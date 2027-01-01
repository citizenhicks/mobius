//! Shared browser/device-code OAuth persistence, single-flight refresh, and RFC 8628 engine.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout};

use super::ModelTransportSettings;
use super::openai_codex::auth::{ChatGptAuth, CodexDeviceLogin};
use super::provider::{ProviderCredential, UsageLimit};
use super::transport::read_bounded;
use super::xai_grok::auth::XaiGrokAuth;
use crate::oauth::{
    DEVICE_CODE_GRANT_TYPE, DevicePollError, REFRESH_LEEWAY, TOKEN_LIMIT,
    classify_device_poll_error, is_expiring, json_error_summary, parse_error_code,
    parse_token_response, resolve_expiry,
};
use crate::{BoxFuture, Error, Result};

const DEFAULT_EXPIRES_IN_SECS: u64 = 3_600;
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);

type AuthMap = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserAuthKind {
    OpenAiCodex,
    XaiGrok,
}

/// Provider-owned browser/device-code account authentication consumed generically by applications.
#[derive(Debug)]
#[non_exhaustive]
pub struct BrowserAuth {
    kind: BrowserAuthKind,
}

impl BrowserAuth {
    pub(super) const CODEX: Self = Self {
        kind: BrowserAuthKind::OpenAiCodex,
    };

    pub(super) const XAI_GROK: Self = Self {
        kind: BrowserAuthKind::XaiGrok,
    };

    /// Reports whether a stored provider credential is configured.
    /// # Errors
    ///
    /// Returns an error if the stored credential cannot be read or decoded.
    pub fn configured(&self, path: &Path) -> Result<bool> {
        match self.kind {
            BrowserAuthKind::OpenAiCodex => ChatGptAuth::configured(path),
            BrowserAuthKind::XaiGrok => XaiGrokAuth::configured(path),
        }
    }

    /// Loads credentials with explicit authentication transport policy.
    /// # Errors
    /// Returns invalid policy or stored credential errors.
    pub fn load_with_transport(
        &self,
        path: &Path,
        settings: ModelTransportSettings,
    ) -> Result<ProviderCredential> {
        match self.kind {
            BrowserAuthKind::OpenAiCodex => Ok(ProviderCredential::Browser(Arc::new(
                ChatGptAuth::load_with_transport(path, settings)?,
            ))),
            BrowserAuthKind::XaiGrok => Ok(ProviderCredential::Browser(Arc::new(
                XaiGrokAuth::load_with_transport(path, settings)?,
            ))),
        }
    }

    /// Starts device authentication with explicit operational policy.
    pub fn start_device_with_transport(
        &self,
        settings: ModelTransportSettings,
    ) -> BoxFuture<'static, Result<DeviceLogin>> {
        match self.kind {
            BrowserAuthKind::OpenAiCodex => Box::pin(async move {
                Ok(DeviceLogin {
                    inner: DeviceLoginKind::OpenAiCodex(CodexDeviceLogin::start(settings).await?),
                })
            }),
            BrowserAuthKind::XaiGrok => Box::pin(async move {
                Ok(DeviceLogin {
                    inner: DeviceLoginKind::Rfc8628(
                        Rfc8628DeviceLogin::start(XaiGrokAuth::spec(), settings).await?,
                    ),
                })
            }),
        }
    }

    /// Reports whether the provider supports cross-device authentication.
    #[must_use]
    pub const fn supports_device_login(&self) -> bool {
        true
    }

    /// Reads account usage through a credential [`Self::load_with_transport`] returned, so
    /// repeated reads reuse its HTTP client and token; `None` for another credential or when
    /// the provider does not expose a usage endpoint.
    #[must_use]
    pub fn usage_limits(
        &self,
        credential: &ProviderCredential,
    ) -> Option<BoxFuture<'static, Result<Vec<UsageLimit>>>> {
        let ProviderCredential::Browser(auth) = credential else {
            return None;
        };
        match self.kind {
            BrowserAuthKind::OpenAiCodex => {
                let auth = Arc::clone(auth).downcast::<ChatGptAuth>().ok()?;
                Some(Box::pin(async move { auth.usage_limits().await }))
            }
            BrowserAuthKind::XaiGrok => None,
        }
    }
}

