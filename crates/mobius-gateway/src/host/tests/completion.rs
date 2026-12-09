//! Acceptance tests for conditional completion, finding dedupe, stale-discussion suppression,
//! pause/edit narrowing, crash recovery, and pilot recipe single-instance convergence.

use super::bots::gateway_with_bot;
use super::hooks::install_model;
use super::*;
use crate::wire::{
    HookSelector, RoutineAction, RoutineBinding, RoutineCompletionPolicy, RoutineDefinition,
    RoutineDeliveryStatus, RoutineDestination, RoutineEvidenceRef, RoutineFindingRef,
    RoutineRunOutcome, RoutineRunStatus, RoutineSchedule,
};
use mobius::backend::checkpoint::TranscriptPageRequest;
use mobius::backend::model::{Model, ModelEventSink, ModelOutput, ModelRequest};
use mobius::protocol::{EventMsg, ToolDiscoveryMode};
use serde_json::Value;

#[derive(Clone)]
enum ScriptStep {
    ToolCall { name: String, arguments: Value },
    Answer(String),
    Fail(String),
}

struct CompletionModel {
    steps: StdMutex<VecDeque<ScriptStep>>,
    tools_seen: StdMutex<Vec<Vec<String>>>,
    calls: AtomicU64,
    block_first_call: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl CompletionModel {
    fn new(steps: impl Into<VecDeque<ScriptStep>>) -> Self {
        Self {
            steps: StdMutex::new(steps.into()),
            tools_seen: StdMutex::new(Vec::new()),
            calls: AtomicU64::new(0),
            block_first_call: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }

    fn blocking_first(steps: impl Into<VecDeque<ScriptStep>>) -> Self {
        let model = Self::new(steps);
        model.block_first_call.store(true, Ordering::SeqCst);
        model
    }
}

impl Model for CompletionModel {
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
        self.tools_seen.lock().unwrap().push(
            request
                .tools
                .iter()
                .chain(request.deferred_tools)
                .map(|tool| tool.name.clone())
                .collect(),
        );
        let call_index = self.calls.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ScriptStep::Answer("Done.".into()));
        let should_block = call_index == 0 && self.block_first_call.load(Ordering::SeqCst);
        Box::pin(async move {
            if should_block {
                self.entered.notify_one();
                self.release.notified().await;
            }
            match step {
                ScriptStep::ToolCall { name, arguments } => ModelOutput::from_output(
                    vec![serde_json::json!({
                        "type": "function_call",
                        "call_id": format!("call-{call_index}"),
                        "name": name,
                        "arguments": arguments.to_string(),
                    })],
                    false,
                    TokenUsage::default(),
                ),
                ScriptStep::Answer(text) => ModelOutput::from_output(
                    vec![serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]
                    })],
                    true,
                    TokenUsage::default(),
                ),
                ScriptStep::Fail(message) => Err(mobius::Error::Provider(message.into())),
            }
        })
    }
}

fn conclude_silent(reason: &str) -> ScriptStep {
    ScriptStep::ToolCall {
        name: "conclude_routine_run".into(),
        arguments: serde_json::json!({
            "outcome": "silent",
            "reason": reason,
        }),
    }
}

fn conclude_notify(
    text: &str,
    key: &str,
    version: &str,
    evidence: Vec<(&str, &str)>,
) -> ScriptStep {
    ScriptStep::ToolCall {
        name: "conclude_routine_run".into(),
        arguments: serde_json::json!({
            "outcome": "notify_user",
            "text": text,
            "finding": {
                "key": key,
                "version": version,
            },
            "evidence": evidence
                .into_iter()
                .map(|(label, locator)| serde_json::json!({ "label": label, "locator": locator }))
                .collect::<Vec<_>>(),
        }),
    }
}

fn conditional_definition(
    workspace: &Path,
    recipe: Option<&str>,
    instructions: &str,
) -> RoutineDefinition {
    RoutineDefinition {
        answer_in: RoutineDestination::Run,
        workspace: workspace.to_path_buf(),
        instructions: instructions.into(),
        bindings: vec![RoutineBinding {
            id: Uuid::new_v4().to_string().into(),
            on: HookSelector::Schedule {
                schedule: RoutineSchedule::interval(6 * 3600),
                ends_at: None,
            },
            action: RoutineAction::Start,
        }],
        completion_policy: Some(RoutineCompletionPolicy::NotifyPersistentChat {
            recipe: recipe.map(Into::into),
        }),
    }
}

