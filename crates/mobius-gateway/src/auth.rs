//! One-time pairing, per-device credentials, and mutual TLS channel authentication.

mod config;
pub use config::AuthConfig;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{Error, Result};

/// Maximum UTF-8 byte length of one gateway client bearer credential.
pub const MAX_CLIENT_CREDENTIAL_BYTES: usize = 512;
const MAX_CLIENT_LABEL_BYTES: usize = 128;
const MAX_AUTH_STATE_BYTES: u64 = 2 * 1024 * 1024;
const REVOKED_PAIRING_EXPIRY: i64 = 0;
const LOCAL_CLIENT_ID: &str = "00000000-0000-0000-0000-000000000001";
const LOCAL_CLIENT_LABEL: &str = "Local möbius CLI";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderAccess {
    Paired,
    LocalOperator,
}

pub(crate) fn is_local_operator(id: &str) -> bool {
    id == LOCAL_CLIENT_ID
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthState {
    pending_pairing: Option<PendingPairing>,
    clients: Vec<ClientToken>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingPairing {
    channel_pin: Option<[u8; 32]>,
    digest: [u8; 32],
    expires_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientToken {
    channel_pin: Option<[u8; 32]>,
    id: String,
    label: String,
    digest: [u8; 32],
    created_at: i64,
}

impl ClientToken {
    fn identity(&self) -> ClientIdentity {
        ClientIdentity {
            id: self.id.clone(),       // rules-allow: the identity outlives the state lock
            label: self.label.clone(), // rules-allow: the identity outlives the state lock
        }
    }
}

/// Identity returned after a successful authentication handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    /// The identifier.
    pub id: String,
    /// The label.
    pub label: String,
}

/// A newly issued bearer token. Only the digest is persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedToken {
    /// The client identifier.
    pub client_id: String,
    /// The token.
    pub token: String,
}

/// One pending code that may be consumed by exactly one client pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingGrant {
    /// The code.
    pub code: String,
    /// The expires at.
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairingStatus {
    Pending,
    Consumed,
    Replaced,
}

/// File-backed authentication state shared by all accepted connections.
pub struct AuthStore {
    path: PathBuf,
    state: Mutex<AuthState>,
    channel_identity: crate::channel::Identity,
    config: AuthConfig,
}

impl std::fmt::Debug for AuthStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthStore")
            .field("path", &self.path)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AuthStore {
    /// Initializes authentication with pairing policy already checked with its gateway
    /// configuration.
    pub(crate) fn initialize(
        path: impl Into<PathBuf>,
        config: AuthConfig,
    ) -> Result<(Self, PairingGrant)> {
        let path = path.into();
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| Error::Internal("authentication path has no parent".into()))?,
        )?;
        let channel_identity = crate::channel::Identity::open(&path)?;
        let grant = new_pairing_grant(&channel_identity, config.pairing_lifetime_seconds)?;
        let state = AuthState {
            pending_pairing: Some(PendingPairing {
                channel_pin: Some(channel_identity.pin()),
                digest: digest(&grant.code),
                expires_at: grant.expires_at,
            }),
            clients: Vec::new(),
        };
        save_auth_state(&path, &state, true)?;
        Ok((
            Self {
                path,
                state: Mutex::new(state),
                channel_identity,
                config,
            },
            grant,
        ))
    }

    /// Opens authentication with pairing policy already checked with its gateway
    /// configuration. Existing clients remain valid when the configured limit is reduced.
    pub(crate) fn open(path: impl Into<PathBuf>, config: AuthConfig) -> Result<Self> {
        let path = path.into();
        let contents =
            crate::publication::read_private(&path, MAX_AUTH_STATE_BYTES, "authentication state")?;
        let state: AuthState = serde_json::from_slice(&contents)?;
        validate_auth_state(&state)?;
        let channel_identity = crate::channel::Identity::open(&path)?;
        Ok(Self {
            path,
            state: Mutex::new(state),
            channel_identity,
            config,
        })
    }

    /// Consumes the pending code and appends an independently issued client token.
    /// # Errors
    ///
    /// Returns an error if authentication fails or its stored state is invalid.
    pub fn pair(&self, code: &str, client_label: &str) -> Result<IssuedToken> {
        self.pair_at(code, client_label, chrono::Utc::now().timestamp())
    }

    fn pair_at(&self, code: &str, client_label: &str, now: i64) -> Result<IssuedToken> {
        self.pair_digest(&credential_digest(code)?, client_label, now)
    }

    pub(crate) fn pair_digest(
        &self,
        candidate: &[u8; 32],
        client_label: &str,
        now: i64,
    ) -> Result<IssuedToken> {
        validate_client_label(client_label)?;
        let mut state = self.lock_state()?;
        let Some(pending) = &state.pending_pairing else {
            return Err(Error::Unauthorized);
        };
        if pending.expires_at <= now || !equal_digest(candidate, &pending.digest) {
            return Err(Error::Unauthorized);
        }
        if state.clients.len() >= self.config.paired_clients {
            return Err(Error::Invalid("paired client limit reached".into()));
        }

        let token = self.channel_identity.credential(&random_secret(2));
        let pending = state.pending_pairing.take();
        state.clients.push(ClientToken {
            channel_pin: Some(self.channel_identity.pin()),
            id: pairing_client_id(candidate),
            label: client_label.into(),
            digest: digest(&token),
            created_at: now,
        });
        self.publish(&mut state, |state| {
            state.clients.pop();
            state.pending_pairing = pending;
        })?;
        drop(state);
        Ok(IssuedToken {
            client_id: pairing_client_id(candidate),
            token,
        })
    }

    /// Consumes the pending code and rotates one existing client token in place.
    /// # Errors
    ///
    /// Returns an error if authentication fails or its stored state is invalid.
    pub fn repair_pairing(
        &self,
        code: &str,
        replacing_token_digest: &[u8; 32],
        client_label: &str,
    ) -> Result<IssuedToken> {
        self.repair_digest(&credential_digest(code)?, client_label, |stored| {
            equal_digest(stored, replacing_token_digest)
        })
    }

    pub(crate) fn repair_digest(
        &self,
        candidate: &[u8; 32],
        client_label: &str,
        matches_replacement: impl Fn(&[u8; 32]) -> bool,
    ) -> Result<IssuedToken> {
        let now = chrono::Utc::now().timestamp();
        validate_client_label(client_label)?;
        let mut state = self.lock_state()?;
        let Some(pending) = &state.pending_pairing else {
            return Err(Error::Unauthorized);
        };
        if pending.expires_at <= now || !equal_digest(candidate, &pending.digest) {
            return Err(Error::Unauthorized);
        }
        let mut matched = None;
        for (index, client) in state.clients.iter().enumerate() {
            if matches_replacement(&client.digest) {
                matched = Some(index);
            }
        }
        let Some(client) = matched.and_then(|index| state.clients.get_mut(index)) else {
            return Err(Error::Unauthorized);
        };

        let token = self.channel_identity.credential(&random_secret(2));
        let client_id = client.id.clone(); // rules-allow: the issued token outlives the state lock
        let previous = (
            std::mem::replace(&mut client.label, client_label.into()),
            client.channel_pin.replace(self.channel_identity.pin()),
            std::mem::replace(&mut client.digest, digest(&token)),
            std::mem::replace(&mut client.created_at, now),
        );
        let pending = state.pending_pairing.take();
        self.publish(&mut state, |state| {
            state.pending_pairing = pending;
            if let Some(client) = state
                .clients
                .iter_mut()
                .find(|client| client.id == client_id)
            {
                (
                    client.label,
                    client.channel_pin,
                    client.digest,
                    client.created_at,
                ) = previous;
            }
        })?;
        drop(state);
        Ok(IssuedToken { client_id, token })
    }

    pub(crate) fn provision_local_client(&self) -> Result<IssuedToken> {
        let token = self.channel_identity.credential(&random_secret(2));
        let now = chrono::Utc::now().timestamp();
        let mut state = self.lock_state()?;
        if let Some(client) = state
            .clients
            .iter_mut()
            .find(|client| client.id == LOCAL_CLIENT_ID)
        {
            let previous = (
                client.channel_pin.replace(self.channel_identity.pin()),
                std::mem::replace(&mut client.digest, digest(&token)),
                std::mem::replace(&mut client.created_at, now),
            );
            self.publish(&mut state, |state| {
                if let Some(client) = state
                    .clients
                    .iter_mut()
                    .find(|client| client.id == LOCAL_CLIENT_ID)
                {
                    (client.channel_pin, client.digest, client.created_at) = previous;
                }
            })?;
        } else {
            if state.clients.len() >= self.config.paired_clients {
                return Err(Error::Invalid("paired client limit reached".into()));
            }
            state.clients.push(ClientToken {
                channel_pin: Some(self.channel_identity.pin()),
                id: LOCAL_CLIENT_ID.into(),
                label: LOCAL_CLIENT_LABEL.into(),
                digest: digest(&token),
                created_at: now,
            });
            self.publish(&mut state, |state| {
                state.clients.pop();
            })?;
        }
        drop(state);
        Ok(IssuedToken {
            client_id: LOCAL_CLIENT_ID.into(),
            token,
        })
    }

    /// Replaces any unused pairing code without invalidating paired clients.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn create_pairing_code(&self) -> Result<PairingGrant> {
        let mut state = self.lock_state()?;
        let grant =
            new_pairing_grant(&self.channel_identity, self.config.pairing_lifetime_seconds)?;
        let pending = state.pending_pairing.replace(PendingPairing {
            channel_pin: Some(self.channel_identity.pin()),
            digest: digest(&grant.code),
            expires_at: grant.expires_at,
        });
        self.publish(&mut state, |state| state.pending_pairing = pending)?;
        drop(state);
        Ok(grant)
    }

    /// Verifies a bearer token against every paired client digest.
    /// # Errors
    ///
    /// Returns an error if authentication fails or its stored state is invalid.
    pub fn authenticate(&self, token: &str) -> Result<ClientIdentity> {
        self.authenticate_digest(&credential_digest(token)?)
    }

    pub(crate) fn authenticate_digest(&self, candidate: &[u8; 32]) -> Result<ClientIdentity> {
        let state = self.lock_state()?;
        let mut matched = None;
        for client in &state.clients {
            if equal_digest(candidate, &client.digest) {
                matched = Some(client);
            }
        }
        let identity = matched.map(ClientToken::identity);
        drop(state);
        identity.ok_or(Error::Unauthorized)
    }

    /// A proof may name a pending code or a paired device. Both are checked again
    /// under the state lock when the subsequent frame consumes or uses them.
    pub(crate) fn verify_channel_credential(
        &self,
        exporter: &[u8; 32],
        presented: &[u8],
    ) -> Result<[u8; 32]> {
        let state = self.lock_state()?;
        let pin = Some(self.channel_identity.pin());
        let pending = state
            .pending_pairing
            .as_ref()
            .filter(|p| p.channel_pin == pin && p.expires_at > chrono::Utc::now().timestamp());
        let mut found = None;
        for candidate in state
            .clients
            .iter()
            .filter(|c| c.channel_pin == pin)
            .map(|c| &c.digest)
            .chain(pending.map(|p| &p.digest))
        {
            if crate::channel::tls::verify_proof(candidate, b"client", exporter, presented) {
                found = Some(*candidate);
            }
        }
        drop(state);
        found.ok_or(Error::Unauthorized)
    }

    pub(crate) fn clients(&self) -> Result<Vec<ClientIdentity>> {
        Ok(self
            .lock_state()?
            .clients
            .iter()
            .map(ClientToken::identity)
            .collect())
    }

    pub(crate) fn unpair_client(&self, actor_id: &str, client_id: &str) -> Result<bool> {
        if actor_id == client_id {
            return Ok(false);
        }
        let mut state = self.lock_state()?;
        if !state.clients.iter().any(|client| client.id == actor_id) {
            return Ok(false);
        }
        let Some(index) = state
            .clients
            .iter()
            .position(|client| client.id == client_id)
        else {
            return Ok(false);
        };
        let removed = state.clients.remove(index);
        self.publish(&mut state, |state| state.clients.insert(index, removed))?;
        drop(state);
        Ok(true)
    }

    pub(crate) fn pairing_status(&self, code: &str) -> Result<PairingStatus> {
        let state = self.lock_state()?;
        if state
            .clients
            .iter()
            .any(|client| client.id == pairing_client_id(&digest(code)))
        {
            return Ok(PairingStatus::Consumed);
        }
        Ok(match &state.pending_pairing {
            Some(pending) if credential_matches(code, &pending.digest) => PairingStatus::Pending,
            Some(_) | None => PairingStatus::Replaced,
        })
    }

    pub(crate) fn revoke_pairing_code(&self, code: &str) -> Result<()> {
        let mut state = self.lock_state()?;
        let Some(pending) = &state.pending_pairing else {
            return Ok(());
        };
        if !credential_matches(code, &pending.digest) {
            return Ok(());
        }
        let pending = state.pending_pairing.replace(PendingPairing {
            channel_pin: Some(self.channel_identity.pin()),
            digest: digest(&random_secret(1)),
            expires_at: REVOKED_PAIRING_EXPIRY,
        });
        self.publish(&mut state, |state| state.pending_pairing = pending)?;
        drop(state);
        Ok(())
    }

    /// Persists the already-updated state, undoing the update when nothing was written.
    fn publish(&self, state: &mut AuthState, undo: impl FnOnce(&mut AuthState)) -> Result<()> {
        match crate::publication::Outcome::applied(save_auth_state(&self.path, state, false)) {
            Ok(publication) => publication.confirm(),
            Err(error) => {
                undo(state);
                Err(error)
            }
        }
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, AuthState>> {
        self.state
            .lock()
            .map_err(crate::poisoned("authentication state"))
    }

    pub(crate) fn channel_acceptor(&self) -> tokio_rustls::TlsAcceptor {
        self.channel_identity.acceptor()
    }
}

