//! Ordered middleware and capability registration.

use crate::SessionId;
use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeMap;
use serde_json::Value;

use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::backend::checkpoint::{ExecutionOutcome, QueuedMessage as DurableQueuedMessage};
use crate::backend::sandbox::Sandbox;
use crate::protocol::EventMsg;
use crate::protocol::FrontendActionListItem;
use crate::protocol::FrontendBlock;
use crate::protocol::FrontendBlockRole;
use crate::protocol::FrontendContribution;
use crate::protocol::FrontendEvent;
use crate::protocol::FrontendSlot;
use crate::protocol::FrontendTone;
use crate::protocol::FrontendWidgetContent;
use crate::protocol::RenderedBlock;
use crate::protocol::ToolCallBeginEvent;
use crate::protocol::ToolCallEndEvent;
use crate::serialized_len;

pub mod artifacts;
pub mod attachments;
pub mod clock;
pub mod compaction;
pub mod computer_control;
mod context;
pub(crate) mod delivery_once;
pub mod extensions;
mod idle;
pub mod image_generation;
pub mod instructions;
pub mod intelligent_ui;
pub mod manifest;
pub mod memory;
pub mod messages;
pub mod questions;
pub mod sessions;
pub mod subagents;
pub mod tasks;
pub mod tools;
pub mod voice;

pub use context::{
    ActiveCommandContext, ApprovalPause, CompactContext, FrontendEventSink, MessageQueue,
    MessageRouteContext, MessageSubmitContext, MiddlewareCommandContext, ModelContext,
    PermissionRequestContext, PostToolUseContext, PreToolUseContext, QueuedMessageSnapshot,
    QueuedMessageView, RuntimeContext, SessionStartContext, SessionStartSource, StopContext,
    SubmissionResult, ToolExposureContext, TurnEndContext, TurnIdentity,
};
pub(crate) use context::{MessageSubmitResult, PreparationNotices, PreparedMessage, StagedInput};
pub(crate) use idle::IdleSchedule;
use tools::Catalog;

/// Configurable heuristic for text context budgets, not a model tokenizer.
/// Observed provider token usage still takes precedence when it is larger.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenEstimate {
    bytes_per_token: f64,
}

impl Default for TokenEstimate {
    #[expect(
        clippy::expect_used,
        reason = "the bundled ratio is a positive constant covered by tests"
    )]
    fn default() -> Self {
        #[derive(serde::Deserialize)]
        struct Defaults {
            bytes_per_token: f64,
        }
        static DEFAULTS: std::sync::LazyLock<Defaults> = std::sync::LazyLock::new(|| {
            crate::config::embedded(include_str!("token_estimation.toml"))
        });
        Self::new(DEFAULTS.bytes_per_token)
            .expect("bundled token estimate must be positive and finite")
    }
}

impl TokenEstimate {
    /// Creates a byte-based estimate suitable for the workload's language and models.
    /// # Errors
    /// Returns an error for a nonfinite or nonpositive ratio.
    pub fn new(bytes_per_token: f64) -> Result<Self> {
        if !bytes_per_token.is_finite() || bytes_per_token <= 0.0 {
            return Err(Error::Invalid(
                "bytes per token must be positive and finite".into(),
            ));
        }
        Ok(Self { bytes_per_token })
    }

    /// Returns the configured UTF-8 byte ratio.
    #[must_use]
    pub const fn bytes_per_token(self) -> f64 {
        self.bytes_per_token
    }

    /// Estimates tokens from serialized UTF-8 bytes, rounding up and saturating.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "f64 has no TryFrom to or from usize; the estimate is nonnegative, range-checked \
                  below, and needs no precision beyond 2^53 bytes"
    )]
    pub fn tokens(self, bytes: usize) -> usize {
        let tokens = (bytes as f64 / self.bytes_per_token).ceil();
        if tokens >= usize::MAX as f64 {
            return usize::MAX;
        }
        // The ratio is positive and finite; this branch is within usize's range.
        tokens as usize
    }

    /// Estimates one public model item, retaining conservative image tile estimates.
    #[must_use]
    pub fn item_tokens(self, item: &Value) -> usize {
        approximate_item_tokens(item, self)
    }
}

/// Result of a middleware-owned frontend command.
#[derive(Debug)]
pub struct MiddlewareCommandOutput {
    /// The events.
    pub events: Vec<FrontendEvent>,
}

/// Read-only middleware UI surface consumed by a frontend shell.
#[derive(Clone, Debug)]
pub struct FrontendExtensions {
    stack: Arc<MiddlewareStack>,
    session_id: SessionId,
}

impl FrontendExtensions {
    pub(crate) fn new(stack: Arc<MiddlewareStack>, session_id: SessionId) -> Result<Self> {
        stack.frontend(&session_id)?;
        Ok(Self { stack, session_id })
    }

