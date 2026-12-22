//! Usage And Approval agent runtime tests.

use super::*;

#[tokio::test]
async fn failed_checkpoint_save_does_not_journal_an_approval_decision() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (workspace, checkpoints, connection) = fault_injection_store();
        let model = Arc::new(ScriptedModel::new([scripted_tool_call()]));
        let mut agent = create_agent(
            AgentConfig::new(
                Arc::new(ModelRouter::new("main", model)),
                test_sandbox(workspace.path(), ApprovalPolicy::Ask),
                checkpoints,
                test_middleware(vec![Arc::new(Tools::new(vec![Arc::new(
                    ApprovalRequiredTestTool,
                )]))]),
                "test prompt",
            )
            .session_context(test_session_context())
            .session_id("approval-save-failure".parse().unwrap()),
        )
        .await
        .unwrap();
        agent.sender().submit(user_op("run the tool")).unwrap();
        let id = loop {
            if let EventMsg::ExecApprovalRequest(request) = agent.next_event().await.unwrap().msg {
                break request.id;
            }
        };
        connection
            .execute_batch(
                "CREATE TRIGGER fail_decision_save BEFORE UPDATE OF latest_checkpoint_json ON sessions
                 WHEN json_extract(NEW.latest_checkpoint_json, '$.pending_approval.decision_received') = 1
                 BEGIN SELECT RAISE(ABORT, 'test decision save failure'); END;",
            )
            .unwrap();
        agent
            .sender()
            .submit(Op::ExecApproval {
                id,
                decision: crate::protocol::ReviewDecision::Approved,
            })
            .unwrap();
        while let Some(event) = agent.next_event().await {
            assert!(!matches!(event.msg, EventMsg::ExecApprovalDecided(_) | EventMsg::ToolCallBegin(_)));
            if matches!(event.msg, EventMsg::TurnAborted(_)) {
                break;
            }
        }
        let decisions: i64 = connection
            .query_row(
                "SELECT count(*) FROM event_journal WHERE event_kind = 'exec_approval_decided'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(decisions, 0);
    })
    .await
    .expect("approval and failed save finish");
}

#[tokio::test]
async fn rejected_prompt_aborts_without_persisting_or_wedging_the_next_turn() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let model = Arc::new(HandoffModel::default());
    let config = runtime_config(
        Arc::new(ModelRouter::new("main", Arc::<HandoffModel>::clone(&model))),
        test_sandbox(workspace.path(), ApprovalPolicy::Ask),
        Arc::<SqliteCheckpoint>::clone(&checkpoints),
        test_middleware(vec![Arc::new(RejectFirstPrompt(AtomicBool::new(false)))]),
        "rejected-prompt",
    );
    let mut agent = create_agent(config).await.expect("create agent");
    let rejected_submission = agent
        .sender()
        .submit(user_op_with_attachments(
            "do not persist this secret",
            vec![SessionFileReference {
                id: "da913625-36d8-4624-815f-5523eb93b95f".into(),
                name: "secret.txt".into(),
                size: 6,
                media_type: "text/plain".into(),
            }],
        ))
        .expect("submit rejected input");
    let mut events = Vec::new();
    loop {
        let event = agent.next_event().await.expect("agent event");
        if event.submission_id.as_deref() != Some(&rejected_submission) {
            continue;
        }
        let terminal = matches!(event.msg, EventMsg::TurnAborted(_));
        events.push(event.msg);
        if terminal {
            break;
        }
    }

    assert!(
        events
            .iter()
            .any(|event| matches!(event, EventMsg::TurnStarted(_)))
    );
    assert!(
        matches!(events.last(), Some(EventMsg::TurnAborted(turn)) if turn.end_reason == Some(crate::backend::checkpoint::TurnEndReason::Rejected))
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        EventMsg::Message(_) | EventMsg::ModelStepStarted(_) | EventMsg::TurnComplete(_)
    )));
    let checkpoint = checkpoints
        .load(&"rejected-prompt".parse().expect("session ID"))
        .await
        .expect("load checkpoint")
        .expect("saved checkpoint");
    let checkpoint =
        serde_json::to_string(&(&checkpoint, &checkpoint.context)).expect("serialize checkpoint");
    assert!(!checkpoint.contains("do not persist this secret"));
    assert!(!checkpoint.contains("da913625-36d8-4624-815f-5523eb93b95f"));

    agent
        .sender()
        .submit(user_op("continue"))
        .expect("submit accepted input");
    while !matches!(
        agent.next_event().await.expect("agent event").msg,
        EventMsg::TurnComplete(_)
    ) {}
    assert_eq!(model.responses.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn compaction_asks_once_more_when_the_model_skips_the_checkpoint() {
    /// Continues the task on its first checkpoint request, as a model at its context limit did.
    struct StraysOnce(AtomicUsize);

    impl Model for StraysOnce {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> BoxFuture<'a, Result<ModelOutput>> {
            Box::pin(async move {
                if request.tools.len() != 1 || request.tools[0].name != "write_handoff" {
                    return Ok(scripted_message("done"));
                }
                assert_eq!(request.required_tool(), Some("write_handoff"));
                if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Ok(scripted_handoff("checkpoint"));
                }
                ModelOutput::from_output(
                    vec![serde_json::json!({
                        "type": "function_call",
                        "call_id": "stray",
                        "name": "bash",
                        "arguments": "{}"
                    })],
                    false,
                    scripted_usage(),
                )
            })
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let workspace = tempfile::tempdir().expect("workspace");
        let model = Arc::new(StraysOnce(AtomicUsize::new(0)));
        let checkpoints = test_checkpoints(workspace.path());
        seed_compaction_history(&checkpoints, "stray").await;
        let router_model = Arc::clone(&model) as Arc<dyn Model>;
        let store = Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>;
        let mut agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new("main", router_model)),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            store,
            test_middleware(vec![Arc::new(Compaction::new(1_000).unwrap())]),
            "stray",
        ))
        .await
        .unwrap();
        agent.sender().submit(user_op("compact this")).unwrap();
        loop {
            match agent.next_event().await.unwrap().msg {
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(aborted) => panic!("turn aborted: {}", aborted.reason),
                _ => {}
            }
        }
        assert_eq!(model.0.load(Ordering::SeqCst), 2);
    })
    .await
    .expect("retried compaction finishes");
}