enum DeviceLoginKind {
    OpenAiCodex(CodexDeviceLogin),
    Rfc8628(Rfc8628DeviceLogin),
}

/// A pending provider device login that owns its verification code and polling client.
pub struct DeviceLogin {
    inner: DeviceLoginKind,
}

impl std::fmt::Debug for DeviceLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            DeviceLoginKind::OpenAiCodex(login) => login.fmt(formatter),
            DeviceLoginKind::Rfc8628(login) => login.fmt(formatter),
        }
    }
}

impl DeviceLogin {
    /// Returns the page where the user enters the device code.
    #[must_use]
    pub fn verification_url(&self) -> &str {
        match &self.inner {
            DeviceLoginKind::OpenAiCodex(_) => CodexDeviceLogin::verification_url(),
            DeviceLoginKind::Rfc8628(login) => login.verification_url(),
        }
    }

    /// Returns the code to enter on the verification page.
    #[must_use]
    pub fn user_code(&self) -> &str {
        match &self.inner {
            DeviceLoginKind::OpenAiCodex(login) => login.user_code(),
            DeviceLoginKind::Rfc8628(login) => login.user_code(),
        }
    }

    /// Polls authentication and stores the credential at the given path.
    /// # Errors
    /// Returns provider, timeout, or credential-storage errors.
    pub async fn complete(self, path: PathBuf) -> Result<()> {
        match self.inner {
            DeviceLoginKind::OpenAiCodex(login) => login.complete(path).await,
            DeviceLoginKind::Rfc8628(login) => login.complete(path).await,
        }
    }
}

/// Declarative RFC 8628 device-code provider parameters.
pub(super) struct Rfc8628Spec {
    pub provider_id: &'static str,
    pub provider_name: &'static str,
    pub missing_login: &'static str,
    pub client_id: &'static str,
    pub scope: &'static str,
    pub device_code_url: &'static str,
    pub token_url: &'static str,
    pub referrer: Option<&'static str>,
    pub verification_host_allowed: fn(&str) -> bool,
    pub verification_host_description: &'static str,
    pub device_headers: Vec<(&'static str, &'static str)>,
    pub refresh_headers: Vec<(&'static str, &'static str)>,
}

/// Persisted credential for any standard RFC 8628 provider.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rfc8628Credential {
    pub access: String,
    pub refresh: String,
    pub expires: u64,
}

/// Reusable single-flight RFC 8628 OAuth session.
pub(super) struct Rfc8628Auth {
    spec: &'static Rfc8628Spec,
    store: ManagedAuth<Rfc8628Credential>,
}

impl Rfc8628Auth {
    pub(super) fn load_with_transport(
        spec: &'static Rfc8628Spec,
        path: impl Into<PathBuf>,
        settings: ModelTransportSettings,
    ) -> Result<Self> {
        Ok(Self {
            spec,
            store: ManagedAuth::load(
                spec.provider_id,
                spec.missing_login,
                path,
                &settings,
                validate_rfc8628_credential,
            )?,
        })
    }

    pub(super) fn configured(spec: &'static Rfc8628Spec, path: &Path) -> Result<bool> {
        configured_entry(path, spec.provider_id, validate_rfc8628_credential)
    }

    pub(super) async fn resolve_token(&self, rejected_token: Option<&str>) -> Result<String> {
        self.resolve_token_at(rejected_token, self.spec.token_url)
            .await
    }

