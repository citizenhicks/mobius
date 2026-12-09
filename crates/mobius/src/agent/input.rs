use crate::SessionId;
use std::future::Future;
use std::sync::Arc;

use crate::Error;
use crate::Result;
use crate::backend::checkpoint::QueuedMessage;
use crate::middleware::ActiveCommandContext;
use crate::middleware::MessageQueue;
use crate::middleware::MessageRouteContext;
use crate::middleware::MiddlewareStack;
use crate::middleware::SubmissionResult;
use crate::protocol::ActiveMessageDelivery;
use crate::protocol::Event;
use crate::protocol::EventMsg;
use crate::protocol::MessageSubmission;
use crate::protocol::Op;
use crate::protocol::ReviewDecision;
use crate::protocol::Submission;
use crate::protocol::SubmissionRejectedEvent;
use crate::protocol::WarningEvent;

use super::EventRecorder;
use super::FRONTEND_DISCONNECTED_REASON;
use super::Runner;
use super::SubmissionInbox;
use super::{AdmissionReply, MessageAcceptance, ReceivedSubmission};

pub(super) enum Wait<T> {
    Ready { value: T, input_changed: bool },
    Interrupted { submission_id: Arc<str> },
}

pub(super) enum ActiveRoute {
    Continue {
        input_changed: bool,
    },
    Interrupted {
        submission_id: Arc<str>,
    },
    Approval {
        submission_id: Arc<str>,
        decision: ReviewDecision,
    },
}

struct ActiveChange {
    submission_id: Arc<str>,
    pending_messages: Vec<QueuedMessage>,
    events: Vec<EventMsg>,
    input_changed: bool,
}

enum UncommittedRoute {
    Continue,
    Rejected(String),
    Changed(ActiveChange),
    Interrupted {
        submission_id: Arc<str>,
    },
    Approval {
        submission_id: Arc<str>,
        decision: ReviewDecision,
    },
}

enum AdmissionOutcome {
    Accepted,
    Rejected(String),
}

/// What routing any message needs, whether or not a turn is active.
struct MessageRouter<'a> {
    checkpoints: &'a dyn crate::backend::checkpoint::CheckpointStore,
    middleware: &'a MiddlewareStack,
    session_id: &'a SessionId,
    events: &'a EventRecorder,
}

struct ActiveTurnRouter<'a> {
    pub router: MessageRouter<'a>,
    pub metadata: &'a std::collections::BTreeMap<String, serde_json::Value>,
    pub turn_id: &'a str,
    pub queued_messages: &'a [QueuedMessage],
    pub expected_approval: Option<&'a str>,
}

impl Runner {
    pub(super) async fn admit_idle_message(
        &mut self,
        submission_id: Arc<str>,
        message: MessageSubmission,
        admission: Option<AdmissionReply>,
    ) -> Result<()> {
        if self.message_accepted(&submission_id).await? {
            if let Some(reply) = admission {
                reply_admission(reply, Ok(MessageAcceptance::AlreadyAccepted));
            }
            return Ok(());
        }
        let result = self.route_idle_message(submission_id, message).await;
        finish_admission(admission, result.map(|outcome| ((), outcome)))
    }

    async fn message_accepted(&self, submission_id: &Arc<str>) -> Result<bool> {
        self.config
            .checkpoints
            .message_accepted(&self.runtime.session_id, submission_id)
            .await
    }

    async fn route_idle_message(
        &mut self,
        submission_id: Arc<str>,
        message: MessageSubmission,
    ) -> Result<AdmissionOutcome> {
        match self
            .message_router()
            .route_message(&self.state.pending_messages, None, submission_id, message)
            .await?
        {
            UncommittedRoute::Changed(change) => {
                self.persist_submission_change(change).await?;
                Ok(AdmissionOutcome::Accepted)
            }
            UncommittedRoute::Rejected(message) => Ok(AdmissionOutcome::Rejected(message)),
            _ => Ok(AdmissionOutcome::Rejected(
                "message was handled without durable admission".into(),
            )),
        }
    }

