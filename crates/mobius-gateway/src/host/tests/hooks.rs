use super::bots::gateway_with_bot;
use super::*;
use crate::wire::{
    BotAction, BotSubscription, HookBinding, HookData, HookEvent, HookKind, HookSource,
};
use mobius::SessionId;
use mobius::backend::checkpoint::SessionKind;
use mobius::backend::model::{Model, ModelEventSink, ModelOutput, ModelRequest, ModelRouter};
use mobius::protocol::{ActiveMessageDelivery, MessageSource, ToolDiscoveryMode};

fn completed_answer() -> mobius::Result<ModelOutput> {
    ModelOutput::from_output(vec![fixture_answer()], true, TokenUsage::default())
}

#[derive(Default)]
pub(super) struct CaptureModel {
    pub(super) entered: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    calls: AtomicU64,
    tools: StdMutex<Vec<Vec<String>>>,
}
impl Model for CaptureModel {
    fn supports_image_input(&self) -> bool {
        true
    }
    fn supports_tool_image_input(&self) -> bool {
        true
    }
    fn tool_discovery(&self) -> ToolDiscoveryMode {
        ToolDiscoveryMode::Native
    }
    fn respond<'a>(
        &'a self,
        request: ModelRequest<'a>,
        _: ModelEventSink,
    ) -> mobius::BoxFuture<'a, mobius::Result<ModelOutput>> {
        self.tools.lock().unwrap().push(
            request
                .tools
                .iter()
                .chain(request.deferred_tools)
                .map(|tool| tool.name.clone())
                .collect(),
        );
        let first = self.calls.fetch_add(1, Ordering::Relaxed) == 0;
        Box::pin(async move {
            if first {
                self.entered.notify_one();
                self.release.notified().await;
            }
            completed_answer()
        })
    }
}

pub(super) async fn install_model(
    gateway: &GatewayHost,
    bot: &crate::wire::BotRecord,
    model: Arc<impl Model + 'static>,
) {
    let state = gateway.state.lock().await;
    let config = state.config.lock().unwrap().clone();
    let composition = bot.config.config.mobius().unwrap();
    let selection = &composition.provider;
    state
        .credentials
        .set(
            &selection.instance,
            &selection.provider,
            "test-token",
            selection.base_url.as_ref(),
            None,
        )
        .unwrap();
    let mut prepared = crate::harness::mobius::assembly::prepare_bot(
        &config,
        crate::bots::RuntimeBot {
            record: Arc::new(bot.clone()),
            composition: Arc::clone(composition),
            settings: Arc::new(crate::config::validate_mobius_settings(composition).unwrap()),
        },
        &state.store,
        &state.credentials,
        Arc::clone(&state.connector_credentials),
        Arc::clone(&state.session_files),
        0,
        Arc::clone(gateway.remote_desktop.configuration()),
    )
    .await
    .unwrap();
    let credentialed = crate::harness::mobius::provider_catalog::CredentialedInstances::resolve(
        &config.configured_providers,
        &state.store,
        &state.credentials,
    )
    .unwrap();
    let route = crate::harness::mobius::provider_catalog::configured_model_providers(
        &config,
        &credentialed,
    )
    .unwrap()
    .into_keys()
    .next()
    .unwrap();
    prepared.test_models(Arc::new(ModelRouter::new(route, model)));
    let bots = Arc::clone(&state.bots);
    drop(state);
    bots.prepared.replace(prepared).await;
}

fn user_submission(id: &str, text: &str) -> Submission {
    Submission {
        id: id.into(),
        op: test_user_message(text, None),
    }
}

async fn direct_mode_bot(
    gateway: &GatewayHost,
    bot: &crate::wire::BotRecord,
) -> crate::wire::BotRecord {
    let mut config = (**bot.config.config.mobius().unwrap()).clone();
    config.middleware.set_setting("tools", "mode", None);
    (*gateway
        .update_bot(
            &bot.id,
            bot.config.revision,
            crate::bots::BotIdentity {
                name: &bot.name,
                description: &bot.description,
                tint: bot.tint,
                shape: bot.shape,
            },
            crate::wire::HarnessConfig::Mobius(Arc::new(config)),
        )
        .await
        .unwrap())
    .clone()
}

