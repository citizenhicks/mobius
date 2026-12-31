use super::super::telemetry::cancellation_reason;
use super::{ActiveRoutine, HostState, MessageTarget};
use crate::harness::mobius::persistent_chat::reported;
use crate::host::catalog::{activity_catalog, gateway_catalog, update_session_activity};
use crate::host::git::{status as git_status, switch_branch as switch_workspace_branch};
use crate::host::rejection::{Rejection, internal};
use crate::host::replay::{
    ReplayEntry, classify_journal_sequence, compact_replay_deltas, event_sequence, project_record,
    publish_ready_and_pending, record_and_publish, validate_gateway_event,
};
use crate::host::session::{JournalDelivery, JournalSequence, TurnLifecycle, turn_lifecycle};
use crate::wire::{
    RoutineRunStatus, ServerFrame, ServerMessage, SessionActivity, SessionActivityState,
    SessionReadyPayload, SharedFrame,
};
use crate::{Error, Result};
use chrono::Utc;
use mobius::backend::checkpoint::SessionKind;
use mobius::backend::checkpoint::TranscriptPageRequest;
use mobius::backend::checkpoint::{ExecutionOutcome, JournalEvent};
use mobius::protocol::{Event, EventMsg, FrontendEvent, ModelStepContentPhase};
use serde_json::Value;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;

impl HostState {
    pub(super) async fn apply_event(&mut self, record: JournalEvent) -> Result<()> {
        let timestamp_ms = record.recorded_at_ms;
        let Some(frame) = self.project_and_publish(record, JournalDelivery::Live)? else {
            return Ok(());
        };
        let ServerMessage::AgentEvent { record, .. } = &frame.message else {
            return Err(Error::Internal(
                "projected journal frame omitted agent event".into(),
            ));
        };
        let event = &record.event;
        let promoted_idle_turn = matches!(&event.msg, EventMsg::TurnStarted(turn)
            if !turn.idle && self.idle_turn.as_ref() == Some(&turn.turn_id));
        match &event.msg {
            EventMsg::TurnStarted(turn) => {
                self.idle_turn = turn.idle.then(|| Arc::clone(&turn.turn_id));
                if !turn.idle {
                    self.last_assistant_text = None;
                    self.report = None;
                }
            }
            // The first accepted report is the run's; a refused call leaves it alone.
            EventMsg::ToolCallBegin(call)
                if self.spec.kind == SessionKind::Check && self.report.is_none() =>
            {
                self.report = reported(call).map(|message| (Arc::clone(&call.call_id), message));
            }
            EventMsg::ToolCallEnd(call) if call.is_error => {
                self.report.take_if(|(call_id, _)| *call_id == call.call_id);
            }
            EventMsg::AssistantMessage(message) => {
                if let Some(text) = assistant_text(message) {
                    self.last_assistant_text = Some(text);
                }
            }
            EventMsg::TurnAborted(turn) => tracing::info!(
                event = "turn_aborted",
                timestamp_ms,
                session_id = %self.running.session_id(),
                bot_id = %self.spec.bot_id,
                turn_id = %turn.turn_id,
                submission_id = ?event.submission_id,
                reason = cancellation_reason(turn.end_reason, self.turn_error.is_some()),
                "turn aborted"
            ),
            // Compaction middleware counts a compaction once its turn ends.
            EventMsg::ContextCompacted => self.compacted_in_turn = true,
            EventMsg::ModelChanged(changed) => self.broadcast_meta(
                changed
                    .model_context_window
                    .map(|window| self.running.context_limit(window)),
            )?,
            _ => {}
        }
        let next_activity = self.activity_for_event(&event.msg);
        // The hidden start already reserved this same turn; its accepted Message releases its own reservation.
        if !promoted_idle_turn {
            account_turn_event(&mut self.pending_turns, &mut self.pending_messages, event);
        }
        match turn_lifecycle(&event.msg) {
            Some(TurnLifecycle::ApprovalRequested { .. }) => self.approval_active = true,
            Some(TurnLifecycle::Finished { .. }) => {
                self.idle_turn = None;
                self.approval_active = false;
                if std::mem::take(&mut self.compacted_in_turn) {
                    self.broadcast_meta(self.context_limit_tokens())?;
                }
            }
            Some(TurnLifecycle::Started { .. }) | None => {}
        }
        let routine_completion = self.observe_routine_event(event);
        if let Some((active, mut status, failure)) = routine_completion {
            if matches!(event.msg, EventMsg::TurnAborted(_))
                && self.bots.storage.run_cancel_requested(active.run.id())?
            {
                status = RoutineRunStatus::Cancelled;
            }
            let (message, class) = match failure {
                Some(failure) => (Some(failure.message), failure.class),
                None if status == RoutineRunStatus::Succeeded => {
                    (self.report.take().map(|(_, message)| message), None)
                }
                None => (None, None),
            };
            self.bots.finish_run(active.run, status, message, class)?;
        }
        if let Some(activity) = next_activity {
            self.set_activity(activity).await?;
            self.broadcast_sessions()
                .await
                .map_err(|rejection| Error::Internal(rejection.message.to_string()))?;
        } else if matches!(
            event.msg,
            EventMsg::Frontend(FrontendEvent::OpenSession { .. })
        ) {
            // A manual fork is durable before this event and has no turn activity of its own.
            let (sessions, approvals) =
                gateway_catalog(&self.checkpoints, &self.activities).await?;
            crate::host::send_catalog(&self.gateway_events, sessions, approvals);
        }

        self.settle_idle().await;
        Ok(())
    }

