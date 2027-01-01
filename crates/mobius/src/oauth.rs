//! Shared transport-agnostic OAuth 2.0/2.1 token, expiry, PKCE, and RFC 8628 primitives.

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::{Error, Result};

/// Proactive refresh margin before an access token expires.
pub const REFRESH_LEEWAY: Duration = Duration::from_secs(60);

/// Maximum response body accepted from an OAuth endpoint.
pub const TOKEN_LIMIT: usize = 64 * 1024;

/// RFC 8628 device authorization grant type.
pub const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Normalized OAuth 2.0/2.1 token endpoint payload.
#[derive(Debug, PartialEq, Eq)]
pub struct OAuthToken {
    /// Bearer access token.
    pub access_token: String,
    /// Rotated refresh token, or the caller's fallback refresh token when not rotated.
    pub refresh_token: Option<String>,
    /// Positive lifetime in seconds returned by the server, if present.
    pub expires_in: Option<u64>,
    /// Scopes granted in the token response, split on whitespace or commas.
    pub scopes: BTreeSet<String>,
}

/// RFC 8628 §3.5 device token polling error classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevicePollError {
    /// The user has not yet completed verification.
    AuthorizationPending,
    /// Polling is too fast; callers must increase the poll interval.
    SlowDown,
    /// The user rejected the authorization request.
    AccessDenied,
    /// The device code expired before approval.
    ExpiredToken,
    /// Any other terminal error response.
    Other,
}

#[derive(Deserialize)]
struct RawTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

/// Current Unix timestamp in whole seconds.
#[must_use]
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Reports whether a token expiring at `expires_at` (Unix seconds) is within `leeway` of expiry.
#[must_use]
pub fn is_expiring(expires_at: u64, leeway: Duration) -> bool {
    now_secs().saturating_add(leeway.as_secs()) >= expires_at
}

/// Computes an RFC 7636 `S256` PKCE challenge for `verifier`.
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Describes a JSON failure by kind and position without echoing credential-bearing input.
#[must_use]
pub fn json_error_summary(error: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}

/// Decodes the unverified JSON payload segment of a JWT access token.
/// # Errors
/// Returns an authentication error when `token` exceeds [`TOKEN_LIMIT`], is not a three-segment
/// JWT, or does not contain a valid base64url-encoded JSON payload.
pub fn jwt_payload(token: &str, provider: &str) -> Result<Value> {
    if token.len() > TOKEN_LIMIT {
        return Err(Error::Auth(format!(
            "{provider} access token was too large"
        )));
    }
    let mut segments = token.split('.');
    let _header = segments.next();
    let payload = segments
        .next()
        .ok_or_else(|| Error::Auth(format!("{provider} access token was not a JWT")))?;
    if segments.next().is_none() || segments.next().is_some() {
        return Err(Error::Auth(format!(
            "{provider} access token was not a JWT"
        )));
    }
    let payload = URL_SAFE_NO_PAD.decode(payload).map_err(|error| {
        Error::Auth(format!(
            "{provider} access token payload was invalid: {error}"
        ))
    })?;
    serde_json::from_slice(&payload).map_err(|error| {
        Error::Auth(format!(
            "{provider} access token payload was invalid: {}",
            json_error_summary(&error)
        ))
    })
}

/// Parses an OAuth 2.0/2.1 token response without echoing secrets in error messages.
/// # Errors
/// Returns an authentication error if `body` is invalid JSON or omits `access_token`.
pub fn parse_token_response(
    body: &[u8],
    provider: &str,
    operation: &str,
    fallback_refresh: Option<&str>,
) -> Result<OAuthToken> {
    let raw: RawTokenResponse = serde_json::from_slice(body).map_err(|error| {
        Error::Auth(format!(
            "{provider} {operation} response was invalid: {}",
            json_error_summary(&error)
        ))
    })?;
    if raw.access_token.trim().is_empty() {
        return Err(Error::Auth(format!(
            "{provider} {operation} response omitted credentials"
        )));
    }
    let refresh_token = raw
        .refresh_token
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            fallback_refresh
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        });
    let expires_in = raw
        .expires_in
        .and_then(|seconds| (seconds > 0).then(|| u64::try_from(seconds).ok()).flatten());
    let scopes = raw
        .scope
        .unwrap_or_default()
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(OAuthToken {
        access_token: raw.access_token,
        refresh_token,
        expires_in,
        scopes,
    })
}