    /// Returns command and widget manifests in capability order, with current session counts.
    /// # Errors
    ///
    /// Never fails today; the `Result` keeps the catalog contract open for validation.
    pub fn contributions(&self) -> Result<Vec<FrontendContribution>> {
        Ok(self.stack.declared_frontend(&self.session_id))
    }

    /// Returns the smallest input-token limit installed middleware enforce for a context window.
    #[must_use]
    pub fn context_limit(&self, context_window: i64) -> i64 {
        self.stack.context_limit(context_window)
    }

    /// Lets installed middleware render capability-specific events.
    #[must_use]
    pub fn render(&self, event: &EventMsg) -> Vec<RenderedBlock> {
        event
            .presentation()
            .into_iter()
            .chain(self.stack.entries.iter().filter_map(|entry| {
                entry
                    .render(event, &self.session_id)
                    .map(|block| RenderedBlock {
                        capability: entry.name().into(),
                        block,
                    })
            }))
            .collect()
    }

    /// Fills each call's preview with the block its tool renders when the call begins.
    pub fn preview_approvals(&self, request: &mut crate::protocol::ExecApprovalRequestEvent) {
        for call in &mut request.calls {
            let event = EventMsg::ToolCallBegin(crate::protocol::ToolCallBeginEvent {
                output_index: None,
                model_step_id: None,
                turn_id: Arc::clone(&request.turn_id),
                call_id: Arc::clone(&call.call_id),
                name: Arc::clone(&call.name),
                arguments: std::mem::take(&mut call.arguments),
            });
            call.preview = self
                .render(&event)
                .into_iter()
                .map(|rendered| rendered.block)
                .find(|block| block.role == crate::protocol::FrontendBlockRole::Tool);
            if let EventMsg::ToolCallBegin(begin) = event {
                call.arguments = begin.arguments;
            }
        }
    }

