use super::*;
use crate::wire::WebhookReceiverConfig;
use mobius::SessionId;

fn fixture() -> (tempfile::TempDir, BotStorage) {
    let root = tempfile::tempdir().expect("root");
    let (storage, _) = BotStorage::open(&root.path().join("bots.sqlite3")).expect("storage");
    (root, storage)
}

#[test]
fn cursor_bookkeeping_does_not_wake_the_dispatcher() {
    use futures_util::FutureExt as _;
    let (_root, storage) = fixture();
    let notify = Arc::new(tokio::sync::Notify::new());
    let activity = Arc::new(crate::host::WorkActivity::new());
    storage.attach_telemetry_notify(&notify, &activity);
    storage
        .advance_source_cursor(&SessionId::new("chat").unwrap(), "bot", 7)
        .unwrap();
    assert!(notify.notified().now_or_never().is_none());
    storage.record_hook(&started("test")).unwrap();
    assert!(notify.notified().now_or_never().is_some());
}

fn source() -> HookSource {
    HookSource::Session {
        session_id: SessionId::new("session-a").unwrap(),
    }
}

fn event(id: &str, data: HookData) -> HookEvent {
    HookEvent {
        id: id.into(),
        source: source(),
        cause_id: None,
        ancestry: Vec::new(),
        bot_id: "bot-a".into(),
        occurred_at: 100,
        data,
    }
}

fn started(id: &str) -> HookEvent {
    event(
        id,
        HookData::SessionTurnStarted {
            session_id: SessionId::new("session-a").unwrap(),
            turn_id: id.into(),
        },
    )
}

fn report(id: &str, source: HookSource, kind: HookKind) -> BotSubscription {
    BotSubscription {
        bot_id: "bot-a".into(),
        binding: HookBinding {
            id: id.into(),
            on: event_selector(source, kind),
            action: BotAction::Report {
                instruction: "Tell me the outcome.".into(),
                session_id: None,
                delivery: None,
            },
        },
        enabled: true,
    }
}

#[test]
fn facts_and_actions_keep_insertion_order_and_durable_receipts() {
    let (root, storage) = fixture();
    storage
        .set_subscription(
            &report("report", source(), HookKind::SessionTurnStarted),
            0,
            100,
        )
        .expect("binding");
    for id in ["z-first", "a-second"] {
        assert!(storage.record_hook(&started(id)).expect("fact"));
    }
    assert_eq!(
        storage
            .unpublished_events(10)
            .expect("facts")
            .iter()
            .map(|event| &*event.id)
            .collect::<Vec<_>>(),
        ["z-first", "a-second"]
    );
    let pending = storage.pending_actions(100, 10).expect("actions");
    assert_eq!(
        pending
            .iter()
            .map(|action| &*action.event.id)
            .collect::<Vec<_>>(),
        ["z-first", "a-second"]
    );
    let ids = pending
        .iter()
        .map(|action| Arc::clone(&action.id))
        .collect::<Vec<_>>();
    storage.action_accepted(&ids[0]).expect("receipt");
    storage.event_published("z-first").expect("published");
    storage
        .action_failed(&ids[1], "offline", Some(105))
        .expect("retry");
    drop(storage);
    let (storage, _) = BotStorage::open(&root.path().join("bots.sqlite3")).expect("reopen");
    assert!(!storage.record_hook(&started("z-first")).expect("duplicate"));
    assert!(!storage.action_pending(&ids[0]).expect("accepted"));
    assert!(
        storage
            .pending_actions(104, 10)
            .expect("not due")
            .is_empty()
    );
    assert_eq!(storage.pending_actions(105, 10).expect("due")[0].id, ids[1]);
    assert_eq!(
        &*storage.unpublished_events(10).expect("unpublished")[0].id,
        "a-second"
    );
    let mut conflict = started("a-second");
    conflict.occurred_at += 1;
    assert!(storage.record_hook(&conflict).is_err());
}