#[tokio::test]
async fn compaction_notice_is_live_and_closes_on_success_failure_and_interrupt() {
    use crate::backend::model::{ModelCancellation, ModelCancellationReason};
    use crate::protocol::FrontendBlockState;
    use tokio::sync::Notify;

    struct InterruptedRequest<'a>(&'a ModelCancellation);
    impl Drop for InterruptedRequest<'_> {
        fn drop(&mut self) {
            assert_eq!(self.0.reason(), ModelCancellationReason::Interrupted);
        }
    }

    struct PausedCompaction {
        entered: Notify,
        release: Notify,
        fail: bool,
    }

    impl Model for PausedCompaction {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> BoxFuture<'a, Result<ModelOutput>> {
            Box::pin(async move {
                if request.tools.len() != 1 || request.tools[0].name != "write_handoff" {
                    return Ok(scripted_message("done"));
                }
                let _interrupt = (request.session_id.map(crate::SessionId::as_str)
                    == Some("interrupt"))
                .then(|| {
                    InterruptedRequest(request.cancellation.expect("compaction cancellation"))
                });
                self.entered.notify_one();
                self.release.notified().await;
                if self.fail {
                    return Err(Error::Provider("compaction failed".into()));
                }
                Ok(scripted_handoff("paused-checkpoint"))
            })
        }
    }

    for outcome in ["success", "failure", "interrupt"] {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let model = Arc::new(PausedCompaction {
                entered: Notify::new(),
                release: Notify::new(),
                fail: outcome == "failure",
            });
            let checkpoints = test_checkpoints(workspace.path());
            seed_compaction_history(&checkpoints, outcome).await;
            let router_model = Arc::clone(&model) as Arc<dyn Model>;
            let store = Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>;
            let mut agent = create_agent(runtime_config(
                Arc::new(ModelRouter::new("main", router_model)),
                test_sandbox(workspace.path(), ApprovalPolicy::Ask),
                store,
                test_middleware(vec![Arc::new(Compaction::new(1_000).unwrap())]),
                outcome,
            ))
            .await
            .unwrap();
            agent.sender().submit(user_op("compact this")).unwrap();
            let mut turn_id = None;
            let pending = loop {
                match agent.next_event().await.unwrap().msg {
                    EventMsg::TurnStarted(turn) => turn_id = Some(turn.turn_id),
                    EventMsg::Frontend(FrontendEvent::Render { capability, block })
                        if capability == "compaction" =>
                    {
                        break block;
                    }
                    _ => {}
                }
            };
            assert_eq!(pending.title, "Context compacting");
            assert_eq!(pending.state, FrontendBlockState::Pending);
            assert!(pending.id.is_some());
            // The pending row must arrive while the provider is still blocked.
            model.entered.notified().await;
            if outcome == "success" {
                let before = checkpoints
                    .load(&outcome.parse().expect("session ID"))
                    .await
                    .unwrap()
                    .unwrap();
                let admission = agent
                    .sender()
                    .send_with_admission(crate::protocol::Submission {
                        id: "steer-during-writer".into(),
                        op: active_user_op(
                            "keep this correction after compaction",
                            turn_id.as_deref().unwrap(),
                            ActiveMessageDelivery::Steer,
                        ),
                    })
                    .unwrap();
                assert_eq!(
                    admission.wait().await.unwrap(),
                    super::super::MessageAcceptance::Accepted
                );
                let queued = checkpoints
                    .load(&outcome.parse().expect("session ID"))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    queued.context, before.context,
                    "the source writer cannot persist provisional history while accepting a steer"
                );
                assert_eq!(
                    (
                        queued.context_epoch,
                        compaction_count(checkpoints.as_ref(), outcome).await
                    ),
                    (0, 0)
                );
                assert!(
                    queued
                        .pending_messages
                        .iter()
                        .any(|message| message.id() == "steer-during-writer")
                );
            }
            if outcome == "interrupt" {
                agent
                    .sender()
                    .submit(Op::Interrupt {
                        turn_id: turn_id.unwrap(),
                    })
                    .unwrap();
            } else {
                model.release.notify_one();
            }
            let mut completions = 0;
            loop {
                match agent.next_event().await.unwrap().msg {
                    EventMsg::Frontend(FrontendEvent::Render { capability, block })
                        if capability == "compaction" =>
                    {
                        assert_eq!(block.id, pending.id);
                        assert_eq!(block.state, FrontendBlockState::Complete);
                        assert_eq!(
                            block.title,
                            match outcome {
                                "success" => "Context compacted",
                                "failure" => "Context compaction failed",
                                _ => "Context compaction cancelled",
                            }
                        );
                        completions += 1;
                    }
                    EventMsg::ContextCompacted => panic!("duplicate live compaction row"),
                    EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) => break,
                    _ => {}
                }
            }
            assert_eq!(completions, 1);
            let saved = checkpoints
                .load(&outcome.parse().expect("session ID"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                compaction_count(checkpoints.as_ref(), outcome).await,
                u64::from(outcome == "success")
            );
            if outcome == "success" {
                assert!(saved.pending_messages.is_empty());
                assert!(saved.context.iter().any(|item| {
                    item.to_string()
                        .contains("keep this correction after compaction")
                }));
            }
        })
        .await
        .expect("compaction notice lifecycle completed");
    }
}