    pub(super) fn project_and_publish(
        &mut self,
        journal: JournalEvent,
        delivery: JournalDelivery,
    ) -> Result<Option<SharedFrame>> {
        validate_gateway_event(&journal.event.msg)?;
        let sequence_kind = classify_journal_sequence(self.sequence, journal.sequence, delivery)?;
        let sequence = journal.sequence;
        if crate::host::bot_events::projects_to_bot(&journal.event.msg) {
            self.bots.mark_session_dirty(self.running.session_id())?;
            self.telemetry.notify.notify_one();
        }
        let (mut record, blocks) = project_record(&*self.running, journal);
        let transcript = if sequence_kind == JournalSequence::Next {
            self.transcript.apply_with_metrics(
                sequence,
                record.recorded_at_ms,
                &record.event,
                &record.stream_metrics,
                blocks,
            )
        } else {
            Vec::new()
        };
        super::super::replay::strip_streamed_text(&mut record, &transcript);
        let run_stats =
            if delivery == JournalDelivery::Live && sequence_kind == JournalSequence::Next {
                self.running.run_stats(sequence)
            } else {
                None
            };
        let frame = ServerFrame::new(ServerMessage::AgentEvent {
            session_id: self.running.session_id().share(),
            record,
            transcript,
            run_stats,
        });
        let entry = ReplayEntry::new(frame)?;
        let frame = &entry.frame;
        if let ServerMessage::AgentEvent { record, .. } = &frame.message {
            crate::wire::apply_session_widget_event(&mut self.widgets, &record.event.msg);
            super::super::replay::update_token_usage(&mut self.token_usage, &record.event.msg);
            if let EventMsg::TokenCount(count) = &record.event.msg
                && let Some(usage) = &count.info
            {
                self.telemetry
                    .note_context(self.running.session_id(), usage);
            }
            if let EventMsg::AssistantMessage(message) = &record.event.msg {
                compact_replay_deltas(
                    &mut self.replay,
                    &mut self.replay_bytes,
                    &message.model_step_id,
                );
            }
        }
        if sequence_kind == JournalSequence::AlreadyLoaded {
            return Ok(None);
        }
        self.work_activity.mark();
        let truncated = record_and_publish(
            &mut self.replay,
            &mut self.replay_bytes,
            &self.events,
            entry.clone(), // rules-allow: the replay records the entry while the caller receives its Arc-backed frame
            delivery != JournalDelivery::Live,
        );
        if truncated {
            self.transcript.trim_before(
                self.replay
                    .front()
                    .and_then(|entry| event_sequence(&entry.frame))
                    .unwrap_or_else(|| sequence.saturating_add(1)),
            );
        }
        self.sequence = sequence;
        Ok(Some(entry.frame))
    }

