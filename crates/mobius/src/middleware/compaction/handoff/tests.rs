use super::*;
use crate::backend::model::{message_input, tool_output};
use crate::protocol::{ATTACHMENT_CONTEXT_MARKER, MessageAuthor, MessageEvent};

fn message(text: &str, delivery: MessageDelivery) -> Value {
    message_input(&MessageEvent {
        author: MessageAuthor::User,
        delivery,
        text: text.into(),
        attachments: Vec::new(),
        reply: None,
        message_target: None,
    })
    .expect("typed user input")
}

fn call(call_id: &str, name: &str) -> Value {
    serde_json::json!({
        "type": "function_call", "call_id": call_id, "name": name, "arguments": "{}"
    })
}

fn shared(input: Vec<Value>) -> Vec<Arc<Value>> {
    input.into_iter().map(Arc::new).collect()
}

#[test]
fn fresh_input_preserves_the_active_request_steers_attachments_and_mixed_batch() {
    let active = message("finish the task", MessageDelivery::Turn);
    let attachment = internal_user_message(ATTACHMENT_CONTEXT_MARKER, "active upload");
    let steer = message("preserve this correction", MessageDelivery::Steer);
    let later_steer = message("and verify twice", MessageDelivery::Steer);
    let later_attachment = internal_user_message(ATTACHMENT_CONTEXT_MARKER, "newer upload");
    let batch = vec![
        call("work", "read_file"),
        call("reset", "new_context"),
        tool_output("reset", &"reset requested".into(), false),
        internal_user_message(REQUEST, ""),
        serde_json::json!({"type":"function_call_output", "call_id":"work", "output":[
            {"type":"input_text", "text":"result that arrived after the checkpoint"},
            {"type":"input_image", "image":{"file":{"id":"screen", "name":"screen.png", "size":100, "media_type":"image/png"}, "width":10, "height":10, "detail":"high"}}
        ]}),
    ];
    let mut input = vec![
        message("previous task", MessageDelivery::Turn),
        internal_user_message(ATTACHMENT_CONTEXT_MARKER, "old upload"),
        active.clone(),
        attachment.clone(),
        call("old-work", "read_file"),
        tool_output(
            "old-work",
            &"old output now recoverable from history".into(),
            false,
        ),
        steer.clone(),
        internal_user_message(NOTES, "stale projection"),
        internal_user_message(NOTES, "old checkpoint"),
    ];
    input.extend(batch.clone());
    input.extend([later_steer.clone(), later_attachment.clone()]);

    let input = shared(input);
    let fresh = retained_input(input.as_slice().into()).expect("fresh context");
    let mut expected = vec![active, attachment, steer];
    expected.extend(batch.into_iter().filter(|item| !is_control(item)));
    expected.extend([later_steer, later_attachment]);

    assert_eq!(fresh, shared(expected));
    assert!(
        fresh
            .iter()
            .all(|retained| input.iter().any(|original| Arc::ptr_eq(retained, original)))
    );
    assert_eq!(
        tool_complete_boundaries(fresh.iter().map(AsRef::as_ref)).last(),
        Some(&fresh.len())
    );
}

#[test]
fn partial_checkpoint_retains_every_unsummarized_parallel_result() {
    let input = shared(vec![
        message("old task", MessageDelivery::Turn),
        serde_json::json!({"role":"assistant", "content":"old answer"}),
        call("a", "read_file"),
        call("b", "read_file"),
        tool_output("a", &"first large result".into(), false),
        tool_output("b", &"second large result".into(), false),
        message("continue", MessageDelivery::Turn),
    ]);
    let retained = retained_input_until(input.as_slice().into(), 2).expect("partial reset");
    assert_eq!(retained, input[2..]);
}

#[test]
fn pre_compaction_clearing_replaces_only_stale_bulky_text_tool_outputs() {
    let huge = "log line\n".repeat(600);
    assert!(huge.len() > CLEAR_TOOL_OUTPUT_MIN_BYTES);
    let small = "short receipt";
    let input = shared(vec![
        message("debug the build", MessageDelivery::Turn),
        call("old-bulky", "read_file"),
        tool_output("old-bulky", &huge.as_str().into(), false),
        call("old-string", "run_command"),
        serde_json::json!({
            "type": "function_call_output",
            "call_id": "old-string",
            "output": huge
        }),
        call("old-small", "grep"),
        tool_output("old-small", &small.into(), false),
        call("old-err", "run_command"),
        tool_output("old-err", &huge.as_str().into(), true),
        call("old-image", "screenshot"),
        serde_json::json!({"type":"function_call_output", "call_id":"old-image", "output":[
            {"type":"input_text", "text": huge},
            {"type":"input_image", "image":{"file":{"id":"screen", "name":"screen.png", "size":100, "media_type":"image/png"}, "width":10, "height":10, "detail":"high"}}
        ]}),
        call("recent-1", "read_file"),
        tool_output("recent-1", &huge.as_str().into(), false),
        call("recent-2", "run_command"),
        tool_output("recent-2", &huge.as_str().into(), false),
    ]);

    let cleared = clear_stale_tool_outputs(input.as_slice().into(), input.len())
        .expect("clearing succeeds")
        .expect("stale bulky output was cleared");
    assert_eq!(cleared.len(), input.len());

    // Both structured-part and plain-string stale bulky outputs are replaced in place.
    for (index, call_id, tool_name) in [
        (2, "old-bulky", "read_file"),
        (4, "old-string", "run_command"),
    ] {
        assert_eq!(cleared[index]["call_id"], call_id);
        let replacement = cleared[index]["output"][0]["text"].as_str().expect("text");
        assert!(replacement.contains(tool_name), "{replacement}");
        assert!(replacement.contains("read_memory"), "{replacement}");
        assert!(replacement.len() < 200, "{replacement}");
    }

    // Untouched entries share the original Arc handles: small output, error output, image output,
    // all function_call items, and the two most recent tool outputs.
    for index in [0, 1, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14] {
        assert!(
            Arc::ptr_eq(&cleared[index], &input[index]),
            "index {index} must stay shared untouched"
        );
    }
    assert_eq!(
        tool_complete_boundaries(cleared.iter().map(AsRef::as_ref)),
        tool_complete_boundaries(input.iter().map(AsRef::as_ref))
    );
}

#[test]
fn pre_compaction_clearing_protects_entire_latest_parallel_batch_and_skips_when_nothing_clears() {
    let huge = "x".repeat(CLEAR_TOOL_OUTPUT_MIN_BYTES + 128);
    let only_recent_batch = shared(vec![
        message("check files", MessageDelivery::Turn),
        call("a", "read_file"),
        call("b", "read_file"),
        call("c", "read_file"),
        tool_output("a", &huge.as_str().into(), false),
        tool_output("b", &huge.as_str().into(), false),
        tool_output("c", &huge.as_str().into(), false),
    ]);
    assert_eq!(
        clear_stale_tool_outputs(only_recent_batch.as_slice().into(), only_recent_batch.len())
            .expect("no error"),
        None,
        "every output in the latest parallel batch stays verbatim with zero allocation"
    );
}
