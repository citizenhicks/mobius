//! Generic OAuth 2.1 (PKCE, RFC 9728 discovery, DCR, refresh) and declarative webhook provisioning.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use url::Url;

use super::credentials::{
    ConnectorCredentialStore, StoredConnectorAuth, StoredOauthClient, StoredOauthToken, copy_record,
};
use super::http;
use crate::wire::{ConnectorAuthSpec, ConnectorOauthClientMode, ConnectorWebhookProvision};
use crate::{Error, Result};

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const REFRESH_SKEW_SECONDS: i64 = 60;

/// In-flight OAuth 2.1 PKCE state held in gateway memory until callback completion.
pub(crate) struct PendingOauth {
    pub(crate) connector_id: Arc<str>,
    pub(crate) auth_key: Arc<str>,
    pub(crate) verifier: Arc<str>,
    pub(crate) redirect_uri: Arc<str>,
    pub(crate) client: Arc<StoredOauthClient>,
    pub(crate) requested_scopes: BTreeSet<String>,
    pub(crate) created_at: i64,
}

/// Result of starting an OAuth 2.1 flow for a Connector.
pub(crate) struct StartedOauth {
    pub(crate) state: String,
    pub(crate) auth_url: String,
    pub(crate) pending: PendingOauth,
    pub(crate) local_listener: Option<TcpListener>,
}

/// Resolves the credential storage key for a Connector (shared group when configured, else connector ID).
pub(crate) fn auth_key<'a>(connector_id: &'a str, auth: &'a ConnectorAuthSpec) -> &'a str {
    match auth {
        ConnectorAuthSpec::Oauth2 {
            group: Some(group), ..
        } => group.as_ref(),
        _ => connector_id,
    }
}

/// Starts an OAuth 2.1 PKCE authorization flow using discovery, DCR, user-provided client, or relay.
pub(crate) async fn start(
    connector_id: &Arc<str>,
    mcp_url: Option<&str>,
    auth: &ConnectorAuthSpec,
    existing: Option<&StoredConnectorAuth>,
    supplied_client_id: Option<&str>,
    supplied_client_secret: Option<&str>,
    supplied_redirect_uri: Option<&str>,
) -> Result<StartedOauth> {
    let ConnectorAuthSpec::Oauth2 {
        client_mode,
        client_id: spec_client_id,
        authorization_url,
        token_url,
        scopes,
        extra_params,
        ..
    } = auth
    else {
        return Err(Error::Invalid(
            "this connector does not use OAuth authentication".into(),
        ));
    };

    let (redirect_uri, local_listener) = if let Some(uri) = supplied_redirect_uri
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        validate_redirect_uri(uri)?;
        (Arc::<str>::from(uri), None)
    } else {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let uri: Arc<str> = format!("http://127.0.0.1:{port}/callback").into();
        (uri, Some(listener))
    };

    let (discovered_auth, discovered_token, discovered_reg, discovered_scopes) =
        if authorization_url.is_none() || token_url.is_none() {
            let target = mcp_url.ok_or_else(|| {
                Error::Invalid("OAuth discovery requires a remote MCP endpoint URL".into())
            })?;
            discover_oauth_metadata(target).await?
        } else {
            (None, None, None, Vec::new())
        };

    let auth_endpoint = authorization_url
        .as_deref()
        .or(discovered_auth.as_deref())
        .ok_or_else(|| {
            Error::Invalid("OAuth authorization endpoint could not be discovered".into())
        })?;
    let token_endpoint = token_url
        .as_deref()
        .or(discovered_token.as_deref())
        .ok_or_else(|| Error::Invalid("OAuth token endpoint could not be discovered".into()))?;
    let validated_auth = http::validate_remote_url(auth_endpoint, false)?;
    let validated_token = http::validate_remote_url(token_endpoint, false)?;

    let client = resolve_client(
        *client_mode,
        validated_auth.as_str(),
        validated_token.as_str(),
        discovered_reg.as_deref(),
        &redirect_uri,
        existing.and_then(|record| record.oauth_client.as_ref()),
        supplied_client_id.or(spec_client_id.as_deref()),
        supplied_client_secret,
    )
    .await?;

    let mut requested_scopes = BTreeSet::new();
    if let Some(oauth) = existing.and_then(|record| record.oauth.as_ref()) {
        for scope in &oauth.scopes {
            requested_scopes.insert(scope.to_owned());
        }
    }
    let effective_scopes = if scopes.is_empty() {
        &discovered_scopes
    } else {
        scopes
    };
    for scope in effective_scopes {
        if !scope.trim().is_empty() {
            requested_scopes.insert(scope.trim().to_owned());
        }
    }

    let state = random_token()?;
    let verifier = random_token()?;
    let challenge = pkce_challenge(&verifier);
    let auth_url = build_authorize_url(
        &validated_auth,
        &client.client_id,
        &redirect_uri,
        &challenge,
        &state,
        &requested_scopes,
        extra_params,
    )?;

    let key: Arc<str> = auth_key(connector_id, auth).into();
    Ok(StartedOauth {
        state,
        auth_url,
        pending: PendingOauth {
            connector_id: Arc::clone(connector_id),
            auth_key: key,
            verifier: verifier.into(),
            redirect_uri,
            client,
            requested_scopes,
            created_at: Utc::now().timestamp(),
        },
        local_listener,
    })
}