#[tokio::test]
async fn compaction_marker_survives_transcript_replay() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let checkpoint_store: Arc<dyn CheckpointStore> = Arc::<SqliteCheckpoint>::clone(&checkpoints);
    let config = runtime_config(
        Arc::new(ModelRouter::new("main", Arc::new(HandoffModel::default()))),
        test_sandbox(workspace.path(), ApprovalPolicy::Ask),
        checkpoint_store,
        test_middleware(vec![Arc::new(
            Compaction::new(1).expect("compaction middleware"),
        )]),
        "durable-compaction",
    );
    let mut agent = create_agent(config).await.expect("create agent");
    agent
        .sender()
        .submit(user_op("hello"))
        .expect("submit input");

    let mut live_markers = 0;
    let mut completed = None;
    loop {
        match agent.next_event().await.expect("agent event").msg {
            EventMsg::Frontend(FrontendEvent::Render { capability, block })
                if capability == "compaction"
                    && block.state == crate::protocol::FrontendBlockState::Complete =>
            {
                live_markers += 1;
            }
            EventMsg::ModelStepCompleted(event) => completed = Some(event),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    let checkpoint = checkpoints
        .load(&"durable-compaction".parse().expect("session ID"))
        .await
        .expect("load checkpoint")
        .expect("saved checkpoint");
    let transcript = checkpoints
        .transcript_page(
            &"durable-compaction".parse().expect("session ID"),
            TranscriptPageRequest {
                before_sequence: None,
                max_batches: 100,
            },
        )
        .await
        .expect("load transcript")
        .into_positioned_items_chronological();
    let replayed = crate::protocol::replay_events(
        &transcript,
        &"durable-compaction".parse().expect("session ID"),
    );

    assert_eq!(live_markers, 1);
    assert_eq!(checkpoint.context_epoch, 1);
    assert_eq!(
        compaction_count(checkpoints.as_ref(), "durable-compaction").await,
        1
    );
    assert_eq!(
        agent
            .frontend()
            .contributions()
            .expect("contributions")
            .iter()
            .find(|contribution| &*contribution.capability == "compaction")
            .and_then(|contribution| contribution.count),
        Some(1)
    );
    assert_eq!(
        checkpoint
            .last_context_rewrite
            .expect("context rewrite")
            .reasons,
        [crate::backend::checkpoint::ContextRewriteReason::Compaction]
    );
    assert_eq!(
        checkpoint
            .context
            .iter()
            .flat_map(|item| {
                item.get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .filter(|part| {
                part.get(crate::backend::model::PROMPT_CACHE_BREAKPOINT_FIELD)
                    .and_then(Value::as_bool)
                    == Some(true)
            })
            .count(),
        1
    );
    let diagnostics = completed
        .expect("completed model step")
        .diagnostics
        .expect("step diagnostics");
    assert_eq!(diagnostics.prompt_cache.context_epoch, 1);
    assert_eq!(
        diagnostics.prompt_cache.outcome,
        crate::protocol::PromptCacheOutcome::ContextRewrite
    );
    assert_eq!(diagnostics.prompt_cache.rewrite_reasons, ["compaction"]);
    assert_eq!(
        replayed
            .iter()
            .filter(|event| matches!(event, EventMsg::ContextCompacted))
            .count(),
        1
    );
}

#[tokio::test]
async fn failing_usage_observer_aborts_before_checkpoint_usage_is_committed() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints = test_checkpoints(workspace.path());
    let checkpoint_store: Arc<dyn CheckpointStore> = Arc::<SqliteCheckpoint>::clone(&checkpoints);
    let model = Arc::new(ScriptedModel::new([scripted_message("done")]));
    let config = runtime_config(
        Arc::new(ModelRouter::new("main", model)),
        test_sandbox(workspace.path(), ApprovalPolicy::Ask),
        checkpoint_store,
        test_middleware(Vec::new()),
        "usage-observer-failure",
    )
    .usage_observer(|_, _| {
        Box::pin(async {
            tokio::task::yield_now().await;
            Err(Error::Checkpoint("usage sink failed".into()))
        })
    });
    let mut agent = create_agent(config).await.expect("create agent");
    agent
        .sender()
        .submit(user_op("hello"))
        .expect("submit input");
    while !matches!(
        agent.next_event().await.expect("agent event").msg,
        EventMsg::TurnAborted(_)
    ) {}
    let saved = checkpoints
        .load(&"usage-observer-failure".parse().expect("session ID"))
        .await
        .expect("load checkpoint")
        .expect("saved checkpoint");
    let execution = checkpoints
        .execution_page(
            &"usage-observer-failure".parse().expect("session ID"),
            ExecutionPageRequest {
                before_sequence: None,
                limit: 1,
            },
        )
        .await
        .expect("execution page")
        .executions
        .pop()
        .expect("failed execution");

    assert_eq!(saved.total_usage, TokenUsage::default());
    assert_eq!(saved.last_usage, None);
    assert_eq!(execution.outcome, ExecutionOutcome::Failed);
    assert_eq!(execution.model_calls, 1);
    assert_eq!(execution.usage, TokenUsage::default());
}

fn idle_compaction(min_tokens: i64) -> Compaction {
    Compaction::new(10_000_000)
        .expect("compaction middleware")
        .idle_compaction(Some(std::time::Duration::from_millis(50)), min_tokens)
        .expect("idle compaction")
}

#[tokio::test]
async fn idle_compaction_runs_once_without_a_model_reply() {
    for (min_tokens, compacts) in [(1_000, true), (10_000_000, false)] {
        let workspace = tempfile::tempdir().expect("workspace");
        let checkpoints = test_checkpoints(workspace.path());
        seed_compaction_history(&checkpoints, "idle").await;
        let model = Arc::new(HandoffModel::default());
        let compaction = idle_compaction(min_tokens);
        let mut agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new("main", Arc::<HandoffModel>::clone(&model))),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::<SqliteCheckpoint>::clone(&checkpoints),
            test_middleware(vec![Arc::new(compaction)]),
            "idle",
        ))
        .await
        .expect("create agent");
        agent.sender().submit(user_op("hello")).expect("submit");
        while !matches!(
            agent.next_event().await.expect("event").msg,
            EventMsg::TurnComplete(_)
        ) {}
        let quiet = std::time::Duration::from_millis(500);
        if compacts {
            let mut compacted = false;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    match agent.next_event().await.expect("event").msg {
                        EventMsg::Frontend(FrontendEvent::Render { capability, block })
                            if capability == "compaction"
                                && block.state == crate::protocol::FrontendBlockState::Complete =>
                        {
                            assert_eq!(block.title, "Context compacted");
                            compacted = true;
                        }
                        EventMsg::TurnComplete(_) => break,
                        EventMsg::TurnAborted(turn) => panic!("idle turn aborted: {}", turn.reason),
                        _ => {}
                    }
                }
            })
            .await
            .expect("idle turn completed");
            assert!(compacted);
            assert_eq!(compaction_count(checkpoints.as_ref(), "idle").await, 1);
        }
        assert!(
            tokio::time::timeout(quiet, agent.next_event())
                .await
                .is_err(),
            "the idle timer fires at most once per idle period"
        );
        assert_eq!(model.responses.load(Ordering::SeqCst), 1);
        assert_eq!(
            model.compactions.load(Ordering::SeqCst),
            usize::from(compacts)
        );
        let saved = checkpoints
            .load(&"idle".parse().expect("session ID"))
            .await
            .expect("load")
            .expect("checkpoint");
        assert!(saved.active_execution.is_none());
    }
}

