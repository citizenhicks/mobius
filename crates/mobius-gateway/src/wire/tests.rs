use mobius::SessionId;
use mobius::protocol::EventMsg;
use std::sync::Arc;
use tokio::io::duplex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;

impl RoutineDefinition {
    pub(crate) fn scheduled_for_test(
        workspace: &std::path::Path,
        instructions: &str,
        schedule: RoutineSchedule,
        ends_at: Option<i64>,
    ) -> Self {
        Self {
            answer_in: RoutineDestination::Run,
            workspace: workspace.to_path_buf(),
            instructions: instructions.into(),
            bindings: vec![RoutineBinding {
                id: uuid::Uuid::new_v4().to_string().into(),
                on: HookSelector::Schedule { schedule, ends_at },
                action: RoutineAction::Start,
            }],
            completion_policy: None,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_frame_write_times_out_after_partial_output() {
    let (mut writer, mut reader) = duplex(4);
    let error = write_frame(&mut writer, &"payload")
        .await
        .expect_err("stalled write");
    assert!(matches!(error, Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut));
    drop(writer);
    let mut partial = Vec::new();
    reader
        .read_to_end(&mut partial)
        .await
        .expect("partial bytes");
    assert_eq!(partial.len(), 4, "only the frame prefix reached the peer");
}

#[tokio::test]
async fn shared_frame_writes_preserve_the_wire_payload_for_every_subscriber() {
    let frame = ServerFrame::new(ServerMessage::Error {
        code: "test".into(),
        message: "shared payload".repeat(100).into(),
        fatal: false,
    });
    let shared = SharedFrame::encoded(frame.clone()).expect("encode frame");
    let (events, mut first) = tokio::sync::broadcast::channel(1);
    let mut second = events.subscribe();
    events.send(shared.clone()).expect("broadcast");
    let original = shared.clone();
    for delivered in [
        first.recv().await.unwrap(),
        second.recv().await.unwrap(),
        shared,
    ] {
        assert!(std::ptr::eq(&*delivered, &*original));
        let mut bytes = Vec::new();
        delivered
            .write(&mut bytes)
            .await
            .expect("write cached bytes");
        let mut reader = FrameReader::new(bytes.as_slice());
        assert_eq!(
            read_frame::<ServerFrame>(&mut reader).await.unwrap(),
            Some(frame.clone())
        );
    }
}

#[test]
fn agent_events_omit_absent_run_stats() {
    for run_stats in [None, Some(Arc::new(RunStats::default()))] {
        let metadata = run_stats.is_some();
        let frame = ServerFrame::new(ServerMessage::AgentEvent {
            session_id: SessionId::new("stats").unwrap(),
            record: RecordedEvent {
                sequence: 1,
                recorded_at_ms: 0,
                event: Event {
                    submission_id: None,
                    msg: EventMsg::ContextCompacted,
                },
                stream_metrics: Vec::new(),
                preview: None,
            },
            transcript: Vec::new(),
            run_stats,
        });
        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            json.get("run_stats").is_some(),
            metadata,
            "frames without a statistics update omit its metadata"
        );
    }
}

#[test]
fn client_frames_reject_unknown_fields() {
    let frame = serde_json::from_value::<ClientFrame>(serde_json::json!({
        "wire": WIRE,
        "type": "list_sessions",
        "request_id": "request-a",
        "unexpected": true,
    }))
    .expect("preserve request correlation");
    assert!(matches!(frame.message,
        ClientMessage::InvalidRequest { request_id, message }
            if &*request_id == "request-a" && message.contains("unknown field `unexpected`")
    ));
}

#[test]
fn client_request_ids_are_bounded_without_echoing_rejected_values() {
    for request_id in [
        Value::String(String::new()),
        Value::String("x".repeat(257)),
        Value::String("é".repeat(129)),
        Value::Null,
    ] {
        let error = serde_json::from_value::<ClientFrame>(serde_json::json!({
            "wire": WIRE,
            "type": "list_sessions",
            "request_id": request_id,
        }))
        .expect_err("reject invalid request ID");
        assert_eq!(error.to_string(), "request ID must be 1–256 bytes");
    }
}

#[test]
fn session_file_bytes_use_standard_base64_and_round_trip() {
    let expected = ClientFrame::new(ClientMessage::UploadSessionFileChunk {
        request_id: "request-upload".into(),
        session_id: SessionId::new("session-a").unwrap(),
        upload_id: "upload-a".into(),
        offset: 0,
        data: vec![0, 0xff],
    });

    let encoded = serde_json::to_value(&expected).expect("encode upload chunk");
    let decoded: ClientFrame =
        serde_json::from_value(encoded.clone()).expect("decode upload chunk");

    assert_eq!(encoded["type"], "upload_session_file_chunk");
    assert_eq!(encoded["data"], "AP8=");
    assert_eq!(decoded, expected);
}

#[tokio::test]
async fn websocket_diagnostics_preserve_safe_metadata_not_peer_details() {
    use tokio_tungstenite::tungstenite::error::UrlError;
    use tokio_tungstenite::tungstenite::http::Response;

    let details = "private-peer-data";
    for (error, expected) in [
        (
            WebSocketError::Url(UrlError::UnableToConnect(details.into())),
            "WebSocket URL failure",
        ),
        (
            WebSocketError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                details,
            )),
            "WebSocket I/O failure: ConnectionReset",
        ),
        (
            WebSocketError::Http(Box::new(
                Response::builder()
                    .status(429)
                    .header("x-peer-details", details)
                    .body(Some(details.as_bytes().to_vec()))
                    .expect("HTTP error response"),
            )),
            "WebSocket handshake failed: HTTP 429",
        ),
    ] {
        let error = websocket_error(error);
        assert_eq!(
            error.to_string(),
            format!("gateway protocol error: {expected}")
        );
        assert!(!format!("{error:?}").contains(details));
    }
}