    /// Drives `future` while routing submissions for the active turn. Newer input ends the
    /// wait early with `on_input`'s value whenever it returns one.
    pub(super) async fn wait_active<F, T>(
        &mut self,
        inbox: &mut SubmissionInbox,
        turn_id: &Arc<str>,
        future: F,
        on_input: impl Fn() -> Option<T>,
    ) -> Result<Wait<T>>
    where
        F: Future<Output = T>,
    {
        tokio::pin!(future);
        let mut input_changed = false;
        loop {
            let drained = self.drain_submissions(inbox, turn_id).await?;
            if let Some(submission_id) = drained.interrupted {
                return Ok(Wait::Interrupted { submission_id });
            }
            if drained.input_changed {
                if let Some(value) = on_input() {
                    return Ok(Wait::Ready {
                        value,
                        input_changed: true,
                    });
                }
                input_changed = true;
            }
            tokio::select! {
                biased;
                value = &mut future => {
                    let drained = self.drain_submissions(inbox, turn_id).await?;
                    if let Some(submission_id) = drained.interrupted {
                        return Ok(Wait::Interrupted { submission_id });
                    }
                    if drained.input_changed {
                        if let Some(value) = on_input() {
                            return Ok(Wait::Ready { value, input_changed: true });
                        }
                        input_changed = true;
                    }
                    return Ok(Wait::Ready { value, input_changed });
                }
                submission = inbox.recv() => {
                    let Some(submission) = submission else {
                        return Err(Error::Stopped(FRONTEND_DISCONNECTED_REASON.into()));
                    };
                    match self.route_active_submission(submission, turn_id, None).await? {
                        ActiveRoute::Interrupted { submission_id } => {
                            return Ok(Wait::Interrupted { submission_id });
                        }
                        ActiveRoute::Continue { input_changed: true } => {
                            if let Some(value) = on_input() {
                                return Ok(Wait::Ready { value, input_changed: true });
                            }
                            input_changed = true;
                        }
                        ActiveRoute::Continue { input_changed: false } | ActiveRoute::Approval { .. } => {}
                    }
                }
            }
        }
    }

    fn message_router(&self) -> MessageRouter<'_> {
        MessageRouter {
            checkpoints: self.config.checkpoints.as_ref(),
            middleware: &self.config.middleware,
            session_id: &self.runtime.session_id,
            events: &self.events,
        }
    }

    async fn persist_submission_change(&mut self, change: ActiveChange) -> Result<()> {
        let ActiveChange {
            submission_id,
            pending_messages,
            events,
            ..
        } = change;
        let events = crate::agent::turn::turn_events(&submission_id, events).collect();
        let previous = std::mem::replace(
            &mut self.state.make_mut().pending_messages,
            pending_messages,
        );
        match self.persist_with_events(events, None).await {
            Ok(_) => Ok(()),
            Err(error) => {
                self.state.make_mut().pending_messages = previous;
                Err(error)
            }
        }
    }

    pub(super) async fn route_active_submission(
        &mut self,
        received: ReceivedSubmission,
        turn_id: &Arc<str>,
        expected_approval: Option<&str>,
    ) -> Result<ActiveRoute> {
        let (submission, admission) = match received {
            ReceivedSubmission::Submission {
                submission,
                admission,
            } => (*submission, admission),
            ReceivedSubmission::Notification {
                notification,
                reply,
            } => {
                self.deferred_notifications.push_back((notification, reply));
                return Ok(ActiveRoute::Continue {
                    input_changed: false,
                });
            }
        };
        if matches!(submission.op, Op::Message { .. })
            && self.message_accepted(&submission.id).await?
        {
            if let Some(reply) = admission {
                reply_admission(reply, Ok(MessageAcceptance::AlreadyAccepted));
            }
            return Ok(ActiveRoute::Continue {
                input_changed: false,
            });
        }
        let result = self
            .route_active_submission_inner(submission, turn_id, expected_approval)
            .await;
        finish_admission(admission, result)
    }

    async fn route_active_submission_inner(
        &mut self,
        mut submission: Submission,
        turn_id: &Arc<str>,
        expected_approval: Option<&str>,
    ) -> Result<(ActiveRoute, AdmissionOutcome)> {
        // A steer uses the initiating author's tool policy throughout the active turn.
        if let Op::Message { message } = &mut submission.op
            && message.author.is_external_report()
            && !self.active_author()?.is_external_report()
        {
            message.requested_delivery = Some(ActiveMessageDelivery::Queue);
        }
        let route = (ActiveTurnRouter {
            router: self.message_router(),
            metadata: &self.runtime.metadata,
            turn_id,
            queued_messages: &self.state.pending_messages,
            expected_approval,
        })
        .route(submission)
        .await?;
        match route {
            UncommittedRoute::Changed(change) => {
                let input_changed = change.input_changed;
                self.persist_submission_change(change).await?;
                Ok((
                    ActiveRoute::Continue { input_changed },
                    AdmissionOutcome::Accepted,
                ))
            }
            UncommittedRoute::Continue => Ok((
                ActiveRoute::Continue {
                    input_changed: false,
                },
                AdmissionOutcome::Rejected("message was handled without durable admission".into()),
            )),
            UncommittedRoute::Rejected(message) => Ok((
                ActiveRoute::Continue {
                    input_changed: false,
                },
                AdmissionOutcome::Rejected(message),
            )),
            UncommittedRoute::Interrupted { submission_id } => Ok((
                ActiveRoute::Interrupted { submission_id },
                AdmissionOutcome::Rejected("operation is not a message".into()),
            )),
            UncommittedRoute::Approval {
                submission_id,
                decision,
            } => Ok((
                ActiveRoute::Approval {
                    submission_id,
                    decision,
                },
                AdmissionOutcome::Rejected("operation is not a message".into()),
            )),
        }
    }
}