    /// Reports whether any installed middleware still runs work for this session.
    /// # Errors
    ///
    /// Returns an error if a middleware cannot read its background state.
    pub async fn has_background_work(&self) -> Result<bool> {
        for entry in &self.stack.entries {
            if entry.has_background_work(&self.session_id).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl MiddlewareCommandOutput {
    /// Returns UI updates without replacing the active session.
    #[must_use]
    pub fn events(events: Vec<FrontendEvent>) -> Self {
        Self { events }
    }

    /// Returns one capability-scoped transcript block.
    #[must_use]
    pub fn render(
        capability: impl Into<String>,
        text: impl Into<String>,
        tone: FrontendTone,
    ) -> Self {
        let title = text.into();
        Self::events(vec![FrontendEvent::Render {
            capability: capability.into(),
            block: FrontendBlock {
                role: FrontendBlockRole::Notice,
                title,
                format: crate::protocol::FrontendBlockFormat::PlainText,
                tone,
                ..Default::default()
            },
        }])
    }
}

/// A capability contribution to the single ordered agent pipeline.
pub trait Middleware: Send + Sync {
    /// Stable ID used to reject duplicate registrations.
    fn name(&self) -> &'static str;

    /// Returns the input-token limit this capability enforces for a model context window.
    fn context_limit(&self, _context_window: i64) -> Option<i64> {
        None
    }

    /// Adds tools to the catalog while the agent is created.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn register(&self, _catalog: &mut Catalog, _runtime: &RuntimeContext) -> Result<()> {
        Ok(())
    }

    /// Contributes one immutable system-prompt section while the agent is created.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn prompt_section(&self, _runtime: &RuntimeContext) -> Result<Option<PromptSection>> {
        Ok(None)
    }

    /// Declares commands and status data that any frontend may render for one session.
    fn frontend(&self, _session_id: &str) -> FrontendContribution {
        FrontendContribution::default()
    }

    /// Renders an event owned by this capability for the destination session.
    ///
    /// Session-bound handles must only be exposed when they belong to `session_id`.
    fn render(&self, _event: &EventMsg, _session_id: &str) -> Option<FrontendBlock> {
        None
    }

    /// Handles a command declared by this middleware's frontend contribution.
    fn command<'a>(
        &'a self,
        context: MiddlewareCommandContext<'a>,
    ) -> BoxFuture<'a, Result<MiddlewareCommandOutput>> {
        Box::pin(async move {
            Err(Error::Unknown(format!(
                "middleware command `{}/{}`",
                self.name(),
                context.command
            )))
        })
    }

    /// Starts or re-enters a session lifecycle.
    fn session_start<'a>(
        &'a self,
        _context: &'a mut SessionStartContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Reports whether this middleware is the session's conversation-message preparer.
    fn handles_messages(&self) -> bool {
        false
    }

    /// Validates and prepares one conversation message for its lifecycle boundary.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn route_message<'a>(
        &'a self,
        _context: &'a mut MessageRouteContext<'_>,
    ) -> BoxFuture<'a, Result<SubmissionResult>> {
        Box::pin(async move {
            Err(Error::Internal(format!(
                "middleware `{}` claimed messages but did not prepare them",
                self.name()
            )))
        })
    }

    /// Produces capability UI cleanup when one queued message reaches its boundary.
    fn message_boundary_events(&self, _submission_id: &str) -> Vec<EventMsg> {
        Vec::new()
    }

    /// Intercepts a prepared conversation message at its delivery boundary.
    fn message_submit<'a>(
        &'a self,
        _context: &'a mut MessageSubmitContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Handles a capability command while a turn is active.
    ///
    /// The active model, tool, or hook future is not polled until this returns. Implementations
    /// must keep work bounded and must not await a resource held by that active future. Return
    /// `None` when the command is unavailable during the active turn.
    fn active_command<'a>(
        &'a self,
        _context: &'a mut ActiveCommandContext<'_>,
    ) -> BoxFuture<'a, Result<Option<SubmissionResult>>> {
        Box::pin(async { Ok(None) })
    }

    /// Mutates durable context before the next model request is assembled.
    fn pre_model<'a>(&'a self, _context: &'a mut ModelContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Hides registered tools whose capability is unavailable at this boundary.
    fn tool_exposure<'a>(
        &'a self,
        _context: &'a mut ToolExposureContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Intercepts one normalized tool call before authorization and persistence.
    fn pre_tool_use<'a>(
        &'a self,
        _context: &'a mut PreToolUseContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Decides whether an approval request should be deferred, allowed, or denied.
    fn permission_request<'a>(
        &'a self,
        _context: &'a mut PermissionRequestContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Transforms model-visible feedback after a tool has executed.
    fn post_tool_use<'a>(
        &'a self,
        _context: &'a mut PostToolUseContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Intercepts context immediately before compaction and may stop the active turn.
    fn pre_compact<'a>(
        &'a self,
        _context: &'a mut CompactContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Repairs or discards capability-owned projections before compacted input is committed.
    /// The original input is read-only; changes are validated before the rewrite is saved.
    fn prepare_compacted_input(
        &self,
        _original: crate::backend::model::ModelInput<'_>,
        _compacted: &mut Vec<Arc<Value>>,
    ) {
    }

    /// Intercepts the committed compacted context and may stop the active turn.
    fn post_compact<'a>(
        &'a self,
        _context: &'a mut CompactContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Decides whether a naturally stopped model should continue once more.
    fn stop<'a>(&'a self, _context: &'a mut StopContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Observes terminal bookkeeping for a completed or aborted turn.
    fn turn_end<'a>(&'a self, _context: &'a mut TurnEndContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Releases session-local state when the agent runtime stops.
    fn session_end<'a>(&'a self, _runtime: &'a RuntimeContext) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Subscribes to the idle timer: how long after a turn ends `idle` should run.
    /// The runtime fires it at most once per idle period; `None` arms no timer.
    fn idle_after(&self, _session_id: &SessionId) -> Option<std::time::Duration> {
        None
    }

    /// Runs in a hidden turn once the session stayed idle for `idle_after`; no model step follows.
    fn idle<'a>(&'a self, _context: &'a mut ModelContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Keeps this capability out of child agents created from the root's configuration.
    fn main_agent_only(&self) -> bool {
        false
    }

    /// Reports work this capability still runs for the session outside an active turn.
    fn has_background_work<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

/// One middleware-owned section of the assembled system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSection {
    title: Option<&'static str>,
    body: String,
    context_kind: crate::protocol::ContextPartKind,
    portable_compaction: bool,
}

impl PromptSection {
    /// Uses the contributing middleware's stable name as the Markdown heading.
    #[must_use]
    pub fn new(body: impl Into<String>) -> Self {
        Self {
            title: None,
            body: body.into(),
            context_kind: crate::protocol::ContextPartKind::Capabilities,
            portable_compaction: false,
        }
    }

    /// Uses an explicit Markdown heading when the middleware name is ambiguous.
    #[must_use]
    pub fn titled(title: &'static str, body: impl Into<String>) -> Self {
        Self {
            title: Some(title),
            body: body.into(),
            context_kind: crate::protocol::ContextPartKind::Capabilities,
            portable_compaction: false,
        }
    }

    /// Declares which context-breakdown bucket this section's bytes belong to.
    #[must_use]
    pub fn with_context_kind(mut self, kind: crate::protocol::ContextPartKind) -> Self {
        self.context_kind = kind;
        self
    }

    /// Controls whether cross-model compaction forwards this section alongside base
    /// Bot instructions. Actor tool manuals stay excluded by default (`false`).
    #[must_use]
    pub const fn with_portable_compaction(mut self, include: bool) -> Self {
        self.portable_compaction = include;
        self
    }
}

