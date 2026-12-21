use base64::Engine as _;

use super::*;
use crate::backend::session_files::SessionFileStore;
use crate::protocol::ContentPart;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

#[tokio::test]
async fn extensionless_images_are_durable_and_reinspectable_after_source_deletion() {
    let workspace = tempfile::tempdir().expect("workspace");
    let state = tempfile::tempdir().expect("state");
    let store = SessionFileStore::new(state.path(), None);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(PNG)
        .expect("PNG");
    let path = workspace.path().join("page");
    std::fs::write(&path, &bytes).expect("image");
    let sandbox = test_sandbox_at(workspace.path());
    let mut catalog = Catalog::default();
    catalog
        .register(Arc::new(ReadFile {
            store: store.clone().into(),
        }))
        .expect("register");
    let calls = finalize_and_bind(
        &mut catalog,
        &[ToolCall {
            call_id: "view".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "page"}),
        }],
    );
    let result = run_calls(
        &catalog,
        calls,
        Arc::clone(&sandbox),
        &test_permissions("session", &[]),
    )
    .await
    .remove(0);
    assert!(!result.is_error, "{}", result.output.text());
    assert!(result.additional_input.is_empty());
    let [
        ContentPart::Text { .. },
        ContentPart::Image { image: first },
    ] = result.output.0.as_slice()
    else {
        panic!("native image");
    };
    std::fs::remove_file(path).expect("remove source");
    assert_eq!(
        store
            .read_file(&"session".parse().expect("session ID"), &first.file)
            .await
            .expect("durable image"),
        bytes
    );
    assert!(
        store
            .read_file(&"another-session".parse().expect("session ID"), &first.file)
            .await
            .is_err()
    );
    let call = catalog
        .bind_call(
            ToolCall {
                call_id: "again".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"file_id": first.file.id}),
            },
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
        .expect("bind");
    let result = run_calls(
        &catalog,
        [call.clone()],
        Arc::clone(&sandbox),
        &test_permissions("session", &[]),
    )
    .await
    .remove(0);
    assert!(!result.is_error, "{}", result.output.text());
    assert_eq!(result.output.files().count(), 1);
    let other_session = test_permissions("another-session", &[]);
    let result = run_calls(&catalog, [call], sandbox, &other_session)
        .await
        .remove(0);
    assert!(
        result.is_error,
        "a shared handler must use the calling session's authority"
    );
    assert!(
        store
            .list_files(
                &"session".parse().expect("session ID"),
                &[
                    crate::backend::session_files::SessionFileOrigin::Upload,
                    crate::backend::session_files::SessionFileOrigin::Artifact
                ]
            )
            .await
            .expect("published files")
            .is_empty()
    );
}

#[tokio::test]
async fn read_file_preserves_text_limits_and_rejects_ambiguous_sources() {
    let workspace = tempfile::tempdir().expect("workspace");
    let state = tempfile::tempdir().expect("state");
    let text = "Bonjour, 世界\n";
    std::fs::write(workspace.path().join("notes.png"), text).expect("text");
    std::fs::write(workspace.path().join("invalid"), [0xff]).expect("invalid UTF-8");
    std::fs::write(
        workspace.path().join("oversized"),
        vec![b'a'; crate::backend::sandbox::MAX_FILE_BYTES + 1],
    )
    .expect("oversized text");
    let sandbox = test_sandbox_at(workspace.path());
    let mut catalog = Catalog::default();
    catalog
        .register(Arc::new(ReadFile {
            store: SessionFileStore::new(state.path(), None).into(),
        }))
        .expect("register");
    let cases = [
        (serde_json::json!({"path": "notes.png"}), false, text),
        (
            serde_json::json!({"path": "invalid"}),
            true,
            "invalid is not valid UTF-8",
        ),
        (
            serde_json::json!({"path": "oversized"}),
            true,
            "file exceeds read limit",
        ),
        (
            serde_json::json!({"path": "notes.png", "file_id": "unused"}),
            true,
            "provide exactly one of path or file_id",
        ),
        (
            serde_json::json!({}),
            true,
            "provide exactly one of path or file_id",
        ),
    ];
    let calls = cases
        .iter()
        .enumerate()
        .map(|(index, (arguments, _, _))| ToolCall {
            call_id: index.to_string().into(),
            name: "read_file".into(),
            arguments: arguments.clone(),
        })
        .collect::<Vec<_>>();
    let calls = finalize_and_bind(&mut catalog, &calls);
    let results = run_calls(&catalog, calls, sandbox, &test_permissions("session", &[])).await;
    assert_eq!(results.len(), cases.len());
    for (result, (arguments, is_error, expected)) in results.into_iter().zip(cases) {
        assert_eq!(result.is_error, is_error, "{arguments}");
        if is_error {
            assert!(
                result.output.text().contains(expected),
                "{}",
                result.output.text()
            );
        } else {
            assert_eq!(result.output.text(), expected);
        }
    }
}

#[test]
fn image_file_id_heading_does_not_invent_a_workspace_link() {
    let state = tempfile::tempdir().expect("state");
    let tool = ReadFile {
        store: SessionFileStore::new(state.path(), None).into(),
    };
    let block = tool
        .render(&EventMsg::ToolCallBegin(
            crate::protocol::ToolCallBeginEvent {
                output_index: None,
                model_step_id: None,
                turn_id: "turn".into(),
                call_id: "read".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"file_id": "session-image-id"}),
            },
        ))
        .expect("read heading");
    assert!(block.text.contains("session-image-id"));
    assert!(block.links.is_empty());
}