    pub(super) fn observe_routine_event(
        &mut self,
        event: &Event,
    ) -> Option<(ActiveRoutine, RoutineRunStatus, Option<super::TurnFailure>)> {
        let active = self.active_routine.as_mut()?;
        if let EventMsg::Error(error) = &event.msg {
            // Keep the first failure until a later completion event persists the routine result.
            active
                .failure
                .get_or_insert_with(|| super::TurnFailure::of(error));
            return None;
        }
        let completion = match turn_lifecycle(&event.msg)? {
            TurnLifecycle::Started { turn_id }
                if event.submission_id.as_ref() == Some(&active.submission_id) =>
            {
                active.turn_id = Some(Arc::clone(turn_id));
                None
            }
            TurnLifecycle::Finished {
                turn_id,
                abort_reason,
            } if active.turn_id.as_ref() == Some(turn_id) => {
                Some(match (active.failure.take(), abort_reason) {
                    (Some(failure), _) => (RoutineRunStatus::Failed, Some(failure)),
                    (None, Some(reason)) => (
                        RoutineRunStatus::Failed,
                        Some(super::TurnFailure {
                            message: Arc::clone(reason),
                            class: None,
                        }),
                    ),
                    (None, None) => (RoutineRunStatus::Succeeded, None),
                })
            }
            _ => None,
        };
        let (status, failure) = completion?;
        self.active_routine
            .take()
            .map(|active| (active, status, failure))
    }

    fn context_limit_tokens(&self) -> Option<i64> {
        self.running
            .session()
            .model
            .model_context_window
            .map(|window| self.running.context_limit(window))
    }

    /// Sends the chat's capability metadata after an event changed it.
    fn broadcast_meta(&self, context_limit_tokens: Option<i64>) -> Result<()> {
        self.broadcast(ServerMessage::SessionMetaChanged {
            session_id: self.running.session_id().share(),
            contributions: self.running.contributions()?,
            context_limit_tokens,
        });
        Ok(())
    }

    pub(super) async fn ready(&self) -> Result<SessionReadyPayload> {
        // Checkpoint reads stay in sequence on one SQLite lane; only Git overlaps them. A runtime
        // failure still wins at once; a pin failure keeps its place after the contributions below.
        let checkpoint = async {
            let runtime =
                self.running.runtime_state().await?.ok_or_else(|| {
                    Error::Internal("the running session has no checkpoint".into())
                })?;
            Ok::<_, Error>((runtime, self.message_pins().await))
        };
        let git = async {
            Ok(if self.spec.workspace.is_some() {
                git_status(self.running.sandbox()).await
            } else {
                None
            })
        };
        let ((runtime, pinned_messages), git) = tokio::try_join!(checkpoint, git)?;
        let context_limit_tokens = self.context_limit_tokens();
        Ok(SessionReadyPayload {
            active_turn_ids: runtime
                .active_turn
                .filter(|active| self.idle_turn.as_ref() != Some(&active.turn_id))
                .map(|active| active.turn_id)
                .into_iter()
                .collect(),
            pending_approvals: runtime
                .undecided_approval
                .into_iter()
                .map(|mut request| {
                    self.running.preview_approvals(&mut request);
                    request
                })
                .collect(),
            latest_sequence: self.sequence,
            workspace: self.spec.workspace_info(),
            attached_folders: self.spec.attached_folders.clone(), // rules-allow: the ready payload owns a snapshot while the spec stays in state
            git,
            session: Arc::clone(self.running.session()),
            contributions: self.running.contributions()?,
            widgets: self.widgets.clone(), // rules-allow: the ready payload owns a snapshot of shared widget handles
            context_limit_tokens,
            token_usage: self.token_usage.as_ref().map(Arc::clone),
            active_message_delivery: self.running.active_message_delivery(),
            run_stats: Arc::new(runtime.stats),
            pinned_messages: pinned_messages?,
            memory: self.spec.memory,
        })
    }

    async fn message_pins(&self) -> Result<BTreeSet<MessageTarget>> {
        Ok(self
            .checkpoints
            .load_state(self.running.session_id(), MESSAGE_PINS_KEY)
            .await?
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default())
    }