/// Assembled actor and cross-model compaction prompts, plus per-section byte sizes.
pub(crate) struct AssembledPrompts {
    pub(crate) actor: String,
    pub(crate) portable_compaction: String,
    pub(crate) sizes: Vec<(crate::protocol::ContextPartKind, usize)>,
}

/// A validated, declaration-ordered middleware pipeline.
///
/// Registration, prompt sections, and forward hooks follow declaration order;
/// only [`Middleware::session_end`] unwinds in reverse. Prompt sections are composed
/// once at agent creation; dynamic durable state belongs in `pre_model`.
#[derive(Clone)]
pub struct MiddlewareStack {
    entries: Vec<Arc<dyn Middleware>>,
}

impl std::fmt::Debug for MiddlewareStack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_list()
            .entries(self.entries.iter().map(|entry| entry.name()))
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct SessionStartResult {
    pub(crate) stop_reason: Option<String>,
    pub(crate) input_changed: bool,
}

impl MiddlewareStack {
    /// Creates a stack and rejects duplicate or incompatible middleware.
    /// # Errors
    ///
    /// Returns an error if configuration is invalid or a required resource cannot be initialized.
    pub fn new(entries: Vec<Arc<dyn Middleware>>) -> Result<Self> {
        let mut names = BTreeSet::new();
        let mut message_handler = None;
        for entry in &entries {
            if !names.insert(entry.name()) {
                return Err(Error::Duplicate(format!("middleware `{}`", entry.name())));
            }
            if entry.handles_messages()
                && let Some(owner) = message_handler.replace(entry.name())
            {
                return Err(Error::Internal(format!(
                    "conversation messages are owned by both `{owner}` and `{}`",
                    entry.name()
                )));
            }
        }
        Ok(Self { entries })
    }

    pub(crate) fn for_child_agents(&self) -> Self {
        // Removing entries from a validated stack cannot introduce a conflict.
        Self {
            entries: self
                .entries
                .iter()
                .filter(|entry| !entry.main_agent_only())
                .map(Arc::clone)
                .collect(),
        }
    }

    pub(crate) fn with_sandbox(&self, sandbox: Arc<Sandbox>) -> Result<Self> {
        let sandbox: Arc<dyn Middleware> = sandbox;
        Self::new(
            std::iter::once(sandbox)
                .chain(self.entries.iter().map(Arc::clone))
                .collect(),
        )
    }