#[test]
fn dispatch_skips_only_receivers_that_already_handled_an_ancestor() {
    let (_root, storage) = fixture();
    let bots = ["bot-a", "bot-b"];
    let subscribe = |bot: &str, id, source, kind| {
        let mut sub = report(id, source, kind);
        sub.bot_id = bot.into();
        storage.set_subscription(&sub, 0, 0).unwrap();
    };
    for bot in bots {
        subscribe(bot, "room:report", source(), HookKind::SessionTurnStarted);
    }
    storage.record_hook(&started("parent")).unwrap();
    let parent = storage.pending_actions(100, 10).unwrap();
    assert_eq!(parent.len(), 1);
    assert_eq!(&*parent[0].bot_id, "bot-a");
    // Existing databases retain these action IDs across gateway upgrades.
    assert_eq!(
        &*parent[0].id,
        "hook-action-c25d2af7372a500693650de689057b374185ff16d274618e4679e48e37edfbca"
    );
    storage.action_accepted(&parent[0].id).unwrap();
    let bot_source = || HookSource::Bot {
        bot_id: "bot-a".into(),
    };
    for bot in bots {
        subscribe(bot, "room:report", bot_source(), HookKind::CustomReceived);
    }
    subscribe(
        "bot-a:room",
        "report",
        bot_source(),
        HookKind::CustomReceived,
    );
    subscribe("bot-a", "other", bot_source(), HookKind::CustomReceived);
    let mut child = event(
        "child",
        HookData::CustomReceived {
            name: "custom".into(),
            data: serde_json::Value::Null,
        },
    );
    child.source = bot_source();
    child.ancestry = (1..MAX_HOOK_ANCESTRY - 1)
        .map(|i| i.to_string().into())
        .collect();
    child.ancestry.push("parent".into());
    storage.record_hook(&child).unwrap();
    child.id = "capped".into();
    child.ancestry.push("child".into());
    assert!(storage.record_hook(&child).unwrap());
    assert!(storage.hook_event("capped").unwrap().is_some());
    let actions = storage.pending_actions(100, 10).unwrap();
    assert_eq!(
        actions
            .iter()
            .map(|a| (&*a.event.id, &*a.bot_id))
            .collect::<Vec<_>>(),
        [
            ("child", "bot-a"),
            ("child", "bot-a:room"),
            ("child", "bot-b")
        ]
    );
    assert_eq!(
        &*actions[0].id,
        stable_id("hook-action", "child", "bot-a:other")
    );
}

#[test]
fn projection_atomically_advances_cursor_with_the_fact_and_matching_actions() {
    let (_root, storage) = fixture();
    storage
        .set_subscription(
            &report("report", source(), HookKind::SessionTurnStarted),
            5,
            0,
        )
        .expect("binding");
    let session_a = SessionId::new("session-a").unwrap();
    assert!(
        storage
            .project_session(&session_a, &started("before"), 5)
            .expect("fact before binding")
    );
    assert!(storage.pending_actions(100, 10).expect("before").is_empty());
    assert!(
        storage
            .project_session(&session_a, &started("after"), 6)
            .expect("after binding")
    );
    assert!(
        !storage
            .project_session(&session_a, &started("replay"), 6)
            .expect("cursor replay")
    );
    assert_eq!(storage.pending_actions(100, 10).expect("actions").len(), 1);
    let mut invalid = started("bad");
    invalid.ancestry = vec!["same".into(), "same".into()];
    assert!(storage.project_session(&session_a, &invalid, 7).is_err());
    assert_eq!(
        storage
            .source_cursor(&SessionId::new("session-a").unwrap())
            .expect("rolled back cursor"),
        (6, Some("bot-a".into()))
    );
    assert!(
        storage
            .hook_event("bad")
            .expect("rolled back fact")
            .is_none()
    );
    assert!(
        storage
            .advance_source_cursor(&SessionId::new("session-a").unwrap(), "bot-b", 7)
            .is_err()
    );
    storage
        .advance_source_cursor(&SessionId::new("session-a").unwrap(), "bot-a", 9)
        .expect("ignored records advance");
    storage
        .advance_source_cursor(&SessionId::new("session-a").unwrap(), "bot-a", 8)
        .expect("monotonic");
    assert_eq!(
        storage
            .source_cursor(&SessionId::new("session-a").unwrap())
            .expect("cursor"),
        (9, Some("bot-a".into()))
    );
}