    pub(super) async fn set_message_pinned(
        &self,
        target: MessageTarget,
        pinned: bool,
    ) -> std::result::Result<(), Rejection> {
        let mut pins = self.message_pins().await.map_err(internal)?;
        let changed = if pinned {
            self.require_assistant_message(target).await?;
            pins.insert(target)
        } else {
            pins.remove(&target)
        };
        if !changed {
            return Ok(());
        }
        self.checkpoints
            .save_state(
                self.running.session_id(),
                MESSAGE_PINS_KEY,
                &serde_json::to_value(&pins).map_err(internal)?,
            )
            .await
            .map_err(internal)?;
        self.broadcast(ServerMessage::MessagePinsChanged {
            session_id: self.running.session_id().share(),
            pinned_messages: pins,
        });
        Ok(())
    }

    async fn require_assistant_message(
        &self,
        target: MessageTarget,
    ) -> std::result::Result<(), Rejection> {
        let page = self
            .checkpoints
            .transcript_page(
                self.running.session_id(),
                TranscriptPageRequest {
                    before_sequence: target.checkpoint_sequence.checked_add(1),
                    max_batches: 1,
                },
            )
            .await
            .map_err(internal)?;
        let is_assistant = page
            .batches
            .first()
            .filter(|batch| batch.sequence == target.checkpoint_sequence)
            .and_then(|batch| batch.items.get(target.batch_item_count.get() - 1))
            .is_some_and(|item| item.get("role").and_then(Value::as_str) == Some("assistant"));
        if is_assistant {
            Ok(())
        } else {
            Err(Rejection::new(
                "invalid_message_target",
                "only assistant messages in this chat can be pinned",
            ))
        }
    }

    pub(super) async fn switch_git_branch(
        &mut self,
        branch: &str,
    ) -> std::result::Result<(), Rejection> {
        self.require_idle()?;
        switch_workspace_branch(self.running.sandbox(), branch).await?;
        self.broadcast_changed().await
    }

    pub(super) async fn broadcast_changed(&mut self) -> std::result::Result<(), Rejection> {
        let payload = self.ready().await.map_err(internal)?;
        let ready = ServerFrame::new(ServerMessage::SessionChanged { payload });
        let pending = std::mem::take(&mut self.pending_startup);
        publish_ready_and_pending(&self.events, ready, pending);
        Ok(())
    }

    pub(super) async fn broadcast_sessions(&self) -> std::result::Result<(), Rejection> {
        let (sessions, approvals) = activity_catalog(&self.checkpoints, &self.activities)
            .await
            .map_err(internal)?;
        crate::host::send_catalog(&self.gateway_events, sessions, approvals);
        Ok(())
    }

    pub(super) fn activity_for_event(&mut self, event: &EventMsg) -> Option<SessionActivity> {
        match event {
            EventMsg::TurnStarted(turn) if turn.idle => None,
            EventMsg::TurnStarted(turn) => {
                self.turn_error = None;
                Some(SessionActivity {
                    state: SessionActivityState::Running,
                    turn_id: Some(Arc::clone(&turn.turn_id)),
                    started_at: Some(Utc::now().timestamp()),
                    ..SessionActivity::default()
                })
            }
            EventMsg::ExecApprovalRequest(request) => Some(SessionActivity {
                state: SessionActivityState::AwaitingApproval,
                turn_id: Some(Arc::clone(&request.turn_id)),
                approval_request_id: Some(Arc::clone(&request.id)),
                started_at: self
                    .activity
                    .started_at
                    .or_else(|| Some(Utc::now().timestamp())),
                ..SessionActivity::default()
            }),
            EventMsg::Error(error) if self.idle_turn.is_some() => {
                self.turn_error = Some(super::TurnFailure::of(error));
                None
            }
            EventMsg::Error(error) if self.activity.state == SessionActivityState::Idle => {
                self.turn_error = None;
                Some(SessionActivity {
                    last_outcome: Some(ExecutionOutcome::Failed),
                    message: Some(Arc::clone(&error.message)),
                    failure: error.failure,
                    ..SessionActivity::default()
                })
            }
            EventMsg::Error(error) => {
                self.turn_error = Some(super::TurnFailure::of(error));
                None
            }
            EventMsg::TurnComplete(turn) if turn.idle => {
                self.turn_error = None;
                None
            }
            EventMsg::TurnComplete(_) => Some(completed_activity(
                self.turn_error.take(),
                self.last_assistant_text.as_deref(),
            )),
            EventMsg::TurnAborted(turn) if turn.idle => {
                self.turn_error = None;
                None
            }
            EventMsg::TurnAborted(turn) => {
                let error = self.turn_error.take();
                Some(SessionActivity {
                    last_outcome: Some(if error.is_some() {
                        ExecutionOutcome::Failed
                    } else {
                        ExecutionOutcome::Aborted
                    }),
                    failure: error.as_ref().and_then(|error| error.class),
                    message: Some(
                        error.map_or_else(|| Arc::clone(&turn.reason), |error| error.message),
                    ),
                    ..SessionActivity::default()
                })
            }
            EventMsg::Frontend(
                FrontendEvent::Widget { .. } | FrontendEvent::RemoveWidget { .. },
            ) => {
                ((self.activity.attention, self.activity.running_commands)
                    != super::super::replay::widget_counts(&self.widgets))
                .then(|| self.activity.clone()) // rules-allow: the catalog receives its own copy of the refreshed activity
            }
            _ => None,
        }
    }