    /// Builds the immutable tool catalog once.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn catalog(&self, runtime: &RuntimeContext) -> Result<Catalog> {
        let mut catalog = Catalog::default();
        let mut validated = BTreeSet::new();
        for entry in &self.entries {
            entry.register(&mut catalog, runtime)?;
            let added = catalog
                .tool_names()
                .filter(|name| !validated.contains(*name))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            for name in added {
                validate_tool_rendering(entry.as_ref(), &name, &runtime.session_id)?;
                validated.insert(name);
            }
        }
        catalog.publish_progress_to(Arc::clone(&runtime.frontend));
        catalog.finalize()?;
        Ok(catalog)
    }

    /// The smallest input-token limit installed middleware enforce for a context window.
    pub(crate) fn context_limit(&self, context_window: i64) -> i64 {
        self.entries
            .iter()
            .filter_map(|entry| entry.context_limit(context_window))
            .min()
            .unwrap_or(context_window)
    }

    /// The assembled prompts and the bytes each middleware contributed to the actor prompt;
    /// the base prompt counts as [`ContextPartKind::Instructions`].
    pub(crate) fn system_prompt(
        &self,
        base: &str,
        runtime: &RuntimeContext,
    ) -> Result<AssembledPrompts> {
        let header = format!("**instructions**\n\n{}", base.trim());
        let mut actor = String::with_capacity(header.len());
        actor.push_str(&header);
        let mut portable_compaction = header;
        let mut sizes = vec![(crate::protocol::ContextPartKind::Instructions, actor.len())];
        for entry in &self.entries {
            let Some(section) = entry.prompt_section(runtime)? else {
                continue;
            };
            let body = section.body.trim();
            if body.is_empty() {
                return Err(Error::Internal(format!(
                    "middleware `{}` returned an empty prompt section",
                    entry.name()
                )));
            }
            let title = section.title.unwrap_or_else(|| entry.name()).trim();
            if title.is_empty() || title.lines().count() != 1 {
                return Err(Error::Internal(format!(
                    "middleware `{}` returned an invalid prompt section title",
                    entry.name()
                )));
            }
            let start = actor.len();
            actor.push_str("\n\n**");
            actor.push_str(title);
            actor.push_str("**\n\n");
            actor.push_str(body);
            sizes.push((section.context_kind, actor.len() - start));
            if section.portable_compaction {
                portable_compaction.push_str("\n\n**");
                portable_compaction.push_str(title);
                portable_compaction.push_str("**\n\n");
                portable_compaction.push_str(body);
            }
        }
        Ok(AssembledPrompts {
            actor,
            portable_compaction,
            sizes,
        })
    }

    /// Builds and validates the frontend-neutral capability catalog.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn frontend(&self, session_id: &str) -> Result<Vec<FrontendContribution>> {
        let contributions = self.declared_frontend(session_id);
        validate_frontend(&contributions)?;
        Ok(contributions)
    }

    /// Every installed middleware appears in the catalog under its own name.
    fn declared_frontend(&self, session_id: &str) -> Vec<FrontendContribution> {
        let mut contributions = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let mut contribution = entry.frontend(session_id);
            contribution.capability = entry.name().into();
            contributions.push(contribution);
        }
        contributions
    }

    fn message_handler(&self) -> Option<&Arc<dyn Middleware>> {
        self.entries.iter().find(|entry| entry.handles_messages())
    }

    fn message_handler_required(&self) -> Result<&Arc<dyn Middleware>> {
        self.message_handler().ok_or_else(|| {
            Error::Internal("conversation message middleware is not installed".into())
        })
    }

    /// The message handler with the queue scoped to it.
    fn handler_queue<'q>(
        &self,
        queued_messages: &'q mut Vec<DurableQueuedMessage>,
    ) -> Result<(&Arc<dyn Middleware>, MessageQueue<'q>)> {
        let entry = self.message_handler_required()?;
        Ok((entry, MessageQueue::scoped(queued_messages, entry.name())))
    }

    pub(crate) fn require_message_handler(&self) -> Result<()> {
        self.message_handler_required().map(|_| ())
    }

    pub(crate) fn validate_message_queue(&self, queued: &[DurableQueuedMessage]) -> Result<()> {
        let owner = self.message_handler_required()?.name();
        if queued.iter().all(|item| item.owner() == owner) {
            Ok(())
        } else {
            Err(Error::Checkpoint(
                "queued message is owned by unavailable middleware".into(),
            ))
        }
    }

    pub(crate) async fn route_message(
        &self,
        context: &mut MessageRouteContext<'_>,
    ) -> Result<SubmissionResult> {
        let entry = self.message_handler_required()?;
        context.queued_messages.scope(entry.name());
        entry.route_message(context).await
    }

    pub(crate) async fn active_command(
        &self,
        middleware: &str,
        context: &mut ActiveCommandContext<'_>,
    ) -> Result<Option<SubmissionResult>> {
        let Some(entry) = self.entries.iter().find(|entry| entry.name() == middleware) else {
            return Ok(None);
        };
        if !declares_command(entry, context.session_id.as_str(), context.command) {
            return Ok(Some(SubmissionResult::Rejected(format!(
                "unknown middleware command `{middleware}/{}`",
                context.command
            ))));
        }
        if entry.handles_messages() {
            context.queued_messages.scope(entry.name());
        }
        entry.active_command(context).await
    }

    pub(crate) fn stage_model_messages(
        &self,
        queued_messages: &mut Vec<DurableQueuedMessage>,
        turn_id: &str,
    ) -> Result<Vec<PreparedMessage>> {
        let (entry, mut queue) = self.handler_queue(queued_messages)?;
        let mut messages = queue.stage_model_messages(turn_id)?;
        for message in &mut messages {
            message.boundary_events = entry.message_boundary_events(&message.submission_id);
        }
        Ok(messages)
    }

    pub(crate) fn messages_ready(
        &self,
        queued_messages: &[DurableQueuedMessage],
        turn_id: &str,
    ) -> Result<bool> {
        let entry = self.message_handler_required()?;
        Ok(queued_messages.iter().any(|item| {
            item.owner() == entry.name()
                && matches!(
                    item.boundary(),
                    crate::backend::checkpoint::QueuedMessageBoundary::Steer {
                        turn_id: target
                    } if target == turn_id
                )
        }))
    }

    pub(crate) fn next_turn(
        &self,
        queued_messages: &mut Vec<DurableQueuedMessage>,
    ) -> Result<Option<PreparedMessage>> {
        let (entry, queue) = self.handler_queue(queued_messages)?;
        Ok(queue.next_turn()?.map(|mut message| {
            message.boundary_events = entry.message_boundary_events(&message.submission_id);
            message
        }))
    }

    pub(crate) fn consume_next_turn(
        &self,
        queued_messages: &mut Vec<DurableQueuedMessage>,
        submission_id: &str,
    ) -> Result<(usize, DurableQueuedMessage)> {
        let (_, mut queue) = self.handler_queue(queued_messages)?;
        queue.consume_next_turn(submission_id)
    }

    pub(crate) async fn message_submit(
        &self,
        turn: TurnIdentity<'_>,
        message: &PreparedMessage,
        events: &mut Vec<EventMsg>,
        receipts: &delivery_once::Receipts,
    ) -> Result<MessageSubmitResult> {
        let event = message
            .event
            .message()
            .ok_or_else(|| Error::Checkpoint("prepared event is not a message".into()))?;
        let mut context = MessageSubmitContext {
            submission_id: &message.submission_id,
            turn,
            author: &event.author,
            message: &event.text,
            attachments: &event.attachments,
            events,
            delivery_once: delivery_once::DeliveryOnce::new(receipts),
            input: Vec::new(),
            rejection: None,
            show_message: true,
        };
        for entry in &self.entries {
            context.delivery_once.owner = entry.name();
            entry.message_submit(&mut context).await?;
        }
        Ok(MessageSubmitResult {
            input: context.input,
            rejection: context.rejection,
            show_message: context.show_message,
        })
    }

    pub(crate) fn finish_message_turn(
        &self,
        queued_messages: &mut Vec<DurableQueuedMessage>,
        turn_id: &str,
        outcome: ExecutionOutcome,
    ) -> Result<()> {
        let (_, mut queue) = self.handler_queue(queued_messages)?;
        if outcome == ExecutionOutcome::Completed {
            return Ok(());
        }
        queue.promote_failed_turn(turn_id)
    }

    pub(crate) async fn session_start(
        &self,
        runtime: &RuntimeContext,
        tools: &Catalog,
        queued_messages: &[DurableQueuedMessage],
        source: SessionStartSource,
        input: &mut Vec<Arc<Value>>,
        receipts: &mut delivery_once::Receipts,
    ) -> Result<SessionStartResult> {
        let compact_input = (source == SessionStartSource::Compact)
            .then(|| input.iter().map(Arc::clone).collect::<Vec<_>>());
        let mut context = SessionStartContext {
            runtime,
            tools,
            delivery_once: delivery_once::DeliveryOnce::new(receipts),
            source,
            queued_messages: QueuedMessageSnapshot::default(),
            input,
            input_changed: false,
            stop_reason: None,
        };
        for (index, entry) in self.entries.iter().enumerate() {
            context.delivery_once.owner = entry.name();
            context.queued_messages =
                QueuedMessageSnapshot::for_owner(entry.name(), queued_messages);
            if let Err(error) = entry.session_start(&mut context).await {
                if let Some(input) = compact_input {
                    *context.input = input;
                    return Err(error);
                }
                let mut rollback_error = None;
                for started in self.entries.iter().take(index).rev() {
                    if let Err(error) = started.session_end(runtime).await
                        && rollback_error.is_none()
                    {
                        rollback_error = Some(error);
                    }
                }
                return Err(match rollback_error {
                    Some(rollback) => Error::Rollback {
                        primary: Box::new(error),
                        rollback: Box::new(rollback),
                    },
                    None => error,
                });
            }
        }
        let mut result = SessionStartResult {
            stop_reason: context.stop_reason,
            input_changed: context.input_changed,
        };
        result.input_changed |= delivery_once::record(receipts, input);
        Ok(result)
    }

    pub(crate) async fn prepare_model(
        &self,
        mut context: ModelContext<'_>,
        idle: Option<&[&str]>,
    ) -> Result<()> {
        let supports_tool_image_input =
            context.model.supports_tool_image_input(context.provider)?;
        self.resolve_tool_exposure(
            context.session_id,
            supports_tool_image_input,
            context.available_tools,
        )
        .await?;
        if let Some(due) = idle {
            for entry in self
                .entries
                .iter()
                .filter(|entry| due.contains(&entry.name()))
            {
                entry.idle(&mut context).await?;
            }
            return Ok(());
        }
        for entry in &self.entries {
            entry.pre_model(&mut context).await?;
        }
        Ok(())
    }

    pub(crate) async fn resolve_tool_exposure(
        &self,
        session_id: &SessionId,
        supports_tool_image_input: bool,
        available: &mut BTreeSet<String>,
    ) -> Result<()> {
        for entry in &self.entries {
            entry
                .tool_exposure(&mut ToolExposureContext {
                    session_id,
                    supports_tool_image_input,
                    available,
                })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn pre_tool_use(&self, context: &mut PreToolUseContext<'_>) -> Result<()> {
        for entry in &self.entries {
            context.delivery_once.owner = entry.name();
            entry.pre_tool_use(context).await?;
        }
        Ok(())
    }

    pub(crate) async fn permission_request(
        &self,
        context: &mut PermissionRequestContext<'_>,
    ) -> Result<()> {
        for entry in &self.entries {
            entry.permission_request(context).await?;
        }
        Ok(())
    }

    pub(crate) async fn post_tool_use(&self, context: &mut PostToolUseContext<'_>) -> Result<()> {
        for entry in &self.entries {
            context.delivery_once.owner = entry.name();
            entry.post_tool_use(context).await?;
        }
        Ok(())
    }

    pub(crate) async fn pre_compact(
        &self,
        mut context: CompactContext<'_>,
    ) -> Result<Option<String>> {
        for entry in &self.entries {
            entry.pre_compact(&mut context).await?;
        }
        Ok(context.stop_reason)
    }

    pub(crate) fn prepare_compacted_input(
        &self,
        original: crate::backend::model::ModelInput<'_>,
        compacted: &mut Vec<Arc<Value>>,
    ) -> Result<()> {
        for entry in &self.entries {
            entry.prepare_compacted_input(original, compacted);
        }
        tools::progress::preserve(original, compacted)
    }

    pub(crate) async fn post_compact(
        &self,
        mut context: CompactContext<'_>,
    ) -> Result<Option<String>> {
        for entry in &self.entries {
            entry.post_compact(&mut context).await?;
        }
        Ok(context.stop_reason)
    }

    pub(crate) async fn stop(&self, context: &mut StopContext<'_>) -> Result<()> {
        for entry in &self.entries {
            entry.stop(context).await?;
        }
        Ok(())
    }

    pub(crate) async fn turn_end(&self, mut context: TurnEndContext<'_>) -> Result<()> {
        for entry in &self.entries {
            context.owner = Some(entry.name());
            entry.turn_end(&mut context).await?;
        }
        Ok(())
    }

    pub(crate) async fn session_end(&self, runtime: &RuntimeContext) -> Result<()> {
        let mut first_error = None;
        for entry in self.entries.iter().rev() {
            if let Err(error) = entry.session_end(runtime).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) async fn command(
        &self,
        middleware: &str,
        context: MiddlewareCommandContext<'_>,
    ) -> Result<MiddlewareCommandOutput> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.name() == middleware)
            .ok_or_else(|| Error::Unknown(format!("middleware `{middleware}`")))?;
        if !declares_command(entry, context.session_id, context.command) {
            return Err(Error::Unknown(format!(
                "middleware command `{middleware}/{}`",
                context.command
            )));
        }
        entry.command(context).await
    }
}