fn validate_client_label(label: &str) -> Result<()> {
    if label != label.trim() || !crate::single_line_field(label, MAX_CLIENT_LABEL_BYTES) {
        return Err(Error::Invalid(format!(
            "client label must be canonical, control-free, and 1–{MAX_CLIENT_LABEL_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_auth_state(state: &AuthState) -> Result<()> {
    if state.clients.len() > crate::config::MAX_CAPACITY {
        return Err(Error::Internal(
            "authentication state exceeds the client limit".into(),
        ));
    }
    if state.pending_pairing.is_none() && state.clients.is_empty() {
        return Err(Error::Internal(
            "authentication state has neither pairing nor client access".into(),
        ));
    }
    let mut client_ids = BTreeSet::new();
    let mut token_digests = BTreeSet::new();
    for client in &state.clients {
        let id = Uuid::parse_str(&client.id).map_err(|error| {
            Error::Internal(format!("authentication client ID is invalid: {error}"))
        })?;
        if id.to_string() != client.id {
            return Err(Error::Internal(
                "authentication client ID must be canonical".into(),
            ));
        }
        if !client_ids.insert(client.id.as_str()) {
            return Err(Error::Internal(
                "authentication state contains duplicate client IDs".into(),
            ));
        }
        if !token_digests.insert(client.digest) {
            return Err(Error::Internal(
                "authentication state contains duplicate token digests".into(),
            ));
        }
        validate_client_label(&client.label)?;
    }
    Ok(())
}

pub(crate) fn credential_digest(candidate: &str) -> Result<[u8; 32]> {
    if candidate.is_empty() || candidate.len() > MAX_CLIENT_CREDENTIAL_BYTES {
        return Err(Error::Unauthorized);
    }
    Ok(digest(candidate))
}

pub(crate) fn equal_digest(candidate: &[u8; 32], expected: &[u8; 32]) -> bool {
    verify_slices_are_equal(candidate, expected).is_ok()
}

pub(crate) fn credential_matches(candidate: &str, expected: &[u8; 32]) -> bool {
    credential_digest(candidate).is_ok_and(|digest| equal_digest(&digest, expected))
}

pub(crate) fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn pairing_client_id(candidate: &[u8; 32]) -> String {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&candidate[..16]);
    Uuid::from_bytes(bytes).to_string()
}

fn new_pairing_grant(
    identity: &crate::channel::Identity,
    lifetime_seconds: u64,
) -> Result<PairingGrant> {
    Ok(PairingGrant {
        code: identity.credential(&random_secret(1)),
        expires_at: chrono::Utc::now()
            .timestamp()
            .checked_add(i64::try_from(lifetime_seconds).map_err(|error| {
                Error::Invalid(format!("pairing lifetime is too large: {error}"))
            })?)
            .ok_or_else(|| Error::Internal("pairing expiry overflow".into()))?,
    })
}

pub(crate) fn random_secret(parts: usize) -> String {
    (0..parts)
        .map(|_| Uuid::new_v4().simple().to_string())
        .collect()
}

fn save_auth_state(path: &Path, state: &AuthState, create_new: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Internal("authentication path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    validate_auth_state(state)?;
    let contents = serde_json::to_vec_pretty(state)?;
    crate::publication::publish(path, &contents, create_new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn persisted_auth_rejects_oversized_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_AUTH_STATE_BYTES + 1)
            .unwrap();
        let Err(error) = AuthStore::open(path, AuthConfig::default()) else {
            panic!("oversized auth must fail");
        };
        assert!(error.to_string().contains("too large"));
    }

    #[test]
    fn pairing_rejects_the_code_at_its_exact_expiry() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("auth.json");
        let (auth, grant) =
            AuthStore::initialize(path, AuthConfig::default()).expect("initialize auth");

        assert!(matches!(
            auth.pair_at(&grant.code, "Mac", grant.expires_at),
            Err(Error::Unauthorized)
        ));
        auth.pair_at(&grant.code, "Mac", grant.expires_at - 1)
            .expect("code is valid before expiry");
    }

    #[test]
    fn unpairing_revokes_the_token_and_blocks_the_stale_client() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("auth.json");
        let (auth, first_code) =
            AuthStore::initialize(&path, AuthConfig::default()).expect("initialize auth");
        let first = auth.pair(&first_code.code, "Mac").expect("pair Mac");
        let second_code = auth.create_pairing_code().expect("second code");
        let second = auth.pair(&second_code.code, "iPhone").expect("pair iPhone");
        let third_code = auth.create_pairing_code().expect("third code");
        let third = auth.pair(&third_code.code, "CLI").expect("pair CLI");

        let removed = auth
            .unpair_client(&first.client_id, &second.client_id)
            .expect("unpair iPhone");
        let stale_removal = auth
            .unpair_client(&second.client_id, &third.client_id)
            .expect("reject stale client");
        let reopened = AuthStore::open(path, AuthConfig::default()).expect("reopen auth");

        assert_eq!(
            (
                removed,
                stale_removal,
                reopened.authenticate(&second.token).is_err(),
                reopened.authenticate(&first.token).is_ok(),
                reopened.authenticate(&third.token).is_ok(),
            ),
            (true, false, true, true, true)
        );
    }

    #[test]
    fn repairing_at_the_client_limit_rotates_the_existing_client() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("auth.json");
        let (auth, mut grant) =
            AuthStore::initialize(path, AuthConfig::default()).expect("initialize auth");
        let capacity = AuthConfig::default().paired_clients;
        let mut first = None;
        for index in 0..capacity {
            let issued = auth
                .pair(&grant.code, &format!("client {index}"))
                .expect("pair client");
            first.get_or_insert(issued);
            if index + 1 < capacity {
                grant = auth.create_pairing_code().expect("next code");
            }
        }
        let first = first.expect("first client");
        let replacement = auth.create_pairing_code().expect("repair code");

        let error = auth
            .pair(&replacement.code, "new client")
            .expect_err("client limit must reject a new client");
        let repaired = auth
            .repair_pairing(&replacement.code, &digest(&first.token), "repaired client")
            .expect("repair existing client");

        assert!(error.to_string().contains("client limit"));
        assert_eq!(repaired.client_id, first.client_id);
        assert_eq!(auth.clients().expect("clients").len(), capacity);
        assert!(auth.authenticate(&first.token).is_err());
        assert!(auth.authenticate(&repaired.token).is_ok());
    }

    #[test]
    fn channel_proofs_are_bound_to_role_connection_and_live_credentials() {
        use crate::channel::tls::proof;
        let dir = tempfile::tempdir().unwrap();
        let (store, grant) =
            AuthStore::initialize(dir.path().join("auth.json"), AuthConfig::default()).unwrap();
        let binding = [0x14; 32];
        let candidate = digest(&grant.code);
        let first = proof(&candidate, b"client", &binding);
        assert_eq!(
            store.verify_channel_credential(&binding, &first).unwrap(),
            candidate
        );
        assert!(
            store
                .verify_channel_credential(&[0x15; 32], &first)
                .is_err()
        );
        for purpose in [b"server".as_slice(), b"replace".as_slice()] {
            assert!(
                store
                    .verify_channel_credential(&binding, &proof(&candidate, purpose, &binding))
                    .is_err()
            );
        }
        let paired = store
            .pair_digest(&candidate, "phone", chrono::Utc::now().timestamp())
            .unwrap();
        assert!(store.verify_channel_credential(&binding, &first).is_err());
        let device = digest(&paired.token);
        let login = proof(&device, b"client", &binding);
        assert_eq!(
            store.verify_channel_credential(&binding, &login).unwrap(),
            device
        );
        let replacement = store.create_pairing_code().unwrap();
        let repair = |tag: &[u8]| {
            store.repair_digest(&digest(&replacement.code), "replacement", |stored| {
                crate::channel::tls::verify_proof(stored, b"replace", &binding, tag)
            })
        };
        assert!(repair(&login).is_err());
        assert_eq!(
            repair(&proof(&device, b"replace", &binding))
                .unwrap()
                .client_id,
            paired.client_id
        );
        assert!(store.verify_channel_credential(&binding, &login).is_err());
    }

    #[test]
    fn remote_auth_requires_the_pin_under_which_each_credential_was_issued() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let (store, grant) = AuthStore::initialize(&path, AuthConfig::default()).unwrap();
        let token = store.pair(&grant.code, "device").unwrap().token;
        let pending = store.create_pairing_code().unwrap();
        drop(store);
        let original = fs::read(&path).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&original).unwrap();
        legacy["clients"][0]
            .as_object_mut()
            .unwrap()
            .remove("channel_pin");
        legacy["pending_pairing"]
            .as_object_mut()
            .unwrap()
            .remove("channel_pin");
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        for rotated in [false, true] {
            if rotated {
                fs::write(&path, &original).unwrap();
                fs::remove_file(path.with_extension("channel-ml-dsa-key")).unwrap();
            }
            let store = AuthStore::open(&path, AuthConfig::default()).unwrap();
            for credential in [&token, &pending.code] {
                let tag = crate::channel::tls::proof(&digest(credential), b"client", &[9; 32]);
                assert!(store.verify_channel_credential(&[9; 32], &tag).is_err());
            }
        }
    }

    #[test]
    fn auth_state_is_owner_only() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("auth.json");
        AuthStore::initialize(&path, AuthConfig::default()).expect("initialize auth");

        let mode = fs::metadata(path)
            .expect("auth metadata")
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o600);
    }
}