    pub(super) async fn resume_activity(&mut self) -> Result<()> {
        let current = &self.activity;
        if current.state != SessionActivityState::AwaitingApproval {
            return Ok(());
        }
        let resumed = SessionActivity {
            state: SessionActivityState::Running,
            turn_id: current.turn_id.as_ref().map(Arc::clone),
            started_at: current.started_at,
            ..SessionActivity::default()
        };
        self.set_activity(resumed).await?;
        self.broadcast_sessions()
            .await
            .map_err(|rejection| Error::Internal(rejection.message.to_string()))
    }

    pub(super) async fn fail_activity(&mut self, message: &str) -> Result<()> {
        if self.activity.state == SessionActivityState::Idle {
            return Ok(());
        }
        self.set_activity(SessionActivity {
            last_outcome: Some(ExecutionOutcome::Failed),
            message: Some(message.into()),
            ..SessionActivity::default()
        })
        .await?;
        self.broadcast_sessions()
            .await
            .map_err(|rejection| Error::Internal(rejection.message.to_string()))
    }

    pub(super) async fn set_activity(&mut self, mut activity: SessionActivity) -> Result<()> {
        (activity.attention, activity.running_commands) =
            super::super::replay::widget_counts(&self.widgets);
        update_session_activity(
            &self.checkpoints,
            &self.activities,
            self.running.session_id(),
            activity.clone(), // rules-allow: the catalog and this actor each keep the activity
        )
        .await?;
        self.activity = activity;
        Ok(())
    }

    pub(super) fn broadcast(&self, message: ServerMessage) {
        if let Err(error) = self
            .events
            .send(SharedFrame::new(ServerFrame::new(message)))
        {
            tracing::debug!(%error, "session frame had no subscribers");
        }
    }

    pub(super) fn require_idle(&self) -> std::result::Result<(), Rejection> {
        if self.is_idle() {
            Ok(())
        } else {
            Err(Rejection::new(
                "agent_busy",
                "finish or interrupt the active turn before changing gateway state",
            ))
        }
    }

