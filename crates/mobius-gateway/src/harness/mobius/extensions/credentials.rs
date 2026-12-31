//! Owner-only private credential store shared by Connector MCP tools, OAuth tokens, and webhooks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const MAX_STORE_BYTES: u64 = 1024 * 1024;
const MAX_SECRET_BYTES: usize = 16 * 1024;

/// Persisted OAuth 2.1 client registration (DCR or user-provided), shared across an auth group.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredOauthClient {
    pub(crate) client_id: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) client_secret: Option<Arc<str>>,
    pub(crate) authorization_url: Arc<str>,
    pub(crate) token_url: Arc<str>,
}

/// Persisted OAuth 2.1 token set.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredOauthToken {
    pub(crate) access_token: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) refresh_token: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) scopes: BTreeSet<String>,
}

/// One private auth record keyed by connector ID or shared OAuth group.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredConnectorAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bearer_token: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) oauth_client: Option<Arc<StoredOauthClient>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) oauth: Option<Arc<StoredOauthToken>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) webhook_secret: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_webhook_id: Option<Arc<str>>,
}

/// Owner-only storage for Connector credentials, never exposed to sandboxes or transcripts.
pub(crate) struct ConnectorCredentialStore {
    path: PathBuf,
    records: Mutex<BTreeMap<String, Arc<StoredConnectorAuth>>>,
}

impl std::fmt::Debug for ConnectorCredentialStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectorCredentialStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConnectorCredentialStore {
    /// Opens `connector-auth.json`, treating a missing file as empty.
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let records =
            match crate::publication::read_private(&path, MAX_STORE_BYTES, "connector credentials")
            {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    BTreeMap::new()
                }
                Err(error) => return Err(error),
            };
        Ok(Self {
            path,
            records: Mutex::new(records),
        })
    }

    /// Reads one auth record without copying secret strings.
    pub(crate) fn get(&self, key: &str) -> Result<Option<Arc<StoredConnectorAuth>>> {
        let records = self
            .records
            .lock()
            .map_err(crate::poisoned("connector credentials"))?;
        Ok(records.get(key).map(Arc::clone))
    }

    /// Returns whether an auth key holds a usable API token (Bearer or OAuth) covering `scopes`.
    pub(crate) fn has_api_auth(&self, key: &str, required_scopes: &[String]) -> Result<bool> {
        let Some(record) = self.get(key)? else {
            return Ok(false);
        };
        if record.bearer_token.is_some() {
            return Ok(true);
        }
        let Some(oauth) = record.oauth.as_ref() else {
            return Ok(false);
        };
        Ok(required_scopes
            .iter()
            .all(|scope| oauth.scopes.contains(scope)))
    }

    /// Returns whether an auth key holds a webhook signing secret.
    pub(crate) fn has_webhook_secret(&self, key: &str) -> Result<bool> {
        Ok(self
            .get(key)?
            .is_some_and(|record| record.webhook_secret.is_some()))
    }

    /// Atomically updates one key's record and persists `connector-auth.json`.
    pub(crate) fn update(
        &self,
        key: &str,
        mutate: impl FnOnce(Option<&StoredConnectorAuth>) -> Result<Option<StoredConnectorAuth>>,
    ) -> Result<()> {
        let mut records = self
            .records
            .lock()
            .map_err(crate::poisoned("connector credentials"))?;
        let current = records.get(key).map(Arc::as_ref);
        let next = mutate(current)?;
        if let Some(record) = &next {
            validate_record(record)?;
        }
        let previous = match next {
            Some(record) => records.insert(key.to_owned(), Arc::new(record)),
            None => records.remove(key),
        };
        let encoded = serde_json::to_vec(&*records)?;
        if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_STORE_BYTES {
            restore(&mut records, key, previous);
            return Err(Error::Invalid(
                "connector credential store is too large".into(),
            ));
        }
        let saved = crate::publication::publish(&self.path, &encoded, false);
        if let Err(error) = &saved
            && !matches!(error, Error::PublicationApplied { .. })
        {
            restore(&mut records, key, previous);
        }
        drop(records);
        saved
    }

    /// Removes one key's entire auth record, returning the removed record if present.
    pub(crate) fn remove(&self, key: &str) -> Result<Option<Arc<StoredConnectorAuth>>> {
        let mut records = self
            .records
            .lock()
            .map_err(crate::poisoned("connector credentials"))?;
        let Some(previous) = records.remove(key) else {
            return Ok(None);
        };
        let encoded = serde_json::to_vec(&*records)?;
        let saved = crate::publication::publish(&self.path, &encoded, false);
        if let Err(error) = saved {
            if !matches!(error, Error::PublicationApplied { .. }) {
                records.insert(key.to_owned(), previous);
            }
            return Err(error);
        }
        drop(records);
        Ok(Some(previous))
    }
}

fn restore(
    records: &mut BTreeMap<String, Arc<StoredConnectorAuth>>,
    key: &str,
    previous: Option<Arc<StoredConnectorAuth>>,
) {
    match previous {
        Some(prev) => {
            records.insert(key.to_owned(), prev);
        }
        None => {
            records.remove(key);
        }
    }
}

fn validate_secret(label: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_SECRET_BYTES || value.chars().any(char::is_control) {
        return Err(Error::Invalid(format!("invalid connector {label}")));
    }
    Ok(())
}

fn validate_record(record: &StoredConnectorAuth) -> Result<()> {
    if let Some(token) = record.bearer_token.as_deref() {
        validate_secret("bearer token", token)?;
    }
    if let Some(secret) = record.webhook_secret.as_deref() {
        validate_secret("webhook secret", secret)?;
    }
    if let Some(oauth) = record.oauth.as_ref() {
        validate_secret("access token", &oauth.access_token)?;
        if let Some(refresh) = oauth.refresh_token.as_deref() {
            validate_secret("refresh token", refresh)?;
        }
    }
    if let Some(client) = record.oauth_client.as_ref() {
        validate_secret("OAuth client ID", &client.client_id)?;
        if let Some(secret) = client.client_secret.as_deref() {
            validate_secret("OAuth client secret", secret)?;
        }
    }
    Ok(())
}

/// Copies optional fields from an existing record into a fresh owned copy using only `Arc::clone`.
pub(crate) fn copy_record(existing: Option<&StoredConnectorAuth>) -> StoredConnectorAuth {
    match existing {
        Some(record) => StoredConnectorAuth {
            bearer_token: record.bearer_token.as_ref().map(Arc::clone),
            oauth_client: record.oauth_client.as_ref().map(Arc::clone),
            oauth: record.oauth.as_ref().map(Arc::clone),
            webhook_secret: record.webhook_secret.as_ref().map(Arc::clone),
            remote_webhook_id: record.remote_webhook_id.as_ref().map(Arc::clone),
        },
        None => StoredConnectorAuth::default(),
    }
}