#[tokio::test]
async fn project_free_chats_expose_reads_without_coding_mutations() {
    let (_root, gateway, bot) = gateway_with_bot().await;
    let bot = direct_mode_bot(&gateway, &bot).await;
    let model = Arc::new(CaptureModel::default());
    model.release.notify_one();
    install_model(&gateway, &bot, Arc::clone(&model)).await;
    let main = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .unwrap();
    let ordinary = gateway
        .create_session_with_id(
            None,
            &bot.id,
            SessionId::generate(),
            SessionKind::Chat,
            "test",
        )
        .await
        .unwrap();
    let chats = [(main, true), (ordinary, false)];
    for (chat, persistent) in chats {
        assert!(chat.ready().await.unwrap().workspace.is_none());
        chat.submit(user_submission("read", "Read the computer-control guide"))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), chat.wait_idle())
            .await
            .unwrap();
        let tools = model.tools.lock().unwrap().last().unwrap().clone();
        assert!(tools.iter().any(|tool| tool == "read_file"));
        assert_eq!(
            tools.iter().any(|tool| tool == "schedule_routine"),
            persistent
        );
        for mutation in ["apply_patch", "bash", "manage_command"] {
            assert!(!tools.iter().any(|tool| tool == mutation));
        }
    }
    gateway.shutdown().await;
}

fn subscription(bot_id: &str, session_id: &SessionId, kind: HookKind, id: &str) -> BotSubscription {
    BotSubscription {
        bot_id: bot_id.into(),
        enabled: true,
        binding: HookBinding {
            id: id.into(),
            on: crate::bots::event_selector(
                HookSource::Session {
                    session_id: session_id.share(),
                },
                kind,
            ),
            action: BotAction::Report {
                instruction: "Tell the user what happened.".into(),
                session_id: None,
                delivery: None,
            },
        },
    }
}

async fn idle_compaction_gateway() -> (tempfile::TempDir, GatewayHost, crate::wire::BotRecord) {
    let (root, gateway, original) = gateway_with_bot().await;
    let mut composition = (**original.config.config.mobius().unwrap()).clone();
    for (setting, value) in [("idle_min_tokens", 1), ("idle_minutes", 1)] {
        composition.middleware.set_setting(
            "compaction",
            setting,
            Some(mobius::protocol::FrontendSettingValue::Integer(value)),
        );
    }
    let bot = gateway
        .state
        .lock()
        .await
        .bots
        .create_bot("Idle test", "Tests idle compaction.", composition.into())
        .unwrap();
    (root, gateway, bot)
}

#[tokio::test]
async fn idle_compaction_keeps_the_last_answer_and_emits_no_turn_hooks() {
    let (root, gateway, bot) = idle_compaction_gateway().await;
    let model = Arc::new(CaptureModel::default());
    model.release.notify_one();
    install_model(&gateway, &bot, Arc::clone(&model)).await;
    let workspace = test_workspace(&root);
    let host = gateway.create_session(&workspace, &bot.id).await.unwrap();
    let mut journal = host.subscribe();
    host.submit(user_submission("user", "Say done"))
        .await
        .unwrap();
    host.wait_idle().await;
    let previous = gateway
        .ready()
        .await
        .unwrap()
        .sessions
        .into_iter()
        .find(|session| session.session_id == *host.session_id())
        .unwrap()
        .activity;
    assert_eq!(previous.message.as_deref(), Some("Done."));
    gateway.dispatch_bot_events(false).await.unwrap();
    let mut hooks = gateway.subscribe();
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::time::resume();
    // This model does not write handoff notes, so maintenance fails after its provider call.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let frame = journal.recv().await.unwrap();
            if matches!(&frame.message, ServerMessage::AgentEvent { record, .. }
                if matches!(&record.event.msg, EventMsg::TurnAborted(turn) if turn.idle))
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    host.wait_idle().await;
    let current = gateway
        .ready()
        .await
        .unwrap()
        .sessions
        .into_iter()
        .find(|session| session.session_id == *host.session_id())
        .unwrap()
        .activity;
    assert_eq!(
        current, previous,
        "maintenance preserves the completed user turn"
    );
    assert!(model.calls.load(Ordering::Relaxed) > 1);
    gateway.dispatch_bot_events(false).await.unwrap();
    while let Ok(frame) = hooks.try_recv() {
        assert!(
            !matches!(&frame.message(), ServerMessage::HookEvent { event }
            if matches!(&event.data, HookData::SessionTurnStarted { .. } | HookData::SessionTurnFinished { .. }))
        );
    }
    gateway.shutdown().await;
}

