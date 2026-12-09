//! Run-bound conditional completion tool for private routine sessions.

use std::sync::{Arc, LazyLock};

use chrono::Utc;
use mobius::backend::model::ToolDefinition;
use mobius::middleware::manifest::MiddlewareManifest;
use mobius::middleware::tools::{Catalog, ExecutionMode, Tool, ToolContext, ToolExposure};
use mobius::middleware::{Middleware, PromptSection, RuntimeContext};
use mobius::protocol::FrontendSymbol;
use mobius::{BoxFuture, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bots::{BotStore, RoutineRunPolicySnapshot};
use crate::wire::{RoutineEvidenceRef, RoutineFindingRef, RoutineRunOutcome};

/// Tool name exposed to opted-in private routine runs.
pub(crate) const CONCLUDE_TOOL_NAME: &str = "conclude_routine_run";
const MAX_PRIOR_FINDINGS_IN_PROMPT: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    label: String,
    symbol: FrontendSymbol,
    description: String,
    conclude_routine_run: String,
    prompt: String,
}

struct Text {
    label: String,
    symbol: FrontendSymbol,
    description: String,
    prompt: String,
    tool: Arc<ToolDefinition>,
}

static TEXT: LazyLock<Text> = LazyLock::new(|| {
    let definition: Definition = mobius::config::embedded(include_str!("routine_completion.toml"));
    let tool = Arc::new(ToolDefinition {
        name: CONCLUDE_TOOL_NAME.into(),
        description: definition.conclude_routine_run,
        parameters: json!({
            "type": "object",
            "properties": {
                "outcome": {
                    "type": "string",
                    "enum": ["silent", "notify_user"]
                },
                "reason": {
                    "type": "string",
                    "description": "Required when outcome is silent; recorded in private run history."
                },
                "text": {
                    "type": "string",
                    "description": "Required when outcome is notify_user; concise Bot-authored message for persistent chat."
                },
                "finding": {
                    "type": "object",
                    "description": "Required when outcome is notify_user; source-grounded key and material version for deduplication.",
                    "properties": {
                        "key": { "type": "string" },
                        "version": { "type": "string" }
                    },
                    "required": ["key", "version"],
                    "additionalProperties": false
                },
                "evidence": {
                    "type": "array",
                    "description": "Optional recipient-visible source references (max 8).",
                    "maxItems": 8,
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string" },
                            "locator": { "type": "string" }
                        },
                        "required": ["label", "locator"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["outcome"],
            "additionalProperties": false
        }),
    });
    Text {
        label: definition.label,
        symbol: definition.symbol,
        description: definition.description,
        prompt: definition.prompt,
        tool,
    }
});

pub(crate) static MANIFEST: LazyLock<MiddlewareManifest> = LazyLock::new(|| MiddlewareManifest {
    id: "routine_completion",
    label: &TEXT.label,
    symbol: &TEXT.symbol,
    description: &TEXT.description,
    required: true,
    default_enabled: false,
    settings: &[],
    requires: &[],
});

pub(crate) struct RoutineCompletion {
    snapshot: RoutineRunPolicySnapshot,
    bots: Arc<BotStore>,
}

impl RoutineCompletion {
    pub(crate) fn new(snapshot: RoutineRunPolicySnapshot, bots: Arc<BotStore>) -> Self {
        Self { snapshot, bots }
    }
}

impl Middleware for RoutineCompletion {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn main_agent_only(&self) -> bool {
        true
    }

    fn register(&self, catalog: &mut Catalog, runtime: &RuntimeContext) -> Result<()> {
        if !matches!(runtime.role, mobius::agent::AgentRole::Main)
            || runtime.session_id != self.snapshot.session_id
            || *runtime.session_context.owner_id != *self.snapshot.bot_id
        {
            return Err(mobius::Error::Invalid(
                "Routine completion can only be installed in its bound private routine run".into(),
            ));
        }
        catalog.register(Arc::new(ConcludeRoutineTool {
            definition: Arc::clone(&TEXT.tool),
            run_id: Arc::clone(&self.snapshot.run_id),
            bots: Arc::clone(&self.bots),
        }))?;
        Ok(())
    }

    fn render(
        &self,
        event: &mobius::protocol::EventMsg,
        _: &str,
    ) -> Option<mobius::protocol::FrontendBlock> {
        mobius::middleware::tools::render_named_tool_event(event, CONCLUDE_TOOL_NAME)
    }

    fn prompt_section(&self, _: &RuntimeContext) -> Result<Option<PromptSection>> {
        let prior = self
            .bots
            .storage
            .recent_findings(
                &self.snapshot.bot_id,
                &self.snapshot.routine_id,
                self.snapshot.recipe_id.as_deref(),
                MAX_PRIOR_FINDINGS_IN_PROMPT,
            )
            .unwrap_or_default();
        if prior.is_empty() {
            return Ok(Some(PromptSection::new(&TEXT.prompt)));
        }
        let mut prompt = String::with_capacity(TEXT.prompt.len() + 256);
        prompt.push_str(&TEXT.prompt);
        prompt.push_str(
            "\n\nPreviously reported findings (do not repeat unless version materially changed):",
        );
        for item in prior {
            prompt.push_str("\n- key=`");
            prompt.push_str(&item.key);
            prompt.push_str("` version=`");
            prompt.push_str(&item.version);
            prompt.push('`');
        }
        Ok(Some(PromptSection::new(prompt)))
    }
}

struct ConcludeRoutineTool {
    definition: Arc<ToolDefinition>,
    run_id: Arc<str>,
    bots: Arc<BotStore>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConcludeArgs {
    outcome: ConcludeKind,
    reason: Option<String>,
    text: Option<String>,
    finding: Option<RoutineFindingRef>,
    #[serde(default)]
    evidence: Vec<RoutineEvidenceRef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConcludeKind {
    Silent,
    NotifyUser,
}

impl Tool for ConcludeRoutineTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Exclusive
    }

    fn call(
        &self,
        context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<mobius::protocol::ToolResponse>> {
        Box::pin(async move {
            let args: ConcludeArgs = serde_json::from_value(arguments)?;
            let outcome = match args.outcome {
                ConcludeKind::Silent => {
                    if args.text.is_some() || args.finding.is_some() || !args.evidence.is_empty() {
                        return Err(mobius::Error::Tool(
                            "silent outcome accepts only `reason`".into(),
                        ));
                    }
                    let reason = args.reason.ok_or_else(|| {
                        mobius::Error::Tool("silent outcome requires `reason`".into())
                    })?;
                    RoutineRunOutcome::Silent {
                        reason: reason.into(),
                    }
                }
                ConcludeKind::NotifyUser => {
                    if args.reason.is_some() {
                        return Err(mobius::Error::Tool(
                            "notify_user outcome does not accept `reason`".into(),
                        ));
                    }
                    let text = args.text.ok_or_else(|| {
                        mobius::Error::Tool("notify_user outcome requires `text`".into())
                    })?;
                    let finding = args.finding.ok_or_else(|| {
                        mobius::Error::Tool("notify_user outcome requires `finding`".into())
                    })?;
                    RoutineRunOutcome::NotifyUser {
                        text: text.into(),
                        finding,
                        evidence: args.evidence,
                        suppressed: false,
                        suppressed_reason: None,
                    }
                }
            };
            let staged = self
                .bots
                .storage
                .stage_run_result(
                    &self.run_id,
                    &context.turn_id,
                    outcome,
                    Utc::now().timestamp(),
                )
                .map_err(|error| mobius::Error::Tool(error.to_string()))?;
            let kind = match staged {
                RoutineRunOutcome::Silent { .. } => "silent",
                RoutineRunOutcome::NotifyUser { .. } => "notify_user",
            };
            let response = json!({
                "staged": true,
                "outcome": kind,
                "note": "Staged for gateway validation on run completion. Nothing has been sent yet."
            });
            Ok(serde_json::to_string(&response)?.into())
        })
    }
}
