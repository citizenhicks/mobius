use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::channel::tls::proof;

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
    assert!(
        error.to_string().contains("too large"),
        "unexpected error: {error}"
    );
}

#[test]
fn pairing_rejects_the_code_at_its_exact_expiry() {
    let directory = tempfile::tempdir().expect("state directory");
    let path = directory.path().join("auth.json");
    let (auth, grant) =
        AuthStore::initialize(path, AuthConfig::default()).expect("initialize auth");

    assert!(
        matches!(
            auth.pair_at(&grant.code, "Mac", grant.expires_at),
            Err(Error::Unauthorized)
        ),
        "pairing code must expire at its exact deadline"
    );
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

    assert!(
        error.to_string().contains("client limit"),
        "unexpected client-limit error: {error}"
    );
    assert_eq!(repaired.client_id, first.client_id);
    assert_eq!(auth.clients().expect("clients").len(), capacity);
    assert!(
        auth.authenticate(&first.token).is_err(),
        "replaced token must stop authenticating"
    );
    assert!(
        auth.authenticate(&repaired.token).is_ok(),
        "repaired token must authenticate"
    );
}

#[test]
fn channel_proofs_are_bound_to_role_connection_and_live_credentials() {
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
            .is_err(),
        "proof bound to another exporter must fail"
    );
    for purpose in [b"server".as_slice(), b"replace".as_slice()] {
        assert!(
            store
                .verify_channel_credential(&binding, &proof(&candidate, purpose, &binding))
                .is_err(),
            "proof with wrong role {purpose:?} must fail"
        );
    }
    let paired = store
        .pair_digest(&candidate, "phone", chrono::Utc::now().timestamp())
        .unwrap();
    assert!(
        store.verify_channel_credential(&binding, &first).is_err(),
        "consumed pairing code proof must fail"
    );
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
    assert!(
        repair(&login).is_err(),
        "client-role proof must not authorize repair"
    );
    assert_eq!(
        repair(&proof(&device, b"replace", &binding))
            .unwrap()
            .client_id,
        paired.client_id
    );
    assert!(
        store.verify_channel_credential(&binding, &login).is_err(),
        "rotated device token proof must fail"
    );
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

    let mut missing_pin: serde_json::Value = serde_json::from_slice(&original).unwrap();
    missing_pin["clients"][0]
        .as_object_mut()
        .unwrap()
        .remove("channel_pin");
    fs::write(&path, serde_json::to_vec(&missing_pin).unwrap()).unwrap();
    assert!(
        AuthStore::open(&path, AuthConfig::default()).is_err(),
        "auth state without a client channel_pin must fail to load"
    );

    let mut missing_pending_pin: serde_json::Value = serde_json::from_slice(&original).unwrap();
    missing_pending_pin["pending_pairing"]
        .as_object_mut()
        .unwrap()
        .remove("channel_pin");
    fs::write(&path, serde_json::to_vec(&missing_pending_pin).unwrap()).unwrap();
    assert!(
        AuthStore::open(&path, AuthConfig::default()).is_err(),
        "auth state without a pending channel_pin must fail to load"
    );

    fs::write(&path, &original).unwrap();
    fs::remove_file(path.with_extension("channel-ml-dsa-key")).unwrap();
    let store = AuthStore::open(&path, AuthConfig::default()).unwrap();
    for credential in [&token, &pending.code] {
        let tag = proof(&digest(credential), b"client", &[9; 32]);
        assert!(
            store.verify_channel_credential(&[9; 32], &tag).is_err(),
            "credential issued under a rotated channel pin must fail"
        );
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
