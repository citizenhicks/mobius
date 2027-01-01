//! ChatGPT OAuth login, credential persistence, and request authorization.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::{Instant, sleep, timeout};

use super::super::ModelTransportSettings;
use super::super::authorization::{OpenAiAuthorization, ResolvedAuthorization, UnauthorizedRetry};
use super::super::browser_auth::{
    ManagedAuth, bounded_json, configured_entry, http_client_with_settings, read_bounded_body,
    save_login_entry,
};
use super::super::provider::UsageLimit;
use super::PROVIDER_ID;
use crate::oauth::{
    REFRESH_LEEWAY, is_expiring, jwt_payload, now_secs, parse_error_code, parse_token_response,
};
use crate::{BoxFuture, Error, Result};

const PROVIDER_NAME: &str = "ChatGPT";
const MISSING_LOGIN: &str = "ChatGPT login is required";
const MAX_USAGE_LABEL_BYTES: usize = 128;
const MAX_USAGE_WINDOW_SECONDS: u64 = 366 * 24 * 60 * 60;
const MAX_USAGE_RESET_AT: i64 = 253_402_300_799;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthManifest {
    client_id: String,
    token_url: String,
    device_user_code_url: String,
    device_token_url: String,
    device_verification_url: String,
    device_redirect_uri: String,
    usage_url: String,
    jwt_auth_claim: String,
    headers: BTreeMap<String, String>,
    websocket_headers: BTreeMap<String, String>,
}

static MANIFEST: LazyLock<AuthManifest> =
    LazyLock::new(|| crate::config::embedded(include_str!("auth.toml")));

pub(crate) struct ChatGptAuth {
    store: ManagedAuth<OAuthCredential>,
}

/// A pending ChatGPT device login that owns its code and polling client.
pub(crate) struct CodexDeviceLogin {
    settings: ModelTransportSettings,
    user_code: String,
    device_auth_id: String,
    interval: Duration,
    client: Client,
}

impl std::fmt::Debug for CodexDeviceLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceLogin")
            .field("settings", &self.settings)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthCredential {
    access: String,
    refresh: String,
    expires: u64,
    account_id: String,
}

#[derive(Serialize)]
struct DeviceUserCodeRequest {
    client_id: &'static str,
}

#[derive(Deserialize)]
struct DeviceUserCodeResponse {
    device_auth_id: String,
    // The device-code endpoint has returned both spellings.
    #[serde(alias = "usercode")] // rules-allow: external API spelling
    user_code: String,
    interval: String,
}

#[derive(Serialize)]
struct DeviceTokenRequest<'a> {
    device_auth_id: &'a str,
    user_code: &'a str,
}

#[derive(Deserialize)]
struct DeviceTokenResponse {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

impl ChatGptAuth {
    pub(crate) fn load_with_transport(
        path: impl Into<PathBuf>,
        settings: ModelTransportSettings,
    ) -> Result<Self> {
        Ok(Self {
            store: ManagedAuth::load(
                PROVIDER_ID,
                MISSING_LOGIN,
                path,
                &settings,
                validate_credential,
            )?,
        })
    }

    pub(crate) fn configured(path: &Path) -> Result<bool> {
        configured_entry(path, PROVIDER_ID, validate_credential)
    }

    async fn authorization(&self) -> Result<(String, String)> {
        self.resolve_authorization(None).await
    }

    async fn resolve_authorization(
        &self,
        rejected_token: Option<&str>,
    ) -> Result<(String, String)> {
        self.store
            .resolve(
                rejected_token,
                validate_credential,
                refresh_required,
                resolved,
                async |client, saved| refresh_token(client, &saved.refresh).await,
            )
            .await
    }

    pub(crate) async fn usage_limits(&self) -> Result<Vec<UsageLimit>> {
        self.usage_limits_at(MANIFEST.usage_url.as_str()).await
    }