#[test]
fn closing_session_retains_final_actions_and_replaying_closure_does_not_cancel_them() {
    let (_root, storage) = fixture();
    storage
        .set_subscription(&report("old", source(), HookKind::SessionTurnStarted), 0, 0)
        .expect("old");
    storage
        .set_subscription(
            &report("final", source(), HookKind::SessionOwnerChanged),
            0,
            0,
        )
        .expect("final");
    storage
        .project_session(&SessionId::new("session-a").unwrap(), &started("work"), 1)
        .expect("work");
    let old = storage
        .pending_actions(100, 10)
        .expect("old action")
        .remove(0);
    let closure = event(
        "owner-change",
        HookData::SessionOwnerChanged {
            session_id: SessionId::new("session-a").unwrap(),
            previous_bot_id: "bot-a".into(),
        },
    );
    storage
        .close_session_sources(std::slice::from_ref(&closure), "{}", &[], &[])
        .expect("close");
    assert!(!storage.action_pending(&old.id).expect("old cancelled"));
    let final_action = storage
        .pending_actions(100, 10)
        .expect("final action")
        .remove(0);
    assert_eq!(final_action.event.id, closure.id);
    assert!(
        storage
            .subscriptions("bot-a")
            .expect("removed bindings")
            .is_empty()
    );
    assert_eq!(
        storage
            .source_cursor(&SessionId::new("session-a").unwrap())
            .expect("removed cursor"),
        (0, None)
    );
    storage
        .advance_source_cursor(&SessionId::new("session-a").unwrap(), "bot-b", 2)
        .expect("new owner cursor");
    storage
        .close_session_sources(
            std::slice::from_ref(&closure),
            "{\"replayed\":true}",
            &[],
            &[],
        )
        .expect("replay");
    assert!(
        storage
            .action_pending(&final_action.id)
            .expect("final action survives replay")
    );
    assert_eq!(
        storage
            .source_cursor(&SessionId::new("session-a").unwrap())
            .expect("new cursor survives replay"),
        (2, Some("bot-b".into()))
    );
    assert_eq!(
        storage.load_catalog().expect("catalog").as_deref(),
        Some("{\"replayed\":true}")
    );
}

fn running() -> RoutineRun {
    RoutineRun {
        id: uuid::Uuid::new_v4().to_string().into(),
        routine_id: "routine-a".into(),
        bot_id: "bot-a".into(),
        started_at: 100,
        finished_at: None,
        status: RoutineRunStatus::Running,
        session_id: Some(SessionId::generate()),
        message: None,
        failure: None,
    }
}

#[test]
fn run_terminal_state_and_command_receipt_commit_with_hooks_or_roll_back_together() {
    let (_root, storage) = fixture();
    storage
        .set_subscription(
            &report(
                "result",
                HookSource::Routine {
                    routine_id: "routine-a".into(),
                },
                HookKind::RunFinished,
            ),
            0,
            0,
        )
        .expect("binding");
    let run = running();
    let cause = started("start-cause");
    storage
        .insert_run_with_cause(&run, "start-command", Some(&cause))
        .expect("reserve and receipt");
    assert_eq!(
        storage
            .command_run("start-command")
            .expect("receipt")
            .expect("run")
            .id,
        run.id
    );
    assert!(
        storage
            .pending_actions(100, 10)
            .expect("running is not reported")
            .is_empty()
    );
    storage.connection.lock().expect("connection").execute_batch("CREATE TRIGGER fail_terminal BEFORE INSERT ON hook_events WHEN NEW.id LIKE '%succeeded' BEGIN SELECT RAISE(ABORT, 'test atomic rollback'); END;").expect("failure seam");
    assert!(
        storage
            .finish_run(&run.id, RoutineRunStatus::Succeeded, 101, None, None)
            .is_err()
    );
    assert_eq!(
        storage.history(None).expect("history")[0].status,
        RoutineRunStatus::Running
    );
    storage
        .connection
        .lock()
        .expect("connection")
        .execute_batch("DROP TRIGGER fail_terminal;")
        .expect("restore");
    let stop = started("stop-cause");
    storage
        .request_run_stop(&run.id, "stop-command", Some(&stop))
        .expect("durable stop intent");
    storage
        .request_run_stop(&run.id, "stop-command", Some(&stop))
        .expect("stop retry");
    assert!(
        storage
            .run_cancel_requested(&run.id)
            .expect("cancel intent")
    );
    let finished = storage
        .finish_run(
            &run.id,
            RoutineRunStatus::Cancelled,
            102,
            Some("cancelled".into()),
            Some(mobius::FailureClass::RateLimited),
        )
        .expect("terminal");
    assert_eq!(
        storage.history(None).expect("history")[0].failure,
        Some(mobius::FailureClass::RateLimited),
        "the stored run keeps its provider failure class"
    );
    assert_eq!(
        storage
            .finish_run(
                &run.id,
                RoutineRunStatus::Cancelled,
                103,
                Some("cancelled".into()),
                Some(mobius::FailureClass::RateLimited),
            )
            .expect("idempotent terminal"),
        finished
    );
    assert!(
        storage
            .finish_run(&run.id, RoutineRunStatus::Failed, 104, None, None)
            .is_err()
    );
    let pending = storage.pending_actions(102, 10).expect("terminal report");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].event.cause_id.as_deref(), Some("stop-cause"));
    assert!(matches!(
        pending[0].event.data,
        HookData::RunFinished {
            status: RoutineRunStatus::Cancelled,
            ..
        }
    ));
}

