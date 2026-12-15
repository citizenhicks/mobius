//! Durable execution records and approval state.

use crate::SessionId;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use crate::backend::sandbox::NetworkAccess;
use crate::backend::sandbox::SandboxMode;
use crate::protocol::MessageAuthor;
use crate::protocol::TokenUsage;
use crate::protocol::ToolCall;

/// Durable phase of the user turn currently running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecutionPhase {
    /// Selects the model case.
    Model,
    /// Selects the completion case.
    Completion {
        /// The last assistant message.
        last_assistant_message: Option<String>,
    },
}

/// Minimal state to restart an uncommitted provider step against the existing context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedReply {
    /// Published recovery handle.
    pub offer: Arc<crate::protocol::ReplyRetry>,
    /// Model step index within the turn to resume from.
    pub step_index: usize,
    /// Original author whose permissions and tool exposure must be retained.
    pub author: Arc<MessageAuthor>,
    /// Whether the turn was already running its stop hook.
    pub stop_hook_active: bool,
    /// Active context identity at failure.
    pub context_epoch: u64,
    /// Active context length at failure.
    pub context_count: usize,
}

/// Mutable state for the user turn currently running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveExecution {
    /// The submission identifier.
    pub submission_id: Arc<str>,
    /// Trusted provenance of the message that initiated this execution.
    pub author: Arc<MessageAuthor>,
    /// The turn identifier.
    pub turn_id: Arc<str>,
    /// The started at milliseconds.
    pub started_at_ms: i64,
    /// The model calls.
    pub model_calls: u64,
    /// Tool results accepted by the execution; in-flight calls are excluded.
    pub tool_calls: u64,
    /// Accepted tool results marked as failures.
    pub failed_tool_calls: u64,
    /// The usage.
    pub usage: TokenUsage,
    /// The model step whose tools may still be executing or awaiting approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_step_id: Option<Arc<str>>,
    /// Failed request which started this manual retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<Arc<str>>,
    /// The next model step.
    pub next_model_step: usize,
    /// The stop hook active.
    pub stop_hook_active: bool,
    /// The phase.
    pub phase: ExecutionPhase,
    /// A hidden turn started by the idle timer; it runs idle hooks instead of a model step.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idle: bool,
}

/// The model step currently in flight for an active execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveModelStep {
    /// The model step identifier.
    pub model_step_id: Arc<str>,
    /// The step index.
    pub step_index: usize,
    /// The started at milliseconds.
    pub started_at_ms: i64,
}

/// Terminal outcome of one user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOutcome {
    /// Selects the completed case.
    Completed,
    /// Selects the aborted case.
    Aborted,
    /// Selects the failed case.
    Failed,
}

/// Why a turn ended before its agent finished answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    /// The user stopped the turn.
    Interrupted,
    /// The user chose to abort at an approval prompt.
    ApprovalAborted,
    /// A hook refused the submitted message.
    Rejected,
    /// A session-start hook stopped a turn that was being resumed.
    StoppedOnResume,
    /// The runtime restarted while the turn was running.
    Restarted,
    /// The agent runner stopped unexpectedly.
    RunnerFailed,
    /// The frontend that submitted the turn went away.
    FrontendDisconnected,
    /// The turn used its whole budget of model steps.
    StepLimit,
    /// A model provider call failed.
    ProviderError,
    /// Any other failure.
    Error,
}

impl TurnEndReason {
    /// The outcome a turn ending this way is recorded with.
    #[must_use]
    pub const fn outcome(self) -> ExecutionOutcome {
        match self {
            Self::Interrupted
            | Self::ApprovalAborted
            | Self::Rejected
            | Self::StoppedOnResume
            | Self::Restarted => ExecutionOutcome::Aborted,
            Self::RunnerFailed
            | Self::FrontendDisconnected
            | Self::StepLimit
            | Self::ProviderError
            | Self::Error => ExecutionOutcome::Failed,
        }
    }