fn reply_admission(reply: AdmissionReply, outcome: Result<MessageAcceptance>) {
    if let Err(Err(error)) = reply.send(outcome) {
        tracing::warn!(%error, "message sender stopped before receiving its admission failure");
    }
}

/// Answers the admission handle, if any, and returns the routed value.
fn finish_admission<T>(
    admission: Option<AdmissionReply>,
    result: Result<(T, AdmissionOutcome)>,
) -> Result<T> {
    let Some(reply) = admission else {
        return result.map(|(value, _)| value);
    };
    match result {
        Ok((value, AdmissionOutcome::Accepted)) => {
            reply_admission(reply, Ok(MessageAcceptance::Accepted));
            Ok(value)
        }
        Ok((value, AdmissionOutcome::Rejected(message))) => {
            reply_admission(reply, Err(Error::Invalid(message)));
            Ok(value)
        }
        Err(error) => {
            reply_admission(reply, Err(Error::Checkpoint(error.to_string())));
            Err(error)
        }
    }
}

impl MessageRouter<'_> {
    /// Routes one message through the message handler against a staged copy of the queue.
    async fn route_message(
        &self,
        queued_messages: &[QueuedMessage],
        active_turn_id: Option<&str>,
        submission_id: Arc<str>,
        mut message: MessageSubmission,
    ) -> Result<UncommittedRoute> {
        // Hooks stage edits; rejection or publication failure must retain the live queue.
        let mut pending_messages = queued_messages.to_vec(); // rules-allow: hooks edit a staged queue so failure keeps the live one
        let mut messages = Vec::new();
        let result = self
            .middleware
            .route_message(&mut MessageRouteContext {
                checkpoints: self.checkpoints,
                session_id: self.session_id,
                submission_id: &submission_id,
                message: &mut message,
                active_turn_id,
                queued_messages: MessageQueue::new(&mut pending_messages),
                events: &mut messages,
            })
            .await?;
        route_submission_result(
            self.events,
            submission_id,
            result,
            pending_messages,
            messages,
        )
        .await
    }
}