/// Commands reach a middleware only when its frontend contribution declares them.
fn declares_command(entry: &Arc<dyn Middleware>, session_id: &str, command: &str) -> bool {
    entry
        .frontend(session_id)
        .commands
        .iter()
        .any(|declared| *declared.name == *command)
}

fn validate_tool_rendering(
    middleware: &dyn Middleware,
    tool_name: &str,
    session_id: &str,
) -> Result<()> {
    let events = [
        (
            "ToolCallBegin",
            EventMsg::ToolCallBegin(ToolCallBeginEvent {
                output_index: None,
                model_step_id: None,
                turn_id: "validation".into(),
                call_id: "validation".into(),
                name: tool_name.into(),
                arguments: serde_json::json!({}),
            }),
        ),
        (
            "successful ToolCallEnd",
            EventMsg::ToolCallEnd(ToolCallEndEvent {
                model_step_id: None,
                turn_id: "validation".into(),
                call_id: "validation".into(),
                name: tool_name.into(),
                output: String::new().into(),
                is_error: false,
            }),
        ),
        (
            "error ToolCallEnd",
            EventMsg::ToolCallEnd(ToolCallEndEvent {
                model_step_id: None,
                turn_id: "validation".into(),
                call_id: "validation".into(),
                name: tool_name.into(),
                output: "validation error".into(),
                is_error: true,
            }),
        ),
    ];
    for (event_name, event) in events {
        if middleware.render(&event, session_id).is_none() {
            return Err(Error::Internal(format!(
                "middleware `{}` registered tool `{tool_name}` but does not render `{event_name}`",
                middleware.name()
            )));
        }
    }
    Ok(())
}