    async fn usage_limits_at(&self, url: &str) -> Result<Vec<UsageLimit>> {
        let mut retry = UnauthorizedRetry::default();
        loop {
            let authorization =
                <Self as OpenAiAuthorization>::authorize_http(self, false, None).await?;
            let mut request = self
                .store
                .client()
                .get(url)
                .bearer_auth(&authorization.token);
            for (name, value) in authorization.headers {
                request = request.header(name, value.as_ref());
            }
            let response = request.send().await?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED
                && retry.retry_unauthorized(self, &authorization.token).await?
            {
                continue;
            }
            if !status.is_success() {
                return Err(Error::Auth(format!(
                    "ChatGPT usage request failed with HTTP {status}"
                )));
            }
            return parse_usage_limits(&bounded_json(response, PROVIDER_NAME, "usage").await?);
        }
    }
}

impl CodexDeviceLogin {
    pub(crate) async fn start(settings: ModelTransportSettings) -> Result<Self> {
        let client = http_client_with_settings(&settings)?;
        let response = client
            .post(MANIFEST.device_user_code_url.as_str())
            .json(&DeviceUserCodeRequest {
                client_id: MANIFEST.client_id.as_str(),
            })
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Auth(format!(
                "ChatGPT device-code login is unavailable (HTTP {status})"
            )));
        }
        let response: DeviceUserCodeResponse =
            bounded_json(response, PROVIDER_NAME, "device-code").await?;
        if response.device_auth_id.trim().is_empty() || response.user_code.trim().is_empty() {
            return Err(Error::Auth(
                "ChatGPT device-code response omitted its code".into(),
            ));
        }
        let interval = response
            .interval
            .trim()
            .parse::<u64>()
            .map_err(|error| {
                Error::Auth(format!("ChatGPT device-code interval was invalid: {error}"))
            })?
            .clamp(1, 30);
        Ok(Self {
            user_code: response.user_code,
            device_auth_id: response.device_auth_id,
            interval: Duration::from_secs(interval),
            client,
            settings,
        })
    }

    pub(crate) fn verification_url() -> &'static str {
        MANIFEST.device_verification_url.as_str()
    }

    pub(crate) fn user_code(&self) -> &str {
        &self.user_code
    }

    pub(crate) async fn complete(self, path: PathBuf) -> Result<()> {
        timeout(
            Duration::from_millis(self.settings.device_code_timeout_ms),
            self.finish_inner(path),
        )
        .await
        .map_err(|error| Error::Auth(format!("ChatGPT device-code login timed out: {error}")))?
    }

    async fn finish_inner(self, path: PathBuf) -> Result<()> {
        let started = Instant::now();
        let response = loop {
            let response = self
                .client
                .post(MANIFEST.device_token_url.as_str())
                .json(&DeviceTokenRequest {
                    device_auth_id: &self.device_auth_id,
                    user_code: &self.user_code,
                })
                .send()
                .await?;
            let status = response.status();
            if status.is_success() {
                break bounded_json::<DeviceTokenResponse>(response, PROVIDER_NAME, "device-token")
                    .await?;
            }
            if !matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
                return Err(Error::Auth(format!(
                    "ChatGPT device-code login failed with HTTP {status}"
                )));
            }
            let remaining = Duration::from_millis(self.settings.device_code_timeout_ms)
                .saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(Error::Auth("ChatGPT device-code login timed out".into()));
            }
            sleep(self.interval.min(remaining)).await;
        };
        if response.authorization_code.trim().is_empty()
            || response.code_challenge.trim().is_empty()
            || response.code_verifier.trim().is_empty()
        {
            return Err(Error::Auth(
                "ChatGPT device-token response omitted authorization data".into(),
            ));
        }
        let credential = exchange_code(
            &self.client,
            &response.authorization_code,
            &response.code_verifier,
            MANIFEST.device_redirect_uri.as_str(),
        )
        .await?;
        save_login_entry(path, PROVIDER_ID, credential).await
    }
}