    /// Display text for a reason that carries no detail of its own.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::ApprovalAborted => "approval aborted",
            Self::Rejected => "rejected",
            Self::StoppedOnResume => "stopped on resume",
            Self::Restarted => "interrupted by restart",
            Self::RunnerFailed => "agent runner failed",
            Self::FrontendDisconnected => "frontend disconnected",
            Self::StepLimit => "model step limit reached",
            Self::ProviderError => "provider error",
            Self::Error => "error",
        }
    }

    /// The reason a turn failing with `error` ends for.
    #[must_use]
    pub fn of(error: &crate::Error) -> Self {
        match error {
            crate::Error::FrontendDisconnected => Self::FrontendDisconnected,
            crate::Error::StepLimit(_) => Self::StepLimit,
            error if error.failure().is_some() => Self::ProviderError,
            _ => Self::Error,
        }
    }
}

/// The outcome of a turn that ended for `end`, or completed when there is none.
#[must_use]
pub fn outcome_of(end: Option<TurnEndReason>) -> ExecutionOutcome {
    end.map_or(ExecutionOutcome::Completed, TurnEndReason::outcome)
}

/// Durable observability record for one completed user turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    /// The session identifier.
    pub session_id: SessionId,
    /// The submission identifier.
    pub submission_id: Arc<str>,
    /// Trusted initiating message provenance retained after the turn ends.
    pub author: Arc<MessageAuthor>,
    /// The turn identifier.
    pub turn_id: Arc<str>,
    /// The started at milliseconds.
    pub started_at_ms: i64,
    /// The finished at milliseconds.
    pub finished_at_ms: i64,
    /// The elapsed milliseconds.
    pub elapsed_ms: u64,
    /// The outcome.
    pub outcome: ExecutionOutcome,
    /// Why the turn ended early; absent when it completed and on records older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<TurnEndReason>,
    /// The model calls.
    pub model_calls: u64,
    /// The tool calls.
    pub tool_calls: u64,
    /// The failed tool calls.
    pub failed_tool_calls: u64,
    /// The usage.
    pub usage: TokenUsage,
}

/// Aggregate execution metrics for one durable session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionStats {
    /// The run count.
    pub run_count: u64,
    /// The failed run count.
    pub failed_run_count: u64,
    /// The aborted run count.
    pub aborted_run_count: u64,
    /// The model calls.
    pub model_calls: u64,
    /// The tool calls.
    pub tool_calls: u64,
    /// The failed tool calls.
    pub failed_tool_calls: u64,
    /// The elapsed milliseconds.
    pub elapsed_ms: u64,
    /// The usage.
    pub usage: TokenUsage,
}

/// One intentional replacement of active model history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRewriteReason {
    /// Bounds materialized attachment images retained for replay.
    Attachments,
    /// Selects the compaction case.
    Compaction,
    /// Discards provider-owned reasoning before a different model route replays context.
    ModelChange,
    /// Selects the memory case.
    Memory,
}

impl ContextRewriteReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Attachments => "attachments",
            Self::Compaction => "compaction",
            Self::ModelChange => "model_change",
            Self::Memory => "memory",
        }
    }
}

/// The latest deliberate active-context rewrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRewrite {
    /// The epoch.
    pub epoch: u64,
    /// The reasons.
    pub reasons: Vec<ContextRewriteReason>,
}

impl ExecutionStats {
    pub(crate) fn checked_record(&mut self, record: &ExecutionRecord) -> Option<()> {
        // Stage the sum so overflow leaves the existing aggregate unchanged.
        let usage = self.usage.checked_sum(&record.usage)?;
        let mut next = self.checked_sum(&Self {
            run_count: 1,
            failed_run_count: u64::from(record.outcome == ExecutionOutcome::Failed),
            aborted_run_count: u64::from(record.outcome == ExecutionOutcome::Aborted),
            model_calls: record.model_calls,
            tool_calls: record.tool_calls,
            failed_tool_calls: record.failed_tool_calls,
            elapsed_ms: record.elapsed_ms,
            usage: TokenUsage::default(),
        })?;
        next.usage = usage;
        *self = next;
        Some(())
    }