/// Exchanges an authorization code + PKCE verifier for OAuth tokens at `pending.client.token_url`.
pub(crate) async fn exchange_code(pending: &PendingOauth, code: &str) -> Result<StoredOauthToken> {
    let token_url = http::validate_remote_url(&pending.client.token_url, false)?;
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &pending.redirect_uri),
        ("client_id", &pending.client.client_id),
        ("code_verifier", &pending.verifier),
    ];
    if let Some(secret) = pending.client.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let mut token = post_token_form(&token_url, &form, None).await?;
    for scope in &pending.requested_scopes {
        token.scopes.insert(scope.to_owned());
    }
    Ok(token)
}

/// Returns a fresh API token for `auth_key`, refreshing OAuth access tokens when near expiry.
pub(crate) async fn resolve_api_token(
    credentials: &ConnectorCredentialStore,
    auth_key: &str,
    force_refresh: bool,
) -> Result<Option<Arc<str>>> {
    let Some(record) = credentials.get(auth_key)? else {
        return Ok(None);
    };
    if let Some(bearer) = record.bearer_token.as_ref() {
        return Ok(Some(Arc::clone(bearer)));
    }
    let Some(oauth) = record.oauth.as_ref() else {
        return Ok(None);
    };
    let now = Utc::now().timestamp();
    let expired = force_refresh
        || oauth
            .expires_at
            .is_some_and(|exp| exp <= now.saturating_add(REFRESH_SKEW_SECONDS));
    if !expired {
        return Ok(Some(Arc::clone(&oauth.access_token)));
    }
    let (Some(refresh), Some(client)) =
        (oauth.refresh_token.as_deref(), record.oauth_client.as_ref())
    else {
        return Ok(Some(Arc::clone(&oauth.access_token)));
    };
    let token_url = http::validate_remote_url(&client.token_url, false)?;
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
        ("client_id", &client.client_id),
    ];
    if let Some(secret) = client.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let mut refreshed = post_token_form(&token_url, &form, Some(refresh)).await?;
    for scope in &oauth.scopes {
        refreshed.scopes.insert(scope.to_owned());
    }
    let access = Arc::clone(&refreshed.access_token);
    let refreshed = Arc::new(refreshed);
    credentials.update(auth_key, |existing| {
        let mut next = copy_record(existing);
        next.oauth = Some(Arc::clone(&refreshed));
        Ok(Some(next))
    })?;
    Ok(Some(access))
}