fn parse_usage_limits(payload: &Value) -> Result<Vec<UsageLimit>> {
    let payload = payload
        .as_object()
        .ok_or_else(|| Error::Auth("ChatGPT usage response was not an object".into()))?;
    let mut limits = parse_usage_bucket(payload.get("rate_limit"), "codex", "Codex")?;
    let Some(additional) = payload.get("additional_rate_limits") else {
        return Ok(limits);
    };
    let Some(additional) = additional.as_array() else {
        if additional.is_null() {
            return Ok(limits);
        }
        return Err(Error::Auth(
            "ChatGPT usage response contained invalid additional limits".into(),
        ));
    };
    for bucket in additional {
        let bucket = bucket.as_object().ok_or_else(|| {
            Error::Auth("ChatGPT usage response contained invalid additional limit".into())
        })?;
        let id = required_usage_name(bucket.get("metered_feature"), "metered feature")?;
        let label = required_usage_name(bucket.get("limit_name"), "limit name")?;
        limits.extend(parse_usage_bucket(bucket.get("rate_limit"), &id, &label)?);
    }
    let mut ids = BTreeSet::new();
    if limits.iter().any(|limit| !ids.insert(&limit.id)) {
        return Err(Error::Auth(
            "ChatGPT usage response contained duplicate limit IDs".into(),
        ));
    }
    Ok(limits)
}

fn parse_usage_bucket(
    rate_limit: Option<&Value>,
    bucket_id: &str,
    label: &str,
) -> Result<Vec<UsageLimit>> {
    let Some(rate_limit) = rate_limit else {
        return Ok(Vec::new());
    };
    let Some(rate_limit) = rate_limit.as_object() else {
        if rate_limit.is_null() {
            return Ok(Vec::new());
        }
        return Err(Error::Auth(
            "ChatGPT usage response contained invalid rate-limit data".into(),
        ));
    };
    let mut limits = Vec::new();
    for (field, suffix) in [
        ("primary_window", "primary"),
        ("secondary_window", "secondary"),
    ] {
        let Some(window) = rate_limit.get(field) else {
            continue;
        };
        if let Some(limit) = parse_usage_window(window, bucket_id, label, suffix)? {
            limits.push(limit);
        }
    }
    Ok(limits)
}

fn parse_usage_window(
    window: &Value,
    bucket_id: &str,
    label: &str,
    suffix: &str,
) -> Result<Option<UsageLimit>> {
    if window.is_null() {
        return Ok(None);
    }
    let window = window
        .as_object()
        .ok_or_else(|| Error::Auth("ChatGPT usage response contained invalid window".into()))?;
    let used_percent = window
        .get("used_percent")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        .ok_or_else(|| Error::Auth("ChatGPT usage response contained invalid percentage".into()))?;
    let window_seconds = window
        .get("limit_window_seconds")
        .and_then(Value::as_u64)
        .filter(|seconds| (1..=MAX_USAGE_WINDOW_SECONDS).contains(seconds))
        .ok_or_else(|| {
            Error::Auth("ChatGPT usage response contained invalid window length".into())
        })?;
    let resets_at = match window.get("reset_at") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|reset| (0..=MAX_USAGE_RESET_AT).contains(reset))
                .ok_or_else(|| {
                    Error::Auth("ChatGPT usage response contained invalid reset time".into())
                })?,
        ),
    };
    Ok(Some(UsageLimit {
        id: format!("{bucket_id}:{suffix}"),
        label: label.to_owned(),
        remaining_fraction: 1.0 - used_percent / 100.0,
        window_seconds,
        resets_at,
    }))
}

fn required_usage_name(value: Option<&Value>, field: &str) -> Result<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.len() <= MAX_USAGE_LABEL_BYTES)
        .map(str::to_owned)
        .ok_or_else(|| Error::Auth(format!("ChatGPT usage response contained invalid {field}")))
}

async fn exchange_code(
    client: &Client,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthCredential> {
    token_request(
        client,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", MANIFEST.client_id.as_str()),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ],
        "exchange",
    )
    .await
}

async fn refresh_token(client: &Client, refresh: &str) -> Result<OAuthCredential> {
    token_request(
        client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", MANIFEST.client_id.as_str()),
        ],
        "refresh",
    )
    .await
}

async fn token_request(
    client: &Client,
    form: &[(&str, &str)],
    operation: &str,
) -> Result<OAuthCredential> {
    let response = client
        .post(MANIFEST.token_url.as_str())
        .form(form)
        .send()
        .await?;
    let status = response.status();
    let label = format!("token {operation}");
    let body = read_bounded_body(response, PROVIDER_NAME, &label).await?;
    if !status.is_success() {
        return Err(token_failure(status, operation, &body));
    }
    let token = parse_token_response(&body, PROVIDER_NAME, &label, None)?;
    let (Some(refresh), Some(expires_in)) = (token.refresh_token, token.expires_in) else {
        return Err(Error::Auth(format!(
            "ChatGPT token {operation} response omitted credentials"
        )));
    };
    let account_id = account_id(&token.access_token)?;
    Ok(OAuthCredential {
        access: token.access_token,
        refresh,
        expires: now_secs().saturating_add(expires_in),
        account_id,
    })
}