fn validate_frontend(contributions: &[FrontendContribution]) -> Result<()> {
    let mut commands = BTreeSet::new();
    let mut widgets = BTreeSet::new();
    let mut references = BTreeSet::new();
    for contribution in contributions {
        for command in &contribution.commands {
            if command.name.is_empty() || command.name.chars().any(char::is_whitespace) {
                return Err(Error::Internal(format!(
                    "invalid frontend command `{}`",
                    command.name
                )));
            }
            if !commands.insert(&*command.name) {
                return Err(Error::Duplicate(format!(
                    "frontend command `{}`",
                    command.name
                )));
            }
        }
        for item in &contribution.widgets {
            if item.id.is_empty() || !widgets.insert((&*contribution.capability, &*item.id)) {
                return Err(Error::Duplicate(format!(
                    "frontend status `{}/{}`",
                    contribution.capability, item.id
                )));
            }
            if matches!(item.slot, FrontendSlot::Navigation | FrontendSlot::ChatMenu)
                && (item.text.trim().is_empty()
                    || (item.content.is_none() && item.action.is_none()))
            {
                return Err(Error::Internal(format!(
                    "frontend surface `{}/{}` requires a label and content or action",
                    contribution.capability, item.id
                )));
            }
            if let Some(FrontendWidgetContent::ActionList {
                title,
                items,
                actions,
            }) = &item.content
            {
                validate_action_list(title, items)?;
                validate_actions(actions)?;
            }
        }
        for reference in &contribution.references {
            if reference.trigger.is_control()
                || reference.trigger.is_whitespace()
                || reference.value.is_empty()
                || reference.value.chars().any(char::is_whitespace)
            {
                return Err(Error::Internal(format!(
                    "invalid frontend reference `{}{}`",
                    reference.trigger, reference.value
                )));
            }
            if !references.insert((reference.trigger, &*reference.value)) {
                return Err(Error::Duplicate(format!(
                    "frontend reference `{}{}`",
                    reference.trigger, reference.value
                )));
            }
        }
    }
    Ok(())
}