/// Waits for a single localhost OAuth redirect callback and returns the authorization code.
pub(crate) async fn wait_local_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String> {
    let expected = Arc::<str>::from(expected_state);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<String>>(1);
    let accept_loop = async move {
        loop {
            let (stream, _) = listener.accept().await?;
            let expected = Arc::clone(&expected);
            let tx = tx.clone(); // rules-allow: each accepted localhost request needs its sender handle
            let service = service_fn(move |request: Request<Incoming>| {
                let expected = Arc::clone(&expected);
                let tx = tx.clone(); // rules-allow: the HTTP service closure forwards one callback result
                async move {
                    let result = parse_callback_request(&request, &expected);
                    let (status, html) = match &result {
                        Ok(_) => (
                            StatusCode::OK,
                            "<!doctype html><html><body><h2>Connected</h2><p>You can close this window and return to M&ouml;bius.</p></body></html>",
                        ),
                        Err(_) => (
                            StatusCode::BAD_REQUEST,
                            "<!doctype html><html><body><h2>Sign-in did not complete</h2><p>You can close this window and try again in M&ouml;bius.</p></body></html>",
                        ),
                    };
                    drop(tx.send(result).await);
                    let response = Response::builder()
                        .status(status)
                        .header(CONTENT_TYPE, "text/html; charset=utf-8")
                        .body(Full::new(Bytes::from_static(html.as_bytes())))
                        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())));
                    Ok::<_, std::convert::Infallible>(response)
                }
            });
            drop(
                http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(stream), service)
                    .await,
            );
            if let Ok(result) = rx.try_recv() {
                return result;
            }
        }
    };
    tokio::time::timeout(CALLBACK_TIMEOUT, accept_loop)
        .await
        .map_err(|_elapsed| Error::Invalid("OAuth browser sign-in timed out".into()))?
}

/// Calls a Connector's declarative webhook provisioning endpoint using its Bearer token.
pub(crate) async fn provision_webhook(
    provision: &ConnectorWebhookProvision,
    bearer_token: &str,
    webhook_url: &str,
    events: &[String],
) -> Result<(Arc<str>, Arc<str>)> {
    let url = http::validate_remote_url(&provision.create_url, false)?;
    let body = substitute_template(&provision.body, webhook_url, events);
    let auth_value = HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|error| Error::Invalid(format!("invalid authorization header: {error}")))?;
    let response =
        http::send_json(Method::POST, &url, &[(AUTHORIZATION, auth_value)], &body).await?;
    if !(200..300).contains(&response.status) {
        let preview =
            http::redact_secret(&String::from_utf8_lossy(&response.body), Some(bearer_token));
        return Err(Error::Invalid(format!(
            "webhook provisioning failed with HTTP {}: {}",
            response.status,
            preview.chars().take(240).collect::<String>()
        )));
    }
    let parsed: Value = serde_json::from_slice(&response.body)?;
    let remote_id = parsed
        .pointer(&provision.id_pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::Invalid("webhook provisioning response did not include a webhook ID".into())
        })?;
    let secret = parsed
        .pointer(&provision.secret_pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::Invalid("webhook provisioning response did not include a signing secret".into())
        })?;
    Ok((Arc::from(remote_id), Arc::from(secret)))
}

const PATH_SEGMENT_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Best-effort deletes a previously provisioned remote webhook on disconnect.
pub(crate) async fn deprovision_webhook(
    provision: &ConnectorWebhookProvision,
    bearer_token: &str,
    remote_id: &str,
) {
    let Some(template) = provision.delete_url.as_deref() else {
        return;
    };
    let encoded_id = percent_encoding::utf8_percent_encode(remote_id, PATH_SEGMENT_ENCODE);
    let resolved = template.replace("{id}", &encoded_id.to_string());
    let Ok(url) = http::validate_remote_url(&resolved, false) else {
        return;
    };
    let Ok(auth_value) = HeaderValue::from_str(&format!("Bearer {bearer_token}")) else {
        return;
    };
    drop(
        http::send(
            Method::DELETE,
            &url,
            &[(AUTHORIZATION, auth_value)],
            Vec::new(),
        )
        .await,
    );
}

