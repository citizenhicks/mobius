use super::*;

#[test]
fn computer_resources_reject_canonical_private_or_writable_aliases_and_ancestors() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let workspace = root.path().join("workspace");
    let attached = root.path().join("attached");
    for directory in [&state, &workspace, &attached] {
        fs::create_dir(directory).unwrap();
    }
    let runtime = managed_directory(&state);
    fs::create_dir_all(&runtime).unwrap();
    let mut config = ComputerConfig {
        node_executable: Some("/bin/sh".into()),
        ..ComputerConfig::default()
    };
    config.browser.executable = Some("/bin/sh".into());
    let attached_roots = [attached.clone()];
    let roots = resource_roots(&runtime, &config, &state, &workspace, &attached_roots).unwrap();
    assert!(roots.contains(&fs::canonicalize(&runtime).unwrap()));
    assert!(!roots.contains(&state.join("desktop/profile")));
    for forbidden in [&state, &workspace, &attached] {
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(forbidden, &alias).unwrap();
        let error =
            resource_roots(&alias, &config, &state, &workspace, &attached_roots).unwrap_err();
        assert!(error.to_string().contains("outside gateway state"));
        config.playwright_module = Some(alias.clone());
        assert!(resource_roots(&runtime, &config, &state, &workspace, &attached_roots).is_err());
        config.playwright_module = None;
        fs::remove_file(alias).unwrap();
    }
    assert!(resource_roots(root.path(), &config, &state, &workspace, &attached_roots).is_err());
}

#[tokio::test]
async fn incomplete_cached_runtime_is_not_accepted() {
    let root = tempfile::tempdir().expect("root");
    let error = install(root.path(), &ComputerConfig::default())
        .await
        .expect_err("missing executable");
    assert!(error.to_string().contains("missing node"));
}