/// Resolves an absolute Unix expiry timestamp from `expires_in`, JWT `exp`, or `default_ttl_secs`.
#[must_use]
pub fn resolve_expiry(token: &OAuthToken, provider: &str, default_ttl_secs: u64) -> u64 {
    if let Some(seconds) = token.expires_in {
        return now_secs().saturating_add(seconds);
    }
    if let Ok(payload) = jwt_payload(&token.access_token, provider)
        && let Some(exp) = payload.get("exp").and_then(Value::as_u64)
        && exp > 0
    {
        return exp;
    }
    now_secs().saturating_add(default_ttl_secs)
}

/// Extracts an OAuth error code from either RFC 6749 `{"error":"..."}` or `{"error":{"code":"..."}}`.
#[must_use]
pub fn parse_error_code(body: &[u8]) -> Option<String> {
    let payload = serde_json::from_slice::<Value>(body).ok()?;
    let code = payload
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/error/code").and_then(Value::as_str))?;
    (!code.trim().is_empty()).then(|| code.to_owned())
}

/// Classifies an RFC 8628 device-token error response without leaking its body.
#[must_use]
pub fn classify_device_poll_error(body: &[u8]) -> DevicePollError {
    match parse_error_code(body).as_deref() {
        Some("authorization_pending") => DevicePollError::AuthorizationPending,
        Some("slow_down") => DevicePollError::SlowDown,
        Some("access_denied") => DevicePollError::AccessDenied,
        Some("expired_token") => DevicePollError::ExpiredToken,
        _ => DevicePollError::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tokens_with_fallback_refresh_and_scopes() {
        let token = parse_token_response(
            br#"{"access_token":"tok-1","expires_in":900,"scope":"openid profile,email"}"#,
            "Test",
            "refresh",
            Some("keep-refresh"),
        )
        .expect("token");
        assert_eq!(token.access_token, "tok-1");
        assert_eq!(token.refresh_token.as_deref(), Some("keep-refresh"));
        assert_eq!(token.expires_in, Some(900));
        assert_eq!(
            token.scopes,
            BTreeSet::from(["email".into(), "openid".into(), "profile".into()])
        );
    }

    #[test]
    fn resolves_expiry_from_jwt_when_expires_in_is_absent() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"exp":1900000000}"#);
        let token = OAuthToken {
            access_token: format!("e30.{payload}.sig"),
            refresh_token: Some("ref".into()),
            expires_in: None,
            scopes: BTreeSet::new(),
        };
        assert_eq!(resolve_expiry(&token, "Test", 3600), 1_900_000_000);
    }

    #[test]
    fn extracts_flat_and_nested_error_codes_and_classifies_device_poll_errors() {
        assert_eq!(
            parse_error_code(br#"{"error":{"code":"refresh_token_expired"}}"#).as_deref(),
            Some("refresh_token_expired")
        );
        assert_eq!(
            classify_device_poll_error(br#"{"error":"authorization_pending"}"#),
            DevicePollError::AuthorizationPending
        );
        assert_eq!(
            classify_device_poll_error(br#"{"error":"slow_down"}"#),
            DevicePollError::SlowDown
        );
        assert_eq!(
            classify_device_poll_error(br#"{"error":"access_denied"}"#),
            DevicePollError::AccessDenied
        );
        assert_eq!(
            classify_device_poll_error(br#"{"error":"expired_token"}"#),
            DevicePollError::ExpiredToken
        );
        assert_eq!(
            classify_device_poll_error(b"not-json"),
            DevicePollError::Other
        );
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
