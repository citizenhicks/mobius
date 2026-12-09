use super::super::OpenReplay;
use super::super::replay::{fork_origin, inherited_cursor};
use super::{
    ActiveRoutine, HostCommand, HostState, NotificationAdmissionResult, ProviderCutoverStatus,
    SourceAdmission, fail_active_routine, try_begin_session_mutation,
};
use crate::bots::{ActiveRoutineRun, BotStore};
use crate::config::ChatSpec;
use crate::harness::ValidatedSubmission;
use crate::harness::{MessageAcceptance, RealtimeCall};
use crate::host::composition::validated;
use crate::host::files::{remove as delete_workspace_file, write as write_workspace_file};
use crate::host::rejection::{Rejection, internal, invalid_config, invalid_workspace, stopped};
use crate::host::replay::{HostSnapshot, SessionHistoryPage, durable_history_page, event_sequence};
use crate::host::session::JournalDelivery;
use crate::wire::HistoryCursor;
use crate::wire::{RoutineRunStatus, ServerMessage, SharedFrame};
use crate::{Error, Result};
use futures_util::StreamExt as _;
use mobius::backend::checkpoint::EventPageRequest;
use mobius::protocol::{Op, ReviewDecision, Submission};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::{mpsc, oneshot};

impl HostState {
    fn project(&self) -> std::result::Result<&Path, Rejection> {
        self.spec
            .workspace
            .as_deref()
            .ok_or_else(super::no_workspace)
    }

    fn begin_session_mutation(
        &self,
    ) -> std::result::Result<tokio::sync::OwnedRwLockReadGuard<()>, Rejection> {
        try_begin_session_mutation(&self.session_mutations, &self.bots)
    }

    pub(super) async fn reconcile_loaded_startup(&mut self) -> Result<()> {
        self.reconcile_startup_through(self.sequence, JournalDelivery::LoadedStartup)
            .await
    }

    pub(super) async fn reconcile_replacement_startup(&mut self) -> Result<()> {
        let high_water = self
            .checkpoints
            .event_page(
                self.running.session_id(),
                EventPageRequest {
                    before_sequence: None,
                    limit: 1,
                },
            )
            .await?
            .latest_sequence;
        self.reconcile_startup_through(high_water, JournalDelivery::ReplacementStartup)
            .await
    }