impl ActiveTurnRouter<'_> {
    async fn route(&self, submission: Submission) -> Result<UncommittedRoute> {
        let Submission { id, op } = submission;
        match op {
            Op::Message { message } => {
                self.router
                    .route_message(self.queued_messages, Some(self.turn_id), id, message)
                    .await
            }
            Op::Interrupt { turn_id } if *turn_id == *self.turn_id => {
                Ok(UncommittedRoute::Interrupted { submission_id: id })
            }
            Op::Interrupt { .. } => {
                warn(self.router.events, id, "interrupt targeted a stale turn").await?;
                Ok(UncommittedRoute::Continue)
            }
            Op::ExecApproval {
                id: approval_id,
                decision,
            } if self.expected_approval == Some(&*approval_id) => Ok(UncommittedRoute::Approval {
                submission_id: id,
                decision,
            }),
            Op::ExecApproval { .. } => {
                warn(
                    self.router.events,
                    id,
                    "approval response targeted a stale request",
                )
                .await?;
                Ok(UncommittedRoute::Continue)
            }
            Op::CapabilityCommand {
                capability,
                command,
                arguments,
                input,
                target,
            } => {
                // Commands can fail after modifying their queue; keep those changes provisional.
                let mut pending_messages = self.queued_messages.to_vec(); // rules-allow: hooks edit a staged queue so failure keeps the live one
                let mut messages = Vec::new();
                let result = self
                    .router
                    .middleware
                    .active_command(
                        &capability,
                        &mut ActiveCommandContext {
                            checkpoints: self.router.checkpoints,
                            submission_id: &id,
                            session_id: self.router.session_id,
                            metadata: self.metadata,
                            active_turn_id: self.turn_id,
                            command: &command,
                            arguments: &arguments,
                            input: input.as_deref(),
                            target,
                            queued_messages: MessageQueue::new(&mut pending_messages),
                            events: &mut messages,
                        },
                    )
                    .await?;
                let Some(result) = result else {
                    warn(
                        self.router.events,
                        id,
                        "command is unavailable during an active turn",
                    )
                    .await?;
                    return Ok(UncommittedRoute::Continue);
                };
                route_submission_result(self.router.events, id, result, pending_messages, messages)
                    .await
            }
            Op::RetryReply { .. } | Op::SetModel { .. } | Op::ResumeSession { .. } => {
                warn(
                    self.router.events,
                    id,
                    "operation is unavailable during an active turn",
                )
                .await?;
                Ok(UncommittedRoute::Continue)
            }
        }
    }
}

async fn route_submission_result(
    events: &EventRecorder,
    submission_id: Arc<str>,
    result: SubmissionResult,
    pending_messages: Vec<QueuedMessage>,
    messages: Vec<EventMsg>,
) -> Result<UncommittedRoute> {
    match result {
        SubmissionResult::Accepted { input_changed } => {
            Ok(UncommittedRoute::Changed(ActiveChange {
                submission_id,
                pending_messages,
                events: messages,
                input_changed,
            }))
        }
        SubmissionResult::Handled => {
            send_messages(events, &submission_id, messages).await?;
            Ok(UncommittedRoute::Continue)
        }
        SubmissionResult::Rejected(message) => {
            send_messages(events, &submission_id, messages).await?;
            events
                .record(Event {
                    submission_id: Some(submission_id),
                    msg: EventMsg::SubmissionRejected(SubmissionRejectedEvent {
                        message: message.clone(), // rules-allow: the rejection event and the returned outcome both own the reason
                    }),
                })
                .await?;
            Ok(UncommittedRoute::Rejected(message))
        }
    }
}

async fn send_messages(
    events: &EventRecorder,
    submission_id: &Arc<str>,
    messages: Vec<EventMsg>,
) -> Result<()> {
    for msg in messages {
        events
            .record(crate::agent::turn::turn_event(submission_id, msg))
            .await?;
    }
    Ok(())
}