fn substitute_template(template: &Value, webhook_url: &str, events: &[String]) -> Value {
    match template {
        Value::String(text) if text == "{webhook_url}" => Value::String(webhook_url.to_owned()),
        Value::String(text) if text == "{events}" => {
            Value::Array(events.iter().map(|e| Value::String(e.to_owned())).collect())
        }
        Value::String(text) => Value::String(text.replace("{webhook_url}", webhook_url)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_template(item, webhook_url, events))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.to_owned(), substitute_template(v, webhook_url, events)))
                .collect(),
        ),
        Value::Null => Value::Null,
        Value::Bool(flag) => Value::Bool(*flag),
        Value::Number(num) => Value::Number(serde_json::Number::clone(num)), // rules-allow: small scalar JSON number copied while rendering template
    }
}

fn parse_callback_request(request: &Request<Incoming>, expected_state: &str) -> Result<String> {
    let query = request.uri().query().unwrap_or_default();
    let mut code = None;
    let mut state = None;
    let mut error_param = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error_param = Some(value.into_owned()),
            _ => {}
        }
    }
    if let Some(error) = error_param {
        return Err(Error::Invalid(format!(
            "OAuth provider rejected sign-in: {error}"
        )));
    }
    if state.as_deref() != Some(expected_state) {
        return Err(Error::Invalid("OAuth callback state mismatch".into()));
    }
    code.filter(|value| !value.is_empty()).ok_or_else(|| {
        Error::Invalid("OAuth callback did not include an authorization code".into())
    })
}

#[derive(Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    registration_endpoint: Option<String>,
}