#[tokio::test]
async fn a_message_steered_into_the_idle_turn_is_answered_after_compaction() {
    use tokio::sync::Notify;

    struct RejectSteer(bool);

    impl Middleware for RejectSteer {
        fn name(&self) -> &'static str {
            "reject_idle_steer"
        }

        fn message_submit<'a>(
            &'a self,
            context: &'a mut MessageSubmitContext<'_>,
        ) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                if self.0 && context.message == "answer this after idle compaction" {
                    context.reject("steer rejected by policy")?;
                }
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct PausedIdleCompaction {
        entered: Notify,
        release: Notify,
        responses: AtomicUsize,
    }

    impl Model for PausedIdleCompaction {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> BoxFuture<'a, Result<ModelOutput>> {
            Box::pin(async move {
                if request.tools.len() != 1 || request.tools[0].name != "write_handoff" {
                    self.responses.fetch_add(1, Ordering::SeqCst);
                    return Ok(scripted_message("done"));
                }
                self.entered.notify_one();
                self.release.notified().await;
                Ok(scripted_handoff("idle-checkpoint"))
            })
        }
    }

    for reject in [false, true] {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let checkpoints = test_checkpoints(workspace.path());
            seed_compaction_history(&checkpoints, "idle-steer").await;
            let model = Arc::new(PausedIdleCompaction::default());
            let compaction = idle_compaction(1);
            let mut agent = create_agent(runtime_config(
                Arc::new(ModelRouter::new(
                    "main",
                    Arc::<PausedIdleCompaction>::clone(&model),
                )),
                test_sandbox(workspace.path(), ApprovalPolicy::Ask),
                Arc::<SqliteCheckpoint>::clone(&checkpoints),
                test_middleware(vec![Arc::new(compaction), Arc::new(RejectSteer(reject))]),
                "idle-steer",
            ))
            .await
            .expect("create agent");
            agent.sender().submit(user_op("hello")).expect("submit");
            while !matches!(
                agent.next_event().await.expect("event").msg,
                EventMsg::TurnComplete(_)
            ) {}
            let idle_turn = loop {
                if let EventMsg::TurnStarted(turn) = agent.next_event().await.expect("event").msg {
                    break turn.turn_id;
                }
            };
            model.entered.notified().await;
            let admission = agent
                .sender()
                .send_with_admission(crate::protocol::Submission {
                    id: "steer-into-idle".into(),
                    op: active_user_op(
                        "answer this after idle compaction",
                        idle_turn.as_ref(),
                        ActiveMessageDelivery::Steer,
                    ),
                })
                .expect("steer");
            assert_eq!(
                admission.wait().await.expect("admission"),
                super::super::MessageAcceptance::Accepted
            );
            model.release.notify_one();
            let mut rejected = false;
            let mut promoted_starts = 0;
            let mut accepted_message = false;
            loop {
                let event = agent.next_event().await.expect("event");
                match event.msg {
                    EventMsg::TurnStarted(turn) if !turn.idle => {
                        assert_eq!(turn.turn_id, idle_turn);
                        assert_eq!(event.submission_id.as_deref(), Some("steer-into-idle"));
                        assert!(!accepted_message, "promotion precedes the accepted message");
                        promoted_starts += 1;
                    }
                    EventMsg::Message(message)
                        if message.text == "answer this after idle compaction" =>
                    {
                        assert_eq!(message.delivery, MessageDelivery::Steer);
                        assert_eq!(
                            promoted_starts, 1,
                            "the accepted steer promotes its idle turn once"
                        );
                        accepted_message = true;
                    }
                    EventMsg::TurnComplete(turn) => {
                        assert_eq!(turn.turn_id, idle_turn, "the idle turn answers the steer");
                        assert_eq!(turn.idle, reject);
                        break;
                    }
                    EventMsg::TurnAborted(turn) => panic!("idle turn aborted: {}", turn.reason),
                    EventMsg::SubmissionRejected(_) => rejected = true,
                    _ => {}
                }
            }
            assert_eq!(rejected, reject);
            assert_eq!(promoted_starts, usize::from(!reject));
            assert_eq!(accepted_message, !reject);
            assert_eq!(
                model.responses.load(Ordering::SeqCst),
                if reject { 1 } else { 2 }
            );
            assert_eq!(
                compaction_count(checkpoints.as_ref(), "idle-steer").await,
                1
            );
            let saved = checkpoints
                .load(&"idle-steer".parse().expect("session ID"))
                .await
                .expect("load")
                .expect("checkpoint");
            assert!(
                saved
                    .active_execution
                    .as_ref()
                    .is_none_or(|active| { active.idle && active.turn_id != idle_turn }),
                "the completed execution is cleared even if the next idle turn has started"
            );
            assert!(saved.pending_messages.is_empty());
            assert_eq!(
                saved.context.iter().any(|item| {
                    item.to_string()
                        .contains("answer this after idle compaction")
                }),
                !reject
            );
            if !reject {
                model.entered.notified().await;
                model.release.notify_one();
                loop {
                    match agent.next_event().await.expect("event").msg {
                        EventMsg::TurnComplete(_) => break,
                        EventMsg::TurnAborted(turn) => panic!("idle turn aborted: {}", turn.reason),
                        _ => {}
                    }
                }
                assert_eq!(
                    compaction_count(checkpoints.as_ref(), "idle-steer").await,
                    2
                );
                assert_eq!(model.responses.load(Ordering::SeqCst), 2);
            }
            assert!(!agent.frontend().has_background_work().await.expect("idle"));
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(250), agent.next_event())
                    .await
                    .is_err(),
                "the new idle period also fires once"
            );
        })
        .await
        .expect("steered idle turn completed");
    }
}

#[tokio::test]
async fn failed_idle_compaction_disarms_without_losing_the_chat() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let workspace = tempfile::tempdir().expect("workspace");
        let checkpoints = test_checkpoints(workspace.path());
        let model = Arc::new(ScriptedModel::new([scripted_message("done")]));
        let compaction = idle_compaction(1);
        let mut agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new(
                "main",
                Arc::<ScriptedModel>::clone(&model),
            )),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::<SqliteCheckpoint>::clone(&checkpoints),
            test_middleware(vec![Arc::new(compaction)]),
            "idle-failure",
        ))
        .await
        .expect("create agent");
        agent
            .sender()
            .submit(user_op("keep this request"))
            .expect("submit");
        while !matches!(
            agent.next_event().await.expect("event").msg,
            EventMsg::TurnComplete(_)
        ) {}
        let before = checkpoints
            .load(&"idle-failure".parse().expect("session ID"))
            .await
            .expect("load")
            .expect("checkpoint");
        while !matches!(
            agent.next_event().await.expect("event").msg,
            EventMsg::TurnAborted(_)
        ) {}
        let saved = checkpoints
            .load(&"idle-failure".parse().expect("session ID"))
            .await
            .expect("load")
            .expect("checkpoint");
        assert_eq!(saved.context, before.context);
        assert_eq!(saved.context_epoch, before.context_epoch);
        assert!(saved.active_execution.is_none());
        assert!(!agent.frontend().has_background_work().await.expect("idle"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), agent.next_event())
                .await
                .is_err(),
            "a failed idle compaction must not retry forever"
        );
        assert_eq!(model.inputs.lock().expect("inputs").len(), 2);
    })
    .await
    .expect("failed idle turn completed");
}

