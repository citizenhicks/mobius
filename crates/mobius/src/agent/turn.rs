mod model;
mod streaming;

use std::sync::Arc;

use uuid::Uuid;

use super::Runner;
use super::SubmissionInbox;
use super::input::{ActiveRoute, Wait};
use super::unix_timestamp_ms;
use crate::backend::checkpoint::{
    ActiveExecution, ExecutionPhase, QueuedMessage, TurnEndReason, outcome_of,
};
use crate::middleware::{PreparedMessage, TurnEndContext};
use crate::protocol::{
    ErrorEvent, Event, EventMsg, MessageAuthor, MessageTarget, TokenCountEvent, TokenUsageInfo,
    TurnAbortedEvent, TurnCompleteEvent, TurnStartedEvent,
};
use crate::{Error, Result};

pub(super) struct SubmissionDrain {
    pub(super) input_changed: bool,
    pub(super) interrupted: Option<Arc<str>>,
}

impl Runner {
    pub(super) fn turn_identity<'a>(
        &'a self,
        turn_id: &'a str,
    ) -> Result<crate::middleware::TurnIdentity<'a>> {
        Ok(self.runtime.turn_identity(turn_id, self.active_author()?))
    }

    pub(super) fn active_author(&self) -> Result<&Arc<MessageAuthor>> {
        self.state
            .active_execution
            .as_ref()
            .map(|execution| &execution.author)
            .ok_or_else(|| Error::Checkpoint("active turn has no initiating message".into()))
    }

    /// Whether the active execution was started by an idle wake-up.
    pub(super) fn active_idle(&self) -> bool {
        self.state
            .active_execution
            .as_ref()
            .is_some_and(|execution| execution.idle)
    }

    pub(super) async fn stop_resumed_turn_at_session_start(&mut self) -> Result<()> {
        let Some(reason) = self.pending_session_start_stop.take() else {
            return Ok(());
        };
        let Some(execution) = self.state.active_execution.as_ref() else {
            return Ok(());
        };
        let submission_id = Arc::clone(&execution.submission_id);
        let turn_id = Arc::clone(&execution.turn_id);
        self.abort_with_events(
            &submission_id,
            &turn_id,
            TurnEndReason::StoppedOnResume,
            Some(&reason),
            Vec::new(),
        )
        .await
    }

    pub(super) async fn ready_or_aborted<T>(
        &mut self,
        wait: Wait<T>,
        turn_id: &Arc<str>,
    ) -> Result<Option<T>> {
        match wait {
            Wait::Ready { value, .. } => Ok(Some(value)),
            Wait::Interrupted { submission_id } => {
                self.interrupt(&submission_id, turn_id).await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn fail_turn(&mut self, submission_id: &Arc<str>, error: Error) -> Result<()> {
        self.fail_turn_with_events(submission_id, error, Vec::new())
            .await
    }

    pub(super) async fn fail_turn_with_events(
        &mut self,
        submission_id: &Arc<str>,
        error: Error,
        mut events: Vec<Event>,
    ) -> Result<()> {
        let Some(turn_id) = self
            .state
            .active_execution
            .as_ref()
            .map(|execution| Arc::clone(&execution.turn_id))
        else {
            return Err(error);
        };
        let mut event = ErrorEvent::from_error(&error);
        event.reply_retry = self
            .state
            .failed_reply
            .as_ref()
            .filter(|failed| failed.offer.submission_id == *submission_id)
            .map(|failed| Arc::clone(&failed.offer));
        let end_reason = TurnEndReason::of(&error);
        // A vanished frontend is described by its label; every other failure by its error.
        let detail =
            (end_reason != TurnEndReason::FrontendDisconnected).then(|| Arc::clone(&event.message));
        events.push(turn_event(submission_id, EventMsg::Error(event)));
        self.abort_with_events(
            submission_id,
            &turn_id,
            end_reason,
            detail.as_deref(),
            events,
        )
        .await
    }

    pub(super) async fn start_message_turn(
        &mut self,
        inbox: &mut SubmissionInbox,
        mut message: PreparedMessage,
    ) -> Result<()> {
        let author = match &message.event {
            EventMsg::Message(event) => Arc::new(event.author.clone()), // rules-allow: the turn keeps the author while the message moves on
            _ => return Err(Error::Checkpoint("prepared message has no author".into())),
        };
        let turn_id: Arc<str> = Uuid::new_v4().to_string().into();
        let mut hook_messages = Vec::new();
        let submitted = self
            .config
            .middleware
            .message_submit(
                self.runtime.turn_identity(&turn_id, &author),
                &message,
                &mut hook_messages,
                &self.state.delivered_once,
            )
            .await?;
        let submission_id = std::mem::take(&mut message.submission_id);
        let mut events = vec![turn_event(
            &submission_id,
            EventMsg::TurnStarted(TurnStartedEvent {
                idle: false,
                turn_id: Arc::clone(&turn_id),
                model_context_window: Some(self.config.context_window),
            }),
        )];
        events.extend(turn_events(&submission_id, hook_messages));
        events.extend(turn_events(
            &submission_id,
            std::mem::take(&mut message.boundary_events),
        ));
        if let Some(rejection) = submitted.rejection {
            let (queue_index, queued_message) =
                self.consume_turn_message(&submission_id, Arc::clone(&turn_id), author)?;
            let result = self
                .abort_with_events(
                    &submission_id,
                    &turn_id,
                    TurnEndReason::Rejected,
                    Some(&rejection),
                    events,
                )
                .await;
            if result.is_err() {
                self.state
                    .make_mut()
                    .pending_messages
                    .insert(queue_index, queued_message);
            }
            return result;
        }
        let mut model_input = message.input;
        crate::backend::model::prepare_turn_input(
            self.state.context.as_slice().into(),
            &mut model_input,
        );
        let checkpoint_sequence = self.state.next_sequence()?;
        let target = message.event.message_target_mut().ok_or_else(|| {
            Error::Checkpoint("prepared input event has no message target".into())
        })?;
        *target = Some(MessageTarget {
            checkpoint_sequence,
            batch_item_count: std::num::NonZeroUsize::MIN
                .saturating_add(self.transcript_delta.len()),
        });
        if submitted.show_message {
            events.push(turn_event(&submission_id, message.event));
        }
        // Retain the removed item at its original position until turn-start publication succeeds.
        let (queue_index, queued_message) =
            self.consume_turn_message(&submission_id, Arc::clone(&turn_id), author)?;
        let previous_failed_reply = self.state.make_mut().failed_reply.take();
        let context_len = self.state.context.len();
        let transcript_len = self.transcript_delta.len();
        let had_first_user_message = self.state.first_user_message.is_some();
        let state = self.state.make_mut();
        Arc::make_mut(&mut state.context).extend(
            submitted
                .input
                .into_iter()
                .filter(|item| {
                    crate::middleware::delivery_once::accept(&mut state.delivered_once, item)
                })
                .map(Arc::new),
        );
        if self.state.first_user_message.is_none()
            && let Some(title_seed) = message.title_seed.take()
        {
            self.state.make_mut().first_user_message = Some(title_seed);
        }
        self.push_context(model_input);
        if let Err(error) = self.persist_with_events(events, None).await {
            let state = self.state.make_mut();
            state.pending_messages.insert(queue_index, queued_message);
            crate::middleware::delivery_once::rollback(
                &mut state.delivered_once,
                state.context.get(context_len..).unwrap_or_default(),
            );
            Arc::make_mut(&mut self.state.make_mut().context).truncate(context_len);
            self.transcript_delta.truncate(transcript_len);
            if !had_first_user_message {
                self.state.make_mut().first_user_message = None;
            }
            self.state.make_mut().failed_reply = previous_failed_reply;
            self.state.make_mut().active_execution = None;
            return Err(error);
        }
        drop(queued_message);
        self.continue_turn(inbox, &submission_id, &turn_id).await
    }

    /// Removes the turn's queued message and begins its execution, putting the message back
    /// if the turn cannot begin. The caller restores it if publishing the start fails.
    fn consume_turn_message(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: Arc<str>,
        author: Arc<MessageAuthor>,
    ) -> Result<(usize, QueuedMessage)> {
        let (queue_index, queued_message) = self
            .config
            .middleware
            .consume_next_turn(&mut self.state.make_mut().pending_messages, submission_id)?;
        if let Err(error) = self.begin_turn(submission_id, turn_id, author) {
            self.state
                .make_mut()
                .pending_messages
                .insert(queue_index, queued_message);
            return Err(error);
        }
        Ok((queue_index, queued_message))
    }

    /// Starts a hidden turn for idle-timer subscribers. A message staged into it makes it a
    /// normal turn; otherwise it completes after the idle hooks without a model step.
    pub(super) async fn run_idle_turn(&mut self, inbox: &mut SubmissionInbox) -> Result<()> {
        let submission_id: Arc<str> = Uuid::new_v4().to_string().into();
        let turn_id: Arc<str> = Uuid::new_v4().to_string().into();
        self.begin_turn(
            &submission_id,
            Arc::clone(&turn_id),
            Arc::new(MessageAuthor::User),
        )?;
        if let Some(execution) = self.state.make_mut().active_execution.as_mut() {
            execution.idle = true;
        }
        let started = turn_event(
            &submission_id,
            EventMsg::TurnStarted(TurnStartedEvent {
                idle: true,
                turn_id: Arc::clone(&turn_id),
                model_context_window: Some(self.config.context_window),
            }),
        );
        if let Err(error) = self.persist_with_events(vec![started], None).await {
            self.state.make_mut().active_execution = None;
            return Err(error);
        }
        if let Err(error) = self.continue_turn(inbox, &submission_id, &turn_id).await {
            self.fail_turn(&submission_id, error).await?;
        }
        Ok(())
    }

    pub(super) async fn retry_reply(
        &mut self,
        inbox: &mut SubmissionInbox,
        submission_id: Arc<str>,
        step_id: &str,
    ) -> Result<()> {
        let Some(failed) = self.state.failed_reply.as_ref().filter(|failed| {
            failed.offer.step_id.as_ref() == step_id
                && failed.offer.route == self.runtime.model_route
                && failed.context_epoch == self.state.context_epoch
                && failed.context_count == self.state.context.len()
        }) else {
            return self
                .emit(
                    submission_id,
                    EventMsg::Warning(crate::protocol::WarningEvent {
                        message: "This reply is no longer available to retry.".into(),
                    }),
                )
                .await;
        };
        let previous = super::LiveCheckpoint(Arc::clone(&self.state.0));
        let turn_id = Arc::clone(&failed.offer.turn_id);
        let retry_of = Arc::clone(&failed.offer.step_id);
        let next_step = failed.step_index;
        let stop_hook = failed.stop_hook_active;
        let author = Arc::clone(&failed.author);
        self.begin_turn(&submission_id, Arc::clone(&turn_id), author)?;
        let state = self.state.make_mut();
        state.failed_reply = None;
        let active = state
            .active_execution
            .as_mut()
            .ok_or_else(|| Error::Checkpoint("missing retry execution".into()))?;
        active.retry_of = Some(retry_of);
        active.next_model_step = next_step;
        active.stop_hook_active = stop_hook;
        let started = turn_event(
            &submission_id,
            EventMsg::TurnStarted(TurnStartedEvent {
                idle: false,
                turn_id: Arc::clone(&turn_id),
                model_context_window: Some(self.config.context_window),
            }),
        );
        if let Err(error) = self.persist_with_events(vec![started], None).await {
            self.state = previous;
            return Err(error);
        }
        drop(previous);
        self.turn_end_turn_id = None;
        if let Err(error) = self.continue_turn(inbox, &submission_id, &turn_id).await {
            self.fail_turn(&submission_id, error).await?;
        }
        Ok(())
    }

    fn begin_turn(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: Arc<str>,
        author: Arc<MessageAuthor>,
    ) -> Result<()> {
        if self.state.active_execution.is_some() {
            return Err(Error::Checkpoint(
                "cannot start a turn while another execution is active".into(),
            ));
        }
        self.state.make_mut().active_execution = Some(ActiveExecution {
            submission_id: Arc::clone(submission_id),
            author,
            turn_id,
            started_at_ms: unix_timestamp_ms()?,
            model_calls: 0,
            tool_calls: 0,
            failed_tool_calls: 0,
            usage: crate::protocol::TokenUsage::default(),
            tool_step_id: None,
            retry_of: None,
            next_model_step: 0,
            stop_hook_active: false,
            phase: ExecutionPhase::Model,
            idle: false,
        });
        Ok(())
    }

    pub(super) async fn drain_submissions(
        &mut self,
        inbox: &mut SubmissionInbox,
        turn_id: &Arc<str>,
    ) -> Result<SubmissionDrain> {
        let cutoff = inbox.cutoff()?;
        let mut input_changed = false;
        while inbox.last_sequence < cutoff {
            let submission = inbox.recv().await.ok_or_else(|| {
                Error::Stopped("agent submission channel closed before terminal cutoff".into())
            })?;
            match self
                .route_active_submission(submission, turn_id, None)
                .await?
            {
                ActiveRoute::Interrupted { submission_id } => {
                    return Ok(SubmissionDrain {
                        input_changed,
                        interrupted: Some(submission_id),
                    });
                }
                ActiveRoute::Continue {
                    input_changed: changed,
                } => {
                    input_changed |= changed;
                }
                ActiveRoute::Approval { .. } => {}
            }
        }
        Ok(SubmissionDrain {
            input_changed,
            interrupted: None,
        })
    }

    pub(super) fn usage_event(&self, submission_id: &Arc<str>) -> Event {
        let last = self.state.last_usage.unwrap_or_default();
        // A model step's own usage scales the parts its request was built from.
        let window = self.config.context_window;
        let context = self
            .context_estimate
            .filter(|_| self.state.last_usage.is_some())
            .map(|estimate| {
                let buffer = window - self.config.middleware.context_limit(window);
                estimate.breakdown(last.input_tokens, buffer, window)
            });
        turn_event(
            submission_id,
            EventMsg::TokenCount(TokenCountEvent {
                info: Some(TokenUsageInfo {
                    context,
                    total_token_usage: self.state.total_usage,
                    context_used: last.context_used(),
                    last_token_usage: last,
                    model_context_window: Some(self.config.context_window),
                }),
                rate_limits: None,
            }),
        )
    }

    async fn complete_turn(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
        events: Vec<Event>,
    ) -> Result<()> {
        self.finish_turn(
            submission_id,
            turn_id,
            None,
            EventMsg::TurnComplete(TurnCompleteEvent {
                idle: self.active_idle(),
                turn_id: Arc::clone(turn_id),
            }),
            events,
        )
        .await
    }

    pub(super) async fn interrupt(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
    ) -> Result<()> {
        self.abort(submission_id, turn_id, TurnEndReason::Interrupted)
            .await
    }

    /// Ends the turn for a reason whose label says all there is to say.
    pub(super) async fn abort(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
        end_reason: TurnEndReason,
    ) -> Result<()> {
        self.abort_with_events(submission_id, turn_id, end_reason, None, Vec::new())
            .await
    }

    /// Ends the turn for `end_reason`; `detail` is display text when its label does not say enough.
    async fn abort_with_events(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
        end_reason: TurnEndReason,
        detail: Option<&str>,
        mut events: Vec<Event>,
    ) -> Result<()> {
        let reason = detail.unwrap_or_else(|| end_reason.label());
        let previous_state = super::LiveCheckpoint(Arc::clone(&self.state.0));
        let transcript_len = self.transcript_delta.len();
        let result = async {
            events.extend(
                self.finish_pending_tools(submission_id, turn_id, reason)
                    .await?,
            );
            self.state.make_mut().active_model_step = None;
            self.state.make_mut().pending_approval = None;
            self.finish_turn(
                submission_id,
                turn_id,
                Some(end_reason),
                EventMsg::TurnAborted(TurnAbortedEvent {
                    idle: self.active_idle(),
                    turn_id: Arc::clone(turn_id),
                    end_reason: Some(end_reason),
                    reason: reason.into(),
                }),
                events,
            )
            .await
        }
        .await;
        if result.is_err() {
            self.state = previous_state;
            self.transcript_delta.truncate(transcript_len);
        }
        result
    }

    async fn finish_turn(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
        end_reason: Option<TurnEndReason>,
        terminal: EventMsg,
        mut events: Vec<Event>,
    ) -> Result<()> {
        self.config.middleware.finish_message_turn(
            &mut self.state.make_mut().pending_messages,
            turn_id,
            outcome_of(end_reason),
        )?;
        events.extend(self.turn_end_events(submission_id, turn_id).await?);
        events.push(turn_event(submission_id, terminal));
        self.approval_pause = None;
        self.finish_and_persist_execution(end_reason, events)
            .await?;
        Ok(())
    }

    async fn turn_end_events(
        &mut self,
        submission_id: &Arc<str>,
        turn_id: &Arc<str>,
    ) -> Result<Vec<Event>> {
        if self.turn_end_turn_id.as_deref() == Some(turn_id) {
            return Ok(Vec::new());
        }
        self.turn_end_turn_id = Some(Arc::clone(turn_id));
        let mut messages = Vec::new();
        self.config
            .middleware
            .turn_end(TurnEndContext {
                session_id: &self.runtime.session_id,
                turn_id,
                owner: None,
                idle: self.active_idle(),
                events: &mut messages,
            })
            .await?;
        if !self.active_idle() {
            self.idle.reset();
        }
        self.catalog.finish_tool_turn(turn_id)?;
        Ok(turn_events(submission_id, messages).collect())
    }
}

pub(super) fn turn_event(submission_id: &Arc<str>, msg: EventMsg) -> Event {
    Event {
        submission_id: Some(Arc::clone(submission_id)),
        msg,
    }
}

/// Tags each message with its submission.
pub(super) fn turn_events(
    submission_id: &Arc<str>,
    messages: impl IntoIterator<Item = EventMsg>,
) -> impl Iterator<Item = Event> {
    messages
        .into_iter()
        .map(move |msg| turn_event(submission_id, msg))
}