async fn run_routine_to_completion(
    gateway: &GatewayHost,
    routine_id: &str,
) -> crate::wire::RoutineRun {
    let command = crate::wire::RoutineCommand {
        routine_id: routine_id.into(),
        action: RoutineAction::Start,
    };
    gateway
        .execute_routine_command(&command, None, None, &Uuid::new_v4().to_string())
        .await
        .expect("start routine");

    let run = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let runs = {
                let state = gateway.state.lock().await;
                state.bots.history(Some(routine_id)).expect("history")
            };
            if let Some(latest) = runs.first()
                && latest.status != RoutineRunStatus::Running
            {
                break latest.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("routine run did not reach terminal status");

    gateway
        .dispatch_bot_events()
        .await
        .expect("dispatch bot events");

    let state = gateway.state.lock().await;
    state.bots.run(&run.id).expect("reloaded run")
}

async fn persistent_chat_messages(
    gateway: &GatewayHost,
    session_id: &SessionId,
) -> Vec<(String, String)> {
    let checkpoints = gateway.checkpoint_store().await;
    let Some(checkpoint) = checkpoints.load(session_id).await.expect("load checkpoint") else {
        return Vec::new();
    };
    checkpoint
        .context
        .iter()
        .filter_map(|item| {
            if item.get("_mobius_internal").is_some() {
                return None;
            }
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
        .collect()
}

#[tokio::test]
async fn silent_check_stays_quiet_and_starts_zero_persistent_chat_turns() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([
        conclude_silent("Nothing changed since the previous check."),
        ScriptStep::Answer("Silent check complete.".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Check for updates."),
            None,
        )
        .await
        .expect("create routine");

    let run = run_routine_to_completion(&gateway, &routine.id).await;
    assert_eq!(run.status, RoutineRunStatus::Succeeded, "run={run:?}");
    assert_eq!(
        run.outcome.as_deref(),
        Some(&RoutineRunOutcome::Silent {
            reason: "Nothing changed since the previous check.".into(),
        })
    );
    assert_eq!(run.delivery, None);
    assert!(
        persistent_chat_messages(&gateway, &bot.conversation_session_id)
            .await
            .is_empty(),
        "silent check must not append anything to persistent chat"
    );
    // Only the private check's 2 model steps (tool call + final answer), zero persistent-chat turns.
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    gateway.shutdown().await;
}

#[tokio::test]
async fn notify_user_appends_bot_authored_message_with_sources_and_blocks_bypass_tools() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([
        conclude_notify(
            "Build pipeline failed on main.",
            "ci:main",
            "run-42",
            vec![("CI Run", "https://example.invalid/runs/42")],
        ),
        ScriptStep::Answer("Check completed.".into()),
        ScriptStep::Answer("Sure, I can inspect the failing step.".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Check CI."),
            None,
        )
        .await
        .expect("create routine");

    let run = run_routine_to_completion(&gateway, &routine.id).await;
    assert_eq!(run.status, RoutineRunStatus::Succeeded, "run={run:?}");
    assert!(matches!(
        run.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: false,
            finding,
            evidence,
            ..
        }) if &*finding.key == "ci:main" && &*finding.version == "run-42" && evidence.len() == 1
    ));
    let delivery = run.delivery.expect("delivery record");
    assert_eq!(delivery.status, RoutineDeliveryStatus::Delivered);
    assert!(delivery.receipt_sequence.is_some());

    // Private routine session must expose `conclude_routine_run` and NOT expose bypass chat tools.
    let private_tools = model.tools_seen.lock().unwrap()[0].clone();
    assert!(private_tools.iter().any(|t| t == "conclude_routine_run"));
    assert!(!private_tools.iter().any(|t| t == "message_chat"));
    assert!(!private_tools.iter().any(|t| t == "list_chats"));
    assert!(!private_tools.iter().any(|t| t == "schedule_routine"));

    // Notification was appended without starting a persistent-chat model turn (still only 2 calls).
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    let messages = persistent_chat_messages(&gateway, &bot.conversation_session_id).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, "assistant");
    assert!(messages[0].1.contains("Build pipeline failed on main."));
    assert!(messages[0].1.contains("Sources:"));
    assert!(
        messages[0]
            .1
            .contains("CI Run: https://example.invalid/runs/42")
    );

    // User replying in persistent chat continues normally with the notification in context.
    let main = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .expect("open persistent chat");
    main.submit(Submission {
        id: "reply-1".into(),
        op: test_user_message("Can you check the logs?", None),
    })
    .await
    .expect("submit user reply");
    tokio::time::timeout(std::time::Duration::from_secs(5), main.wait_idle())
        .await
        .expect("persistent chat idle");
    assert_eq!(model.calls.load(Ordering::SeqCst), 3);

    let after_reply = persistent_chat_messages(&gateway, &bot.conversation_session_id).await;
    assert_eq!(after_reply.len(), 3);
    assert_eq!(after_reply[0].0, "assistant");
    assert_eq!(
        after_reply[1],
        ("user".into(), "Can you check the logs?".into())
    );
    assert_eq!(
        after_reply[2],
        (
            "assistant".into(),
            "Sure, I can inspect the failing step.".into()
        )
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn missing_staged_result_fails_opted_in_run_without_notifying() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([ScriptStep::Answer(
        "I forgot to call conclude_routine_run.".into(),
    )]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, None, "Check something."),
            None,
        )
        .await
        .expect("create routine");

    let run = run_routine_to_completion(&gateway, &routine.id).await;
    assert_eq!(run.status, RoutineRunStatus::Failed);
    assert!(
        run.message
            .as_deref()
            .is_some_and(|e| e.contains("conditional completion result"))
    );
    assert_eq!(run.outcome, None);
    assert_eq!(run.delivery, None);
    assert!(
        persistent_chat_messages(&gateway, &bot.conversation_session_id)
            .await
            .is_empty()
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn failed_run_after_staging_discards_staged_notification() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([
        conclude_notify("Staged before crash", "err-1", "v1", Vec::new()),
        ScriptStep::Fail("upstream provider exploded".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, None, "Check."),
            None,
        )
        .await
        .expect("create routine");

    let run = run_routine_to_completion(&gateway, &routine.id).await;
    assert_eq!(run.status, RoutineRunStatus::Failed);
    assert_eq!(run.outcome, None);
    assert_eq!(run.delivery, None);
    assert!(
        persistent_chat_messages(&gateway, &bot.conversation_session_id)
            .await
            .is_empty()
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn finding_dedupe_suppresses_duplicates_and_notifies_on_material_version_update() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([
        // Run 1: initial finding v1 -> notify
        conclude_notify(
            "Invoice #99 due May 1.",
            "invoice:99",
            "2026-05-01",
            Vec::new(),
        ),
        ScriptStep::Answer("Run 1 done.".into()),
        // Run 2: same key & version -> suppressed
        conclude_notify(
            "Invoice #99 due May 1.",
            "invoice:99",
            "2026-05-01",
            Vec::new(),
        ),
        ScriptStep::Answer("Run 2 done.".into()),
        // Run 3: same key & version -> suppressed
        conclude_notify(
            "Invoice #99 due May 1.",
            "invoice:99",
            "2026-05-01",
            Vec::new(),
        ),
        ScriptStep::Answer("Run 3 done.".into()),
        // Run 4: material version update -> notify
        conclude_notify(
            "Invoice #99 moved to May 8.",
            "invoice:99",
            "2026-05-08",
            Vec::new(),
        ),
        ScriptStep::Answer("Run 4 done.".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Watch invoices."),
            None,
        )
        .await
        .expect("create routine");

    let run1 = run_routine_to_completion(&gateway, &routine.id).await;
    let run2 = run_routine_to_completion(&gateway, &routine.id).await;
    let run3 = run_routine_to_completion(&gateway, &routine.id).await;
    let run4 = run_routine_to_completion(&gateway, &routine.id).await;

    assert_eq!(run1.status, RoutineRunStatus::Succeeded);
    assert!(matches!(
        run1.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: false,
            ..
        })
    ));
    assert_eq!(
        run1.delivery.as_ref().map(|d| d.status),
        Some(RoutineDeliveryStatus::Delivered)
    );

    for suppressed_run in [&run2, &run3] {
        assert_eq!(suppressed_run.status, RoutineRunStatus::Succeeded);
        assert!(matches!(
            suppressed_run.outcome.as_deref(),
            Some(RoutineRunOutcome::NotifyUser {
                suppressed: true,
                ..
            })
        ));
        assert_eq!(suppressed_run.delivery, None);
    }

    assert_eq!(run4.status, RoutineRunStatus::Succeeded);
    assert!(matches!(
        run4.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: false,
            ..
        })
    ));
    assert_eq!(
        run4.delivery.as_ref().map(|d| d.status),
        Some(RoutineDeliveryStatus::Delivered)
    );

    let messages = persistent_chat_messages(&gateway, &bot.conversation_session_id).await;
    assert_eq!(messages.len(), 2);
    assert!(messages[0].1.contains("Invoice #99 due May 1."));
    assert!(messages[1].1.contains("Invoice #99 moved to May 8."));
    gateway.shutdown().await;
}

#[tokio::test]
async fn stale_discussion_suppresses_notification_when_user_messaged_during_run() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::blocking_first([
        conclude_notify("You have a pending item.", "item:1", "v1", Vec::new()),
        // Call 2 is the user message in persistent chat while the routine is paused at call 0!
        // Wait: CompletionModel pops in FIFO order, so let's make sure the user turn gets an Answer
        // and the routine gets conclude_notify then Answer. Let's handle it cleanly:
        // Call 0 (routine, blocked): concludes notify_user after release
        // Call 1 (persistent chat user turn while routine blocked): answers "Got it."
        // Call 2 (routine post-tool): answers "Check complete."
        ScriptStep::Answer("Got it.".into()),
        ScriptStep::Answer("Check complete.".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Check."),
            None,
        )
        .await
        .expect("create routine");

    let command = crate::wire::RoutineCommand {
        routine_id: Arc::clone(&routine.id),
        action: RoutineAction::Start,
    };
    gateway
        .execute_routine_command(&command, None, None, "start-stale")
        .await
        .expect("start routine");

    // Wait for the private routine to enter its first model call.
    tokio::time::timeout(std::time::Duration::from_secs(5), model.entered.notified())
        .await
        .expect("routine entered model");

    // User sends a message in persistent chat while the routine is running.
    let main = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .expect("open persistent chat");
    main.submit(Submission {
        id: "user-mid-run".into(),
        op: test_user_message("Already handled item 1!", None),
    })
    .await
    .expect("submit user message");
    tokio::time::timeout(std::time::Duration::from_secs(5), main.wait_idle())
        .await
        .expect("persistent chat idle");

    // Now release the private routine so it stages notify_user and finishes.
    model.release.notify_one();

    let run = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let runs = {
                let state = gateway.state.lock().await;
                state.bots.history(Some(&routine.id)).expect("history")
            };
            if let Some(latest) = runs.first()
                && latest.status != RoutineRunStatus::Running
            {
                break latest.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("routine completed");
    gateway.dispatch_bot_events().await.expect("dispatch");

    let run = {
        let state = gateway.state.lock().await;
        state.bots.run(&run.id).expect("reload run")
    };
    assert_eq!(run.status, RoutineRunStatus::Succeeded, "run={run:?}");
    assert!(matches!(
        run.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: true,
            suppressed_reason: Some(_),
            ..
        })
    ));
    assert_eq!(run.delivery, None);

    // Persistent chat only has the user message + Bot reply, no stale ping.
    let messages = persistent_chat_messages(&gateway, &bot.conversation_session_id).await;
    assert_eq!(messages.len(), 2);
    assert!(
        !messages
            .iter()
            .any(|(_, text)| text.contains("pending item"))
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn pausing_routine_cancels_pending_notification_and_releases_finding() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let model = Arc::new(CompletionModel::new([
        conclude_notify("Alert A", "alert:a", "v1", Vec::new()),
        ScriptStep::Answer("Run 1 done.".into()),
        conclude_notify("Alert A", "alert:a", "v1", Vec::new()),
        ScriptStep::Answer("Run 2 done.".into()),
    ]));
    install_model(&gateway, &bot, Arc::clone(&model)).await;

    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Check alerts."),
            None,
        )
        .await
        .expect("create routine");

    // Start run 1 and wait for it to finish WITHOUT dispatching bot events yet.
    let start_cmd = crate::wire::RoutineCommand {
        routine_id: Arc::clone(&routine.id),
        action: RoutineAction::Start,
    };
    gateway
        .execute_routine_command(&start_cmd, None, None, "start-1")
        .await
        .expect("start run 1");

    let run1_id = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let runs = {
                let state = gateway.state.lock().await;
                state.bots.history(Some(&routine.id)).expect("history")
            };
            if let Some(latest) = runs.first()
                && latest.status != RoutineRunStatus::Running
            {
                break Arc::clone(&latest.id);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("run 1 finished");

    // Pause the routine BEFORE notification delivery runs.
    gateway
        .execute_routine_command(
            &crate::wire::RoutineCommand {
                routine_id: Arc::clone(&routine.id),
                action: RoutineAction::Pause,
            },
            None,
            None,
            "pause-1",
        )
        .await
        .expect("pause routine");
    gateway.dispatch_bot_events().await.expect("dispatch");

    let run1 = {
        let state = gateway.state.lock().await;
        state.bots.run(&run1_id).expect("reload run 1")
    };
    assert_eq!(run1.status, RoutineRunStatus::Succeeded);
    assert!(matches!(
        run1.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: true,
            ..
        })
    ));
    assert!(
        persistent_chat_messages(&gateway, &bot.conversation_session_id)
            .await
            .is_empty()
    );

    // Resume and run again: because the cancelled pending notification released the finding,
    // the next check can now deliver Alert A (key = alert:a, version = v1).
    gateway
        .execute_routine_command(
            &crate::wire::RoutineCommand {
                routine_id: Arc::clone(&routine.id),
                action: RoutineAction::Resume,
            },
            None,
            None,
            "resume-1",
        )
        .await
        .expect("resume routine");

    let run2 = run_routine_to_completion(&gateway, &routine.id).await;
    assert_eq!(run2.status, RoutineRunStatus::Succeeded);
    assert!(matches!(
        run2.outcome.as_deref(),
        Some(RoutineRunOutcome::NotifyUser {
            suppressed: false,
            ..
        })
    ));
    assert_eq!(
        run2.delivery.as_ref().map(|d| d.status),
        Some(RoutineDeliveryStatus::Delivered)
    );
    let messages = persistent_chat_messages(&gateway, &bot.conversation_session_id).await;
    assert_eq!(messages.len(), 1);
    assert!(messages[0].1.contains("Alert A"));
    gateway.shutdown().await;
}

#[tokio::test]
async fn crash_recovery_finalizes_staged_run_and_deduplicates_committed_receipt() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let routine = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Check."),
            None,
        )
        .await
        .expect("create routine");

    // Simulate a run that staged notify_user and crashed before finish_run ran.
    let (bots, checkpoints) = {
        let state = gateway.state.lock().await;
        (Arc::clone(&state.bots), Arc::clone(&state.checkpoints))
    };
    let (run_id, run_session): (Arc<str>, SessionId) = {
        let BeginRun::Started(active) = bots
            .begin_run_with_baseline(&routine.id, "crash-cmd", None, 0)
            .expect("begin run")
        else {
            panic!("expected started run");
        };
        let run_id: Arc<str> = active.id().into();
        let run_session = active.session_id().share();
        bots.storage
            .stage_run_result(
                &run_id,
                "turn-crash",
                RoutineRunOutcome::NotifyUser {
                    text: "Recovered alert".into(),
                    finding: RoutineFindingRef {
                        key: "crash:1".into(),
                        version: "v1".into(),
                    },
                    evidence: vec![RoutineEvidenceRef {
                        label: "Log".into(),
                        locator: "log://crash-1".into(),
                    }],
                    suppressed: false,
                    suppressed_reason: None,
                },
                Utc::now().timestamp(),
            )
            .expect("stage run result");
        (run_id, run_session)
    };

    // Mark the private run session as having completed a turn in checkpoints, then recover.
    let mut checkpoint = Checkpoint::empty(run_session.share());
    checkpoint.session_context = Arc::new(mobius::protocol::SessionContext {
        owner_id: Arc::clone(&bot.id),
        ..Default::default()
    });
    checkpoint.catalog_visible = false;
    checkpoints
        .save(
            checkpoint,
            Vec::new(),
            Some(mobius::backend::checkpoint::ExecutionRecord {
                session_id: run_session.share(),
                turn_id: "turn-crash".into(),
                submission_id: "sub".into(),
                author: Arc::new(MessageAuthor::User),
                started_at_ms: Utc::now().timestamp_millis() - 10,
                finished_at_ms: Utc::now().timestamp_millis(),
                elapsed_ms: 10,
                outcome: mobius::backend::checkpoint::ExecutionOutcome::Completed,
                usage: TokenUsage::default(),
                model_calls: 1,
                tool_calls: 1,
                failed_tool_calls: 0,
            }),
        )
        .await
        .expect("save run checkpoint");
    checkpoints
        .append_event(
            &run_session,
            Utc::now().timestamp_millis(),
            mobius::protocol::Event {
                submission_id: Some("sub".into()),
                msg: EventMsg::TurnComplete(mobius::protocol::TurnCompleteEvent {
                    idle: false,
                    turn_id: "turn-crash".into(),
                }),
            },
        )
        .await
        .expect("append turn complete");

    // 1. Recover routine outcomes -> finalizes via shared transaction & queues pending notification.
    gateway.recover_routine_outcomes().await.expect("recover");
    let pending = bots
        .storage
        .pending_notifications(Utc::now().timestamp(), 10)
        .expect("pending notifications");
    assert_eq!(pending.len(), 1);
    let delivery_id = Arc::clone(&pending[0].delivery_id);

    // 2. Simulate crash AFTER checkpoints committed the receipt, BEFORE bots.sqlite3 acknowledged it:
    // directly deliver once via HostHandle, leaving bots.sqlite3 status = pending.
    let main = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .expect("open persistent chat");
    let first_sequence = main
        .append_notification(
            Arc::clone(&bot.id),
            Arc::clone(&delivery_id),
            "Recovered alert\n\nSources:\n- Log: log://crash-1".into(),
        )
        .await
        .expect("first direct delivery");
    assert!(first_sequence >= 1);

    // 3. Now dispatch_bot_events retries the still-pending notification -> hits AlreadyDelivered,
    // marks delivered with the original sequence, and produces AT MOST ONE message.
    gateway.dispatch_bot_events().await.expect("dispatch retry");
    let recovered = bots.run(&run_id).expect("reload recovered run");
    assert_eq!(recovered.status, RoutineRunStatus::Succeeded);
    let delivery = recovered.delivery.expect("delivery");
    assert_eq!(delivery.status, RoutineDeliveryStatus::Delivered);
    assert_eq!(delivery.receipt_sequence, Some(first_sequence));

    let transcript = checkpoints
        .transcript_page(
            &bot.conversation_session_id,
            TranscriptPageRequest {
                before_sequence: None,
                max_batches: 10,
            },
        )
        .await
        .expect("transcript page");
    assert_eq!(transcript.batches.len(), 1);
    gateway.shutdown().await;
}

#[tokio::test]
async fn single_instance_convergence_for_pilot_recipes_reuses_routine_and_discards_unused_watch() {
    let (root, gateway, bot) = gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let def = conditional_definition(&workspace, Some("proactive_agent"), "First instruction");
    let first = gateway
        .create_routine(&bot.id, &def, None)
        .await
        .expect("create first recipe routine");
    let second = gateway
        .create_routine(
            &bot.id,
            &conditional_definition(&workspace, Some("proactive_agent"), "Second instruction"),
            None,
        )
        .await
        .expect("converge to existing recipe routine");
    assert_eq!(first.id, second.id);
    assert_eq!(second.instructions, "First instruction");

    let routines = {
        let state = gateway.state.lock().await;
        state
            .bots
            .routine_records(Some(&bot.id), Utc::now().timestamp())
            .expect("routine records")
    };
    assert_eq!(routines.len(), 1);
    gateway.shutdown().await;
}