async fn seed_compaction_history(store: &SqliteCheckpoint, session: &str) {
    let mut checkpoint = Checkpoint::empty(session.parse().expect("session ID"));
    checkpoint.model_route = Some("main".into());
    checkpoint.session_context = test_session_context().into();
    checkpoint.context = Arc::new(vec![Arc::new(crate::backend::model::user_message(
        &"prior history ".repeat(1_000),
    ))]);
    let context = checkpoint.context.to_vec();
    store
        .save(checkpoint, context, None)
        .await
        .expect("seed checkpoint");
}

struct CountingApprovalTool(Arc<AtomicUsize>);

impl Tool for CountingApprovalTool {
    fn definition(&self) -> &std::sync::Arc<ToolDefinition> {
        crate::backend::model::test_support::static_tool_definition!(
            "book_courier",
            "Book a courier shipment",
            serde_json::json!({"type": "object"})
        )
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn approval(&self) -> ApprovalRequirement {
        ApprovalRequirement::Always
    }

    fn call(
        &self,
        _context: ToolContext,
        _arguments: serde_json::Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("booked".into())
        })
    }
}

fn scripted_book_courier(call_id: &str) -> ModelOutput {
    ModelOutput::from_output(
        vec![serde_json::json!({
            "type": "function_call",
            "call_id": call_id,
            "name": "book_courier",
            "arguments": "{}"
        })],
        false,
        scripted_usage(),
    )
    .expect("tool output")
}

async fn seed_stale_pending_approval(
    checkpoints: &SqliteCheckpoint,
    session_id: &str,
    age_seconds: i64,
) {
    let session_id: crate::SessionId = session_id.parse().expect("session ID");
    let now_ms = crate::agent::unix_timestamp_ms().expect("unix timestamp");
    let stale_ms = now_ms - age_seconds * 1_000;
    let call = crate::protocol::ToolCall {
        call_id: "stale-call".into(),
        name: "book_courier".into(),
        arguments: serde_json::json!({}),
    };
    let mut checkpoint = Checkpoint::empty(session_id);
    checkpoint.model_route = Some("main".into());
    checkpoint.session_context = test_session_context().into();
    checkpoint.context = Arc::new(vec![
        Arc::new(crate::backend::model::user_message("book a courier")),
        Arc::new(serde_json::json!({
            "type": "function_call",
            "call_id": "stale-call",
            "name": "book_courier",
            "arguments": "{}"
        })),
    ]);
    checkpoint.active_execution = Some(crate::backend::checkpoint::ActiveExecution {
        submission_id: "sub-stale".into(),
        author: Arc::new(MessageAuthor::User),
        turn_id: "turn-stale".into(),
        started_at_ms: stale_ms,
        model_calls: 1,
        tool_calls: 0,
        failed_tool_calls: 0,
        usage: TokenUsage::default(),
        tool_step_id: None,
        retry_of: None,
        next_model_step: 1,
        stop_hook_active: false,
        phase: crate::backend::checkpoint::ExecutionPhase::Model,
        idle: false,
    });
    checkpoint.pending_tools = vec![call.clone()];
    checkpoint.pending_approval = Some(Arc::new(crate::backend::checkpoint::PendingApproval {
        submission_id: "sub-stale".into(),
        turn_id: "turn-stale".into(),
        request_id: "req-stale".into(),
        approval_call_ids: vec!["stale-call".into()],
        authorized_call_ids: Vec::new(),
        calls: vec![call].into(),
        reason: "one or more tools require approval".into(),
        sandbox_mode: crate::backend::sandbox::SandboxMode::WorkspaceWrite,
        network_access: crate::backend::sandbox::NetworkAccess::Allowed,
        decision_received: false,
        requested_at_ms: Some(stale_ms),
    }));
    let context = checkpoint.context.to_vec();
    checkpoints
        .save(checkpoint, context, None)
        .await
        .expect("save stale pending approval");
}