    /// Adds completed execution totals, leaving this value unchanged on overflow.
    pub fn checked_add(&mut self, other: &Self) -> Option<()> {
        *self = self.checked_sum(other)?;
        Some(())
    }

    fn checked_sum(&self, other: &Self) -> Option<Self> {
        Some(Self {
            run_count: self.run_count.checked_add(other.run_count)?,
            failed_run_count: self.failed_run_count.checked_add(other.failed_run_count)?,
            aborted_run_count: self
                .aborted_run_count
                .checked_add(other.aborted_run_count)?,
            model_calls: self.model_calls.checked_add(other.model_calls)?,
            tool_calls: self.tool_calls.checked_add(other.tool_calls)?,
            failed_tool_calls: self
                .failed_tool_calls
                .checked_add(other.failed_tool_calls)?,
            elapsed_ms: self.elapsed_ms.checked_add(other.elapsed_ms)?,
            usage: self.usage.checked_sum(&other.usage)?,
        })
    }
}

/// A tool batch waiting for a frontend decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    /// The submission identifier.
    pub submission_id: Arc<str>,
    /// The turn identifier.
    pub turn_id: Arc<str>,
    /// The request identifier.
    pub request_id: Arc<str>,
    /// The approval call identifiers.
    pub approval_call_ids: Vec<Arc<str>>,
    /// The authorized call identifiers.
    pub authorized_call_ids: Vec<Arc<str>>,
    /// The calls.
    pub calls: Arc<[ToolCall]>,
    /// The reason.
    pub reason: String,
    /// The sandbox mode.
    pub sandbox_mode: SandboxMode,
    /// The network access.
    pub network_access: NetworkAccess,
    /// The decision received.
    pub decision_received: bool,
    /// When approval was requested, in Unix milliseconds; absent on checkpoints written before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_at_ms: Option<i64>,
}

impl PendingApproval {
    /// Presents only the calls awaiting approval, excluding already authorized calls.
    #[must_use]
    pub fn request_event(&self) -> crate::protocol::ExecApprovalRequestEvent {
        crate::protocol::ExecApprovalRequestEvent {
            id: Arc::clone(&self.request_id),
            turn_id: Arc::clone(&self.turn_id),
            calls: self
                .calls
                .iter()
                .filter(|call| self.approval_call_ids.contains(&call.call_id))
                .map(|call| crate::protocol::ApprovalCall {
                    call_id: Arc::clone(&call.call_id),
                    name: Arc::clone(&call.name),
                    arguments: call.arguments.clone(), // rules-allow: the pending approval keeps its calls
                    preview: None,
                })
                .collect(),
            reason: self.reason.clone(), // rules-allow: the pending approval stays durable while the event is emitted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_end_reason_has_its_outcome_and_errors_map_to_one() {
        assert_eq!(outcome_of(None), ExecutionOutcome::Completed);
        for aborted in [
            TurnEndReason::Interrupted,
            TurnEndReason::ApprovalAborted,
            TurnEndReason::Rejected,
            TurnEndReason::StoppedOnResume,
            TurnEndReason::Restarted,
        ] {
            assert_eq!(outcome_of(Some(aborted)), ExecutionOutcome::Aborted);
        }
        for (error, reason) in [
            (
                crate::Error::FrontendDisconnected,
                TurnEndReason::FrontendDisconnected,
            ),
            (crate::Error::StepLimit(8), TurnEndReason::StepLimit),
            (
                crate::Error::Auth("expired".into()),
                TurnEndReason::ProviderError,
            ),
            (crate::Error::Tool("broke".into()), TurnEndReason::Error),
        ] {
            assert_eq!(TurnEndReason::of(&error), reason);
            assert_eq!(reason.outcome(), ExecutionOutcome::Failed);
            assert!(!reason.label().is_empty());
        }
        assert_eq!(
            serde_json::to_value(TurnEndReason::StoppedOnResume).unwrap(),
            "stopped_on_resume"
        );
    }
}
