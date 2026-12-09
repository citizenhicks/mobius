//! Tests for idempotent Bot-authored notifications appended without a model turn.

use super::*;
use crate::SessionId;
use crate::agent::AssistantNotification;

#[tokio::test]
async fn append_assistant_notification_commits_idempotently_without_calling_model() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let session_id = SessionId::new("notif-idempotent").expect("session id");
    let mut agent = create_agent(config(
        workspace.path(),
        Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>,
        &session_id,
    ))
    .await
    .expect("create agent");

    let first = agent
        .sender()
        .append_assistant_notification(AssistantNotification {
            delivery_id: "delivery-1".into(),
            text: "Found an update.".into(),
        })
        .expect("enqueue first notification")
        .wait()
        .await
        .expect("first notification receipt");
    assert!(!first.already_delivered);
    assert!(first.sequence >= 1);

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let event = agent.next_event().await.expect("notification event");
            if matches!(event.msg, EventMsg::AssistantMessage(_)) {
                break event;
            }
        }
    })
    .await
    .expect("event timeout");
    assert_eq!(event.submission_id.as_deref(), Some("delivery-1"));
    match event.msg {
        EventMsg::AssistantMessage(message) => {
            assert_eq!(message.content[0].text, "Found an update.");
        }
        other => panic!("expected AssistantMessage, got {other:?}"),
    }

    let duplicate = agent
        .sender()
        .append_assistant_notification(AssistantNotification {
            delivery_id: "delivery-1".into(),
            text: "Found an update.".into(),
        })
        .expect("enqueue duplicate notification")
        .wait()
        .await
        .expect("duplicate notification receipt");
    assert!(duplicate.already_delivered);
    assert_eq!(duplicate.sequence, first.sequence);

    let checkpoint = checkpoints
        .load(&session_id)
        .await
        .expect("load checkpoint")
        .expect("checkpoint exists");
    assert_eq!(checkpoint.context.len(), 1);
    assert_eq!(checkpoint.context[0]["role"], "assistant");
    assert_eq!(
        checkpoint.context[0]["content"][0]["text"],
        "Found an update."
    );

    let transcript = checkpoints
        .transcript_page(
            &session_id,
            TranscriptPageRequest {
                before_sequence: None,
                max_batches: 10,
            },
        )
        .await
        .expect("transcript page");
    assert_eq!(transcript.batches.len(), 1);
}

#[tokio::test]
async fn append_assistant_notification_defers_during_active_turn_and_preserves_order() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let session_id = SessionId::new("notif-deferred").expect("session id");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let model = Arc::new(BlockingModel {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        calls: AtomicUsize::new(0),
    });
    let mut agent = create_agent(config_with_model(
        workspace.path(),
        Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>,
        &session_id,
        "test",
        model,
    ))
    .await
    .expect("create agent");

    agent
        .sender()
        .submit(user_op("hello"))
        .expect("submit user op");
    drain_until_notified(&mut agent, &started).await;

    let pending = agent
        .sender()
        .append_assistant_notification(AssistantNotification {
            delivery_id: "delivery-deferred".into(),
            text: "Routine ping".into(),
        })
        .expect("enqueue deferred notification");
    let wait_task = tokio::spawn(async move { pending.wait().await });

    tokio::task::yield_now().await;
    assert!(
        !wait_task.is_finished(),
        "notification should defer until the active turn completes"
    );

    release.notify_one();
    let turn_events = collect_until_turn_end(&mut agent).await;
    assert!(
        turn_events
            .iter()
            .any(|event| matches!(event, EventMsg::TurnComplete(_)))
    );

    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), wait_task)
        .await
        .expect("wait task timeout")
        .expect("wait task join")
        .expect("deferred notification receipt");
    assert!(!receipt.already_delivered);

    let checkpoint = checkpoints
        .load(&session_id)
        .await
        .expect("load checkpoint")
        .expect("checkpoint");
    let texts: Vec<(String, String)> = checkpoint
        .context
        .iter()
        .filter_map(|item| {
            let role = item.get("role")?.as_str()?.to_owned();
            let text = item
                .get("content")?
                .as_array()?
                .first()?
                .get("text")?
                .as_str()?
                .to_owned();
            Some((role, text))
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            ("user".to_owned(), "hello".to_owned()),
            ("assistant".to_owned(), "done".to_owned()),
            ("assistant".to_owned(), "Routine ping".to_owned()),
        ]
    );
}

#[tokio::test]
async fn user_reply_sees_notification_in_context_and_advances_user_sequence() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let session_id = SessionId::new("notif-followup").expect("session id");
    let model = Arc::new(ScriptedModel::new([scripted_message("Got it.")]));
    let mut agent = create_agent(config_with_model(
        workspace.path(),
        Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>,
        &session_id,
        "test",
        Arc::clone(&model) as Arc<dyn Model>,
    ))
    .await
    .expect("create agent");

    assert_eq!(
        checkpoints
            .latest_user_message_sequence(&session_id)
            .await
            .expect("initial user sequence"),
        0
    );

    let first = agent
        .sender()
        .append_assistant_notification(AssistantNotification {
            delivery_id: "delivery-a".into(),
            text: "Check found a deadline.".into(),
        })
        .expect("enqueue first notification")
        .wait()
        .await
        .expect("first receipt");
    assert!(first.sequence >= 1);
    assert_eq!(
        checkpoints
            .latest_user_message_sequence(&session_id)
            .await
            .expect("sequence after assistant notification"),
        0,
        "assistant notifications must not advance latest_user_message_sequence"
    );

    agent
        .sender()
        .submit(user_op("What deadline?"))
        .expect("submit reply");
    let events = collect_until_turn_end(&mut agent).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EventMsg::TurnComplete(_)))
    );

    {
        let inputs = model.inputs.lock().expect("model inputs");
        assert_eq!(inputs.len(), 1);
        let rendered = serde_json::to_string(&inputs[0]).expect("serialize model input");
        drop(inputs);
        assert!(rendered.contains("Check found a deadline."));
        assert!(rendered.contains("What deadline?"));
    }

    let after_user = checkpoints
        .latest_user_message_sequence(&session_id)
        .await
        .expect("sequence after user message");
    assert!(after_user > first.sequence);

    let second = agent
        .sender()
        .append_assistant_notification(AssistantNotification {
            delivery_id: "delivery-b".into(),
            text: "Second ping".into(),
        })
        .expect("enqueue second notification")
        .wait()
        .await
        .expect("second receipt");
    assert!(second.sequence > after_user);
    assert_eq!(
        checkpoints
            .latest_user_message_sequence(&session_id)
            .await
            .expect("sequence after second notification"),
        after_user
    );

    let transcript = checkpoints
        .transcript_page(
            &session_id,
            TranscriptPageRequest {
                before_sequence: None,
                max_batches: 10,
            },
        )
        .await
        .expect("transcript");
    assert!(transcript.batches.len() >= 3);
}