    pub(super) async fn resolve_token_at(
        &self,
        rejected_token: Option<&str>,
        token_url: &str,
    ) -> Result<String> {
        let spec = self.spec;
        self.store
            .resolve(
                rejected_token,
                validate_rfc8628_credential,
                rfc8628_refresh_required,
                |credential| {
                    credential.access.clone() // rules-allow: the token leaves the credential lock as an owned copy
                },
                async |client, saved| {
                    refresh_rfc8628_token(client, spec, token_url, &saved.refresh).await
                },
            )
            .await
    }
}

/// Reusable pending RFC 8628 device-code login.
pub(super) struct Rfc8628DeviceLogin {
    spec: &'static Rfc8628Spec,
    settings: ModelTransportSettings,
    verification_url: String,
    user_code: String,
    device_code: String,
    interval: Duration,
    expires_in: Option<u64>,
    client: Client,
}

impl std::fmt::Debug for Rfc8628DeviceLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Rfc8628DeviceLogin")
            .field("provider", &self.spec.provider_id)
            .field("settings", &self.settings)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
}

impl Rfc8628DeviceLogin {
    pub(super) async fn start(
        spec: &'static Rfc8628Spec,
        settings: ModelTransportSettings,
    ) -> Result<Self> {
        Self::start_at(spec, settings, spec.device_code_url).await
    }

    pub(super) async fn start_at(
        spec: &'static Rfc8628Spec,
        settings: ModelTransportSettings,
        device_code_url: &str,
    ) -> Result<Self> {
        let client = http_client_with_settings(&settings)?;
        let mut form = vec![("client_id", spec.client_id), ("scope", spec.scope)];
        if let Some(referrer) = spec.referrer {
            form.push(("referrer", referrer));
        }
        let mut request = client
            .post(device_code_url)
            .header("accept", "application/json");
        for &(name, value) in &spec.device_headers {
            request = request.header(name, value);
        }
        let response = request.form(&form).send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Auth(format!(
                "{} device-code login is unavailable (HTTP {status})",
                spec.provider_name
            )));
        }
        let response: DeviceCodeResponse =
            bounded_json(response, spec.provider_name, "device-code").await?;
        if response.device_code.trim().is_empty() || response.user_code.trim().is_empty() {
            return Err(Error::Auth(format!(
                "{} device-code response omitted its code",
                spec.provider_name
            )));
        }
        let verification_url = select_verification_url(
            spec,
            response.verification_uri_complete.as_deref(),
            &response.verification_uri,
        )?;
        let interval = response.interval.unwrap_or(5).clamp(1, 30);
        Ok(Self {
            spec,
            settings,
            verification_url,
            user_code: response.user_code,
            device_code: response.device_code,
            interval: Duration::from_secs(interval),
            expires_in: response.expires_in.filter(|seconds| *seconds > 0),
            client,
        })
    }

    pub(super) fn verification_url(&self) -> &str {
        &self.verification_url
    }

    pub(super) fn user_code(&self) -> &str {
        &self.user_code
    }

    pub(super) async fn complete(self, path: PathBuf) -> Result<()> {
        let token_url = self.spec.token_url;
        self.complete_at(path, token_url).await
    }

    pub(super) async fn complete_at(self, path: PathBuf, token_url: &str) -> Result<()> {
        let provider_name = self.spec.provider_name;
        let budget = self.poll_budget();
        timeout(budget, self.finish_inner(path, token_url, budget))
            .await
            .map_err(|error| {
                Error::Auth(format!(
                    "{provider_name} device-code login timed out: {error}"
                ))
            })?
    }

    #[cfg(test)]
    pub(super) const fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    fn poll_budget(&self) -> Duration {
        let configured = Duration::from_millis(self.settings.device_code_timeout_ms);
        self.expires_in
            .map(Duration::from_secs)
            .map_or(configured, |expires| expires.min(configured))
    }

    async fn finish_inner(
        mut self,
        path: PathBuf,
        token_url: &str,
        budget: Duration,
    ) -> Result<()> {
        let started = Instant::now();
        let spec = self.spec;
        let credential = loop {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(Error::Auth(format!(
                    "{} device-code login timed out",
                    spec.provider_name
                )));
            }
            sleep(self.interval.min(remaining)).await;

            let mut request = self
                .client
                .post(token_url)
                .header("accept", "application/json");
            for &(name, value) in &spec.device_headers {
                request = request.header(name, value);
            }
            let response = request
                .form(&[
                    ("grant_type", DEVICE_CODE_GRANT_TYPE),
                    ("device_code", self.device_code.as_str()),
                    ("client_id", spec.client_id),
                ])
                .send()
                .await?;
            let status = response.status();
            let body = read_bounded_body(response, spec.provider_name, "device-token").await?;
            if status.is_success() {
                break decode_rfc8628_token(&body, spec.provider_name, "device-token", None)?;
            }
            match classify_device_poll_error(&body) {
                DevicePollError::AuthorizationPending => {}
                DevicePollError::SlowDown => {
                    self.interval = self
                        .interval
                        .saturating_add(SLOW_DOWN_STEP)
                        .min(MAX_POLL_INTERVAL);
                }
                DevicePollError::AccessDenied => {
                    return Err(Error::Auth(format!(
                        "{} sign-in was denied",
                        spec.provider_name
                    )));
                }
                DevicePollError::ExpiredToken => {
                    return Err(Error::Auth(format!(
                        "{} device-code login expired; try again",
                        spec.provider_name
                    )));
                }
                DevicePollError::Other => {
                    return Err(Error::Auth(format!(
                        "{} device-code login failed with HTTP {status}",
                        spec.provider_name
                    )));
                }
            }
        };
        save_login_entry(path, spec.provider_id, credential).await
    }
}