#[tokio::test]
async fn a_steered_idle_turn_publishes_normal_activity_and_hooks_without_an_extra_reservation() {
    #[derive(Default)]
    struct PausedCompactor {
        compacting: tokio::sync::Notify,
        release_compaction: tokio::sync::Notify,
        answering: tokio::sync::Notify,
        release_answer: tokio::sync::Notify,
        answers: AtomicU64,
    }
    impl Model for PausedCompactor {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> mobius::BoxFuture<'a, mobius::Result<ModelOutput>> {
            Box::pin(async move {
                if request.tools.len() == 1 && request.tools[0].name == "write_handoff" {
                    self.compacting.notify_one();
                    self.release_compaction.notified().await;
                    return ModelOutput::from_output(
                        vec![
                            serde_json::json!({"type":"function_call","call_id":"handoff","name":"write_handoff",
                            "arguments":r#"{"notes":"Keep the task and latest request."}"#}),
                        ],
                        false,
                        TokenUsage::default(),
                    );
                }
                if request.tools.iter().any(|tool| tool.name == "patch_memory") {
                    return ModelOutput::from_output(Vec::new(), true, TokenUsage::default());
                }
                if self.answers.fetch_add(1, Ordering::Relaxed) > 0 {
                    self.answering.notify_one();
                    self.release_answer.notified().await;
                }
                completed_answer()
            })
        }
    }

    let (root, gateway, bot) = idle_compaction_gateway().await;
    let model = Arc::new(PausedCompactor::default());
    install_model(&gateway, &bot, Arc::clone(&model)).await;
    let workspace = test_workspace(&root);
    let host = gateway.create_session(&workspace, &bot.id).await.unwrap();
    let mut journal = host.subscribe();
    host.submit(user_submission("initial", "Say done"))
        .await
        .unwrap();
    host.wait_idle().await;
    gateway.dispatch_bot_events(false).await.unwrap();
    let mut catalog = gateway.subscribe();
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::time::resume();
    let idle_turn = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let frame = journal.recv().await.unwrap();
            if let ServerMessage::AgentEvent { record, .. } = &frame.message
                && let EventMsg::TurnStarted(turn) = &record.event.msg
                && turn.idle
            {
                break Arc::clone(&turn.turn_id);
            }
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        model.compacting.notified(),
    )
    .await
    .unwrap();
    host.submit(Submission {
        id: "steer".into(),
        op: Op::Message {
            message: MessageSubmission {
                author: MessageAuthor::User,
                text: "Say done again".into(),
                attachments: Vec::new(),
                reply: None,
                requested_delivery: Some(ActiveMessageDelivery::Steer),
                target_turn_id: Some(idle_turn.to_string()),
            },
        },
    })
    .await
    .unwrap();
    model.release_compaction.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        model.answering.notified(),
    )
    .await
    .unwrap();
    let running = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let ServerMessage::Sessions { sessions, .. } =
                catalog.recv().await.unwrap().message()
                && let Some(activity) = sessions
                    .into_iter()
                    .find(|session| session.session_id == *host.session_id())
                    .map(|session| session.activity)
                && activity.state == crate::wire::SessionActivityState::Running
            {
                break activity;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(running.turn_id.as_ref(), Some(&idle_turn));
    assert!(!host.runtime_is_idle().await.unwrap());
    assert!(!host.stop_if_idle().await);
    model.release_answer.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), host.wait_idle())
        .await
        .unwrap();
    gateway.dispatch_bot_events(false).await.unwrap();
    let mut hooks = Vec::new();
    while let Ok(frame) = catalog.try_recv() {
        if let ServerMessage::HookEvent { event } = frame.message() {
            match &event.data {
                HookData::SessionTurnStarted { turn_id, .. } if turn_id == &idle_turn => {
                    hooks.push("started");
                }
                HookData::SessionTurnFinished {
                    turn_id, silent, ..
                } if turn_id == &idle_turn => {
                    assert!(!silent, "a visible chat's turn end may notify");
                    hooks.push("finished");
                }
                _ => {}
            }
        }
    }
    assert_eq!(hooks, ["started", "finished"]);
    assert_eq!(model.answers.load(Ordering::Relaxed), 2);
    gateway.shutdown().await;
}