#[tokio::test]
async fn expired_approval_returns_control_without_executing_or_granting_session_approval() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let workspace = tempfile::tempdir().expect("workspace");
        let checkpoints = test_checkpoints(workspace.path());
        seed_stale_pending_approval(&checkpoints, "expired-approval", 14 * 60).await;

        let executions = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(ScriptedModel::new([
            scripted_book_courier("fresh-call"),
            scripted_message("Booked after recheck."),
        ]));
        let clock = crate::middleware::clock::Clock::from_settings(|_| None).expect("clock");
        let mut agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new(
                "main",
                Arc::<ScriptedModel>::clone(&model),
            )),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::<SqliteCheckpoint>::clone(&checkpoints),
            test_middleware(vec![
                Arc::new(clock),
                Arc::new(Tools::new(vec![Arc::new(CountingApprovalTool(Arc::clone(
                    &executions,
                )))])),
            ]),
            "expired-approval",
        ))
        .await
        .expect("create agent");

        let stale_request = loop {
            if let EventMsg::ExecApprovalRequest(request) =
                agent.next_event().await.expect("event").msg
            {
                break request;
            }
        };
        assert_eq!(&*stale_request.id, "req-stale");

        agent
            .sender()
            .submit(Op::ExecApproval {
                id: stale_request.id,
                decision: crate::protocol::ReviewDecision::ApprovedForSession,
            })
            .expect("submit expired approval");

        let mut saw_expired_render = false;
        let mut expired_tool_output = None;
        let fresh_request = loop {
            match agent.next_event().await.expect("event").msg {
                EventMsg::ToolCallBegin(begin) => {
                    panic!(
                        "expired approval must not begin tool execution: {}",
                        begin.call_id
                    );
                }
                EventMsg::Frontend(FrontendEvent::Render { capability, block })
                    if capability == "sandbox" && block.title == "Expired" =>
                {
                    assert_eq!(block.id.as_deref(), Some("turn-stale/approval:req-stale"));
                    assert_eq!(block.tone, crate::protocol::FrontendTone::Warning);
                    assert_eq!(block.symbol, Some(crate::protocol::FrontendSymbol::Clock));
                    assert_eq!(
                        block.content,
                        crate::protocol::ToolContent::from(
                            "Approved 14 minutes after request — not executed"
                        )
                    );
                    saw_expired_render = true;
                }
                EventMsg::ToolCallEnd(end) if &*end.call_id == "stale-call" => {
                    assert!(end.is_error);
                    expired_tool_output = Some(end.output);
                }
                EventMsg::ExecApprovalRequest(request) => break request,
                EventMsg::TurnComplete(_) => {
                    panic!("expired ApprovedForSession must not auto-approve subsequent calls")
                }
                _ => {}
            }
        };
        assert!(saw_expired_render);
        assert_eq!(
            expired_tool_output,
            Some(crate::protocol::ToolContent::from(
                "The user approved this action 14 minutes after it was requested. The action has expired and was not executed. Recheck the relevant information before proceeding. Request fresh approval if the action is still appropriate."
            ))
        );
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        {
            let inputs = model.inputs.lock().expect("inputs");
            let count = inputs.len();
            let has_clock = inputs
                .first()
                .is_some_and(|step| step.iter().any(|item| crate::protocol::internal_message_kind(item) == Some("clock")));
            drop(inputs);
            assert_eq!(count, 1);
            assert!(
                has_clock,
                "clock middleware must refresh current time after an expired approval"
            );
        }

        // Approving the fresh request within the 120s window executes normally.
        agent
            .sender()
            .submit(Op::ExecApproval {
                id: fresh_request.id,
                decision: crate::protocol::ReviewDecision::Approved,
            })
            .expect("submit fresh approval");
        let mut fresh_succeeded = false;
        loop {
            match agent.next_event().await.expect("event").msg {
                EventMsg::ToolCallEnd(end) if &*end.call_id == "fresh-call" => {
                    assert!(!end.is_error);
                    assert_eq!(end.output, crate::protocol::ToolContent::from("booked"));
                    fresh_succeeded = true;
                }
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(turn) => panic!("turn aborted: {}", turn.reason),
                _ => {}
            }
        }
        assert!(fresh_succeeded);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("expired approval flow finishes");
}

#[tokio::test]
async fn expired_pending_approval_still_honors_denial_and_abort() {
    for (session, decision) in [
        (
            "expired-deny",
            crate::protocol::ReviewDecision::Denied {
                rejection: "cancelled".into(),
            },
        ),
        ("expired-abort", crate::protocol::ReviewDecision::Abort),
    ] {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let checkpoints = test_checkpoints(workspace.path());
            seed_stale_pending_approval(&checkpoints, session, 14 * 60).await;

            let executions = Arc::new(AtomicUsize::new(0));
            let model = Arc::new(ScriptedModel::new([scripted_message("Stopped.")]));
            let mut agent = create_agent(runtime_config(
                Arc::new(ModelRouter::new("main", model)),
                test_sandbox(workspace.path(), ApprovalPolicy::Ask),
                Arc::<SqliteCheckpoint>::clone(&checkpoints),
                test_middleware(vec![Arc::new(Tools::new(vec![Arc::new(
                    CountingApprovalTool(Arc::clone(&executions)),
                )]))]),
                session,
            ))
            .await
            .expect("create agent");

            let request_id = loop {
                if let EventMsg::ExecApprovalRequest(request) =
                    agent.next_event().await.expect("event").msg
                {
                    break request.id;
                }
            };
            agent
                .sender()
                .submit(Op::ExecApproval {
                    id: request_id,
                    decision: decision.clone(),
                })
                .expect("submit decision");

            let mut saw_denied_output = false;
            let mut saw_aborted = false;
            loop {
                match agent.next_event().await.expect("event").msg {
                    EventMsg::Frontend(FrontendEvent::Render { capability, block })
                        if capability == "sandbox" && block.title == "Expired" =>
                    {
                        panic!("denial or abort must not render an expired approval block");
                    }
                    EventMsg::ToolCallEnd(end) if &*end.call_id == "stale-call" => {
                        assert!(end.is_error);
                        if !matches!(decision, crate::protocol::ReviewDecision::Abort) {
                            assert_eq!(
                                end.output,
                                crate::protocol::ToolContent::from("tool denied: cancelled")
                            );
                            saw_denied_output = true;
                        }
                    }
                    EventMsg::TurnComplete(_) => break,
                    EventMsg::TurnAborted(turn) => {
                        assert_eq!(
                            turn.end_reason,
                            Some(crate::backend::checkpoint::TurnEndReason::ApprovalAborted)
                        );
                        saw_aborted = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            if matches!(decision, crate::protocol::ReviewDecision::Abort) {
                assert!(saw_aborted);
            } else {
                assert!(saw_denied_output);
            }
        })
        .await
        .expect("expired deny/abort finishes");
    }
}

#[tokio::test]
async fn code_mode_skips_approval_for_read_only_scripts_and_requests_approval_for_mutations() {
    struct ReadPingTool;

    impl Tool for ReadPingTool {
        fn definition(&self) -> &Arc<ToolDefinition> {
            static DEF: std::sync::LazyLock<Arc<ToolDefinition>> = std::sync::LazyLock::new(|| {
                Arc::new(ToolDefinition {
                    name: "read_ping".into(),
                    description: "Read-only ping".into(),
                    parameters: serde_json::json!({
                        "type": "object",
                        "additionalProperties": false
                    }),
                })
            });
            &DEF
        }

        fn exposure(&self) -> crate::middleware::tools::ToolExposure {
            crate::middleware::tools::ToolExposure::Direct
        }

        fn read_only(&self) -> bool {
            true
        }

        fn call(
            &self,
            _context: crate::middleware::tools::ToolContext,
            _arguments: serde_json::Value,
        ) -> crate::BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
            Box::pin(async { Ok("pong".into()) })
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let workspace = tempfile::tempdir().expect("workspace");
        let checkpoints = test_checkpoints(workspace.path());
        let read_script = ModelOutput::from_output(
            vec![serde_json::json!({
                "type": "function_call",
                "call_id": "code-read",
                "name": crate::middleware::tools::EXECUTE_CODE_NAME,
                "arguments": serde_json::json!({ "code": "await read_ping()" }).to_string(),
            })],
            false,
            scripted_usage(),
        )
        .expect("read script output");
        let mut_script = ModelOutput::from_output(
            vec![serde_json::json!({
                "type": "function_call",
                "call_id": "code-mut",
                "name": crate::middleware::tools::EXECUTE_CODE_NAME,
                "arguments": serde_json::json!({ "code": "await approval_required()" }).to_string(),
            })],
            false,
            scripted_usage(),
        )
        .expect("mut script output");
        let model = Arc::new(ScriptedModel::new([
            read_script,
            mut_script,
            scripted_message("all done"),
        ]));
        let mut agent = create_agent(
            AgentConfig::new(
                Arc::new(ModelRouter::new("main", model)),
                test_sandbox(workspace.path(), ApprovalPolicy::Ask),
                checkpoints,
                test_middleware(vec![Arc::new(
                    Tools::new(vec![
                        Arc::new(ReadPingTool),
                        Arc::new(ApprovalRequiredTestTool),
                    ])
                    .tool_mode(crate::middleware::tools::ToolMode::Code),
                )]),
                "test prompt",
            )
            .session_context(test_session_context())
            .session_id("code-mode-approval".parse().unwrap()),
        )
        .await
        .expect("create code mode agent");

        agent
            .sender()
            .submit(user_op("run read then write in code mode"))
            .expect("submit");

        let mut saw_read_end = false;
        let mut approval_requests = 0_usize;
        let mut saw_mut_end = false;
        loop {
            match agent.next_event().await.expect("event").msg {
                EventMsg::ToolCallEnd(end) if &*end.call_id == "code-read" => {
                    assert!(!end.is_error, "{}", end.output.text());
                    assert_eq!(end.output.text(), "pong");
                    assert_eq!(approval_requests, 0, "read-only script must not prompt");
                    saw_read_end = true;
                }
                EventMsg::ExecApprovalRequest(request) => {
                    approval_requests += 1;
                    assert_eq!(request.calls.len(), 1);
                    assert_eq!(
                        request.calls[0].name.as_ref(),
                        crate::middleware::tools::EXECUTE_CODE_NAME
                    );
                    agent
                        .sender()
                        .submit(Op::ExecApproval {
                            id: request.id,
                            decision: crate::protocol::ReviewDecision::Approved,
                        })
                        .expect("approve mutating script");
                }
                EventMsg::ToolCallEnd(end) if &*end.call_id == "code-mut" => {
                    assert!(!end.is_error, "{}", end.output.text());
                    assert_eq!(end.output.text(), "executed");
                    saw_mut_end = true;
                }
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(aborted) => panic!("unexpected abort: {aborted:?}"),
                _ => {}
            }
        }
        assert!(saw_read_end);
        assert_eq!(approval_requests, 1);
        assert!(saw_mut_end);
    })
    .await
    .expect("code mode approval test finishes");
}

