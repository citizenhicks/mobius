use super::payload::{CONTEXT_LIMIT, preview, project};
use super::*;
use crate::bots::watches::Receiver;
use crate::wire::{
    ReceiverAuth, ReceiverField, ReceiverSecretSource, SignedContent, WebhookReceiverConfig,
};
use hyper::HeaderMap;
use serde_json::{Value, json};

#[test]
fn preset_catalog_advertises_focused_sources_and_secret_directions() {
    let list = presets(true).unwrap();
    let catalog: Vec<_> = list
        .iter()
        .map(|preset| {
            (
                preset.id.as_str(),
                preset.symbol.as_ref().expect("source tile glyph").as_str(),
                preset.config.is_some(),
            )
        })
        .collect();
    assert_eq!(
        catalog,
        [("custom", "webhook", true), ("local", "terminal", false),]
    );
    assert!(
        list.iter()
            .filter_map(|preset| preset.config.as_ref())
            .all(valid)
    );

    let custom = &list[0];
    assert_eq!(custom.secret_source, ReceiverSecretSource::Generated);
    assert!(custom.suggested_events.is_empty());
}

/// Each fixture signs the same external bytes with independently generated signatures.
#[test]
fn signed_senders_accept_the_original_bytes_and_enforce_their_timestamp() {
    type SignedFixture = (
        &'static str,
        WebhookReceiverConfig,
        &'static str,
        &'static [(&'static str, &'static str)],
        bool,
    );
    let body = br#"{"type":"build","webhookTimestamp":1700000000000}"#;
    let hmac_hex = WebhookReceiverConfig {
        secret_source: ReceiverSecretSource::Generated,
        auth: ReceiverAuth::HmacSha256 {
            header: "X-Hub-Signature-256".into(),
            prefix: "sha256=".into(),
            content: SignedContent::Body,
            base64: false,
            timestamp_header: None,
            timestamp_pointer_ms: None,
            window_seconds: None,
        },
        delivery_id: Some(ReceiverField::Header("X-GitHub-Delivery".into())),
        event_type: Some(ReceiverField::Header("X-GitHub-Event".into())),
        ..WebhookReceiverConfig::default()
    };
    let svix_b64 = WebhookReceiverConfig {
        secret_source: ReceiverSecretSource::Provided,
        auth: ReceiverAuth::HmacSha256 {
            header: "svix-signature".into(),
            prefix: "v1,".into(),
            content: SignedContent::IdTimestampBody,
            base64: true,
            timestamp_header: Some("svix-timestamp".into()),
            timestamp_pointer_ms: None,
            window_seconds: Some(300),
        },
        delivery_id: Some(ReceiverField::Header("svix-id".into())),
        event_type: Some(ReceiverField::Pointer("/event_type".into())),
        ..WebhookReceiverConfig::default()
    };
    let cases: Vec<SignedFixture> = vec![
        (
            "hmac_hex",
            hmac_hex,
            "test-secret",
            &[(
                "x-hub-signature-256",
                "sha256=ecd95f5bada42dabf26cf85f09917bbbbe77e3787a2bce388c71ab2924b63672",
            )],
            false,
        ),
        (
            "svix_b64",
            svix_b64,
            "whsec_dGVzdC1zZWNyZXQ=",
            &[
                ("svix-id", "msg_test"),
                ("svix-timestamp", "1700000000"),
                (
                    "svix-signature",
                    "v1,ivrJrv95YZHadKRgZ76y6VFw7Ftlt5hexj3yD9VNIWI=",
                ),
            ],
            true,
        ),
        (
            "timestamp_envelope",
            WebhookReceiverConfig {
                auth: ReceiverAuth::HmacSha256 {
                    header: "Stripe-Signature".into(),
                    prefix: String::new(),
                    content: SignedContent::TimestampEnvelope,
                    base64: false,
                    timestamp_header: None,
                    timestamp_pointer_ms: None,
                    window_seconds: Some(300),
                },
                ..Default::default()
            },
            "test-secret",
            &[(
                "stripe-signature",
                "t=1700000000,v1=336b8669a2a1af1f5da339e6cac8df03e06a3506a18fd183e397a2a6d0056538",
            )],
            true,
        ),
        (
            "version_timestamp_body",
            WebhookReceiverConfig {
                auth: ReceiverAuth::HmacSha256 {
                    header: "X-Slack-Signature".into(),
                    prefix: "v0=".into(),
                    content: SignedContent::VersionTimestampBody,
                    base64: false,
                    timestamp_header: Some("X-Slack-Request-Timestamp".into()),
                    timestamp_pointer_ms: None,
                    window_seconds: Some(300),
                },
                ..Default::default()
            },
            "test-secret",
            &[
                (
                    "x-slack-signature",
                    "v0=0a5839e8c63e67a1344983be7af472c0744f7e038b044de562f61072be07ccc6",
                ),
                ("x-slack-request-timestamp", "1700000000"),
            ],
            true,
        ),
        (
            "body_timestamp_pointer",
            WebhookReceiverConfig {
                delivery_id: Some(ReceiverField::Header("X-Delivery".into())),
                auth: ReceiverAuth::HmacSha256 {
                    header: "X-Signature".into(),
                    prefix: String::new(),
                    content: SignedContent::Body,
                    base64: false,
                    timestamp_header: None,
                    timestamp_pointer_ms: Some("/webhookTimestamp".into()),
                    window_seconds: Some(60),
                },
                ..Default::default()
            },
            "test-secret",
            &[(
                "x-signature",
                "ecd95f5bada42dabf26cf85f09917bbbbe77e3787a2bce388c71ab2924b63672",
            )],
            true,
        ),
    ];
    for (name, config, key, fields, timestamped) in cases {
        assert!(valid(&config), "{name}");
        let receiver = Receiver {
            is_draft: false,
            config,
            signing_key: Some(key.into()),
            digest: [0; 32],
            revision: None,
        };
        let mut headers = HeaderMap::new();
        for &(header_name, value) in fields {
            headers.insert(header_name, value.parse().unwrap());
        }
        assert!(
            verify::authenticated(&receiver, &headers, "", body, 1_700_000_000),
            "{name}"
        );
        assert!(
            !verify::authenticated(&receiver, &headers, "", b"{}", 1_700_000_000),
            "{name}"
        );
        if timestamped {
            assert!(
                !verify::authenticated(&receiver, &headers, "", body, 1_700_004_000),
                "{name}"
            );
        }
    }
}