#[tokio::test]
async fn canonical_chat_queues_sources_and_deduplicates_delivery_after_ack_gap() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let bot = direct_mode_bot(&gateway, &bot).await;
    let model = Arc::new(CaptureModel::default());
    install_model(&gateway, &bot, Arc::clone(&model)).await;
    let (left, right) = tokio::join!(
        gateway.open_session(&bot.conversation_session_id),
        gateway.open_session(&bot.conversation_session_id)
    );
    let main = left.unwrap();
    assert!(Arc::ptr_eq(&main.inner, &right.unwrap().inner));
    assert!(main.ready().await.unwrap().workspace.is_none());
    main.submit(user_submission("user", "Inspect my work"))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), model.entered.notified())
        .await
        .unwrap();
    let source = MessageAuthor::Source {
        message_id: "peer".into(),
        source: MessageSource::Session {
            session_id: SessionId::new("owned-session").unwrap(),
        },
        cause_id: Some("original-hook".into()),
        ancestry: vec!["original-hook".into()],
        handle: "other chat".into(),
        symbol: None,
    };
    main.deliver_source(
        Submission::message(MessageSubmission {
            author: source.clone(),
            text: "Status report".into(),
            attachments: Vec::new(),
            reply: None,
            requested_delivery: Some(ActiveMessageDelivery::Steer),
            target_turn_id: None,
        }),
        Arc::clone(&bot.id),
    )
    .await
    .unwrap();
    let checkpoints = Arc::clone(&gateway.state.lock().await.checkpoints);
    let checkpoint = checkpoints.load(main.session_id()).await.unwrap().unwrap();
    assert_eq!(
        *checkpoint.active_execution.unwrap().author,
        MessageAuthor::User
    );
    assert_eq!(checkpoint.pending_messages.len(), 1);
    let queued = serde_json::to_value(&checkpoint.pending_messages[0]).unwrap();
    assert_eq!(queued["boundary"]["type"], "queue");
    assert_eq!(queued["author"], serde_json::to_value(&source).unwrap());
    model.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), main.wait_idle())
        .await
        .unwrap();

    gateway
        .set_bot_subscription(BotSubscription {
            bot_id: Arc::clone(&bot.id),
            enabled: true,
            binding: HookBinding {
                id: "custom-report".into(),
                on: crate::bots::event_selector(
                    HookSource::Bot {
                        bot_id: Arc::clone(&bot.id),
                    },
                    HookKind::CustomReceived,
                ),
                action: BotAction::Report {
                    instruction: "Summarize this evidence.".into(),
                    session_id: None,
                    delivery: None,
                },
            },
        })
        .await
        .unwrap();
    let event = gateway
        .emit_bot_hook(
            &bot.id,
            "outage",
            serde_json::json!({"Server_ID": "alpha"}),
            "custom-input",
        )
        .await
        .unwrap();
    let bots = Arc::clone(&gateway.state.lock().await.bots);
    let pending = bots
        .storage
        .pending_actions(Utc::now().timestamp(), 10)
        .unwrap()
        .remove(0);
    gateway.execute_hook_action(&pending).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), main.wait_idle())
        .await
        .unwrap();
    // Simulate a crash after Core admission but before the outbox acknowledgement.
    gateway.execute_hook_action(&pending).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), main.wait_idle())
        .await
        .unwrap();
    assert_eq!(model.calls.load(Ordering::Relaxed), 3);
    assert!(
        checkpoints
            .message_accepted(main.session_id(), &pending.id)
            .await
            .unwrap()
    );
    gateway.dispatch_bot_events(false).await.unwrap();
    assert!(!bots.storage.action_pending(&pending.id).unwrap());
    let history =
        mobius::backend::checkpoint::event_turn_page(checkpoints.as_ref(), main.session_id(), None)
            .await
            .unwrap()
            .into_chronological();
    let report_count = history.iter().filter(|record| matches!(&record.event.msg, EventMsg::Message(message) if matches!(&message.author, MessageAuthor::Source { message_id, .. } if **message_id == *pending.id))).count();
    assert_eq!(report_count, 1);
    let executions = checkpoints
        .execution_page(
            main.session_id(),
            mobius::backend::checkpoint::ExecutionPageRequest {
                before_sequence: None,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert!(executions.executions.iter().any(|execution| matches!(&*execution.author, MessageAuthor::Source { cause_id: Some(cause), ancestry, .. } if cause == &event.id && ancestry.as_slice() == std::slice::from_ref(&event.id))));
    for record in &history {
        if let EventMsg::TurnComplete(turn) = &record.event.msg {
            let hook = bots
                .storage
                .hook_event(&format!(
                    "session-{}-{}",
                    main.session_id(),
                    record.sequence
                ))
                .unwrap()
                .unwrap();
            if executions
                .executions
                .iter()
                .any(|execution| *execution.turn_id == *turn.turn_id && *execution.author == source)
            {
                assert_eq!(hook.cause_id.as_deref(), Some("peer"));
                assert_eq!(hook.ancestry, ["original-hook".into(), "peer".into()]);
            }
        }
    }
    assert!(
        model.tools.lock().unwrap()[0]
            .iter()
            .any(|tool| tool == "schedule_routine")
    );
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let ordinary = gateway.create_session(&workspace, &bot.id).await.unwrap();
    ordinary
        .submit(user_submission("ordinary", "Hello"))
        .await
        .unwrap();
    ordinary.wait_idle().await;
    assert!(
        !model
            .tools
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .iter()
            .any(|tool| tool == "schedule_routine")
    );
    assert_eq!(
        gateway
            .delete_sessions(
                &[main.session_id().share()],
                mobius::backend::session_files::SessionFileSelection::All
            )
            .await
            .unwrap_err()
            .code,
        "persistent_chat"
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn steering_a_report_to_a_busy_project_chat_preserves_the_human_turn_boundary() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let model = Arc::new(CaptureModel::default());
    install_model(&gateway, &bot, Arc::clone(&model)).await;
    let chat = gateway
        .create_session(&test_workspace(&root), &bot.id)
        .await
        .unwrap();
    gateway
        .set_bot_subscription(BotSubscription {
            bot_id: Arc::clone(&bot.id),
            enabled: true,
            binding: HookBinding {
                id: "project-report".into(),
                on: crate::bots::event_selector(
                    HookSource::Bot {
                        bot_id: Arc::clone(&bot.id),
                    },
                    HookKind::CustomReceived,
                ),
                action: BotAction::Report {
                    instruction: "Summarize the build.".into(),
                    session_id: Some(chat.session_id().share()),
                    delivery: Some(ActiveMessageDelivery::Steer),
                },
            },
        })
        .await
        .unwrap();
    chat.submit(user_submission("owner", "Continue my work."))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), model.entered.notified())
        .await
        .unwrap();
    gateway
        .emit_bot_hook(
            &bot.id,
            "build",
            serde_json::json!({"result":"ok"}),
            "build-1",
        )
        .await
        .unwrap();
    let (bots, checkpoints) = {
        let state = gateway.state.lock().await;
        (Arc::clone(&state.bots), Arc::clone(&state.checkpoints))
    };
    let pending = bots
        .storage
        .pending_actions(Utc::now().timestamp(), 10)
        .unwrap()
        .remove(0);
    assert!(matches!(
        pending.action,
        BotAction::Report {
            delivery: Some(ActiveMessageDelivery::Steer),
            ..
        }
    ));
    gateway.execute_hook_action(&pending).await.unwrap();
    let checkpoint = checkpoints.load(chat.session_id()).await.unwrap().unwrap();
    assert_eq!(
        *checkpoint.active_execution.unwrap().author,
        MessageAuthor::User
    );
    let [queued] = checkpoint.pending_messages.as_slice() else {
        panic!("expected one queued report")
    };
    let queued = serde_json::to_value(queued).unwrap();
    assert_eq!(queued["boundary"]["type"], "queue");
    assert_eq!(queued["author"]["source"]["source_id"], "hook");
    model.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), chat.wait_idle())
        .await
        .unwrap();
    assert_eq!(model.calls.load(Ordering::Relaxed), 2);
    gateway.shutdown().await;
}