#[tokio::test]
async fn read_file_streams_bounded_line_ranges_including_oversized_text_files() {
    let workspace = tempfile::tempdir().expect("workspace");
    let state = tempfile::tempdir().expect("state");
    // Build a >1 MiB text file (~60k lines) that exceeds MAX_FILE_BYTES on a full read.
    let mut big = String::with_capacity(crate::backend::sandbox::MAX_FILE_BYTES + 64 * 1024);
    for line in 1..=60_000_usize {
        use std::fmt::Write as _;
        writeln!(big, "line-{line:05}-payload-0123456789").expect("write");
    }
    assert!(big.len() > crate::backend::sandbox::MAX_FILE_BYTES);
    std::fs::write(workspace.path().join("big.log"), &big).expect("big log");
    std::fs::write(workspace.path().join("empty.txt"), "").expect("empty");
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG)
        .expect("PNG");
    std::fs::write(workspace.path().join("pic.png"), &png).expect("png");

    let sandbox = Arc::new(
        Sandbox::new(
            Arc::new(
                crate::backend::sandbox::local::LocalSandbox::new(workspace.path())
                    .expect("sandbox"),
            ),
            crate::backend::sandbox::ApprovalPolicy::Ask,
        )
        .tool_output_limit(crate::backend::sandbox::OutputLimit::new(260).expect("output limit")),
    );
    let mut catalog = Catalog::default();
    catalog
        .register(Arc::new(ReadFile {
            store: SessionFileStore::new(state.path(), None).into(),
        }))
        .expect("register");

    let cases = [
        // Full read of >1 MiB text fails with guidance instead of reading 50 MiB.
        (
            serde_json::json!({"path": "big.log"}),
            true,
            "pass offset and limit",
        ),
        // Deep slice into >1 MiB file succeeds with exact lines and continuation offset.
        (
            serde_json::json!({"path": "big.log", "offset": 50_000, "limit": 2}),
            false,
            "[lines 50000–50001; pass offset=50002 to read more]\nline-50000-payload-0123456789\nline-50001-payload-0123456789\n",
        ),
        // Final lines mark end of file cleanly.
        (
            serde_json::json!({"path": "big.log", "offset": 59_999, "limit": 5}),
            false,
            "[lines 59999–60000; end of file]\nline-59999-payload-0123456789\nline-60000-payload-0123456789\n",
        ),
        // Byte budget stops cleanly on line boundaries with continuation offset.
        (
            serde_json::json!({"path": "big.log", "offset": 1, "limit": 50}),
            false,
            "stopped at output limit, pass offset=",
        ),
        // Empty file at offset 1 reports empty cleanly; offset 2 fails past EOF.
        (
            serde_json::json!({"path": "empty.txt", "offset": 1}),
            false,
            "[empty file]",
        ),
        (
            serde_json::json!({"path": "empty.txt", "offset": 2}),
            true,
            "is empty; offset 2 is past end of file",
        ),
        // Validation errors are clear and actionable.
        (
            serde_json::json!({"path": "big.log", "offset": 60_001}),
            true,
            "has only 60000 line(s); offset 60001 is past end of file",
        ),
        (
            serde_json::json!({"path": "big.log", "offset": 0}),
            true,
            "offset must be at least 1",
        ),
        (
            serde_json::json!({"path": "big.log", "limit": 0}),
            true,
            "limit must be at least 1",
        ),
        (
            serde_json::json!({"path": "pic.png", "offset": 1, "limit": 5}),
            true,
            "apply only to UTF-8 text files, not images",
        ),
        (
            serde_json::json!({"file_id": "abc", "offset": 1}),
            true,
            "apply only when reading a text file by path",
        ),
        (
            serde_json::json!({"file_id": "src/main.rs"}),
            true,
            "pass workspace paths using `path`",
        ),
    ];
    let calls = cases
        .iter()
        .enumerate()
        .map(|(index, (arguments, _, _))| ToolCall {
            call_id: index.to_string().into(),
            name: "read_file".into(),
            arguments: arguments.clone(),
        })
        .collect::<Vec<_>>();
    let calls = finalize_and_bind(&mut catalog, &calls);
    let results = run_calls(&catalog, calls, sandbox, &test_permissions("session", &[])).await;
    for (result, (arguments, is_error, expected)) in results.into_iter().zip(cases) {
        assert_eq!(
            result.is_error,
            is_error,
            "{arguments}: {}",
            result.output.text()
        );
        if expected.contains('\n') || expected == "[empty file]" {
            assert_eq!(result.output.text(), expected, "{arguments}");
        } else {
            assert!(
                result.output.text().contains(expected),
                "{arguments}: {}",
                result.output.text()
            );
        }
    }

    let tool = ReadFile {
        store: SessionFileStore::new(state.path(), None).into(),
    };
    let rendered = tool
        .render(&EventMsg::ToolCallBegin(
            crate::protocol::ToolCallBeginEvent {
                output_index: None,
                model_step_id: None,
                turn_id: "turn".into(),
                call_id: "range".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "src/lib.rs", "offset": 10, "limit": 20}),
            },
        ))
        .expect("range heading");
    assert_eq!(rendered.text, "src/lib.rs (lines 10–29)");
    assert_eq!(rendered.links.len(), 1);
}
