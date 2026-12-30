//! The current time, told to the model sparingly, plus a bounded, input-interruptible `sleep`
//! tool for waiting between checks. Time notes are ordinary saved input, so prompt caches and
//! continuations keep their prefix; compaction drops them and the next request tells the time
//! again.

use chrono::{DateTime, FixedOffset, Local};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

use super::tools::{ApprovalRequirement, Catalog, Tool, ToolContext, ToolExposure, tool_block_id};
use super::{
    ApprovalPause, Middleware, ModelContext, PromptSection, RuntimeContext, SessionStartContext,
    SessionStartSource,
};
use crate::backend::model::{ModelInput, ToolDefinition, internal_user_message, set_field};
use crate::protocol::{
    EventMsg, FrontendBlock, FrontendBlockRole, FrontendBlockState, FrontendBlockUpdate,
    FrontendSettingValue, FrontendSymbol, FrontendTone, ToolResponse, internal_message_kind,
};
use crate::{BoxFuture, Error, Result};

mod text {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Definition {
        pub(super) default_enabled: bool,
        pub(super) manifest_label: String,
        pub(super) manifest_symbol: crate::protocol::FrontendSymbol,
        pub(super) manifest_description: String,
        pub(super) prompt_time: String,
        pub(super) time_format: String,
        pub(super) resume_after_seconds: i64,
        pub(super) prompt_sleep: String,
        pub(super) min_sleep_ms: u64,
        pub(super) max_sleep_ms: u64,
        pub(super) max_reason_bytes: usize,
        pub(super) sleep_completed: String,
        pub(super) sleep_woke_early: String,
        pub(super) sleep_error_duration: String,
        pub(super) sleep_error_reason: String,
        pub(super) sleep: crate::middleware::tools::ToolSpec,
        #[serde(deserialize_with = "crate::middleware::manifest::deserialize_settings")]
        pub(super) settings: Vec<crate::middleware::manifest::MiddlewareSettingManifest>,
    }
    crate::embedded_config! {
        pub(super) static DEFINITION: Definition = include_str!("clock.toml") => super::configure_definition;
    }
}

fn configure_definition(definition: &mut text::Definition) {
    assert!((1..=86_400).contains(&definition.resume_after_seconds));
    assert!(definition.min_sleep_ms >= 1);
    assert!(definition.max_sleep_ms >= definition.min_sleep_ms);
    assert!(definition.max_reason_bytes >= 1);
    crate::middleware::tools::limit_schema(
        &mut definition.sleep.tool,
        [
            (
                "/properties/duration_ms",
                "minimum",
                definition.min_sleep_ms.into(),
            ),
            (
                "/properties/duration_ms",
                "maximum",
                definition.max_sleep_ms.into(),
            ),
            ("/properties/reason", "minLength", 1.into()),
            (
                "/properties/reason",
                "maxLength",
                definition.max_reason_bytes.into(),
            ),
        ],
    );
}

super::manifest::middleware_manifest! {
    /// Configuration and presentation metadata for time reminders and sleeping.
    "clock", text::DEFINITION, required: false, settings: &text::DEFINITION.settings
}

const KIND: &str = "clock";
/// When the note was written, as RFC 3339. The leading underscore keeps it out of provider
/// requests.
const AT_FIELD: &str = "_clock_at";
const CANCELLED_BY_INPUT_PREFIX: &str = "execution cancelled";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepArgs {
    duration_ms: u64,
    reason: String,
}

/// Tells the model the time before a request whenever its last note is stale, and exposes
/// the direct `sleep` tool.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    interval: chrono::Duration,
}

