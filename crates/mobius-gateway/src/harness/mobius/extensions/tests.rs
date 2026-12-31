use super::*;

fn commit_snapshot(store: &ExtensionStore, package: &Path) -> String {
    let digest = tree_digest(package).expect("package digest");
    let snapshot = store.snapshot_root(&digest);
    fs::create_dir_all(snapshot.parent().expect("snapshot parent")).expect("snapshot directory");
    fs::rename(package, &snapshot).expect("commit snapshot");
    digest
}

fn installed_plugin(digest: String, hooks: Vec<ExtensionHookRecord>) -> InstalledExtension {
    InstalledExtension {
        kind: ExtensionKind::Plugin,
        name: "hooked".into(),
        label: None,
        description: String::new().into(),
        symbol: None,
        icon_url: None,
        version: None,
        source: Some(ExtensionSource {
            url: "https://example.com/hooked.git".into(),
            reference: None,
            subdirectory: None,
        }),
        resolved_revision: "a".repeat(40).into(),
        digest: digest.into(),
        skills: Vec::new().into(),
        hooks: hooks.into(),
        trusted_hook_digest: None,
        mcp_url: None,
        auth: crate::wire::ConnectorAuthSpec::None.into(),
        discovered_tools: Arc::from([]),
        trigger: None,
        webhook_provision: None,
        recipe: None,
        webhook_id: None,
    }
}

#[test]
fn prune_removes_only_unreferenced_snapshots() {
    let temporary = tempfile::tempdir().expect("temporary extensions");
    let store = ExtensionStore {
        root: temporary.path().join("store"),
    };
    let retained = "a".repeat(64);
    let orphan = "b".repeat(64);
    fs::create_dir_all(store.snapshot_root(&retained)).expect("retained snapshot");
    fs::create_dir_all(store.snapshot_root(&orphan)).expect("orphan snapshot");
    let mut config = GatewayConfig::new(crate::config::DEFAULT_LISTEN, None).expect("config");
    config.installed_extensions.insert(
        "plugin:hooked".into(),
        installed_plugin(retained.clone(), Vec::new()),
    );

    store.prune(&config).expect("prune snapshots");

    assert!(store.snapshot_root(&retained).exists());
    assert!(!store.snapshot_directory(&orphan).exists());
}

#[test]
fn startup_validation_rejects_tampered_snapshot() {
    let temporary = tempfile::tempdir().expect("temporary extensions");
    let store = ExtensionStore {
        root: temporary.path().join("store"),
    };
    let package = temporary.path().join("package");
    fs::create_dir_all(package.join(".codex-plugin")).expect("manifest directory");
    fs::create_dir_all(package.join("hooks")).expect("hooks directory");
    fs::write(
        package.join(".codex-plugin/plugin.json"),
        r#"{"name":"hooked"}"#,
    )
    .expect("manifest");
    fs::write(
        package.join("hooks/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
    )
    .expect("hooks");
    let digest = commit_snapshot(&store, &package);
    let mut config = GatewayConfig::new(crate::config::DEFAULT_LISTEN, None).expect("config");
    config.installed_extensions.insert(
        "plugin:hooked".into(),
        installed_plugin(
            digest.clone(),
            vec![ExtensionHookRecord {
                event: "SessionStart".into(),
                matcher: None,
                command: "true".into(),
                timeout_seconds: 10,
            }],
        ),
    );
    fs::write(
        store.snapshot_root(&digest).join("hooks/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"false"}]}]}}"#,
    )
    .expect("tamper snapshot");

    let error = store
        .verify_installed_snapshots(&config)
        .expect_err("tampered snapshot must fail at startup");

    assert!(error.to_string().contains("digest changed"));
}

#[test]
fn tree_digest_has_unambiguous_path_and_content_framing() {
    let temporary = tempfile::tempdir().expect("temporary packages");
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    fs::create_dir(&first).expect("first package");
    fs::create_dir(&second).expect("second package");
    let first_file = first.join("a");
    let second_file = second.join("a\u{1}");
    fs::write(&first_file, b"\0content").expect("first file");
    fs::write(&second_file, b"content").expect("second file");
    fs::set_permissions(&first_file, mobius::owner_only::dir()).expect("first mode");
    fs::set_permissions(&second_file, mobius::owner_only::file()).expect("second mode");

    assert_ne!(
        tree_digest(&first).expect("first digest"),
        tree_digest(&second).expect("second digest")
    );
}

#[test]
fn export_skips_only_root_git_and_preserves_the_snapshot_digest() {
    let temporary = tempfile::tempdir().expect("package");
    let source = temporary.path().join("source");
    let exported = temporary.path().join("export");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("z"), "last").unwrap();
    fs::write(source.join(".git"), "checkout").unwrap();
    fs::write(source.join("nested/.git"), "nested").unwrap();
    export_package(&source, &exported).unwrap();
    let digest = tree_digest(&exported).unwrap();
    assert_eq!(
        digest,
        "167e5ceb17402568150f1f6fa5e5d3300a164a801701fc32c953a37a8315d38d"
    );
    assert_ne!(tree_digest(&source).unwrap(), digest);
}

#[test]
fn snapshot_permissions_reject_symlinks_in_both_directions() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    fs::write(&target, "keep").unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let before = fs::metadata(&target).unwrap().permissions();
    for read_only in [true, false] {
        assert!(set_tree_read_only(&link, read_only).is_err());
        assert_eq!(fs::metadata(&target).unwrap().permissions(), before);
    }
}

#[test]
fn private_git_credentials_never_enter_stored_source() {
    let (source, authorization) = ExtensionSource::parse(
        "https://owner:p%40ss%2Bword@git.example/team/repo.git",
        None,
        None,
    )
    .unwrap();
    assert_eq!(&*source.url, "https://git.example/team/repo.git");
    let authorization = authorization.unwrap();
    assert!(authorization.is_sensitive());
    assert_eq!(authorization, "Basic b3duZXI6cEBzcyt3b3Jk");
    let parsed = Url::parse("ssh://git@git.example/team/repo.git").unwrap();
    let legacy = ExtensionSource {
        url: parsed.as_str().into(),
        ..source
    };
    legacy.validate_metadata(&parsed).unwrap();
    for url in [
        "ssh://git:password@git.example/team",
        "ssh://-option@git.example/team",
    ] {
        assert!(legacy.validate_metadata(&Url::parse(url).unwrap()).is_err());
    }
    assert!(ExtensionSource::parse(parsed.as_str(), None, None).is_err());
}
