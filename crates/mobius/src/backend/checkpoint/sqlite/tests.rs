//! SQLite checkpoint storage tests.

use crate::SessionId;
use std::sync::mpsc;

use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;
use crate::backend::checkpoint::ExecutionOutcome;
use crate::protocol::EventMsg;
use crate::protocol::ModelStepOutcome;

fn session(value: &str) -> SessionId {
    SessionId::new(value).unwrap()
}

fn checkpoint(session_id: &str) -> Checkpoint {
    Checkpoint::for_test_owner(session_id, "test-bot")
}

#[tokio::test]
async fn approval_candidates_only_read_session_headers() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("approval.sqlite3");
    let store = SqliteCheckpoint::new(&path).unwrap();
    for id in ["idle", "waiting"] {
        store.save(checkpoint(id), vec![], None).await.unwrap();
    }
    // A full checkpoint load would fail on this deliberately missing context.
    Connection::open(path)
        .unwrap()
        .execute_batch(
            "UPDATE sessions SET context_count = 1;
         UPDATE sessions SET latest_checkpoint_json =
            json_set(latest_checkpoint_json, '$.pending_approval', json('{}'))
            WHERE session_id = 'waiting';",
        )
        .unwrap();
    let waiting = store.pending_approval_sessions().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].session_id, session("waiting"));
}

#[tokio::test]
async fn a_session_keeps_the_kind_it_was_created_with() {
    use crate::backend::checkpoint::SessionKind;

    let directory = tempfile::tempdir().expect("directory");
    let store = SqliteCheckpoint::new(directory.path().join("kind.sqlite3")).expect("store");
    for (id, kind) in [("plain", SessionKind::Chat), ("check", SessionKind::Check)] {
        let mut state = checkpoint(id);
        state.kind = kind;
        store.save(state, Vec::new(), None).await.expect("save");
        let id = session(id);
        assert_eq!(
            store.load(&id).await.expect("load").expect("saved").kind,
            kind
        );
        let summary = store.session_summary(&id).await.expect("summary");
        assert_eq!(summary.expect("saved").kind, kind);
    }
}

#[tokio::test]
async fn admission_receipts_commit_with_queue_and_survive_consumption() {
    use crate::backend::checkpoint::{QueuedMessage, QueuedMessageBoundary};
    use crate::protocol::{MessageAuthor, MessageDelivery, MessageEvent};

    let session_id = session("session");
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("receipts.sqlite3");
    let store = SqliteCheckpoint::new(&path).expect("store");
    let mut state = checkpoint("session");
    store
        .save(state.clone(), Vec::new(), None)
        .await
        .expect("seed");
    state.pending_messages.push(
        QueuedMessage::new(
            "messages",
            "input",
            QueuedMessageBoundary::Turn,
            MessageEvent {
                author: MessageAuthor::User,
                delivery: MessageDelivery::Turn,
                text: "hello".into(),
                attachments: Vec::new(),
                reply: None,
                message_target: None,
            },
        )
        .expect("message"),
    );
    assert!(store.save(state.clone(), Vec::new(), None).await.is_err());
    assert!(
        !store
            .message_accepted(&session_id, "input")
            .await
            .expect("absent receipt")
    );
    state.sequence += 1;
    store
        .save(state.clone(), Vec::new(), None)
        .await
        .expect("admit");
    state.sequence += 1;
    let message = state.pending_messages.pop().expect("queued message");
    store
        .save(state.clone(), Vec::new(), None)
        .await
        .expect("consume");
    assert!(
        store
            .message_accepted(&session_id, "input")
            .await
            .expect("durable receipt")
    );
    assert!(
        !store
            .message_accepted(&session("other"), "input")
            .await
            .expect("session scope")
    );
    store
        .delete_sessions(&[session_id.share()])
        .await
        .expect("delete");
    assert!(
        !store
            .message_accepted(&session_id, "input")
            .await
            .expect("deleted receipt")
    );

    // A warm save skips known receipts only while no other connection has committed.
    state.pending_messages.push(message);
    state.context = Arc::new(vec![Arc::new(json!({"role": "user", "content": "hello"}))]);
    state.sequence = 1;
    store
        .save(state.clone(), Vec::new(), None)
        .await
        .expect("readmit");
    SqliteCheckpoint::new(&path)
        .expect("second connection")
        .delete_sessions(&[session_id.share()])
        .await
        .expect("delete elsewhere");
    store
        .save(state.clone(), Vec::new(), None)
        .await
        .expect("recreate");
    assert!(
        store
            .message_accepted(&session_id, "input")
            .await
            .expect("receipt after another connection deleted it")
    );
}

fn execution(session_id: &str, turn: u64) -> ExecutionRecord {
    let started_at_ms = i64::try_from(turn * 100).expect("execution start");
    ExecutionRecord {
        session_id: session(session_id),
        submission_id: format!("submission-{turn}").into(),
        author: crate::protocol::MessageAuthor::User.into(),
        turn_id: format!("turn-{turn}").into(),
        started_at_ms,
        finished_at_ms: started_at_ms + 25,
        elapsed_ms: 25,
        outcome: ExecutionOutcome::Completed,
        end_reason: None,
        model_calls: 1,
        tool_calls: turn,
        failed_tool_calls: 0,
        usage: crate::protocol::TokenUsage {
            total_tokens: 1,
            ..crate::protocol::TokenUsage::default()
        },
    }
}

mod context;
mod event_journal;
mod journals;
mod model_steps;
mod sessions;
mod strict;