fn select_verification_url(
    spec: &Rfc8628Spec,
    complete: Option<&str>,
    base: &str,
) -> Result<String> {
    let candidate = complete
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| base.trim());
    let parsed = Url::parse(candidate).map_err(|error| {
        Error::Auth(format!(
            "{} device-code verification URL was invalid: {error}",
            spec.provider_name
        ))
    })?;
    if !is_https_443_host(&parsed, spec.verification_host_allowed) {
        return Err(Error::Auth(format!(
            "{} device-code verification URL must use https on {}",
            spec.provider_name, spec.verification_host_description
        )));
    }
    Ok(candidate.to_owned())
}

async fn refresh_rfc8628_token(
    client: &Client,
    spec: &Rfc8628Spec,
    token_url: &str,
    refresh: &str,
) -> Result<Rfc8628Credential> {
    let mut request = client.post(token_url).header("accept", "application/json");
    for &(name, value) in &spec.refresh_headers {
        request = request.header(name, value);
    }
    let response = request
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", spec.client_id),
        ])
        .send()
        .await?;
    let status = response.status();
    let body = read_bounded_body(response, spec.provider_name, "token refresh").await?;
    if !status.is_success() {
        return Err(rfc8628_refresh_failure(spec.provider_name, status, &body));
    }
    decode_rfc8628_token(&body, spec.provider_name, "token refresh", Some(refresh))
}

fn decode_rfc8628_token(
    body: &[u8],
    provider_name: &str,
    operation: &str,
    fallback_refresh: Option<&str>,
) -> Result<Rfc8628Credential> {
    let token = parse_token_response(body, provider_name, operation, fallback_refresh)?;
    let expires = resolve_expiry(&token, provider_name, DEFAULT_EXPIRES_IN_SECS);
    let Some(refresh) = token.refresh_token else {
        return Err(Error::Auth(format!(
            "{provider_name} {operation} response omitted credentials"
        )));
    };
    Ok(Rfc8628Credential {
        access: token.access_token,
        refresh,
        expires,
    })
}

pub(super) fn rfc8628_refresh_failure(
    provider_name: &str,
    status: StatusCode,
    body: &[u8],
) -> Error {
    match (status, parse_error_code(body).as_deref()) {
        (StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED, Some("invalid_grant")) => {
            Error::Auth(format!("{provider_name} session expired; sign in again"))
        }
        _ => Error::Auth(format!(
            "{provider_name} token refresh failed with HTTP {status}"
        )),
    }
}