#[test]
fn remote_watch_acceptance_is_scoped_and_survives_the_gateway_restart() {
    use crate::bots::watches::Receipt;
    let (root, storage) = fixture();
    let draft_id = storage
        .prepare_watch("bot-a", "build", "fixture-client", 100)
        .unwrap();
    let token = storage
        .configure_receiver(&draft_id, &WebhookReceiverConfig::default(), None, 100)
        .unwrap();
    let sample = serde_json::json!({"commit":"initial probe"});
    assert_eq!(
        storage
            .receive_watch(&draft_id, &token, Some("probe"), sample.clone(), 100)
            .unwrap(),
        Receipt::Accepted
    );
    assert!(storage.unpublished_events(10).unwrap().is_empty());
    assert!(storage.pending_actions(100, 10).unwrap().is_empty());
    let source = HookSource::Bot {
        bot_id: "bot-a".into(),
    };
    let selector = HookSelector::Event {
        source,
        kind: HookKind::CustomReceived,
        custom_name: Some("build".into()),
        routine_outcome: None,
        session_outcome: None,
    };
    storage
        .transaction(|tx| {
            for id in [&*draft_id, "watch-two"] {
                let binding = HookBinding {
                    id: id.into(),
                    on: selector.clone(),
                    action: BotAction::Routine {
                        command: RoutineCommand {
                            routine_id: id.into(),
                            action: crate::wire::RoutineAction::Start,
                        },
                    },
                };
                save_binding(tx, "bot-a", Some(id), &binding, true, 0, 1)?;
            }
            crate::bots::watches::activate_setup(tx, &draft_id, 101)
        })
        .unwrap();
    assert_eq!(
        storage
            .receive_watch(&draft_id, &token, Some("probe"), sample, 101)
            .unwrap(),
        Receipt::Duplicate
    );
    assert_eq!(
        storage
            .receive_watch(
                &draft_id,
                &token,
                Some("probe"),
                serde_json::Value::Null,
                101
            )
            .unwrap(),
        Receipt::Conflict
    );
    assert!(storage.unpublished_events(10).unwrap().is_empty());
    assert!(storage.pending_actions(101, 10).unwrap().is_empty());
    let value = serde_json::json!({"commit":"fixture"});
    let send = |store: &BotStorage, id, bearer, key, data, time| {
        store
            .receive_watch(id, bearer, Some(key), data, time)
            .unwrap()
    };
    assert_eq!(
        send(&storage, "watch-two", &token, "build-1", value.clone(), 100),
        Receipt::Unknown
    );
    assert_eq!(
        send(&storage, &draft_id, &token, "build-1", value.clone(), 100),
        Receipt::Accepted
    );
    drop(storage);
    let (storage, _) = BotStorage::open(&root.path().join("bots.sqlite3")).unwrap();
    assert_eq!(
        send(&storage, &draft_id, &token, "build-1", value, 200),
        Receipt::Duplicate
    );
    assert_eq!(
        send(
            &storage,
            &draft_id,
            &token,
            "build-1",
            serde_json::Value::Null,
            200
        ),
        Receipt::Conflict
    );
    assert_eq!(storage.pending_actions(200, 10).unwrap().len(), 1);
    // An unserved receiver can fill its queue, even after the rate window resets.
    for _ in 1..30 {
        assert_eq!(
            storage
                .receive_watch(&draft_id, &token, None, serde_json::Value::Null, 3800)
                .unwrap(),
            Receipt::Accepted
        );
    }
    assert_eq!(
        storage
            .receive_watch(&draft_id, &token, None, serde_json::Value::Null, 7600)
            .unwrap(),
        Receipt::Busy
    );
    let first = storage.pending_actions(7600, 1).unwrap().remove(0);
    storage.action_accepted(&first.id).unwrap();
    assert_eq!(
        storage
            .receive_watch(&draft_id, &token, None, serde_json::Value::Null, 7600)
            .unwrap(),
        Receipt::Accepted
    );
    let rotated = storage.connect_watch(&draft_id, None).unwrap();
    assert!(!storage.watch_credential_matches(&draft_id, &token).unwrap());
    assert!(
        storage
            .watch_credential_matches(&draft_id, &rotated)
            .unwrap()
    );
    storage.disconnect_watch(&draft_id).unwrap();
    assert!(
        !storage
            .watch_credential_matches(&draft_id, &rotated)
            .unwrap()
    );
}