#[tokio::test]
async fn cross_model_compaction_omits_actor_only_prompt_sections_while_same_model_keeps_prefix() {
    struct CaptureModel {
        handoff_instructions: Mutex<Vec<String>>,
        actor_instructions: Mutex<Vec<String>>,
    }

    impl CaptureModel {
        fn new() -> Self {
            Self {
                handoff_instructions: Mutex::new(Vec::new()),
                actor_instructions: Mutex::new(Vec::new()),
            }
        }
    }

    impl Model for CaptureModel {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> BoxFuture<'a, Result<ModelOutput>> {
            Box::pin(async move {
                if request.tools.len() == 1 && request.tools[0].name == "write_handoff" {
                    self.handoff_instructions
                        .lock()
                        .unwrap()
                        .push(request.instructions.to_owned());
                    return Ok(scripted_handoff("compact checkpoint"));
                }
                self.actor_instructions
                    .lock()
                    .unwrap()
                    .push(request.instructions.to_owned());
                Ok(scripted_message("done"))
            })
        }
    }

    struct ActorOnlyGuide;

    impl Middleware for ActorOnlyGuide {
        fn name(&self) -> &'static str {
            "actor_only_guide"
        }

        fn prompt_section(
            &self,
            _: &crate::middleware::RuntimeContext,
        ) -> Result<Option<crate::middleware::PromptSection>> {
            Ok(Some(crate::middleware::PromptSection::new(
                "Actor-only tool guide: invoke execute_code and search_memory.",
            )))
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "Workspace policy: preserve exact ticket IDs.",
        )
        .expect("write AGENTS.md");
        let instructions_mw = Arc::new(
            crate::middleware::instructions::Instructions::discover(Some(workspace.path()))
                .expect("workspace instructions"),
        );

        // 1. Cross-model compaction: separate `compact` route receives portable instructions only.
        let main_model = Arc::new(CaptureModel::new());
        let compact_model = Arc::new(CaptureModel::new());
        let mut router = ModelRouter::new("main", Arc::clone(&main_model) as Arc<dyn Model>);
        router
            .register("compact", Arc::clone(&compact_model) as Arc<dyn Model>)
            .expect("register compact route");
        let checkpoints = test_checkpoints(workspace.path());
        seed_compaction_history(&checkpoints, "cross-model-compaction").await;
        let mut agent = create_agent(runtime_config(
            Arc::new(router),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>,
            test_middleware(vec![
                Arc::clone(&instructions_mw) as Arc<dyn Middleware>,
                Arc::new(ActorOnlyGuide),
                Arc::new(Compaction::new(1_000).unwrap().model_route("compact")),
            ]),
            "cross-model-compaction",
        ))
        .await
        .expect("create cross-model agent");
        agent.sender().submit(user_op("compact cross")).unwrap();
        loop {
            match agent.next_event().await.unwrap().msg {
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(aborted) => panic!("unexpected abort: {}", aborted.reason),
                _ => {}
            }
        }
        {
            let cross_handoff = compact_model.handoff_instructions.lock().unwrap();
            assert_eq!(cross_handoff.len(), 1);
            assert!(cross_handoff[0].contains("test prompt"));
            assert!(cross_handoff[0].contains("Workspace policy: preserve exact ticket IDs."));
            assert!(
                !cross_handoff[0].contains("Actor-only tool guide"),
                "cross-model compaction must omit actor-only sections: {}",
                cross_handoff[0]
            );
            assert!(
                !cross_handoff[0].contains("new_context"),
                "cross-model compaction must omit actor compaction tool guide: {}",
                cross_handoff[0]
            );
            drop(cross_handoff);
        }
        {
            let main_actor = main_model.actor_instructions.lock().unwrap();
            assert_eq!(main_actor.len(), 1);
            assert!(main_actor[0].contains("Actor-only tool guide"));
            assert!(main_actor[0].contains("Workspace policy: preserve exact ticket IDs."));
            drop(main_actor);
        }

        // 2. Same-model compaction: keeps full actor instructions to preserve prefix KV caching.
        let same_model = Arc::new(CaptureModel::new());
        let same_checkpoints = test_checkpoints(workspace.path());
        seed_compaction_history(&same_checkpoints, "same-model-compaction").await;
        let mut same_agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new(
                "main",
                Arc::clone(&same_model) as Arc<dyn Model>,
            )),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::clone(&same_checkpoints) as Arc<dyn CheckpointStore>,
            test_middleware(vec![
                instructions_mw as Arc<dyn Middleware>,
                Arc::new(ActorOnlyGuide),
                Arc::new(Compaction::new(1_000).unwrap()),
            ]),
            "same-model-compaction",
        ))
        .await
        .expect("create same-model agent");
        same_agent.sender().submit(user_op("compact same")).unwrap();
        loop {
            match same_agent.next_event().await.unwrap().msg {
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(aborted) => panic!("unexpected abort: {}", aborted.reason),
                _ => {}
            }
        }
        {
            let same_handoff = same_model.handoff_instructions.lock().unwrap();
            assert_eq!(same_handoff.len(), 1);
            assert!(same_handoff[0].contains("Actor-only tool guide"));
            assert!(same_handoff[0].contains("Workspace policy: preserve exact ticket IDs."));
            drop(same_handoff);
        }
    })
    .await
    .expect("portable compaction prompt test finishes");
}