#[tokio::test]
async fn session_closure_keeps_final_fact_and_revokes_old_source_authorization() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let source = gateway.create_session(&workspace, &bot.id).await.unwrap();
    gateway.dispatch_bot_events(false).await.unwrap();
    gateway
        .set_bot_subscription(subscription(
            &bot.id,
            source.session_id(),
            HookKind::SessionOwnerChanged,
            "owner-change",
        ))
        .await
        .unwrap();
    let target = {
        let state = gateway.state.lock().await;
        state
            .bots
            .create_bot(
                "New owner",
                "Own this chat.",
                bot.config.config.clone().into(),
            )
            .unwrap()
    };
    gateway
        .reassign_session(source.session_id(), &target.id)
        .await
        .unwrap();
    let bots = Arc::clone(&gateway.state.lock().await.bots);
    let pending = bots
        .storage
        .pending_actions(Utc::now().timestamp(), 10)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert!(
        matches!(&pending[0].event.data, HookData::SessionOwnerChanged { previous_bot_id, .. } if previous_bot_id == &bot.id)
    );
    assert!(bots.subscriptions(&bot.id).unwrap().is_empty());
    // Exact replay keeps the captured final action, even after subscriptions are removed.
    bots.close_session_sources(std::slice::from_ref(&pending[0].event))
        .unwrap();
    assert!(bots.storage.action_pending(&pending[0].id).unwrap());
    gateway
        .set_bot_subscription(subscription(
            &target.id,
            source.session_id(),
            HookKind::SessionDeleted,
            "deleted",
        ))
        .await
        .unwrap();
    gateway
        .delete_sessions(
            &[source.session_id().share()],
            mobius::backend::session_files::SessionFileSelection::All,
        )
        .await
        .unwrap();
    assert!(
        bots.storage
            .pending_actions(Utc::now().timestamp(), 10)
            .unwrap()
            .iter()
            .any(
                |action| matches!(action.event.data, HookData::SessionDeleted { .. })
                    && action.bot_id == target.id
            )
    );
    assert!(bots.subscriptions(&target.id).unwrap().is_empty());
    gateway.shutdown().await;
}