#[test]
fn projection_cannot_expose_a_secret_by_renaming_it() {
    let config = WebhookReceiverConfig {
        fields: [("details".into(), "/secret".into())].into(),
        ..Default::default()
    };
    assert_eq!(
        project(&config, json!({"secret":"private"})),
        json!({"details":"[redacted]"})
    );
}

#[test]
fn large_github_style_payload_compacts_without_losing_issue_title_or_preview() {
    let mut repo = serde_json::Map::new();
    for i in 0..45 {
        repo.insert(
            format!("endpoint_{i}_url"),
            json!(format!(
                "https://api.github.com/repos/owner/repo/items/{i}{{/id}}"
            )),
        );
    }
    for i in 0..15 {
        repo.insert(format!("allow_feature_{i}"), json!(true));
        repo.insert(format!("has_module_{i}"), json!(false));
    }
    repo.insert("full_name".into(), json!("owner/repo"));
    repo.insert("html_url".into(), json!("https://github.com/owner/repo"));
    repo.insert("default_branch".into(), json!("main"));

    let mut issue = serde_json::Map::new();
    for i in 0..20 {
        issue.insert(
            format!("meta_{i}_url"),
            json!(format!(
                "https://api.github.com/repos/owner/repo/issues/7/meta/{i}"
            )),
        );
    }
    issue.insert("active_lock_reason".into(), Value::Null);
    issue.insert("assignees".into(), json!([]));
    issue.insert("body".into(), json!("Repro steps.\n".repeat(650)));
    issue.insert(
        "closed_by".into(),
        json!({"avatar_url": "https://avatars.example/1", "login": "bot"}),
    );
    issue.insert(
        "html_url".into(),
        json!("https://github.com/owner/repo/issues/7"),
    );
    issue.insert("number".into(), json!(7));
    issue.insert("state".into(), json!("open"));
    issue.insert("title".into(), json!("Mobius live check"));

    let payload = json!({
        "action": "opened",
        "issue": Value::Object(issue),
        "repository": Value::Object(repo),
        "sender": {
            "login": "alice",
            "avatar_url": "https://avatars.example/2",
            "events_url": "https://api.github.com/users/alice/events{/privacy}",
            "html_url": "https://github.com/alice"
        }
    });
    assert!(payload.to_string().len() > CONTEXT_LIMIT);

    let projected = project(&WebhookReceiverConfig::default(), payload);
    assert!(projected.to_string().len() <= CONTEXT_LIMIT);
    assert_eq!(projected.pointer("/action"), Some(&json!("opened")));
    assert_eq!(
        projected.pointer("/issue/title"),
        Some(&json!("Mobius live check"))
    );
    assert_eq!(
        projected.pointer("/repository/full_name"),
        Some(&json!("owner/repo"))
    );
    assert_eq!(projected.pointer("/sender/login"), Some(&json!("alice")));

    let summary = preview(&projected);
    assert!(summary.len() <= 2048);
    let parsed: Value = serde_json::from_str(&summary).expect("compact preview is valid JSON");
    assert_eq!(parsed.pointer("/action"), Some(&json!("opened")));
    assert_eq!(
        parsed.pointer("/issue/title"),
        Some(&json!("Mobius live check"))
    );
}

#[test]
fn uncompactable_payload_still_falls_back_to_truncated_index() {
    let mut wide = serde_json::Map::new();
    for i in 0..400 {
        wide.insert(format!("field_{i:03}"), json!("value-".repeat(8)));
    }
    let projected = project(&WebhookReceiverConfig::default(), Value::Object(wide));
    assert_eq!(projected.get("truncated"), Some(&json!(true)));
    assert!(projected.get("available_fields").is_some());
}

#[test]
fn preview_of_wide_unicode_json_fits_its_byte_budget_and_remains_valid_json() {
    let fields: serde_json::Map<_, _> = (0..80)
        .map(|i| (format!("{}-{i}", "🌳".repeat(45)), json!("🪴".repeat(64))))
        .collect();
    let preview = preview(&Value::Object(fields));
    assert!(
        preview.len() <= 2048,
        "preview exceeded the inspector's byte budget"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&preview).unwrap()["truncated"],
        true
    );
}