#[tokio::test]
async fn compaction_clears_stale_bulky_tool_outputs_without_mutating_durable_history() {
    struct CaptureHandoffInputs(Mutex<Vec<Vec<Value>>>);

    impl Model for CaptureHandoffInputs {
        fn respond<'a>(
            &'a self,
            request: ModelRequest<'a>,
            _: ModelEventSink,
        ) -> BoxFuture<'a, Result<ModelOutput>> {
            let captured = request.input.iter().cloned().collect::<Vec<_>>();
            let is_handoff = request.tools.len() == 1 && request.tools[0].name == "write_handoff";
            Box::pin(async move {
                if is_handoff {
                    self.0.lock().unwrap().push(captured);
                    return Ok(scripted_handoff("compact checkpoint"));
                }
                Ok(scripted_message("done"))
            })
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let workspace = tempfile::tempdir().expect("workspace");
        let checkpoints = test_checkpoints(workspace.path());
        let stale_payload = format!("OLD_BULKY_NEEDLE {}", "x".repeat(5_000));
        let recent_payload = format!("RECENT_KEEP_NEEDLE {}", "y".repeat(5_000));
        let mut checkpoint = Checkpoint::empty("clear-tools".parse().expect("session ID"));
        checkpoint.model_route = Some("main".into());
        checkpoint.session_context = test_session_context().into();
        checkpoint.context = Arc::new(vec![
            Arc::new(crate::backend::model::user_message("Investigate build")),
            Arc::new(serde_json::json!({
                "type": "function_call",
                "call_id": "stale-1",
                "name": "read_file",
                "arguments": "{\"path\":\"big.log\"}"
            })),
            Arc::new(crate::backend::model::tool_output(
                "stale-1",
                &stale_payload.as_str().into(),
                false,
            )),
            Arc::new(serde_json::json!({"role": "assistant", "content": "Checked big.log."})),
            Arc::new(serde_json::json!({
                "type": "function_call",
                "call_id": "recent-1",
                "name": "grep",
                "arguments": "{\"pattern\":\"err\"}"
            })),
            Arc::new(crate::backend::model::tool_output(
                "recent-1",
                &recent_payload.as_str().into(),
                false,
            )),
            Arc::new(serde_json::json!({
                "type": "function_call",
                "call_id": "recent-2",
                "name": "run_command",
                "arguments": "{\"cmd\":\"cargo test\"}"
            })),
            Arc::new(crate::backend::model::tool_output(
                "recent-2",
                &"all tests passed".into(),
                false,
            )),
        ]);
        let initial_context = checkpoint.context.to_vec();
        checkpoints
            .save(checkpoint, initial_context, None)
            .await
            .expect("seed checkpoint");

        let model = Arc::new(CaptureHandoffInputs(Mutex::new(Vec::new())));
        let mut agent = create_agent(runtime_config(
            Arc::new(ModelRouter::new(
                "main",
                Arc::clone(&model) as Arc<dyn Model>,
            )),
            test_sandbox(workspace.path(), ApprovalPolicy::Ask),
            Arc::clone(&checkpoints) as Arc<dyn CheckpointStore>,
            test_middleware(vec![Arc::new(Compaction::new(1_000).unwrap())]),
            "clear-tools",
        ))
        .await
        .expect("create agent");

        agent.sender().submit(user_op("continue")).unwrap();
        loop {
            match agent.next_event().await.unwrap().msg {
                EventMsg::TurnComplete(_) => break,
                EventMsg::TurnAborted(aborted) => panic!("turn aborted: {}", aborted.reason),
                _ => {}
            }
        }

        let serialized = {
            let captured = model.0.lock().unwrap();
            assert_eq!(captured.len(), 1);
            serde_json::to_string(&captured[0]).unwrap()
        };
        assert!(
            !serialized.contains("OLD_BULKY_NEEDLE"),
            "stale bulky tool output must be cleared from compaction input"
        );
        assert!(
            serialized.contains("Cleared earlier `read_file` tool output"),
            "cleared placeholder should name the tool"
        );
        assert!(
            serialized.contains("RECENT_KEEP_NEEDLE"),
            "recent bulky tool output must stay verbatim for compaction"
        );

        let transcript = checkpoints
            .transcript_page(
                &"clear-tools".parse().expect("session ID"),
                crate::backend::checkpoint::TranscriptPageRequest {
                    before_sequence: None,
                    max_batches: 50,
                },
            )
            .await
            .expect("load durable transcript");
        let durable = serde_json::to_string(&transcript.batches).unwrap();
        assert!(
            durable.contains("OLD_BULKY_NEEDLE"),
            "durable SQLite transcript must preserve cleared tool outputs verbatim"
        );
    })
    .await
    .expect("compaction tool clearing test finishes");
}