    pub(super) async fn reconcile_startup_through(
        &mut self,
        high_water: u64,
        delivery: JournalDelivery,
    ) -> Result<()> {
        if high_water == 0 {
            return Ok(());
        }
        loop {
            let record = self.running.events().recv().await.ok_or_else(|| {
                Error::Internal("agent stopped before the startup high-water was delivered".into())
            })?;
            let sequence = record.sequence;
            if let Some(frame) = self.project_and_publish(record, delivery)?
                && delivery == JournalDelivery::ReplacementStartup
            {
                self.pending_startup.push(frame);
            }
            if sequence >= high_water {
                break;
            }
        }
        loop {
            match self.running.events().try_recv() {
                Ok(record) => {
                    if let Some(frame) = self.project_and_publish(record, delivery)?
                        && delivery == JournalDelivery::ReplacementStartup
                    {
                        self.pending_startup.push(frame);
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(Error::Internal(
                        "agent stopped while startup events were reconciled".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn run(mut self) {
        loop {
            tokio::select! {
                Some(admission) = self.admissions.next(), if !self.admissions.is_empty() => {
                    if !matches!(admission.result, Ok(MessageAcceptance::Accepted))
                        && admission.reserved && self.pending_messages.remove(&admission.id) {
                        self.pending_turns = self.pending_turns.saturating_sub(1);
                    }
                    respond(admission.reply, admission.result.map(|_| ()).map_err(|error| source_rejection(&error)), "source admission");
                    self.last_active = std::time::Instant::now();
                    self.settle_idle().await;
                }
                Some(notification) = self.notification_admissions.next(), if !self.notification_admissions.is_empty() => {
                    respond(
                        notification.reply,
                        notification
                            .result
                            .map(|receipt| receipt.sequence)
                            .map_err(|error| source_rejection(&error)),
                        "notification admission",
                    );
                    self.last_active = std::time::Instant::now();
                    self.settle_idle().await;
                }
                command = self.commands.recv() => {
                    let Some(command) = command else { break };
                    if !Box::pin(self.handle(command)).await { break; }
                }
                event = self.running.events().recv() => if let Some(event) = event {
                    self.last_active = std::time::Instant::now();
                    if let Err(error) = self.apply_event(event).await {
                        let message: Arc<str> = error.to_string().into();
                        self.broadcast(ServerMessage::Error {
                            code: "host_error".into(),
                            message: Arc::clone(&message),
                            fatal: true,
                        });
                        if let Err(activity_error) = self.fail_activity(&message).await {
                            self.broadcast(ServerMessage::Error {
                                code: "session_activity".into(),
                                message: activity_error.to_string().into(),
                                fatal: false,
                            });
                        }
                        break;
                    }
                } else {
                    self.broadcast(ServerMessage::Error {
                        code: "agent_stopped".into(),
                        message: "the agent stopped".into(),
                        fatal: true,
                    });
                    if let Err(error) = self.fail_activity("the agent stopped").await {
                        self.broadcast(ServerMessage::Error {
                            code: "session_activity".into(),
                            message: error.to_string().into(),
                            fatal: false,
                        });
                    }
                    break;
                }
            }
        }
        self.commands.close();
        if let Some(rejection) = fail_queued_routine_commands(&mut self.commands, &self.bots) {
            self.broadcast(ServerMessage::Error {
                code: "routine_state_error".into(),
                message: rejection.message,
                fatal: false,
            });
        }
        if self.approval_active {
            drop(self.active_routine.take());
        }
        if let Err(error) = fail_active_routine(
            &self.bots,
            &mut self.active_routine,
            "the agent stopped before the Bot routine completed",
        ) {
            self.broadcast(ServerMessage::Error {
                code: "routine_state_error".into(),
                message: error.to_string().into(),
                fatal: false,
            });
        }
        for waiter in self.idle_waiters.drain(..) {
            respond(waiter, (), "idle waiter");
        }
        self.shutdown_agent().await;
        self.alive.store(false, Ordering::Release);
        self.terminated.store(true, Ordering::Release);
        self.termination.notify_waiters();
    }

    async fn shutdown_agent(&mut self) {
        self.running.shutdown();
        while self.running.events().recv().await.is_some() {}
        if self.activity.running_commands > 0 {
            self.widgets
                .retain(|widget| !super::super::replay::is_running_commands(widget));
            let activity = std::mem::take(&mut self.activity);
            if let Err(error) = self.set_activity(activity).await {
                tracing::warn!(%error, "could not clear retired command activity");
            } else if let Err(error) = self.broadcast_sessions().await {
                tracing::warn!(message = %error.message, "could not publish retired command activity");
            }
        }
    }

    pub(super) async fn handle(&mut self, command: HostCommand) -> bool {
        match command {
            HostCommand::RefreshBot => self.refresh_bot().await,
            HostCommand::RuntimeIsIdle { reply } => {
                let result = if self.is_idle() {
                    self.runtime_is_idle().await
                } else {
                    Ok(false)
                };
                respond(reply, result, "session command");
            }
            #[cfg(test)]
            HostCommand::BotId { reply } => {
                respond(reply, Arc::clone(&self.spec.bot_id), "bot id");
            }
            HostCommand::AcceptsFileAttachments { reply } => {
                let result = async {
                    let _mutation = self.begin_session_mutation()?;
                    self.bind_bot().await?;
                    Ok(self.running.bot().capabilities.attachments)
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::RealtimeModel { reply } => {
                let result = async {
                    let _mutation = self.begin_session_mutation()?;
                    self.bind_bot().await?;
                    let bot = self.bots.bot(&self.spec.bot_id).map_err(internal)?;
                    let active_turn_id = self.activity.turn_id.as_ref().map(Arc::clone);
                    self.running
                        .realtime(RealtimeCall {
                            bot,
                            active_turn_id,
                        })
                        .unwrap_or_else(|| {
                            Err(Rejection::new(
                                "realtime_voice",
                                "this Bot's harness has no voice calls",
                            ))
                        })
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::Snapshot {
                last_sequence,
                reply,
            } => {
                respond(reply, self.snapshot_value(last_sequence).await, "snapshot");
            }
            HostCommand::Ready { reply } => {
                respond(reply, self.ready().await.map_err(internal), "ready");
            }
            HostCommand::HistoryPage { before, reply } => {
                respond(reply, self.history_page_value(before).await, "history page");
            }
            HostCommand::Submit { submission, reply } => {
                let result = async {
                    let _mutation = self.begin_session_mutation()?;
                    if matches!(
                        submission.submission().op,
                        Op::Message { .. } | Op::CapabilityCommand { .. } | Op::RetryReply { .. }
                    ) {
                        self.bind_bot().await?;
                    }
                    let resumes_approval = matches!(
                        &submission.submission().op,
                        Op::ExecApproval {
                            decision: ReviewDecision::Approved
                                | ReviewDecision::ApprovedForSession
                                | ReviewDecision::Denied { .. },
                            ..
                        }
                    );
                    let result = match &submission.submission().op {
                        Op::SetModel { .. } => Err(Rejection::new(
                            "bot_configuration_required",
                            "change the model on this chat's Bot profile",
                        )),
                        _ => self.submit_validated(submission),
                    };
                    if result.is_ok()
                        && resumes_approval
                        && let Err(error) = self.resume_activity().await
                    {
                        self.broadcast(ServerMessage::Error {
                            code: "session_activity".into(),
                            message: error.to_string().into(),
                            fatal: false,
                        });
                    }
                    result
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::DeliverSource {
                submission,
                bot_id,
                reply,
            } => self.accept_source(submission, bot_id, reply).await,
            HostCommand::AppendNotification {
                bot_id,
                delivery_id,
                text,
                reply,
            } => self.accept_notification(&bot_id, delivery_id, text, reply),
            HostCommand::ReassignBot { bot_id, reply } => {
                let result = async {
                    let _mutation = self.begin_session_mutation()?;
                    self.require_idle_runtime().await?;
                    if self.spec.bot_id == bot_id {
                        return Ok(());
                    }
                    let mut next = self.spec.clone(); // rules-allow: the current spec stays until the replacement starts
                    let previous_bot_id = std::mem::replace(&mut next.bot_id, bot_id);
                    self.replace_running(Some(next), false).await?;
                    super::super::bot_events::close_reassigned_source(
                        &self.checkpoints,
                        &self.bots,
                        self.running.session_id(),
                        &previous_bot_id,
                    )
                    .await
                    .map_err(internal)
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::AttachFolder { folder, reply } => {
                let result = self.attach_folder(folder).await;
                respond(reply, result, "session command");
            }
            HostCommand::SetMemory { memory, reply } => {
                let result = self.set_memory(memory).await;
                respond(reply, result, "session command");
            }
            HostCommand::SetMessagePinned {
                target,
                pinned,
                reply,
            } => {
                let result = self.set_message_pinned(target, pinned).await;
                respond(reply, result, "session command");
            }
            HostCommand::Workspace { reply } => {
                let workspace = (
                    Arc::clone(self.running.sandbox()),
                    self.spec.workspace.clone(), // rules-allow: the requester reads outside the actor with its own path
                );
                respond(reply, Ok(workspace), "session command");
            }
            HostCommand::DeleteWorkspaceFile { path, reply } => {
                let result = async {
                    self.require_idle()?;
                    let _mutation = self.begin_session_mutation()?;
                    self.project()?;
                    delete_workspace_file(self.running.sandbox(), &path).await?;
                    self.storage_reads.invalidate();
                    Ok(())
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::WriteWorkspaceFile {
                path,
                content,
                reply,
            } => {
                let result = async {
                    self.require_idle()?;
                    let _mutation = self.begin_session_mutation()?;
                    self.project()?;
                    write_workspace_file(self.running.sandbox(), &path, &content).await?;
                    self.storage_reads.invalidate();
                    Ok(())
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::SwitchGitBranch { branch, reply } => {
                let result = async {
                    let _mutation = self.begin_session_mutation()?;
                    self.project()?;
                    self.switch_git_branch(&branch).await
                }
                .await;
                respond(reply, result, "session command");
            }
            HostCommand::ProviderCutoverStatus { reply } => {
                let status = ProviderCutoverStatus {
                    idle: self.is_idle(),
                };
                respond(reply, status, "provider cutover status");
            }
            HostCommand::RunRoutine { run, input, reply } => {
                let result = match self.begin_session_mutation() {
                    Ok(_mutation) => match self.bind_bot().await {
                        Ok(()) => self.run_routine(run, input),
                        Err(rejection) => {
                            let result = self.bots.finish_run(
                                run,
                                RoutineRunStatus::Failed,
                                Some(Arc::clone(&rejection.message)),
                                None,
                            );
                            result.map_err(internal).and(Err(rejection))
                        }
                    },
                    Err(rejection) => match self.bots.finish_run(
                        run,
                        RoutineRunStatus::Failed,
                        Some(Arc::clone(&rejection.message)),
                        None,
                    ) {
                        Ok(_) => Err(rejection),
                        Err(error) => Err(internal(error)),
                    },
                };
                respond(reply, result, "session command");
            }
            HostCommand::WaitIdle { reply } => {
                if self.is_idle() {
                    respond(reply, (), "idle waiter");
                } else {
                    self.idle_waiters.push(reply);
                }
            }
            HostCommand::StopIfIdle { quiet_for, reply } => {
                // A timed release also waits out a running idle turn such as a dream.
                let quiet = quiet_for.is_zero()
                    || (self.idle_turn.is_none() && self.last_active.elapsed() >= quiet_for);
                if !self.is_idle() || !quiet {
                    respond(reply, false, "stop-if-idle");
                    return true;
                }
                self.alive.store(false, Ordering::Release);
                respond(reply, true, "stop-if-idle");
                return false;
            }
            HostCommand::Shutdown => return false,
        }
        true
    }

    async fn accept_source(
        &mut self,
        submission: ValidatedSubmission,
        bot_id: Arc<str>,
        reply: oneshot::Sender<std::result::Result<(), Rejection>>,
    ) {
        if !matches!(submission.submission().op, Op::Message { .. }) {
            let result = async {
                let _mutation = self.begin_session_mutation()?;
                self.bind_bot().await?;
                if *self.spec.bot_id != *bot_id {
                    return Err(invalid_config("the chat now belongs to another Bot"));
                }
                if !matches!(submission.submission().op, Op::Interrupt { .. }) {
                    return Err(invalid_config(
                        "source commands support only message and interrupt",
                    ));
                }
                self.submit_validated(submission)
            }
            .await;
            respond(reply, result, "source command");
            return;
        }
        let result = async {
            let submission =
                if crate::bots::is_persistent(self.running.session_id(), &self.spec.bot_id) {
                    submission.with_queued_delivery()
                } else {
                    submission
                };
            let _mutation = self.begin_session_mutation()?;
            self.bind_bot().await?;
            if *self.spec.bot_id != *bot_id {
                return Err(Rejection::new(
                    "invalid_submission",
                    "the chat now belongs to another Bot",
                ));
            }
            let id = Arc::clone(&submission.submission().id);
            self.running
                .admit(submission)
                .ok_or_else(stopped)?
                .map(|admission| (id, admission))
                .map_err(internal)
        }
        .await;
        match result {
            Ok((id, admission)) => {
                let reserved = self.pending_messages.insert(Arc::clone(&id));
                self.pending_turns += usize::from(reserved);
                self.work_activity.mark();
                self.admissions.push(Box::pin(async move {
                    SourceAdmission {
                        id,
                        reserved,
                        result: admission.await,
                        reply,
                    }
                }));
            }
            Err(error) => {
                respond(reply, Err(error), "source delivery");
            }
        }
    }

    fn accept_notification(
        &self,
        bot_id: &str,
        delivery_id: Arc<str>,
        text: String,
        reply: oneshot::Sender<std::result::Result<u64, Rejection>>,
    ) {
        let result = (|| {
            let _mutation = self.begin_session_mutation()?;
            if *self.spec.bot_id != *bot_id {
                return Err(Rejection::new(
                    "invalid_submission",
                    "the chat now belongs to another Bot",
                ));
            }
            if !crate::bots::is_persistent(self.running.session_id(), &self.spec.bot_id) {
                return Err(invalid_config(
                    "routine notifications can only append to the owning Bot's persistent chat",
                ));
            }
            self.running
                .append_notification(mobius::agent::AssistantNotification { delivery_id, text })
                .ok_or_else(stopped)?
                .map_err(internal)
        })();
        match result {
            Ok(commit_future) => {
                self.work_activity.mark();
                self.notification_admissions.push(Box::pin(async move {
                    NotificationAdmissionResult {
                        result: commit_future.await,
                        reply,
                    }
                }));
            }
            Err(error) => {
                respond(reply, Err(error), "notification delivery");
            }
        }
    }

    pub(super) async fn snapshot_value(
        &self,
        last_sequence: Option<u64>,
    ) -> std::result::Result<HostSnapshot, Rejection> {
        let ready = self.ready().await.map_err(internal)?;
        let replay = match last_sequence.and_then(|last| self.replay_after(last)) {
            Some(frames) => OpenReplay::Frames(frames),
            None => OpenReplay::Transcript {
                through_sequence: self.sequence,
                page: self.transcript.snapshot(),
                next: self.transcript_next().await?,
            },
        };
        Ok(HostSnapshot { ready, replay })
    }

    /// Where history continues before the live transcript: this chat's older turns, or,
    /// once it holds the chat's first turn, the chat it was forked from.
    async fn transcript_next(&self) -> std::result::Result<Option<HistoryCursor>, Rejection> {
        if let Some(before_sequence) = self.transcript.history_before() {
            return Ok(Some(HistoryCursor {
                session_id: self.running.session_id().share(),
                before_sequence,
            }));
        }
        match fork_origin(self.checkpoints.as_ref(), self.running.session_id()).await? {
            Some((parent, parent_sequence)) => {
                inherited_cursor(self.checkpoints.as_ref(), parent, parent_sequence).await
            }
            None => Ok(None),
        }
    }

    pub(super) async fn history_page_value(
        &self,
        before: Option<HistoryCursor>,
    ) -> std::result::Result<SessionHistoryPage, Rejection> {
        durable_history_page(
            self.checkpoints.as_ref(),
            self.running.session_id(),
            &*self.running,
            before,
        )
        .await
    }

    /// The replay frames after `last_sequence`, while the window still holds them all.
    fn replay_after(&self, last_sequence: u64) -> Option<Vec<SharedFrame>> {
        let oldest = self
            .replay
            .front()
            .and_then(|entry| event_sequence(&entry.frame));
        let expired = last_sequence < self.sequence
            && oldest.is_none_or(|oldest| last_sequence.saturating_add(1) < oldest);
        if last_sequence > self.sequence || expired {
            return None;
        }
        Some(
            self.replay
                .iter()
                .filter(|entry| {
                    event_sequence(&entry.frame).is_some_and(|sequence| sequence > last_sequence)
                })
                .map(|entry| entry.frame.clone()) // rules-allow: the replay buffer keeps its shared frames
                .collect(),
        )
    }

    pub(super) fn run_routine(
        &mut self,
        run: ActiveRoutineRun,
        submission: Submission,
    ) -> std::result::Result<(), Rejection> {
        if let Err(rejection) = self.require_idle() {
            self.bots
                .finish_run(
                    run,
                    RoutineRunStatus::Failed,
                    Some("the agent was busy when this invocation became due".into()),
                    None,
                )
                .map_err(internal)?;
            return Err(rejection);
        }
        let submission_id = Arc::clone(&submission.id);
        if let Err(rejection) = self.submit(submission) {
            self.bots
                .finish_run(
                    run,
                    RoutineRunStatus::Failed,
                    Some(Arc::clone(&rejection.message)),
                    None,
                )
                .map_err(internal)?;
            return Err(rejection);
        }
        self.active_routine = Some(ActiveRoutine {
            run,
            submission_id,
            turn_id: None,
            failure: None,
        });
        Ok(())
    }

    pub(super) fn submit(&mut self, submission: Submission) -> std::result::Result<(), Rejection> {
        self.submit_validated(validated(submission)?)
    }

    fn submit_validated(
        &mut self,
        submission: ValidatedSubmission,
    ) -> std::result::Result<(), Rejection> {
        let message_submission_id = matches!(submission.submission().op, Op::Message { .. })
            .then(|| Arc::clone(&submission.submission().id));
        let resolves_approval = matches!(submission.submission().op, Op::ExecApproval { .. });
        self.running
            .submit(submission)
            .ok_or_else(stopped)?
            .map_err(|error| agent_rejection(&error))?;
        self.work_activity.mark();
        if let Some(submission_id) = message_submission_id {
            self.pending_turns += 1;
            self.pending_messages.insert(submission_id);
        }
        if resolves_approval {
            self.approval_active = false;
        }
        Ok(())
    }

    async fn refresh_bot(&mut self) {
        if let Ok(_mutation) = self.begin_session_mutation()
            && let Err(rejection) = self.bind_bot().await
        {
            tracing::warn!(code = %rejection.code, "could not adopt updated Bot settings");
        }
    }

    async fn bind_bot(&mut self) -> std::result::Result<(), Rejection> {
        if !self.is_idle() {
            return Ok(());
        }
        let configuration_changed = !self
            .running
            .is_current(&self.bots.bot(&self.spec.bot_id).map_err(internal)?);
        if !configuration_changed {
            return Ok(());
        }
        if self.runtime_is_idle().await? {
            self.replace_running(None, false).await?;
        }
        Ok(())
    }

    async fn runtime_is_idle(&self) -> std::result::Result<bool, Rejection> {
        if self
            .running
            .runtime_state()
            .await
            .map_err(internal)?
            .is_some_and(|runtime| !runtime.is_settled())
        {
            return Ok(false);
        }
        self.running.is_idle().await.map_err(internal)
    }

    async fn require_idle_runtime(&self) -> std::result::Result<(), Rejection> {
        self.require_idle()?;
        if !self.runtime_is_idle().await? {
            return Err(Rejection::new(
                "agent_busy",
                "wait for background work before changing this chat",
            ));
        }
        Ok(())
    }

    async fn attach_folder(&mut self, folder: PathBuf) -> std::result::Result<(), Rejection> {
        self.require_idle_runtime().await?;
        let _mutation = self.begin_session_mutation()?;
        let next = {
            let gateway = crate::config::lock(&self.harness.gateway).map_err(internal)?;
            self.spec.with_attached_folder(
                &folder,
                self.harness.store.state_dir(),
                gateway.tls.as_ref(),
            )
        };
        let Some(next) = next.map_err(invalid_workspace)? else {
            return Ok(());
        };
        self.replace_running(Some(next), true).await?;
        self.storage_reads.invalidate();
        Ok(())
    }

    async fn set_memory(&mut self, memory: Option<bool>) -> std::result::Result<(), Rejection> {
        self.require_idle_runtime().await?;
        let _mutation = self.begin_session_mutation()?;
        let Some(next) = self.spec.with_memory(memory) else {
            return Ok(());
        };
        self.replace_running(Some(next), true).await
    }

    /// Replaces the drained run with one for `next`, or the current spec. `reuse` restarts the
    /// running Bot preparation instead of preparing the saved Bot again.
    async fn replace_running(
        &mut self,
        next: Option<ChatSpec>,
        reuse: bool,
    ) -> std::result::Result<(), Rejection> {
        // Keep replacement and rollback futures off every command handler's stack.
        Box::pin(async {
            // Failed replacement restarts from the old preparation after draining the running agent.
            self.stop_and_drain_running().await.map_err(internal)?;
            let spec = next.as_ref().unwrap_or(&self.spec);
            let replacement = if reuse {
                self.running.restart(spec, "mobius-gateway").await
            } else {
                crate::harness::start(
                    &self.harness,
                    spec,
                    self.running.session_id(),
                    "mobius-gateway",
                )
                .await
            };
            let replacement = match replacement {
                Ok(replacement) => replacement,
                Err(primary) => {
                    let recovery = self
                        .running
                        .restart(&self.spec, "mobius-gateway-rollback")
                        .await;
                    let recovery = match recovery {
                        Ok(recovery) => recovery,
                        Err(rollback) => {
                            return Err(internal(mobius::Error::Rollback {
                                primary: Box::new(mobius::Error::Internal(primary.to_string())),
                                rollback: Box::new(mobius::Error::Internal(rollback.to_string())),
                            }));
                        }
                    };
                    self.running = recovery;
                    if let Err(rollback) = self.reconcile_replacement_startup().await {
                        return Err(internal(mobius::Error::Rollback {
                            primary: Box::new(mobius::Error::Internal(primary.to_string())),
                            rollback: Box::new(mobius::Error::Internal(rollback.to_string())),
                        }));
                    }
                    return Err(super::super::harness_unavailable(primary));
                }
            };
            let previous = std::mem::replace(&mut self.running, replacement);
            if let Some(next) = next {
                self.spec = next;
            }
            drop(previous);
            self.reconcile_replacement_startup()
                .await
                .map_err(internal)?;
            self.broadcast_changed().await?;
            Ok(())
        })
        .await
    }

    pub(super) async fn stop_and_drain_running(&mut self) -> Result<()> {
        self.running.shutdown();
        while let Some(record) = self.running.events().recv().await {
            self.apply_event(record).await?;
        }
        Ok(())
    }
}

pub(in crate::host) fn fail_queued_routine_commands(
    commands: &mut mpsc::Receiver<HostCommand>,
    bots: &BotStore,
) -> Option<Rejection> {
    let mut first_error = None;
    while let Ok(command) = commands.try_recv() {
        let HostCommand::RunRoutine { run, reply, .. } = command else {
            continue;
        };
        let rejection = match bots.finish_run(
            run,
            RoutineRunStatus::Failed,
            Some("the agent stopped before the Bot routine began".into()),
            None,
        ) {
            Ok(_) => stopped(),
            Err(error) => {
                let rejection = internal(&error);
                first_error.get_or_insert(error);
                rejection
            }
        };
        respond(reply, Err(rejection), "routine");
    }
    first_error.map(internal)
}

/// Maps an agent ingress or admission failure to the rejection its requester receives.
fn agent_rejection(error: &mobius::Error) -> Rejection {
    let code = match error {
        mobius::Error::Busy(_) => "agent_busy",
        mobius::Error::Stopped(_) => "agent_stopped",
        mobius::Error::Checkpoint(_) | mobius::Error::Sqlite(_) | mobius::Error::Internal(_) => {
            "gateway_error"
        }
        _ => "invalid_submission",
    };
    let fatal = matches!(error, mobius::Error::Stopped(_));
    Rejection {
        code,
        message: error.to_string().into(),
        fatal,
    }
}

/// A source sender keeps its own connection when the target agent refuses delivery.
fn source_rejection(error: &mobius::Error) -> Rejection {
    Rejection {
        fatal: false,
        ..agent_rejection(error)
    }
}

fn respond<T>(reply: oneshot::Sender<T>, value: T, waiter: &str) {
    if reply.send(value).is_err() {
        tracing::debug!(waiter, "requester stopped waiting");
    }
}
