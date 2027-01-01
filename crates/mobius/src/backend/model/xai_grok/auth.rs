//! xAI Grok subscription OAuth manifest and request authorization.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;

use super::super::ModelTransportSettings;
use super::super::authorization::{OpenAiAuthorization, ResolvedAuthorization};
use super::super::browser_auth::{Rfc8628Auth, Rfc8628Spec};
use super::PROVIDER_ID;
use crate::{BoxFuture, Error, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthManifest {
    client_id: String,
    scope: String,
    device_code_url: String,
    token_url: String,
    referrer: String,
    client_version: String,
    headers: BTreeMap<String, String>,
}

static MANIFEST: LazyLock<AuthManifest> =
    LazyLock::new(|| crate::config::embedded(include_str!("auth.toml")));

static USER_AGENT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "mobius/{} grok-shell/{}",
        env!("CARGO_PKG_VERSION"),
        MANIFEST.client_version
    )
});

static SPEC: LazyLock<Rfc8628Spec> = LazyLock::new(|| {
    let manifest = LazyLock::force(&MANIFEST);
    Rfc8628Spec {
        provider_id: PROVIDER_ID,
        provider_name: "Grok",
        missing_login: "Grok login is required",
        client_id: manifest.client_id.as_str(),
        scope: manifest.scope.as_str(),
        device_code_url: manifest.device_code_url.as_str(),
        token_url: manifest.token_url.as_str(),
        referrer: Some(manifest.referrer.as_str()),
        verification_host_allowed: is_xai_host,
        verification_host_description: "x.ai",
        device_headers: vec![
            ("x-grok-client-version", manifest.client_version.as_str()),
            ("x-grok-client-surface", "ui"),
        ],
        refresh_headers: vec![("x-grok-client-version", manifest.client_version.as_str())],
    }
});

pub(crate) struct XaiGrokAuth {
    inner: Rfc8628Auth,
}

impl XaiGrokAuth {
    pub(crate) fn spec() -> &'static Rfc8628Spec {
        LazyLock::force(&SPEC)
    }

    pub(crate) fn load_with_transport(
        path: impl Into<PathBuf>,
        settings: ModelTransportSettings,
    ) -> Result<Self> {
        Ok(Self {
            inner: Rfc8628Auth::load_with_transport(Self::spec(), path, settings)?,
        })
    }

    pub(crate) fn configured(path: &Path) -> Result<bool> {
        Rfc8628Auth::configured(Self::spec(), path)
    }
}

pub(super) fn is_xai_host(host: &str) -> bool {
    host == "x.ai" || host.ends_with(".x.ai")
}

pub(super) fn is_allowed_inference_host(host: &str) -> bool {
    is_xai_host(host) || host == "cli-chat-proxy.grok.com"
}

impl OpenAiAuthorization for XaiGrokAuth {
    fn authorize_http<'a>(
        &'a self,
        _streaming: bool,
        session_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        Box::pin(async move {
            let token = self.inner.resolve_token(None).await?;
            let mut headers = MANIFEST
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), Cow::Borrowed(value.as_str())))
                .collect::<Vec<_>>();
            headers.push((
                "x-grok-client-version",
                Cow::Borrowed(MANIFEST.client_version.as_str()),
            ));
            headers.push(("user-agent", Cow::Borrowed(USER_AGENT.as_str())));
            if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
                headers.push(("x-grok-conv-id", Cow::Borrowed(session_id)));
                headers.push(("x-grok-session-id", Cow::Borrowed(session_id)));
            }
            Ok(ResolvedAuthorization {
                token: token.into(),
                headers,
            })
        })
    }

    fn authorize_websocket<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        Box::pin(async {
            Err(Error::Invalid(
                "Grok does not support WebSocket transport".into(),
            ))
        })
    }

    fn recover_unauthorized<'a>(&'a self, rejected_token: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.inner.resolve_token(Some(rejected_token)).await?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests;