fn rfc8628_refresh_required(credential: &Rfc8628Credential, rejected_token: Option<&str>) -> bool {
    rejected_token.map_or_else(
        || is_expiring(credential.expires, REFRESH_LEEWAY),
        |token| credential.access == token,
    )
}

fn validate_rfc8628_credential(credential: Rfc8628Credential) -> Result<Rfc8628Credential> {
    if credential.access.trim().is_empty()
        || credential.refresh.trim().is_empty()
        || credential.expires == 0
    {
        return Err(Error::Auth(
            "saved OAuth credentials are incomplete; log in again".into(),
        ));
    }
    Ok(credential)
}

/// Validates that `url` uses HTTPS on port 443 with no userinfo and a host matching `allowed`.
pub(super) fn is_https_443_host(url: &Url, allowed: impl FnOnce(&str) -> bool) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(allowed)
}

/// Single-flight file-backed OAuth credential store shared by browser-authenticated providers.
pub(super) struct ManagedAuth<C> {
    provider_id: &'static str,
    missing_message: &'static str,
    path: Arc<Path>,
    client: Client,
    credential: Mutex<C>,
}

impl<C> ManagedAuth<C> {
    pub(super) fn load(
        provider_id: &'static str,
        missing_message: &'static str,
        path: impl Into<PathBuf>,
        settings: &ModelTransportSettings,
        validate: fn(C) -> Result<C>,
    ) -> Result<Self>
    where
        C: DeserializeOwned,
    {
        let path: Arc<Path> = path.into().into();
        let credential = read_entry(&path, provider_id, missing_message, validate)?;
        Ok(Self {
            provider_id,
            missing_message,
            path,
            client: http_client_with_settings(settings)?,
            credential: Mutex::new(credential),
        })
    }

    pub(super) const fn client(&self) -> &Client {
        &self.client
    }

    pub(super) async fn resolve<R, F>(
        &self,
        rejected_token: Option<&str>,
        validate: fn(C) -> Result<C>,
        needs_refresh: fn(&C, Option<&str>) -> bool,
        project: fn(&C) -> R,
        refresh: F,
    ) -> Result<R>
    where
        C: Serialize + DeserializeOwned + Send + 'static,
        F: AsyncFnOnce(&Client, &C) -> Result<C>,
    {
        let mut credential = self.credential.lock().await;
        if !needs_refresh(&credential, rejected_token) {
            return Ok(project(&credential));
        }

        let path = Arc::clone(&self.path);
        let provider_id = self.provider_id;
        let missing_message = self.missing_message;
        let (lock, saved) = tokio::task::spawn_blocking(move || {
            let lock = acquire_lock(&path)?;
            let saved = read_entry(&path, provider_id, missing_message, validate)?;
            Ok::<_, Error>((lock, saved))
        })
        .await
        .map_err(|error| Error::Auth(format!("credential lock task failed: {error}")))??;
        if !needs_refresh(&saved, rejected_token) {
            *credential = saved;
            return Ok(project(&credential));
        }

        let refreshed = refresh(&self.client, &saved).await?;
        let path = Arc::clone(&self.path);
        let (refreshed, durability) =
            tokio::task::spawn_blocking(move || write_entry(&path, provider_id, refreshed))
                .await
                .map_err(|error| Error::Auth(format!("credential save task failed: {error}")))??;
        *credential = refreshed;
        let resolved = project(&credential);
        drop(credential);
        drop(lock);
        durability?;
        Ok(resolved)
    }
}

pub(super) fn http_client_with_settings(settings: &ModelTransportSettings) -> Result<Client> {
    super::transport::cached_model_client(None, None, Some(settings.oauth_request_timeout_ms))
}