async fn discover_oauth_metadata(
    mcp_url: &str,
) -> Result<(Option<String>, Option<String>, Option<String>, Vec<String>)> {
    let parsed = http::validate_remote_url(mcp_url, false)?;
    let probe = http::send_json(
        Method::POST,
        &parsed,
        &[],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "mobius", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await?;

    let mut resource_metadata_url = None;
    let mut header_scopes = Vec::new();
    if let Some(www) = probe
        .headers
        .get(hyper::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
    {
        resource_metadata_url = extract_auth_param(www, "resource_metadata");
        if let Some(scope) = extract_auth_param(www, "scope") {
            header_scopes.extend(scope.split_whitespace().map(str::to_owned));
        }
    }

    let origin = format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or_default(),
        parsed.port().map_or_else(String::new, |p| format!(":{p}"))
    );
    let mut auth_servers = Vec::new();
    let mut candidate_rm = Vec::new();
    if let Some(explicit) = resource_metadata_url {
        candidate_rm.push(explicit);
    }
    let path = parsed.path().trim_end_matches('/');
    if !path.is_empty() && path != "/" {
        candidate_rm.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    candidate_rm.push(format!("{origin}/.well-known/oauth-protected-resource"));

    for candidate in candidate_rm {
        let Ok(rm_url) = http::validate_remote_url(&candidate, false) else {
            continue;
        };
        if let Ok(resp) = http::send(Method::GET, &rm_url, &[], Vec::new()).await
            && (200..300).contains(&resp.status)
            && let Ok(meta) = serde_json::from_slice::<ProtectedResourceMetadata>(&resp.body)
        {
            if header_scopes.is_empty() {
                header_scopes = meta.scopes_supported;
            }
            if !meta.authorization_servers.is_empty() {
                auth_servers = meta.authorization_servers;
                break;
            }
        }
    }
    if auth_servers.is_empty() {
        auth_servers.push(origin);
    }

    for server in auth_servers {
        let trimmed = server.trim_end_matches('/');
        let Ok(server_url) = http::validate_remote_url(trimmed, false) else {
            continue;
        };
        let server_origin = format!(
            "{}://{}{}",
            server_url.scheme(),
            server_url.host_str().unwrap_or_default(),
            server_url
                .port()
                .map_or_else(String::new, |p| format!(":{p}"))
        );
        let candidates = [
            format!("{trimmed}/.well-known/oauth-authorization-server"),
            format!("{server_origin}/.well-known/oauth-authorization-server"),
            format!("{trimmed}/.well-known/openid-configuration"),
        ];
        for candidate in candidates {
            let Ok(as_url) = http::validate_remote_url(&candidate, false) else {
                continue;
            };
            if let Ok(resp) = http::send(Method::GET, &as_url, &[], Vec::new()).await
                && (200..300).contains(&resp.status)
                && let Ok(meta) = serde_json::from_slice::<AuthorizationServerMetadata>(&resp.body)
                && meta.authorization_endpoint.is_some()
                && meta.token_endpoint.is_some()
            {
                return Ok((
                    meta.authorization_endpoint,
                    meta.token_endpoint,
                    meta.registration_endpoint,
                    header_scopes,
                ));
            }
        }
    }
    Err(Error::Invalid(
        "could not discover OAuth 2.1 metadata for this MCP server".into(),
    ))
}

#[derive(Deserialize)]
struct DcrResponse {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "client resolution merges discovery, persisted state, and user input"
)]
async fn resolve_client(
    mode: ConnectorOauthClientMode,
    authorization_url: &str,
    token_url: &str,
    registration_url: Option<&str>,
    redirect_uri: &str,
    existing: Option<&Arc<StoredOauthClient>>,
    supplied_client_id: Option<&str>,
    supplied_client_secret: Option<&str>,
) -> Result<Arc<StoredOauthClient>> {
    match mode {
        ConnectorOauthClientMode::Dcr => {
            let reg_endpoint = registration_url.ok_or_else(|| {
                Error::Invalid(
                    "this server does not advertise OAuth Dynamic Client Registration".into(),
                )
            })?;
            let reg_url = http::validate_remote_url(reg_endpoint, false)?;
            let body = json!({
                "client_name": "Möbius",
                "redirect_uris": [redirect_uri],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none"
            });
            let response = http::send_json(Method::POST, &reg_url, &[], &body).await?;
            if !(200..300).contains(&response.status) {
                return Err(Error::Invalid(format!(
                    "OAuth dynamic client registration failed with HTTP {}",
                    response.status
                )));
            }
            let registered: DcrResponse = serde_json::from_slice(&response.body)?;
            Ok(Arc::new(StoredOauthClient {
                client_id: registered.client_id.into(),
                client_secret: registered.client_secret.map(Into::into),
                authorization_url: authorization_url.into(),
                token_url: token_url.into(),
            }))
        }
        ConnectorOauthClientMode::UserProvided => {
            if let Some(client_id) = supplied_client_id
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let secret = supplied_client_secret
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(Arc::from);
                return Ok(Arc::new(StoredOauthClient {
                    client_id: client_id.into(),
                    client_secret: secret,
                    authorization_url: authorization_url.into(),
                    token_url: token_url.into(),
                }));
            }
            if let Some(stored) = existing {
                return Ok(Arc::new(StoredOauthClient {
                    client_id: Arc::clone(&stored.client_id),
                    client_secret: stored.client_secret.as_ref().map(Arc::clone),
                    authorization_url: authorization_url.into(),
                    token_url: token_url.into(),
                }));
            }
            Err(Error::Invalid(
                "enter your OAuth client ID before signing in".into(),
            ))
        }
        ConnectorOauthClientMode::CloudRelay => {
            let client_id = supplied_client_id
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    Error::Invalid("this relayed OAuth connector is missing its client ID".into())
                })?;
            Ok(Arc::new(StoredOauthClient {
                client_id: client_id.into(),
                client_secret: None,
                authorization_url: authorization_url.into(),
                token_url: token_url.into(),
            }))
        }
    }
}