#[tokio::test]
async fn deletion_hook_recovers_after_checkpoint_commit_before_bot_commit() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let source = gateway.create_session(&workspace, &bot.id).await.unwrap();
    gateway
        .set_bot_subscription(subscription(
            &bot.id,
            source.session_id(),
            HookKind::SessionDeleted,
            "deleted",
        ))
        .await
        .unwrap();
    let event = HookEvent {
        id: "committed-deletion".into(),
        bot_id: Arc::clone(&bot.id),
        source: HookSource::Session {
            session_id: source.session_id().share(),
        },
        data: HookData::SessionDeleted {
            session_id: source.session_id().share(),
        },
        occurred_at: Utc::now().timestamp(),
        cause_id: None,
        ancestry: Vec::new(),
    };
    assert!(source.stop_if_idle().await);
    let state = gateway.state.lock().await;
    state
        .checkpoints
        .save_state(
            "gateway",
            "session_hook_closures",
            &serde_json::json!([event]),
        )
        .await
        .unwrap();
    state
        .checkpoints
        .delete_sessions(&[source.session_id().share()])
        .await
        .unwrap();
    super::super::deletion::recover_session_hook_closures(&state)
        .await
        .unwrap();
    super::super::deletion::recover_session_hook_closures(&state)
        .await
        .unwrap();
    assert_eq!(
        state
            .bots
            .storage
            .pending_actions(Utc::now().timestamp(), 10)
            .unwrap()
            .len(),
        1
    );
    assert!(state.bots.subscriptions(&bot.id).unwrap().is_empty());
    drop(state);
    gateway.shutdown().await;
}