fn validate_action_list(title: &str, items: &[FrontendActionListItem]) -> Result<()> {
    if title.trim().is_empty() {
        return Err(Error::Internal(
            "frontend action list title is empty".into(),
        ));
    }
    let mut item_ids = BTreeSet::new();
    for item in items {
        if item.id.trim().is_empty() || item.text.trim().is_empty() {
            return Err(Error::Internal(
                "frontend action list item requires an ID and text".into(),
            ));
        }
        if !item_ids.insert(&item.id) {
            return Err(Error::Duplicate(format!(
                "frontend action list item `{}`",
                item.id
            )));
        }
        validate_actions(&item.actions)?;
    }
    Ok(())
}

fn validate_actions(actions: &[crate::protocol::FrontendAction]) -> Result<()> {
    let mut action_ids = BTreeSet::new();
    for action in actions {
        if action.id.trim().is_empty()
            || action.label.trim().is_empty()
            || action.symbol.as_str().trim().is_empty()
            || (action.input_from_label
                && (action.editor.is_some()
                    || !matches!(
                        action.op,
                        crate::protocol::Op::CapabilityCommand { input: None, .. }
                    )))
            || action.editor.as_ref().is_some_and(|editor| {
                editor.title.trim().is_empty()
                    || editor.label.trim().is_empty()
                    || editor.submit_label.trim().is_empty()
            })
        {
            return Err(Error::Internal(
                "frontend list action requires an ID, label, and symbol".into(),
            ));
        }
        if !action_ids.insert(&action.id) {
            return Err(Error::Duplicate(format!(
                "frontend list action `{}`",
                action.id
            )));
        }
    }
    Ok(())
}

/// Loads one middleware state record, or the default when none is saved.
pub(crate) async fn load_state_or_default<T: serde::de::DeserializeOwned + Default>(
    checkpoints: &dyn crate::backend::checkpoint::CheckpointStore,
    scope: &str,
    key: &str,
) -> Result<T> {
    Ok(checkpoints
        .load_state(scope, key)
        .await?
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default())
}

fn approximate_item_tokens(item: &Value, estimate: TokenEstimate) -> usize {
    let image_tokens = crate::protocol::content_parts(item)
        .into_iter()
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("input_image"))
        .fold(0usize, |total, part| {
            let width = part
                .pointer("/image/width")
                .and_then(Value::as_u64)
                .unwrap_or(2048);
            let height = part
                .pointer("/image/height")
                .and_then(Value::as_u64)
                .unwrap_or(2048);
            // Conservative tile estimate; observed provider usage also drives compaction.
            let tokens = width
                .div_ceil(512)
                .saturating_mul(height.div_ceil(512))
                .saturating_mul(256)
                .saturating_add(256);
            total.saturating_add(usize::try_from(tokens).unwrap_or(usize::MAX))
        });
    serialized_len(&PublicItem(item))
        .map_or(0, |bytes| estimate.tokens(bytes))
        .saturating_add(image_tokens)
        .max(1)
}

struct PublicItem<'a>(&'a Value);

impl Serialize for PublicItem<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let Some(fields) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let mut map = serializer.serialize_map(None)?;
        for (name, value) in fields.iter().filter(|(name, _)| !name.starts_with('_')) {
            if let Some(parts) = value.as_array()
                && crate::protocol::content_parts(self.0)
                    .is_some_and(|content| std::ptr::eq(parts, content))
            {
                map.serialize_entry(name, &ImageTokenContent(parts))?;
            } else {
                map.serialize_entry(name, value)?;
            }
        }
        map.end()
    }
}

struct ImageTokenContent<'a>(&'a [Value]);

impl Serialize for ImageTokenContent<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.iter().map(|part| {
            (part.get("type").and_then(Value::as_str) != Some("input_image")).then_some(part)
        }))
    }
}

#[cfg(test)]
mod tests;