    /// Releases what an idle chat no longer holds: the desktop and its idle waiters.
    pub(super) async fn settle_idle(&mut self) {
        if !self.is_idle() {
            return;
        }
        self.running.sandbox().release_desktop_use().await;
        for waiter in self.idle_waiters.drain(..) {
            if waiter.send(()).is_err() {
                tracing::debug!("idle waiter stopped waiting");
            }
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        self.pending_turns == 0
            && self.admissions.is_empty()
            && !self.approval_active
            && self.active_routine.is_none()
    }
}

const MAX_ACTIVITY_MESSAGE_BYTES: usize = 512;
const MESSAGE_PINS_KEY: &str = "message_pins.v1";

fn completed_activity(
    error: Option<super::TurnFailure>,
    final_answer: Option<&str>,
) -> SessionActivity {
    let failed = error.is_some();
    SessionActivity {
        last_outcome: Some(if failed {
            ExecutionOutcome::Failed
        } else {
            ExecutionOutcome::Completed
        }),
        failure: error.as_ref().and_then(|error| error.class),
        message: error
            .map(|error| error.message)
            .or_else(|| final_answer.map(bounded_activity_message)),
        ..SessionActivity::default()
    }
}

fn bounded_activity_message(message: &str) -> Arc<str> {
    message
        .split_at_checked(message.floor_char_boundary(MAX_ACTIVITY_MESSAGE_BYTES))
        .map_or(message, |(head, _)| head)
        .into()
}

fn account_turn_event(
    pending_turns: &mut usize,
    pending_messages: &mut HashSet<Arc<str>>,
    event: &Event,
) {
    match &event.msg {
        EventMsg::TurnStarted(_) => {
            let reserved = event
                .submission_id
                .as_deref()
                .is_some_and(|submission_id| pending_messages.remove(submission_id));
            if !reserved {
                *pending_turns = pending_turns.saturating_add(1);
            }
        }
        EventMsg::Message(message)
            if message.delivery == mobius::protocol::MessageDelivery::Queue => {}
        EventMsg::Message(_) | EventMsg::SubmissionRejected(_) => {
            if event
                .submission_id
                .as_deref()
                .is_some_and(|submission_id| pending_messages.remove(submission_id))
            {
                *pending_turns = pending_turns.saturating_sub(1);
            }
        }
        EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) => {
            *pending_turns = pending_turns.saturating_sub(1);
        }
        _ => {}
    }
}

fn assistant_text(message: &mobius::protocol::AssistantMessageEvent) -> Option<String> {
    let text = message
        .content
        .iter()
        .filter(|content| content.phase == ModelStepContentPhase::FinalAnswer)
        .map(|content| content.text.as_str())
        .collect::<String>();
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod accounting_tests {
    use super::*;
    use mobius::protocol::{
        MessageAuthor, MessageDelivery, MessageEvent, SubmissionRejectedEvent, TurnCompleteEvent,
        TurnStartedEvent,
    };

    fn event(submission_id: &str, msg: EventMsg) -> Event {
        Event {
            submission_id: Some(submission_id.into()),
            msg,
        }
    }

    fn message(delivery: MessageDelivery) -> EventMsg {
        EventMsg::Message(MessageEvent {
            author: MessageAuthor::Source {
                cause_id: None,
                ancestry: Vec::new(),
                message_id: "message-1".into(),
                source: mobius::protocol::MessageSource::Session {
                    session_id: mobius::SessionId::new("reviewer").unwrap(),
                },
                handle: "reviewer".into(),
                symbol: None,
            },
            delivery,
            text: "Review this".into(),
            attachments: Vec::new(),
            reply: None,
            message_target: None,
        })
    }

    #[test]
    fn queued_message_keeps_the_execution_reserved_until_its_turn_finishes() {
        let mut pending_turns = 2;
        let mut messages = HashSet::from(["queued".into()]);
        for event in [
            event("queued", message(MessageDelivery::Queue)),
            event(
                "active",
                EventMsg::TurnComplete(TurnCompleteEvent {
                    idle: false,
                    turn_id: "active".into(),
                }),
            ),
            event(
                "queued",
                EventMsg::TurnStarted(TurnStartedEvent {
                    idle: false,
                    turn_id: "next".into(),
                    model_context_window: None,
                }),
            ),
        ] {
            account_turn_event(&mut pending_turns, &mut messages, &event);
            assert!(
                pending_turns > 0,
                "queued work must keep the old execution reserved"
            );
        }
        account_turn_event(
            &mut pending_turns,
            &mut messages,
            &event(
                "queued",
                EventMsg::TurnComplete(TurnCompleteEvent {
                    idle: false,
                    turn_id: "next".into(),
                }),
            ),
        );
        assert_eq!(pending_turns, 0);
        assert!(messages.is_empty());
    }

    #[test]
    fn rejection_releases_its_message_reservation() {
        let mut pending_turns = 1;
        let mut messages = HashSet::from(["message-1".into()]);

        account_turn_event(
            &mut pending_turns,
            &mut messages,
            &event(
                "message-1",
                EventMsg::SubmissionRejected(SubmissionRejectedEvent {
                    message: "rejected".into(),
                }),
            ),
        );

        assert_eq!(pending_turns, 0);
        assert!(messages.is_empty());
    }
}