pub(super) async fn read_bounded_body(
    response: reqwest::Response,
    provider: &'static str,
    operation: &str,
) -> Result<Vec<u8>> {
    read_bounded(response, TOKEN_LIMIT, provider, || {
        Error::Auth(format!("{provider} {operation} response was too large"))
    })
    .await
}

pub(super) async fn bounded_json<T: DeserializeOwned>(
    response: reqwest::Response,
    provider: &'static str,
    operation: &str,
) -> Result<T> {
    let body = read_bounded_body(response, provider, operation).await?;
    serde_json::from_slice(&body).map_err(|error| {
        Error::Auth(format!(
            "{provider} {operation} response was invalid: {}",
            json_error_summary(&error)
        ))
    })
}

pub(super) fn configured_entry<T: DeserializeOwned>(
    path: &Path,
    provider_id: &str,
    validate: impl FnOnce(T) -> Result<T>,
) -> Result<bool> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut auth = parse_auth_file(path, &contents)?;
    let Some(entry) = auth.remove(provider_id) else {
        return Ok(false);
    };
    let credential = decode_entry(path, entry)?;
    validate(credential)?;
    Ok(true)
}

pub(super) fn read_entry<T: DeserializeOwned>(
    path: &Path,
    provider_id: &str,
    missing_message: &str,
    validate: impl FnOnce(T) -> Result<T>,
) -> Result<T> {
    let mut auth = parse_auth_file(path, &fs::read(path)?)?;
    let entry = auth
        .remove(provider_id)
        .ok_or_else(|| Error::Auth(missing_message.into()))?;
    let credential = decode_entry(path, entry)?;
    validate(credential)
}

fn decode_entry<T: DeserializeOwned>(path: &Path, entry: Value) -> Result<T> {
    serde_json::from_value(entry).map_err(|error| {
        Error::Auth(format!(
            "{} is not a valid auth file: {}",
            path.display(),
            json_error_summary(&error)
        ))
    })
}

fn parse_auth_file(path: &Path, contents: &[u8]) -> Result<AuthMap> {
    serde_json::from_slice(contents).map_err(|error| {
        Error::Auth(format!(
            "{} is not a valid auth file: {}",
            path.display(),
            json_error_summary(&error)
        ))
    })
}

pub(super) fn acquire_lock(path: &Path) -> Result<File> {
    secure_parent(path)?;
    let lock_path = path.with_file_name("auth.lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    lock.set_permissions(crate::owner_only::file())?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn write_entry<T: Serialize>(
    path: &Path,
    provider_id: &str,
    credential: T,
) -> Result<(T, Result<()>)> {
    write_entry_with_sync(path, provider_id, credential, File::sync_all)
}

pub(super) fn write_entry_with_sync<T: Serialize>(
    path: &Path,
    provider_id: &str,
    credential: T,
    sync_parent: impl FnOnce(&File) -> io::Result<()>,
) -> Result<(T, Result<()>)> {
    secure_parent(path)?;
    let mut auth = match fs::read(path) {
        Ok(contents) => parse_auth_file(path, &contents)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => AuthMap::new(),
        Err(error) => return Err(error.into()),
    };
    auth.insert(provider_id.into(), serde_json::to_value(&credential)?);
    let contents = serde_json::to_vec_pretty(&auth)?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::Auth("auth path has no parent".into()))?;
    let parent_file = File::open(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file().set_permissions(crate::owner_only::file())?;
    file.write_all(&contents)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    let durability = sync_parent(&parent_file).map_err(Error::PublicationDurability);
    Ok((credential, durability))
}

pub(super) async fn save_login_entry<T: Serialize + Send + 'static>(
    path: PathBuf,
    provider_id: &'static str,
    credential: T,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let _lock = acquire_lock(&path)?;
        write_entry(&path, provider_id, credential)?.1
    })
    .await
    .map_err(|error| Error::Auth(format!("credential lock task failed: {error}")))?
}

fn secure_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Auth("auth path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, crate::owner_only::dir())?;
    Ok(())
}