async fn post_token_form(
    token_url: &Url,
    fields: &[(&str, &str)],
    fallback_refresh: Option<&str>,
) -> Result<StoredOauthToken> {
    let body = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in fields {
            serializer.append_pair(k, v);
        }
        serializer.finish().into_bytes()
    };
    let headers = [(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    )];
    let response = http::send(Method::POST, token_url, &headers, body).await?;
    if !(200..300).contains(&response.status) {
        return Err(Error::Invalid(format!(
            "OAuth token exchange failed with HTTP {}",
            response.status
        )));
    }
    let parsed: TokenResponse = serde_json::from_slice(&response.body)?;
    if parsed.access_token.is_empty() {
        return Err(Error::Invalid(
            "OAuth token response was missing access_token".into(),
        ));
    }
    let expires_at = parsed
        .expires_in
        .filter(|seconds| *seconds > 0)
        .map(|seconds| Utc::now().timestamp().saturating_add(seconds));
    let scopes = parsed
        .scope
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let refresh_token = parsed
        .refresh_token
        .filter(|value| !value.is_empty())
        .or_else(|| fallback_refresh.map(str::to_owned))
        .map(Into::into);
    Ok(StoredOauthToken {
        access_token: parsed.access_token.into(),
        refresh_token,
        expires_at,
        scopes,
    })
}

fn build_authorize_url(
    base: &Url,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
    scopes: &BTreeSet<String>,
    extra_params: &BTreeMap<String, String>,
) -> Result<String> {
    let mut url = Url::parse(base.as_str())
        .map_err(|error| Error::Invalid(format!("invalid authorization URL: {error}")))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("code_challenge", challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", state);
        if !scopes.is_empty() {
            let joined = scopes
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            query.append_pair("scope", &joined);
        }
        for (key, value) in extra_params {
            query.append_pair(key, value);
        }
    }
    Ok(url.into())
}

fn validate_redirect_uri(uri: &str) -> Result<()> {
    let parsed = Url::parse(uri)
        .map_err(|error| Error::Invalid(format!("invalid OAuth redirect URI: {error}")))?;
    let valid_scheme = parsed.scheme() == "https"
        || (cfg!(test) && parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"));
    if !valid_scheme || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::Invalid(
            "remote OAuth redirect URI must use HTTPS".into(),
        ));
    }
    Ok(())
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_err| Error::Internal("random generator failed for OAuth state".into()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn extract_auth_param(header: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let (_, rest) = header.split_once(&needle)?;
    if let Some(quoted) = rest.strip_prefix('"') {
        let (value, _) = quoted.split_once('"')?;
        Some(value.to_owned())
    } else {
        rest.split(|c: char| c == ',' || c.is_whitespace())
            .next()
            .map(str::to_owned)
    }
}

/// Builds the outbound HTTP authentication header pair for a Connector's auth spec and secret.
pub(crate) fn auth_header(
    spec: &ConnectorAuthSpec,
    secret: &str,
) -> Result<(HeaderName, HeaderValue)> {
    let (name, prefix) = match spec {
        ConnectorAuthSpec::Bearer { header, prefix, .. } => (
            header.as_deref().unwrap_or("authorization"),
            prefix.as_deref().unwrap_or("Bearer "),
        ),
        _ => ("authorization", "Bearer "),
    };
    let header_name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| Error::Invalid(format!("invalid auth header name `{name}`: {error}")))?;
    let mut value = HeaderValue::from_str(&format!("{prefix}{secret}"))
        .map_err(|error| Error::Invalid(format!("invalid auth header value: {error}")))?;
    value.set_sensitive(true);
    Ok((header_name, value))
}