#[test]
fn watch_probe_verifies_a_new_match_and_deleting_the_bot_revokes_its_setup() {
    let (_root, storage) = fixture();
    let id = storage
        .prepare_watch("bot", "build", "fixture-client", 100)
        .unwrap();
    let secret = storage
        .configure_receiver(&id, &WebhookReceiverConfig::default(), None, 100)
        .unwrap();
    storage
        .receive_watch(&id, &secret, Some("first"), serde_json::Value::Null, 101)
        .unwrap();
    assert_eq!(storage.test_watch_setup(&id, 101).unwrap(), Some(101));
    // A blocked matcher would have passed by comparing the earlier receipt to the same second.
    storage
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER block_sample BEFORE UPDATE OF received_at ON watch_setups
         WHEN NEW.received_at IS NOT NULL BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    assert!(storage.test_watch_setup(&id, 101).is_err());
    assert_eq!(storage.watch_setup_status(&id, 101).unwrap(), Some(101));
    storage
        .delete_runs_and_save_catalog("{}", None, Some("bot"), None, None)
        .unwrap();
    assert!(storage.watch_setup_status(&id, 101).is_err());
    assert_eq!(
        storage
            .receive_watch(&id, &secret, Some("first"), serde_json::Value::Null, 102)
            .unwrap(),
        crate::bots::watches::Receipt::Unknown
    );
    let remaining: i64 = storage
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM watch_setup_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn reconnecting_a_sender_managed_watch_retains_verification_and_filters() {
    use crate::wire::{ReceiverAuth, ReceiverField, ReceiverSecretSource, SignedContent};
    let (_root, storage) = fixture();
    let id = storage
        .prepare_watch("bot-a", "mail", "client", 100)
        .unwrap();
    let config = WebhookReceiverConfig {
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
        events: vec!["message.received".into()],
        ..Default::default()
    };
    storage
        .configure_receiver(&id, &config, Some("whsec_dGVzdC1zZWNyZXQ=".into()), 100)
        .unwrap();
    let binding = HookBinding {
        id: Arc::clone(&id),
        on: HookSelector::Event {
            source: HookSource::Bot {
                bot_id: "bot-a".into(),
            },
            kind: HookKind::CustomReceived,
            custom_name: Some("mail".into()),
            routine_outcome: None,
            session_outcome: None,
        },
        action: BotAction::Routine {
            command: RoutineCommand {
                routine_id: Arc::clone(&id),
                action: crate::wire::RoutineAction::Start,
            },
        },
    };
    storage
        .transaction(|tx| {
            save_binding(tx, "bot-a", Some(&id), &binding, true, 0, 1)?;
            crate::bots::watches::activate_setup(tx, &id, 101)
        })
        .unwrap();
    storage.disconnect_watch(&id).unwrap();
    storage.local_receiver(&id, "bot-a", "mail", 102).unwrap();
    assert!(
        storage.receiver(&id, 102).unwrap().is_none(),
        "local emit must leave remote delivery revoked"
    );
    assert_eq!(
        storage.watch_history(&id).unwrap().secret_source,
        ReceiverSecretSource::Provided
    );
    assert!(
        storage.connect_watch(&id, None).is_err(),
        "only the sender may issue this secret"
    );
    assert!(
        storage.connect_watch(&id, Some("invalid!".into())).is_err(),
        "invalid replacement must leave the receiver disconnected"
    );
    let replacement = storage
        .connect_watch(&id, Some("whsec_YmFja3Vw".into()))
        .unwrap();
    let active = storage.receiver(&id, 103).unwrap().unwrap();
    assert_eq!(active.config, config);
    assert_eq!(active.signing_key.as_deref(), Some(replacement.as_str()));
    // Changing the accepted events keeps the credential and shows in the watch's status.
    assert!(storage.set_watch_events(&id, vec![String::new()]).is_err());
    storage
        .set_watch_events(&id, vec!["message.received".into()])
        .unwrap();
    assert_eq!(
        storage.watch_history(&id).unwrap().events,
        ["message.received"]
    );
    let changed = storage.receiver(&id, 104).unwrap().unwrap();
    assert_eq!(changed.signing_key.as_deref(), Some(replacement.as_str()));
    assert_ne!(changed.revision, active.revision);
}
