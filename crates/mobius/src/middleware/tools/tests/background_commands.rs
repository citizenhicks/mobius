use super::*;

fn command_context(sandbox: &Arc<Sandbox>, owner: &str, authorized: bool) -> ToolContext {
    ToolContext::new(
        Arc::clone(sandbox),
        test_permissions(owner, if authorized { &["command"] } else { &[] }).for_call("command"),
        "turn",
    )
}

#[tokio::test]
async fn bash_caps_output_and_restricts_poll_and_stop_to_its_owner() {
    let sandbox = Arc::new(
        Sandbox::new(
            Arc::new(crate::backend::sandbox::local::LocalSandbox::new(".").expect("sandbox")),
            crate::backend::sandbox::ApprovalPolicy::Ask,
        )
        .tool_output_limit(crate::backend::sandbox::OutputLimit::new(512).expect("output limit")),
    );
    let response = Bash
        .call(
            command_context(&sandbox, "owner", true),
            serde_json::json!({"timeout_ms": 1000, "command": "printf head; printf error-head >&2; i=0; while [ $i -lt 500 ]; do printf '\\001'; printf '\\001' >&2; i=$((i+1)); done; printf tail; printf error-tail >&2; sleep 60"}),
        )
        .await
        .expect("bash");
    let text = response.completed_content().text();
    assert!(text.len() <= 512, "{} bytes", text.len());
    let output: Value = serde_json::from_str(&text).expect("complete JSON after escaping");
    assert_eq!(output["status"], "running");
    assert_eq!(output["truncated"], true);
    for (stream, head, tail) in [
        ("stdout", "head", "tail"),
        ("stderr", "error-head", "error-tail"),
    ] {
        let text = output[stream].as_str().expect("stream text");
        assert!(text.starts_with(head) && text.ends_with(tail), "{text:?}");
    }
    let id = output["command_id"].as_str().expect("running command ID");

    for action in ["poll", "stop"] {
        assert!(
            ManageCommand
                .call(
                    command_context(&sandbox, "other", false),
                    serde_json::json!({"command_id": id, "action": action}),
                )
                .await
                .is_err()
        );
    }
    assert!(
        ManageCommand
            .call(
                command_context(&sandbox, "owner", false),
                serde_json::json!({"command_id": id, "action": "restart"}),
            )
            .await
            .is_err()
    );

    let listed = ManageCommand
        .call(
            command_context(&sandbox, "owner", false),
            serde_json::json!({"action": "list"}),
        )
        .await
        .expect("list owned commands");
    let listed: Value =
        serde_json::from_str(&listed.completed_content().text()).expect("list json");
    let commands = listed["commands"].as_array().expect("commands array");
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["command_id"], id);
    assert_eq!(commands[0]["status"], "running");

    let other_listed = ManageCommand
        .call(
            command_context(&sandbox, "other", false),
            serde_json::json!({"action": "list"}),
        )
        .await
        .expect("list other session");
    let other_listed: Value =
        serde_json::from_str(&other_listed.completed_content().text()).expect("other list json");
    assert!(
        other_listed["commands"]
            .as_array()
            .expect("commands array")
            .is_empty()
    );

    for (arguments, expected) in [
        (
            serde_json::json!({"command_id": id, "action": "poll", "wait_ms": 0}),
            "running",
        ),
        (
            serde_json::json!({"command_id": id, "action": "stop"}),
            "stopped",
        ),
    ] {
        let response = ManageCommand
            .call(command_context(&sandbox, "owner", false), arguments)
            .await
            .expect("manage owned command without new approval");
        let output: Value =
            serde_json::from_str(&response.completed_content().text()).expect("command output");
        assert_eq!(output["status"], expected);
        assert_eq!(output["stdout"], "");
    }
    assert!(
        !sandbox
            .has_background_commands(&"owner".parse().expect("session ID"))
            .expect("stopped command removed")
    );
    let after_stop = ManageCommand
        .call(
            command_context(&sandbox, "owner", false),
            serde_json::json!({"command_id": id, "action": "poll"}),
        )
        .await
        .expect_err("consumed id fails")
        .to_string();
    assert!(
        after_stop.contains("no active background commands"),
        "{after_stop}"
    );
}