impl Clock {
    /// Reads the reminder interval from the Bot's settings, or its default.
    /// # Errors
    ///
    /// Returns an error when the interval is outside the supported range.
    pub fn from_settings<'a>(
        setting: impl Fn(&str) -> Option<&'a FrontendSettingValue>,
    ) -> Result<Self> {
        let id = "interval_minutes";
        let minutes = match setting(id) {
            None => super::manifest::integer_default(&text::DEFINITION.settings, id),
            Some(FrontendSettingValue::Integer(value)) => *value,
            Some(FrontendSettingValue::String(_)) => {
                return Err(Error::Invalid(format!(
                    "middleware setting `{}.{id}` must be integer",
                    MANIFEST.id
                )));
            }
        };
        let interval = chrono::Duration::try_minutes(minutes)
            .filter(|interval| *interval > chrono::Duration::zero())
            .ok_or_else(|| Error::Invalid(format!("invalid `{}.{id}` interval", MANIFEST.id)))?;
        Ok(Self { interval })
    }

    fn resume_interval(self) -> chrono::Duration {
        self.interval.min(chrono::Duration::seconds(
            text::DEFINITION.resume_after_seconds,
        ))
    }

    /// The note to add before a request at `now`, or `None` while the last one is fresh.
    fn note(
        self,
        input: ModelInput<'_>,
        now: DateTime<FixedOffset>,
        model_step: usize,
        approval_pause: Option<ApprovalPause>,
    ) -> Option<Value> {
        if approval_pause.is_some_and(|pause| pause.expired) || slept_since_last_note(input) {
            return Some(format_note(now));
        }
        let resume = self.resume_interval();
        let interval = if model_step == 0
            || approval_pause.is_some_and(|pause| {
                chrono::Duration::from_std(pause.waited).map_or(true, |waited| waited >= resume)
            }) {
            resume
        } else {
            self.interval
        };
        let last = input
            .iter()
            .rev()
            .find(|item| internal_message_kind(item) == Some(KIND))
            .and_then(|item| item.get(AT_FIELD)?.as_str())
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
        if last.is_some_and(|last| {
            last <= now
                && now - last < interval
                && last.with_timezone(now.offset()).date_naive() == now.date_naive()
        }) {
            return None;
        }
        Some(format_note(now))
    }
}