#[tokio::test]
async fn hot_dispatch_skips_clean_sessions_and_reconciliation_drains_full_pages() {
    let (_root, gateway, bot) = gateway_with_bot().await;
    let db = Arc::clone(&gateway.state.lock().await.checkpoints);
    let id = SessionId::new("missed").unwrap();
    let mut checkpoint = Checkpoint::empty(id.share());
    Arc::make_mut(&mut checkpoint.session_context).owner_id = bot.id;
    db.save(checkpoint, vec![], None).await.unwrap();
    for time in 0..101 {
        let event = Event {
            submission_id: None,
            msg: EventMsg::Warning(mobius::protocol::WarningEvent {
                message: "notice".into(),
            }),
        };
        assert!(!crate::host::bot_events::projects_to_bot(&event.msg));
        db.append_event(&id, time, event).await.unwrap();
    }
    let cursor = || gateway.bots.storage.source_cursor(&id).unwrap().0;
    gateway.dispatch_bot_events(false).await.unwrap();
    assert_eq!(cursor(), 0);
    gateway.dispatch_bot_events(true).await.unwrap();
    assert_eq!(cursor(), 100);
    gateway.dispatch_bot_events(false).await.unwrap();
    assert_eq!(cursor(), 101);
    gateway.shutdown().await;
}

#[tokio::test]
async fn projection_error_requeues_remaining_dirty_sessions_for_the_next_hot_pass() {
    let (_root, gateway, bot) = gateway_with_bot().await;
    let (db, checkpoints_db) = {
        let state = gateway.state.lock().await;
        (
            Arc::clone(&state.checkpoints),
            state.store.checkpoints_path(),
        )
    };
    let broken = SessionId::new("a-broken").unwrap();
    let healthy = SessionId::new("b-healthy").unwrap();
    for id in [&broken, &healthy] {
        let mut checkpoint = Checkpoint::empty(id.share());
        Arc::make_mut(&mut checkpoint.session_context).owner_id = Arc::clone(&bot.id);
        db.save(checkpoint, vec![], None).await.unwrap();
        db.append_event(
            id,
            1,
            Event {
                submission_id: None,
                msg: EventMsg::Warning(mobius::protocol::WarningEvent {
                    message: "notice".into(),
                }),
            },
        )
        .await
        .unwrap();
    }
    let conn = rusqlite::Connection::open(&checkpoints_db).unwrap();
    let original: String = conn
        .query_row(
            "SELECT event_json FROM event_journal WHERE session_id = ?1 AND sequence = 1",
            [broken.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE event_journal SET event_json = 'not-json' WHERE session_id = ?1 AND sequence = 1",
        [broken.as_str()],
    )
    .unwrap();
    gateway.bots.mark_session_dirty(&broken).unwrap();
    gateway.bots.mark_session_dirty(&healthy).unwrap();
    assert!(gateway.dispatch_bot_events(false).await.is_err());
    assert_eq!(gateway.bots.storage.source_cursor(&healthy).unwrap().0, 0);

    conn.execute(
        "UPDATE event_journal SET event_json = ?2 WHERE session_id = ?1 AND sequence = 1",
        rusqlite::params![broken.as_str(), original],
    )
    .unwrap();
    drop(conn);
    gateway.dispatch_bot_events(false).await.unwrap();
    assert_eq!(gateway.bots.storage.source_cursor(&broken).unwrap().0, 1);
    assert_eq!(gateway.bots.storage.source_cursor(&healthy).unwrap().0, 1);
    gateway.shutdown().await;
}