fn token_failure(status: StatusCode, operation: &str, body: &[u8]) -> Error {
    let code = parse_error_code(body);
    let reason = match (operation, status, code.as_deref()) {
        ("refresh", StatusCode::UNAUTHORIZED, Some("refresh_token_expired")) => {
            "ChatGPT session expired; sign in again"
        }
        (
            "refresh",
            StatusCode::UNAUTHORIZED,
            Some("refresh_token_reused" | "refresh_token_invalidated"),
        ) => "ChatGPT session is no longer valid; sign in again",
        _ => {
            return Error::Auth(format!(
                "ChatGPT token {operation} failed with HTTP {status}"
            ));
        }
    };
    Error::Auth(reason.into())
}

fn account_id(access_token: &str) -> Result<String> {
    jwt_payload(access_token, PROVIDER_NAME)?
        .get(MANIFEST.jwt_auth_claim.as_str())
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::Auth("ChatGPT access token omitted its account ID".into()))
}

fn refresh_required(credential: &OAuthCredential, rejected_token: Option<&str>) -> bool {
    rejected_token.map_or_else(
        || is_expiring(credential.expires, REFRESH_LEEWAY),
        |token| credential.access == token,
    )
}

fn resolved(credential: &OAuthCredential) -> (String, String) {
    (
        credential.access.clone(), // rules-allow: the token leaves the credential lock as an owned copy
        credential.account_id.clone(), // rules-allow: the account ID leaves the credential lock as an owned copy
    )
}

fn validate_credential(credential: OAuthCredential) -> Result<OAuthCredential> {
    if credential.access.is_empty()
        || credential.refresh.is_empty()
        || credential.account_id.is_empty()
        || credential.expires == 0
    {
        return Err(Error::Auth(
            "saved ChatGPT credentials are incomplete; log in again".into(),
        ));
    }
    if account_id(&credential.access)? != credential.account_id {
        return Err(Error::Auth(
            "saved ChatGPT account ID does not match its access token; log in again".into(),
        ));
    }
    Ok(credential)
}

impl OpenAiAuthorization for ChatGptAuth {
    fn authorize_http<'a>(
        &'a self,
        streaming: bool,
        session_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        Box::pin(async move {
            let (token, account_id) = self.authorization().await?;
            let mut headers = MANIFEST
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), Cow::Borrowed(value.as_str())))
                .collect::<Vec<_>>();
            headers.push(("chatgpt-account-id", account_id.into()));
            headers.push((
                "user-agent",
                concat!("mobius/", env!("CARGO_PKG_VERSION")).into(),
            ));
            if let Some(session_id) = session_id {
                headers.push(("session-id", Cow::Borrowed(session_id)));
                headers.push(("thread-id", Cow::Borrowed(session_id)));
                if streaming {
                    headers.push(("x-client-request-id", Cow::Borrowed(session_id)));
                }
            }
            Ok(ResolvedAuthorization {
                token: token.into(),
                headers,
            })
        })
    }

    fn authorize_websocket<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        Box::pin(async move {
            let (token, account_id) = self.authorization().await?;
            Ok(ResolvedAuthorization {
                token: token.into(),
                headers: MANIFEST
                    .headers
                    .iter()
                    .chain(&MANIFEST.websocket_headers)
                    .map(|(name, value)| (name.as_str(), Cow::Borrowed(value.as_str())))
                    .chain([
                        ("chatgpt-account-id", account_id.into()),
                        (
                            "user-agent",
                            concat!("mobius/", env!("CARGO_PKG_VERSION")).into(),
                        ),
                        ("session-id", Cow::Borrowed(session_id)),
                        ("thread-id", Cow::Borrowed(session_id)),
                        ("x-client-request-id", Cow::Borrowed(session_id)),
                    ])
                    .collect(),
            })
        })
    }

    fn recover_unauthorized<'a>(&'a self, rejected_token: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.resolve_authorization(Some(rejected_token)).await?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests;