async fn warn(events: &EventRecorder, id: Arc<str>, message: &str) -> Result<()> {
    events
        .record(Event {
            submission_id: Some(id),
            msg: EventMsg::Warning(WarningEvent {
                message: message.into(),
            }),
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc;

    use super::*;
    use crate::backend::checkpoint::Checkpoint;
    use crate::backend::checkpoint::JournalEvent;
    use crate::backend::checkpoint::sqlite::SqliteCheckpoint;
    use crate::middleware::Middleware;

    #[derive(Clone, Copy)]
    enum MutatingRoute {
        Handled,
        Rejected,
        Failed,
    }

    struct MutatingMessageMiddleware(MutatingRoute);

    async fn event_recorder() -> (
        tempfile::TempDir,
        Arc<dyn crate::backend::checkpoint::CheckpointStore>,
        EventRecorder,
        mpsc::Receiver<JournalEvent>,
    ) {
        let directory = tempfile::tempdir().expect("checkpoint directory");
        let checkpoints: Arc<dyn crate::backend::checkpoint::CheckpointStore> = Arc::new(
            SqliteCheckpoint::new(directory.path().join("checkpoints.sqlite3"))
                .expect("checkpoint store"),
        );
        let checkpoint = Checkpoint::for_test_owner("session-1", "test-bot");
        checkpoints
            .save(checkpoint, Vec::new(), None)
            .await
            .expect("initial checkpoint");
        let (recorder, events) = crate::agent::recorder::RecorderIngress::spawn(
            Arc::clone(&checkpoints),
            "session-1".parse().expect("session ID"),
        );
        (directory, checkpoints, recorder, events)
    }

    impl Middleware for MutatingMessageMiddleware {
        fn name(&self) -> &'static str {
            "mutating_message"
        }

        fn handles_messages(&self) -> bool {
            true
        }

        fn route_message<'a>(
            &'a self,
            context: &'a mut crate::middleware::MessageRouteContext<'_>,
        ) -> crate::BoxFuture<'a, Result<SubmissionResult>> {
            Box::pin(async move {
                context.queued_messages.enqueue(
                    context.submission_id,
                    crate::backend::checkpoint::QueuedMessageBoundary::Turn,
                    crate::protocol::MessageEvent::test_user(
                        crate::protocol::MessageDelivery::Turn,
                        &context.message.text,
                    ),
                )?;
                match self.0 {
                    MutatingRoute::Handled => Ok(SubmissionResult::Handled),
                    MutatingRoute::Rejected => Ok(SubmissionResult::Rejected("rejected".into())),
                    MutatingRoute::Failed => Err(Error::Internal("failed".into())),
                }
            })
        }
    }

    #[tokio::test]
    async fn unaccepted_message_routes_cannot_mutate_the_durable_queue() {
        for outcome in [
            MutatingRoute::Handled,
            MutatingRoute::Rejected,
            MutatingRoute::Failed,
        ] {
            let middleware =
                MiddlewareStack::new(vec![Arc::new(MutatingMessageMiddleware(outcome))])
                    .expect("middleware stack");
            let queued = Vec::new();
            let (_directory, checkpoints, events, mut receiver) = event_recorder().await;
            let result = (ActiveTurnRouter {
                router: MessageRouter {
                    middleware: &middleware,
                    checkpoints: checkpoints.as_ref(),
                    session_id: &"session-1".parse().expect("session ID"),
                    events: &events,
                },
                metadata: &std::collections::BTreeMap::new(),
                turn_id: "turn-1",
                queued_messages: &queued,
                expected_approval: None,
            })
            .route(Submission {
                id: "message-1".into(),
                op: Op::Message {
                    message: crate::protocol::MessageSubmission {
                        author: crate::protocol::MessageAuthor::User,
                        text: "hello".into(),
                        attachments: Vec::new(),
                        reply: None,
                        requested_delivery: None,
                        target_turn_id: None,
                    },
                },
            })
            .await;

            assert!(queued.is_empty());
            assert_eq!(result.is_err(), matches!(outcome, MutatingRoute::Failed));
            if matches!(outcome, MutatingRoute::Rejected) {
                assert!(matches!(
                    receiver.recv().await.expect("rejection event").event,
                    Event {
                        submission_id: Some(id),
                        msg: EventMsg::SubmissionRejected(SubmissionRejectedEvent { message }),
                    } if id.as_ref() == "message-1" && message == "rejected"
                ));
            }
        }
    }
}