#[tokio::test]
async fn framed_reader_retains_a_partial_prefix_when_cancelled() {
    let first = ClientFrame::new(ClientMessage::ListRoutines {
        request_id: "request-a".into(),
        bot_id: None,
    });
    let second = ClientFrame::new(ClientMessage::GetProfile {
        request_id: "request-b".into(),
        parts: crate::wire::ProfileParts::default(),
    });
    let encode = |frame: &ClientFrame| {
        let payload = serde_json::to_vec(frame).expect("encode frame");
        let mut encoded = u32::try_from(payload.len())
            .expect("frame length")
            .to_be_bytes()
            .to_vec();
        encoded.extend_from_slice(&payload);
        encoded
    };
    let mut encoded = encode(&first);
    encoded.extend_from_slice(&encode(&second));
    let (mut writer, reader) = duplex(4096);
    let mut reader = FrameReader::new(reader);
    writer
        .write_all(&encoded[..1])
        .await
        .expect("write partial prefix");

    {
        let pending = read_frame::<ClientFrame>(&mut reader);
        tokio::pin!(pending);
        tokio::select! {
            biased;
            result = &mut pending => panic!("partial frame completed: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
    }
    writer.write_all(&encoded[1..]).await.expect("finish frame");
    let actual_first = read_frame::<ClientFrame>(&mut reader)
        .await
        .expect("read resumed frame")
        .expect("frame");
    let actual_second = read_frame::<ClientFrame>(&mut reader)
        .await
        .expect("read buffered frame")
        .expect("frame");

    assert_eq!([actual_first, actual_second], [first, second]);
}

#[test]
fn server_frame_decodes_session_opened_with_a_widget_action_tag() {
    let encoded = serde_json::json!({
        "wire": WIRE,
        "type": "session_opened",
        "request_id": "request-open",
        "payload": {
            "active_turn_ids": [],
            "pending_approvals": [],
            "latest_sequence": 4,
            "attached_folders": [],
            "workspace": { "id": "workspace-a", "path": "/workspace" },
            "git": null,
            "session": {
                "session_id": "session-a",
                "context": {
                    "owner_id": "bot-a"
                },
                "model": {
                    "route": "default",
                    "model": "model-a",
                    "reasoning_effort": null,
                    "model_context_window": null
                }
            },
            "contributions": [{
                "capability": "subagents",
                "accepts_file_attachments": false,
                "commands": [],
                "widgets": [{
                    "id": "subagents",
                    "slot": "header",
                    "text": "subagents",
                    "tone": "neutral",
                    "symbol": null,
                    "icon_only": false,
                    "progress": null,
                    "content": null,
                    "action": {
                        "type": "capability_command",
                        "capability": "subagents",
                        "command": "subagents",
                        "arguments": "",
                        "input": null,
                        "target": null
                    }
                }],
                "references": []
            }],
            "widgets": [],
            "context_limit_tokens": 250_000,
            "active_message_delivery": "steer",
            "pinned_messages": [{"checkpoint_sequence": 4, "batch_item_count": 2}],
            "run_stats": {
                "run_count": 0,
                "failed_run_count": 0,
                "aborted_run_count": 0,
                "model_calls": 0,
                "tool_calls": 0,
                "failed_tool_calls": 0,
                "elapsed_ms": 0,
                "usage": {
                    "input_tokens": 0,
                    "cached_input_tokens": 0,
                    "cache_write_input_tokens": 0,
                    "output_tokens": 0,
                    "reasoning_output_tokens": 0,
                    "total_tokens": 0
                },
                "active": null
            }
        }
    });

    let frame: ServerFrame = serde_json::from_value(encoded).expect("decode nested session ready");
    let ServerMessage::SessionOpened {
        request_id,
        payload,
    } = frame.message
    else {
        panic!("expected session-opened frame");
    };

    assert_eq!(
        (
            &*request_id,
            &*payload.session.session_id,
            payload.context_limit_tokens,
            payload.contributions[0].widgets[0].action.is_some(),
        ),
        ("request-open", "session-a", Some(250_000), true)
    );
}

#[tokio::test]
async fn read_frame_rejects_an_oversized_declared_payload() {
    let (mut writer, reader) = duplex(8);
    let mut reader = FrameReader::new(reader);
    let oversized = u32::try_from(MAX_FRAME_BYTES + 1).expect("frame limit fits u32");
    writer
        .write_all(&oversized.to_be_bytes())
        .await
        .expect("write prefix");

    let error = read_frame::<ClientFrame>(&mut reader)
        .await
        .expect_err("oversized frame must fail");

    assert!(matches!(error, Error::Protocol(_)), "{error}");
}

#[test]
fn session_catalog_accepts_optional_activity_metadata() {
    let mut frame = serde_json::json!({
        "wire": WIRE, "type": "sessions_changed", "revision": "1",
        "sessions": [{
            "session_id": "chat", "session_context": {"owner_id": "bot"},
            "sequence": 1, "execution_stats": mobius::backend::checkpoint::ExecutionStats::default(),
            "pinned": false, "created_at": 1, "updated_at": 1,
            "activity": {"attention": 2, "state": "idle", "future_counter": 3}
        }]
    });
    let decoded: ServerFrame = serde_json::from_value(frame.clone()).expect("session catalog");
    let ServerMessage::SessionsChanged { sessions, .. } = decoded.message else {
        panic!("expected catalog update");
    };
    let [SessionSlot::Changed(chat)] = sessions.as_slice() else {
        panic!("expected changed chat");
    };
    assert_eq!(
        (chat.activity.attention, chat.activity.running_commands),
        (2, 0)
    );

    frame["sessions"][0]["activity"]["running_commands"] = serde_json::json!("invalid");
    assert!(serde_json::from_value::<ServerFrame>(frame).is_err());
}

#[test]
fn validate_wire_requires_the_exact_contract() {
    let legacy = serde_json::json!({"version": 114, "type": "authenticated"});
    assert!(
        serde_json::from_value::<ServerFrame>(legacy).is_err(),
        "legacy envelope admitted"
    );
    for (version, guidance) in [
        (WIRE - 1, "update the client"),
        (WIRE + 1, "update the gateway"),
    ] {
        let error = validate_wire(version).expect_err("incompatible version must fail");
        assert!(
            matches!(error, Error::Protocol(ref reason) if reason.contains(guidance)),
            "{error}"
        );
    }
}

#[test]
fn transcript_ops_use_flat_kind_tagged_items_and_rows() {
    let ops = serde_json::json!([
        {
            "op": "item",
            "item": {
                "id": "block:tools:run",
                "turn_id": "turn",
                "recorded_at_ms": 5,
                "state": "pending",
                "target": null,
                "kind": "block",
                "capability": "tools",
                "group_title": "Bash · make",
                "block": {
                    "id": "run", "group": "cmd", "update": "replace", "state": "pending",
                    "role": "tool", "title": "Command · poll", "text": "", "symbol": null,
                    "files": [], "content": [], "format": "plain_text", "tone": "neutral"
                }
            }
        },
        {"op": "append_text", "id": "assistant:step:final_answer", "text": "lo"},
        {
            "op": "row",
            "row": {
                "id": "worked:turn",
                "position": {"depth": 0, "sequence": 3, "index": 4},
                "items": [{"item": "assistant:step:commentary"}, {"row": "activity:block:tools:run"}],
                "kind": "worked",
                "counts": {"tool_calls": 1},
                "started_at_ms": 1
            }
        },
        {"op": "remove_row", "id": "activity:block:tools:run"},
        {
            "op": "append_block",
            "id": "block:tools:run",
            "delta": {"text": "\nok", "state": "complete", "item_state": "complete"}
        },
        {
            "op": "extend_row",
            "id": "activity:block:tools:run",
            "items": [{"item": "block:tools:poll"}],
            "kind": "activity",
            "counts": {"tool_calls": 2}
        },
        {
            "op": "extend_row",
            "id": "worked:turn",
            "items": [],
            "kind": "worked",
            "counts": {"tool_calls": 2},
            "started_at_ms": 1
        }
    ]);
    let decoded: Vec<TranscriptOp> = serde_json::from_value(ops.clone()).expect("decode ops");
    let TranscriptOp::Row { row } = &decoded[2] else {
        panic!("a row op");
    };
    assert_eq!(
        row.kind,
        TranscriptRowKind::Worked {
            counts: ActivityCounts {
                tool_calls: 1,
                ..ActivityCounts::default()
            },
            started_at_ms: 1,
            duration_ms: None,
        }
    );
    assert_eq!(serde_json::to_value(&decoded).expect("encode ops"), ops);
}

#[test]
fn a_paired_client_can_request_a_scoped_watch_credential() {
    let message = serde_json::json!({
        "type":"connect_watch", "request_id":"connect", "routine_id":"release-watch"
    });
    let request: ClientMessage = serde_json::from_value(message.clone()).expect("watch connection");
    assert_eq!(serde_json::to_value(request).unwrap(), message);
}

#[test]
fn conditional_completion_fields_are_additive_on_wire_3() {
    let legacy_definition = serde_json::json!({
        "answer_in": {"type": "run"},
        "workspace": "/tmp/work",
        "instructions": "Check things.",
        "bindings": []
    });
    let decoded: RoutineDefinition =
        serde_json::from_value(legacy_definition).expect("decode legacy RoutineDefinition");
    assert_eq!(decoded.completion_policy, None);
    let encoded = serde_json::to_value(&decoded).expect("encode RoutineDefinition");
    assert!(
        encoded.get("completion_policy").is_none(),
        "absent completion_policy must be omitted on wire"
    );

    let with_policy = RoutineDefinition {
        completion_policy: Some(RoutineCompletionPolicy::NotifyPersistentChat {
            recipe: Some("proactive_agent".into()),
        }),
        ..decoded
    };
    let encoded_with = serde_json::to_value(&with_policy).expect("encode with policy");
    let roundtrip: RoutineDefinition =
        serde_json::from_value(encoded_with).expect("roundtrip policy");
    assert_eq!(roundtrip.completion_policy, with_policy.completion_policy);

    let outcome = RoutineRunOutcome::NotifyUser {
        text: "Heads up".into(),
        finding: RoutineFindingRef {
            key: "k1".into(),
            version: "v1".into(),
        },
        evidence: vec![RoutineEvidenceRef {
            label: "Doc".into(),
            locator: "https://example.invalid/doc".into(),
        }],
        suppressed: false,
        suppressed_reason: None,
    };
    let encoded_outcome = serde_json::to_value(&outcome).expect("encode outcome");
    assert_eq!(encoded_outcome["suppressed"], false);
    assert!(encoded_outcome.get("suppressed_reason").is_none());
    assert_eq!(
        serde_json::from_value::<RoutineRunOutcome>(encoded_outcome).expect("decode outcome"),
        outcome
    );

    let recipes = crate::bots::automation_recipes(false);
    assert_eq!(recipes.len(), 2);
    assert_eq!(&*recipes[0].id, "proactive_agent");
    assert!(recipes[0].available);
    assert_eq!(&*recipes[1].id, "bot_email");
    assert!(!recipes[1].available);
    assert!(recipes[1].unavailable_reason.is_some());

    let https_recipes = crate::bots::automation_recipes(true);
    assert!(https_recipes[1].available);
    assert!(https_recipes[1].unavailable_reason.is_none());
}