fn slept_since_last_note(input: ModelInput<'_>) -> bool {
    let sleep_name = text::DEFINITION.sleep.tool.name.as_str();
    for item in input.iter().rev() {
        if internal_message_kind(item) == Some(KIND) {
            return false;
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && item.get("name").and_then(Value::as_str) == Some(sleep_name)
        {
            return true;
        }
    }
    false
}

fn format_note(now: DateTime<FixedOffset>) -> Value {
    let time = now.format(&text::DEFINITION.time_format).to_string();
    let mut item =
        internal_user_message(KIND, &text::DEFINITION.prompt_time.replace("{time}", &time));
    set_field(&mut item, AT_FIELD, Value::String(now.to_rfc3339()));
    item
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    match (hours, minutes, seconds) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

fn sleep_reason(arguments: &Value) -> String {
    arguments
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map_or_else(
            || String::from(text::DEFINITION.sleep.title()),
            String::from,
        )
}

struct Sleep;

impl Tool for Sleep {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.sleep.tool
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn approval(&self) -> ApprovalRequirement {
        ApprovalRequirement::Never
    }

    fn polls(&self) -> bool {
        true
    }

    fn cancel_on_input(&self) -> bool {
        true
    }

    fn call(&self, _context: ToolContext, arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        Box::pin(async move {
            let arguments: SleepArgs = serde_json::from_value(arguments)?;
            let def = &*text::DEFINITION;
            if !(def.min_sleep_ms..=def.max_sleep_ms).contains(&arguments.duration_ms) {
                return Err(Error::Tool(
                    def.sleep_error_duration
                        .replace("{min}", &def.min_sleep_ms.to_string())
                        .replace("{max}", &def.max_sleep_ms.to_string()),
                ));
            }
            let reason = arguments.reason.trim();
            if reason.is_empty() || reason.len() > def.max_reason_bytes {
                return Err(Error::Tool(
                    def.sleep_error_reason
                        .replace("{max}", &def.max_reason_bytes.to_string()),
                ));
            }
            let started = tokio::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(arguments.duration_ms)).await;
            let elapsed_ms =
                u64::try_from(started.elapsed().as_millis()).unwrap_or(arguments.duration_ms);
            let elapsed = format_duration_ms(elapsed_ms.max(1));
            Ok(def.sleep_completed.replace("{elapsed}", &elapsed).into())
        })
    }
}

impl Middleware for Clock {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn register(&self, catalog: &mut Catalog, _runtime: &RuntimeContext) -> Result<()> {
        catalog.register(Arc::new(Sleep))
    }

    fn prompt_section(&self, _runtime: &RuntimeContext) -> Result<Option<PromptSection>> {
        Ok(Some(PromptSection::new(
            text::DEFINITION.prompt_sleep.as_str(),
        )))
    }

    fn render(&self, event: &EventMsg, _session_id: &str) -> Option<FrontendBlock> {
        let sleep_name = text::DEFINITION.sleep.tool.name.as_str();
        match event {
            EventMsg::ToolCallBegin(call) if call.name.as_ref() == sleep_name => {
                Some(FrontendBlock {
                    id: Some(tool_block_id(
                        &call.turn_id,
                        call.model_step_id.as_deref(),
                        &call.call_id,
                    )),
                    state: FrontendBlockState::Pending,
                    role: FrontendBlockRole::Tool,
                    title: sleep_reason(&call.arguments),
                    text: call
                        .arguments
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .map_or_default(format_duration_ms),
                    symbol: Some(FrontendSymbol::Clock),
                    ..Default::default()
                })
            }
            EventMsg::ToolCallEnd(result) if result.name.as_ref() == sleep_name => {
                let output = result.output.text();
                let woke_early = result.is_error && output.starts_with(CANCELLED_BY_INPUT_PREFIX);
                let (tone, text) = if woke_early {
                    (
                        FrontendTone::Neutral,
                        String::from(text::DEFINITION.sleep_woke_early.as_str()),
                    )
                } else if result.is_error {
                    (FrontendTone::Error, output)
                } else {
                    (FrontendTone::Neutral, output)
                };
                Some(FrontendBlock {
                    id: Some(tool_block_id(
                        &result.turn_id,
                        result.model_step_id.as_deref(),
                        &result.call_id,
                    )),
                    update: FrontendBlockUpdate::Append,
                    state: FrontendBlockState::Complete,
                    role: FrontendBlockRole::Tool,
                    symbol: Some(FrontendSymbol::Clock),
                    text,
                    tone,
                    ..Default::default()
                })
            }
            _ => None,
        }
    }

    fn session_start<'a>(
        &'a self,
        context: &'a mut SessionStartContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if context.source() == SessionStartSource::Compact {
                context.push_input(format_note(Local::now().fixed_offset()));
            }
            Ok(())
        })
    }

    fn pre_model<'a>(&'a self, context: &'a mut ModelContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(item) = self.note(
                context.input(),
                Local::now().fixed_offset(),
                context.model_step,
                context.approval_pause(),
            ) {
                context.append_model_input(item);
            }
            Ok(())
        })
    }

    fn prepare_compacted_input(&self, _original: ModelInput<'_>, compacted: &mut Vec<Arc<Value>>) {
        compacted.retain(|item| internal_message_kind(item) != Some(KIND));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ToolCallBeginEvent, ToolCallEndEvent, ToolContent};

    fn at(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).expect("time")
    }

    fn clock(minutes: i64) -> Clock {
        let value = FrontendSettingValue::Integer(minutes);
        Clock::from_settings(|_| Some(&value)).expect("clock")
    }

    #[test]
    fn clock_is_enabled_by_default() {
        assert!(MANIFEST.default_enabled);
    }

    #[test]
    fn a_note_is_added_when_none_is_fresh() {
        let clock = clock(30);
        let first = clock
            .note(
                ModelInput::from(&[] as &[Value]),
                at("2026-11-21T14:03:00+00:00"),
                0,
                None,
            )
            .expect("an empty context is told the time");
        assert_eq!(
            first["content"][0]["text"],
            "Current time: 2026-11-21 14:03 +00:00 (Saturday)"
        );
        assert!(first.get(AT_FIELD).is_some());
        let input = [first];
        let input = ModelInput::from(&input[..]);
        assert!(
            clock
                .note(input, at("2026-11-21T14:20:00+00:00"), 1, None)
                .is_none(),
            "mid-turn steps within the interval keep the existing note"
        );
        assert!(
            clock
                .note(input, at("2026-11-21T14:04:30+00:00"), 0, None)
                .is_none(),
            "a quick follow-up turn within resume_after_seconds keeps the existing note"
        );
        assert!(
            clock
                .note(input, at("2026-11-21T14:05:00+00:00"), 0, None)
                .is_some(),
            "a resumed turn past resume_after_seconds refreshes the time"
        );
        assert!(
            clock
                .note(
                    input,
                    at("2026-11-21T14:03:10+00:00"),
                    1,
                    Some(ApprovalPause {
                        waited: std::time::Duration::from_secs(10),
                        expired: false,
                    }),
                )
                .is_none(),
            "a prompt approval keeps the existing note"
        );
        assert!(
            clock
                .note(
                    input,
                    at("2026-11-21T14:05:00+00:00"),
                    1,
                    Some(ApprovalPause {
                        waited: std::time::Duration::from_secs(120),
                        expired: false,
                    }),
                )
                .is_some(),
            "a delayed approval refreshes the time on the next model step"
        );
        assert!(
            clock
                .note(
                    input,
                    at("2026-11-21T14:03:05+00:00"),
                    1,
                    Some(ApprovalPause {
                        waited: std::time::Duration::from_secs(5),
                        expired: true,
                    }),
                )
                .is_some(),
            "an expired approval always refreshes the time"
        );
        assert!(
            clock
                .note(input, at("2026-11-21T14:33:00+00:00"), 1, None)
                .is_some(),
            "the interval has passed"
        );
        let late = [clock
            .note(input, at("2026-11-21T23:50:00+00:00"), 1, None)
            .expect("the interval has passed")];
        assert!(
            clock
                .note(
                    ModelInput::from(&late[..]),
                    at("2026-11-22T00:01:00+00:00"),
                    1,
                    None,
                )
                .is_some(),
            "a new day is told even within the interval"
        );
        let ordinary =
            Arc::new(serde_json::json!({"type":"message","role":"user","content":"Keep this"}));
        let mut compacted = late.into_iter().map(Arc::new).collect::<Vec<_>>();
        compacted.push(Arc::clone(&ordinary));
        clock.prepare_compacted_input(input, &mut compacted);
        assert_eq!(compacted, [ordinary]);
        assert!(
            clock
                .note(
                    ModelInput::from(&compacted[..]),
                    at("2026-11-22T00:01:00+00:00"),
                    1,
                    None,
                )
                .is_some()
        );
    }

    #[test]
    fn sleep_refreshes_the_time_note_on_the_next_model_step() {
        let clock = clock(30);
        let first = clock
            .note(
                ModelInput::from(&[] as &[Value]),
                at("2026-11-21T14:03:00+00:00"),
                0,
                None,
            )
            .expect("initial time");
        let after_sleep = [
            first,
            serde_json::json!({"type": "function_call", "name": "sleep", "call_id": "call-1", "arguments": "{}"}),
            serde_json::json!({"type": "function_call_output", "call_id": "call-1", "output": "Slept 5s."}),
        ];
        let refreshed = clock
            .note(
                ModelInput::from(&after_sleep[..]),
                at("2026-11-21T14:03:05+00:00"),
                1,
                None,
            )
            .expect("sleep forces a fresh time note even within the interval");
        let after_refresh = [
            after_sleep[0].clone(),
            after_sleep[1].clone(),
            after_sleep[2].clone(),
            refreshed,
        ];
        assert!(
            clock
                .note(
                    ModelInput::from(&after_refresh[..]),
                    at("2026-11-21T14:03:10+00:00"),
                    2,
                    None,
                )
                .is_none(),
            "the refreshed note suppresses duplicate reminders on subsequent steps"
        );
    }

    #[test]
    fn sleep_tool_is_direct_polling_and_cancellable_on_input() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let runtime = crate::middleware::tests::lifecycle_runtime(temporary.path());
        let mut catalog = Catalog::default();
        clock(30)
            .register(&mut catalog, &runtime)
            .expect("register sleep");
        assert!(
            catalog
                .direct_definitions()
                .iter()
                .any(|tool| tool.name == "sleep")
        );
        assert!(!catalog.requires_approval("sleep"));
        assert!(Sleep.polls());
        let call = crate::protocol::ToolCall {
            call_id: "call-1".into(),
            name: "sleep".into(),
            arguments: serde_json::json!({"duration_ms": 1000, "reason": "Waiting"}),
        };
        assert!(catalog.cancels_on_input([&call]));
    }

    #[test]
    fn render_uses_clock_symbol_and_agent_reason() {
        let clock = clock(30);
        let begin = clock
            .render(
                &EventMsg::ToolCallBegin(ToolCallBeginEvent {
                    output_index: None,
                    model_step_id: Some("step-1".into()),
                    turn_id: "turn-1".into(),
                    call_id: "call-1".into(),
                    name: "sleep".into(),
                    arguments: serde_json::json!({
                        "duration_ms": 600_000,
                        "reason": "Checking the three-quarter checkpoint for a change in the ranking."
                    }),
                }),
                "session-1",
            )
            .expect("begin block");
        assert_eq!(begin.state, FrontendBlockState::Pending);
        assert_eq!(begin.role, FrontendBlockRole::Tool);
        assert_eq!(begin.symbol, Some(FrontendSymbol::Clock));
        assert_eq!(
            begin.title,
            "Checking the three-quarter checkpoint for a change in the ranking."
        );
        assert_eq!(begin.text, "10m");

        let early = clock
            .render(
                &EventMsg::ToolCallEnd(ToolCallEndEvent {
                    model_step_id: Some("step-1".into()),
                    turn_id: "turn-1".into(),
                    call_id: "call-1".into(),
                    name: "sleep".into(),
                    output: ToolContent::from("execution cancelled by newer input; result unknown"),
                    is_error: true,
                }),
                "session-1",
            )
            .expect("early wake block");
        assert_eq!(early.update, FrontendBlockUpdate::Append);
        assert_eq!(early.state, FrontendBlockState::Complete);
        assert_eq!(early.symbol, Some(FrontendSymbol::Clock));
        assert_eq!(early.tone, FrontendTone::Neutral);
        assert!(early.title.is_empty());
        assert_eq!(early.text, "Woke early for incoming input.");
    }

    #[tokio::test]
    async fn sleep_tool_waits_and_validates_bounds() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let runtime = crate::middleware::tests::lifecycle_runtime(temporary.path());
        let mut catalog = Catalog::default();
        clock(30)
            .register(&mut catalog, &runtime)
            .expect("register sleep");
        crate::middleware::tools::Tools::new(Vec::new())
            .register(&mut catalog, &runtime)
            .expect("register tools_search owner");
        catalog.finalize().expect("finalize catalog");
        let sandbox = Arc::new(crate::backend::sandbox::Sandbox::new(
            Arc::new(
                crate::backend::sandbox::local::LocalSandbox::new(temporary.path())
                    .expect("sandbox"),
            ),
            crate::backend::sandbox::ApprovalPolicy::Ask,
        ));
        let permissions = crate::backend::sandbox::SandboxPermissions::restore(
            &"session-a".parse().expect("session ID"),
            crate::backend::sandbox::SandboxMode::WorkspaceWrite,
            crate::backend::sandbox::NetworkAccess::Denied,
            Vec::new(),
        );
        let run = |args: Value| {
            let bound = catalog
                .bind_call(
                    crate::protocol::ToolCall {
                        call_id: "call-1".into(),
                        name: "sleep".into(),
                        arguments: args,
                    },
                    &std::collections::BTreeSet::new(),
                    &std::collections::BTreeSet::new(),
                )
                .expect("bind direct sleep call");
            let catalog = &catalog;
            let sandbox = Arc::clone(&sandbox);
            let permissions = &permissions;
            async move {
                let mut results = crate::middleware::tools::execute_batch(
                    catalog,
                    [bound],
                    sandbox,
                    permissions,
                    &crate::middleware::tools::ToolStep {
                        turn_id: &"turn-1".into(),
                        model_step_id: Some(&"step-1".into()),
                        model_route: &"test".into(),
                        author: &crate::protocol::MessageAuthor::User.into(),
                    },
                )
                .await;
                results.pop().expect("single tool result")
            }
        };

        let rejected_zero = run(serde_json::json!({"duration_ms": 0, "reason": "Too short"})).await;
        assert!(rejected_zero.is_error);

        let rejected_blank = run(serde_json::json!({"duration_ms": 10, "reason": "   "})).await;
        assert!(rejected_blank.is_error);

        let completed = run(serde_json::json!({"duration_ms": 15, "reason": "Short check"})).await;
        assert!(!completed.is_error);
        assert!(completed.output.text().starts_with("Slept "));
    }

    #[test]
    fn the_interval_must_be_an_integer() {
        let value = FrontendSettingValue::String("soon".into());
        assert!(Clock::from_settings(|_| Some(&value)).is_err());
        let value = FrontendSettingValue::Integer(i64::MAX);
        assert!(
            Clock::from_settings(|_| Some(&value)).is_err(),
            "overflow is a configuration error"
        );
        let default = Clock::from_settings(|_| None).expect("default");
        assert_eq!(default.interval, chrono::Duration::minutes(30));
    }

    #[tokio::test]
    async fn compaction_session_start_injects_a_fresh_time_note() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let runtime = crate::middleware::tests::lifecycle_runtime(temporary.path());
        let clock = clock(30);
        let mut input = Vec::new();
        let catalog = crate::middleware::tools::Catalog::default();
        for source in [
            SessionStartSource::Startup,
            SessionStartSource::Resume,
            SessionStartSource::Compact,
        ] {
            clock
                .session_start(&mut SessionStartContext {
                    delivery_once: crate::middleware::delivery_once::DeliveryOnce::testing(),
                    runtime: &runtime,
                    tools: &catalog,
                    source,
                    queued_messages: Default::default(),
                    input: &mut input,
                    input_changed: false,
                    stop_reason: None,
                })
                .await
                .expect("session start");
        }
        assert_eq!(input.len(), 1);
        assert_eq!(internal_message_kind(&input[0]), Some(KIND));
        assert!(input[0].get(AT_FIELD).is_some());
    }
}