#[tokio::test]
async fn manage_command_validates_actions_waits_for_completion_and_projects_across_compaction() {
    let workspace = tempfile::tempdir().expect("workspace");
    let sandbox = test_sandbox_at(workspace.path());
    let started = Bash
        .call(
            command_context(&sandbox, "session", true),
            serde_json::json!({"run_in_background": true, "command": "sleep 0.1; printf done"}),
        )
        .await
        .expect("start background command");
    let started: Value =
        serde_json::from_str(&started.completed_content().text()).expect("started json");
    let id = started["command_id"].as_str().expect("id");

    // Validation rejects mismatched parameters.
    for invalid in [
        serde_json::json!({"action": "list", "command_id": id}),
        serde_json::json!({"action": "list", "wait_ms": 100}),
        serde_json::json!({"action": "stop", "command_id": id, "wait_ms": 100}),
        serde_json::json!({"action": "poll"}),
        serde_json::json!({"action": "stop"}),
    ] {
        assert!(
            ManageCommand
                .call(command_context(&sandbox, "session", false), invalid.clone())
                .await
                .is_err(),
            "{invalid}"
        );
    }

    // Compaction continuity projects active commands and replaces any stale projection.
    let runtime = crate::middleware::tests::lifecycle_runtime(workspace.path());
    let catalog = Catalog::default();
    let stack = crate::middleware::MiddlewareStack::new(vec![Arc::<Sandbox>::clone(&sandbox)])
        .expect("stack");
    let mut compacted = vec![Arc::new(crate::backend::model::internal_user_message(
        "background_commands",
        "stale snapshot",
    ))];
    stack
        .prepare_compacted_input((&[]).into(), &mut compacted)
        .expect("strip stale projection");
    assert!(compacted.is_empty());
    stack
        .session_start(
            &runtime,
            &catalog,
            &[],
            crate::middleware::SessionStartSource::Compact,
            &mut compacted,
            &mut Default::default(),
        )
        .await
        .expect("compact start");
    assert_eq!(compacted.len(), 1);
    let projected = compacted[0]["content"][0]["text"].as_str().expect("text");
    assert!(projected.contains(id), "{projected}");

    // Polling with wait_ms wakes up cleanly with the finished output in a single call.
    let polled = ManageCommand
        .call(
            command_context(&sandbox, "session", false),
            serde_json::json!({"command_id": id, "action": "poll", "wait_ms": 5_000}),
        )
        .await
        .expect("poll waits for output or exit");
    let mut output: Value =
        serde_json::from_str(&polled.completed_content().text()).expect("poll json");
    let mut combined_stdout = output["stdout"].as_str().unwrap_or_default().to_owned();
    if output["status"] == "running" {
        let final_poll = ManageCommand
            .call(
                command_context(&sandbox, "session", false),
                serde_json::json!({"command_id": id, "action": "poll", "wait_ms": 5_000}),
            )
            .await
            .expect("collect exit");
        output = serde_json::from_str(&final_poll.completed_content().text()).expect("final json");
        combined_stdout.push_str(output["stdout"].as_str().unwrap_or_default());
    }
    assert_eq!(output["status"], "exited");
    assert_eq!(output["exit_code"], 0);
    assert_eq!(combined_stdout, "done");

    // Compaction adds nothing when no background commands remain active.
    let mut empty = Vec::new();
    stack
        .session_start(
            &runtime,
            &catalog,
            &[],
            crate::middleware::SessionStartSource::Compact,
            &mut empty,
            &mut Default::default(),
        )
        .await
        .expect("compact start without active commands");
    assert!(empty.is_empty());
}
