//! Tool registry, dispatch, and minimal filesystem tools.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use bm25::Document;
use bm25::Language;
use bm25::{SearchEngine, SearchEngineBuilder};
use futures_util::future::join_all;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Middleware, PromptSection};
use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::backend::model::TOOLS_SEARCH_NAME;
use crate::backend::model::{ModelInput, ToolDefinition};
use crate::backend::sandbox::Sandbox;
use crate::backend::sandbox::SandboxPermissions;
use crate::backend::sandbox::ToolPermissions;
use crate::preview_json;
use crate::protocol::EventMsg;
use crate::protocol::FrontendBlock;
use crate::protocol::FrontendBlockRole;
use crate::protocol::FrontendBlockState;
use crate::protocol::FrontendBlockUpdate;
use crate::protocol::FrontendTone;
use crate::protocol::TokenUsage;
use crate::protocol::ToolCall;
use crate::protocol::ToolLoad;
use crate::protocol::ToolLoadEvent;

mod text {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Definition {
        pub(super) default_enabled: bool,
        pub(super) manifest_description: String,
        pub(super) manifest_label: String,
        pub(super) manifest_symbol: crate::protocol::FrontendSymbol,
        pub(super) prompt_safety: String,
        pub(super) prompt_turns: String,
        pub(super) render_load: String,
        pub(super) async_pending_note: String,
        pub(super) repeat_notice: String,
        pub(super) repeat_skipped: String,
        pub(super) repeat_stop: String,
        pub(super) prompt_tool_progress: String,
        #[serde(deserialize_with = "crate::middleware::manifest::deserialize_settings")]
        pub(super) settings: Vec<crate::middleware::manifest::MiddlewareSettingManifest>,
        pub(super) search: std::sync::Arc<crate::backend::model::ToolDefinition>,
    }
    crate::embedded_config! { pub(super) static DEFINITION: Definition = include_str!("tools.toml") => super::limit_search; }
}
pub(super) mod arguments;
mod code_mode;
mod coding;
mod commands;
mod patch;
pub(crate) mod progress;
mod repeats;
use code_mode::CodeModeScope;
pub use code_mode::EXECUTE_CODE_NAME;
use repeats::RepeatDecision;

use coding::{ApplyPatch, ReadFile};
use commands::{Bash, ManageCommand};
#[cfg(test)]
use patch::{apply_chunks, parse_patch};

const MAX_TOOL_UI_BYTES: usize = 512;
const MAX_TOOL_UI_LINES: usize = 5;
const MAX_TOOL_SEARCH_QUERY_BYTES: usize = 512;
const MAX_TOOL_SEARCH_RESULTS: usize = 8;
const MAX_MUTATION_BYTES: usize = 128_000;
const MAX_COMMAND_BYTES: usize = 64_000;
// Commands run as one `sh -c` argument, which Linux caps at 128 KiB (MAX_ARG_STRLEN).
const _: () = assert!(MAX_COMMAND_BYTES < 128 * 1024);
const MAX_PATCH_MATCH_WORK: usize = 32 * 1024 * 1024;
/// File contents one patch may hold between preparing and committing it.
const MAX_PATCH_PREPARED_BYTES: usize = 16 * 1024 * 1024;

super::manifest::middleware_manifest! {
/// Configuration and presentation metadata for workspace tools.
    "tools", text::DEFINITION, required: true, settings: &text::DEFINITION.settings
}

/// Whether a tool can overlap other calls in its model-produced batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    /// Selects the parallel case.
    Parallel,
    /// Selects the exclusive case.
    Exclusive,
}

/// Whether a tool requires sandbox mutation approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRequirement {
    /// Selects the never case.
    Never,
    /// Selects the always case.
    Always,
}

/// How registered workspace tools are exposed to the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolMode {
    /// Expose each tool directly as an individual model tool schema.
    #[default]
    Direct,
    /// Expose a single `execute_code` tool running Python in-process with access to available tools.
    Code,
}

impl ToolMode {
    /// Returns the stable configuration value for this tool-calling mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Code => "code",
        }
    }
}

impl std::fmt::Display for ToolMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for ToolMode {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "direct" => Ok(Self::Direct),
            "code" => Ok(Self::Code),
            other => Err(Error::Invalid(format!(
                "unsupported tool mode `{other}`; expected `direct` or `code`"
            ))),
        }
    }
}

/// Whether a tool is initially visible to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExposure {
    /// Included in every model request.
    Direct,
    /// Discoverable through `tools_search` and callable only after materialization.
    Deferred,
    /// Registered for internal ownership but unavailable to the model.
    Hidden,
}

/// Dependencies available only to terminal tool handlers.
pub struct ToolContext {
    /// Stable provider call identity used by durable command handlers.
    pub call_id: Arc<str>,
    /// Trusted provenance of the message that initiated this tool's turn.
    pub author: Arc<crate::protocol::MessageAuthor>,
    /// The sandbox.
    pub sandbox: Arc<Sandbox>,
    /// The permissions.
    pub permissions: ToolPermissions,
    /// The turn identifier.
    pub turn_id: Arc<str>,
    model_route: Arc<str>,
    model_step_id: Option<Arc<str>>,
    usage: ToolUsage,
    events: ToolEvents,
    frontend: Option<super::FrontendEventSink>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolContext")
            .field("call_id", &self.call_id)
            .field("author", &self.author)
            .field("turn_id", &self.turn_id)
            .field("model_route", &self.model_route)
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    #[cfg(test)]
    pub(crate) fn new(
        sandbox: Arc<Sandbox>,
        permissions: ToolPermissions,
        turn_id: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            call_id: Arc::default(),
            author: Arc::new(crate::protocol::MessageAuthor::User),
            sandbox,
            permissions,
            turn_id: turn_id.into(),
            model_route: Arc::default(),
            model_step_id: None,
            usage: ToolUsage::default(),
            events: ToolEvents::default(),
            frontend: None,
        }
    }

    /// The sink for transient progress while this call runs, when a frontend is attached.
    pub(crate) fn frontend(&self) -> Option<&super::FrontendEventSink> {
        self.frontend.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn with_model_route(mut self, route: impl Into<Arc<str>>) -> Self {
        self.model_route = route.into();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_call_id(mut self, call_id: Arc<str>) -> Self {
        self.call_id = call_id;
        self
    }

    /// The durable reference for a result this invocation will deliver later.
    #[must_use]
    pub fn deferred_call(&self) -> crate::protocol::DeferredToolCall {
        crate::protocol::DeferredToolCall::new(self.model_step_id.as_deref(), &self.call_id)
    }

    /// Returns the model route active for this tool call.
    #[must_use]
    pub fn model_route(&self) -> &str {
        &self.model_route
    }

    /// Records provider-reported usage for a paid operation on its actual model route.
    /// # Errors
    ///
    /// Returns an error if usage was already recorded or its state is unavailable.
    pub fn report_usage(&self, route: impl Into<Arc<str>>, usage: TokenUsage) -> Result<()> {
        self.usage.record(route.into(), usage)
    }

    /// Appends one durable protocol event to commit atomically with this tool result.
    /// # Errors
    ///
    /// Returns an error if the event collector is unavailable.
    pub fn emit_event(&self, event: EventMsg) -> Result<()> {
        self.events.push(event)
    }
}

#[derive(Default)]
struct ToolEvents(Arc<Mutex<Vec<EventMsg>>>);

impl ToolEvents {
    fn push(&self, event: EventMsg) -> Result<()> {
        self.0
            .lock()
            .map_err(|error| Error::Tool(format!("tool event state is unavailable: {error}")))?
            .push(event);
        Ok(())
    }

    fn take(&self) -> Result<Vec<EventMsg>> {
        Ok(std::mem::take(&mut *self.0.lock().map_err(|error| {
            Error::Tool(format!("tool event state is unavailable: {error}"))
        })?))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReportedToolUsage {
    pub(crate) route: Arc<str>,
    pub(crate) usage: TokenUsage,
}

#[derive(Clone, Default)]
struct ToolUsage(Arc<Mutex<Option<ReportedToolUsage>>>);

impl ToolUsage {
    fn record(&self, route: Arc<str>, usage: TokenUsage) -> Result<()> {
        let mut recorded = self
            .0
            .lock()
            .map_err(|error| Error::Tool(format!("tool usage state is unavailable: {error}")))?;
        if recorded.is_some() {
            return Err(Error::Tool("tool usage was already recorded".into()));
        }
        *recorded = Some(ReportedToolUsage { route, usage });
        drop(recorded);
        Ok(())
    }

    fn take(&self) -> Result<Option<ReportedToolUsage>> {
        Ok(self
            .0
            .lock()
            .map_err(|error| Error::Tool(format!("tool usage state is unavailable: {error}")))?
            .take())
    }
}

/// External identity used when a tool participates in extension hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookIdentity {
    /// Tool name exposed to hook matchers and payloads.
    pub name: &'static str,
    /// Matcher subjects checked in declaration order.
    pub subjects: &'static [&'static str],
}

/// A named tool Adapter registered by middleware.
pub trait Tool: Send + Sync {
    /// Returns the provider-facing tool schema.
    fn definition(&self) -> &Arc<ToolDefinition>;

    /// Supplies capability-local instructions when this tool is installed.
    fn prompt_section(&self) -> Option<&str> {
        None
    }

    /// Renders this tool's events into frontend-neutral transcript blocks.
    fn render(&self, event: &EventMsg) -> Option<FrontendBlock> {
        render_named_tool_event(event, &self.definition().name)
    }

    /// Declares how the tool is exposed to the model.
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    /// Declares whether calls may overlap.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Exclusive
    }

    /// Declares whether this tool requires sandbox mutation approval.
    fn approval(&self) -> ApprovalRequirement {
        ApprovalRequirement::Never
    }

    /// Declares whether a specific call requires sandbox mutation approval.
    ///
    /// Tools whose approval depends on arguments should return [`ApprovalRequirement::Always`]
    /// from [`Self::approval`] as the conservative default and override this method to return
    /// [`ApprovalRequirement::Never`] for safe calls.
    fn approval_for(&self, _arguments: &Value) -> ApprovalRequirement {
        self.approval()
    }

    /// Allows accepted model input to cancel this tool while it is waiting.
    fn cancel_on_input(&self) -> bool {
        false
    }

    /// Declares that calls only inspect state and never act on the user's behalf.
    fn read_only(&self) -> bool {
        false
    }

    /// Declares whether a specific call only inspects state and never acts on the user's behalf.
    fn read_only_for(&self, _arguments: &Value) -> bool {
        self.read_only()
    }

    /// Declares that calls check on outside work, so identical results are expected.
    fn polls(&self) -> bool {
        false
    }

    /// Declares an external hook alias and matcher subjects.
    fn hook_identity(&self) -> Option<HookIdentity> {
        None
    }

    /// Maps provider-facing arguments into the extension hook payload.
    fn hook_input(&self, arguments: &Value) -> Value {
        // Hook rewrites must not mutate the original call before validation accepts them.
        arguments.clone() // rules-allow: the hook payload is an owned copy of borrowed arguments
    }

    /// Maps a hook rewrite back into provider-facing arguments.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn rewrite_hook_input(&self, input: Value) -> Result<Value> {
        Ok(input)
    }

    /// Starts a validated call and returns its completed output or its accepted deferred invocation.
    fn call(
        &self,
        context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>>;
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HookTool {
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) subjects: Vec<Arc<str>>,
}

struct RegisteredTool {
    definition: Arc<ToolDefinition>,
    exposure: ToolExposure,
    execution_mode: ExecutionMode,
    approval: ApprovalRequirement,
    cancel_on_input: bool,
    read_only: bool,
    polls: bool,
    handler: RegisteredHandler,
}

impl std::borrow::Borrow<str> for RegisteredTool {
    fn borrow(&self) -> &str {
        &self.definition.name
    }
}

impl PartialEq for RegisteredTool {
    fn eq(&self, other: &Self) -> bool {
        self.definition.name == other.definition.name
    }
}

impl Eq for RegisteredTool {}

impl PartialOrd for RegisteredTool {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RegisteredTool {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.definition.name.cmp(&other.definition.name)
    }
}

enum RegisteredHandler {
    Tool(Arc<dyn Tool>),
    Search,
    CodeMode,
}

/// The validated tool registry built during agent creation.
#[derive(Default)]
pub struct Catalog {
    tools: BTreeSet<RegisteredTool>,
    registered_definitions: Arc<[Arc<ToolDefinition>]>,
    direct_definitions: Arc<[Arc<ToolDefinition>]>,
    deferred_definitions: Arc<[Arc<ToolDefinition>]>,
    schema_bytes: Arc<HashMap<String, usize>>,
    deferred_search: Option<SearchEngine<usize>>,
    revision: String,
    finalized: bool,
    tool_mode: ToolMode,
    repeats: Arc<repeats::RepeatGuard>,
    /// Where running tools publish transient progress for this agent's frontends.
    frontend: Option<super::FrontendEventSink>,
}

/// One catalog snapshot resolved for a model boundary.
#[derive(Clone)]
pub(crate) struct PreparedToolSet<'a> {
    direct: Arc<[Arc<ToolDefinition>]>,
    deferred: Arc<[Arc<ToolDefinition>]>,
    schema_bytes: Arc<HashMap<String, usize>>,
    available: Cow<'a, BTreeSet<String>>,
    searchable: BTreeSet<String>,
    materialized: BTreeSet<String>,
    catalog_revision: String,
}

#[derive(Default)]
pub(crate) struct ToolEffects {
    pub(crate) input: Vec<Value>,
    pub(crate) events: Vec<EventMsg>,
}

fn repeat_notice() -> Value {
    crate::backend::model::internal_user_message("tool_repeat", &text::DEFINITION.repeat_notice)
}

impl PreparedToolSet<'_> {
    fn require_available(&self, name: &str) -> Result<()> {
        if !self.available.contains(name) {
            return Err(Error::Tool(format!(
                "tool `{name}` is unavailable for this model step"
            )));
        }
        Ok(())
    }

    pub(crate) fn direct(&self) -> &[Arc<ToolDefinition>] {
        &self.direct
    }

    pub(crate) fn deferred(&self) -> &[Arc<ToolDefinition>] {
        &self.deferred
    }

    pub(crate) fn materialized(&self) -> &BTreeSet<String> {
        &self.materialized
    }

    pub(crate) fn serialized_schema_bytes(&self) -> Result<usize> {
        let mut count = 0_usize;
        let mut total = 2_usize; // JSON array brackets `[]`
        let visible = self.direct.iter().chain(
            self.deferred
                .iter()
                .filter(|tool| self.materialized.contains(&tool.name)),
        );
        for tool in visible {
            let bytes = match self.schema_bytes.get(&tool.name) {
                Some(&cached) => cached,
                None => crate::serialized_len(tool)?,
            };
            total = total.saturating_add(bytes);
            count += 1;
        }
        Ok(total.saturating_add(count.saturating_sub(1)))
    }

    pub(crate) fn accept_materialized(
        &mut self,
        tools: &BTreeSet<String>,
        turn_id: &str,
        load_id: &str,
    ) -> Result<ToolEffects> {
        if !tools.is_subset(&self.searchable) {
            return Err(Error::Provider(
                "provider materialized a tool outside the searchable catalog".into(),
            ));
        }
        self.materialized.extend(tools.iter().cloned()); // rules-allow: the step keeps its own materialized names
        Ok(materialization_effects(
            &self.catalog_revision,
            tools.iter().cloned(), // rules-allow: the load record owns the materialized names
            turn_id,
            load_id,
        ))
    }
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Catalog")
            .field("tools", &self.registered_definitions())
            .field("revision", &self.revision)
            .field("finalized", &self.finalized)
            .finish_non_exhaustive()
    }
}

impl Catalog {
    /// Lets running tools publish transient progress, such as a command's live output.
    pub(crate) fn publish_progress_to(&mut self, frontend: super::FrontendEventSink) {
        self.frontend = Some(frontend);
    }

    fn observe_hosted(
        &self,
        turn_id: &str,
        model_step_id: &str,
        execution: &crate::protocol::HostedToolExecution,
    ) -> Result<RepeatDecision> {
        let identity = repeats::RepeatGuard::hosted_identity(
            &execution.name,
            execution.arguments.as_ref(),
            execution.result_fingerprint,
        );
        self.repeats.observe(
            turn_id,
            identity,
            execution.result_fingerprint,
            Some((model_step_id, execution.call_id.as_str())),
        )
    }

    pub(crate) fn repeat_stop(&self, turn_id: &str) -> Result<Option<&'static str>> {
        Ok(self
            .repeats
            .should_stop(turn_id)?
            .then_some(text::DEFINITION.repeat_stop.as_str()))
    }

    pub(crate) fn finish_tool_turn(&self, turn_id: &str) -> Result<()> {
        self.repeats.finish_turn(turn_id)
    }

    /// Registers one tool and rejects invalid definitions or duplicate names.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        if self.finalized {
            return Err(Error::Internal("tool catalog is already finalized".into()));
        }
        let definition = Arc::clone(tool.definition());
        definition.validate()?;
        if definition.name == TOOLS_SEARCH_NAME || definition.name == EXECUTE_CODE_NAME {
            return Err(Error::Internal(format!(
                "tool name `{}` is reserved",
                definition.name
            )));
        }
        let entry = RegisteredTool {
            definition,
            exposure: tool.exposure(),
            execution_mode: tool.execution_mode(),
            approval: tool.approval(),
            cancel_on_input: tool.cancel_on_input(),
            read_only: tool.read_only(),
            polls: tool.polls(),
            handler: RegisteredHandler::Tool(tool),
        };
        self.insert(entry)
    }

    fn register_search(&mut self) -> Result<()> {
        if self.finalized {
            return Err(Error::Internal("tool catalog is already finalized".into()));
        }
        let definition = tools_search_definition();
        definition.validate()?;
        self.insert(RegisteredTool {
            definition,
            exposure: ToolExposure::Direct,
            execution_mode: ExecutionMode::Exclusive,
            approval: ApprovalRequirement::Never,
            cancel_on_input: false,
            read_only: true,
            polls: false,
            handler: RegisteredHandler::Search,
        })
    }

    fn register_code_mode(&mut self) -> Result<()> {
        if self.finalized {
            return Err(Error::Internal("tool catalog is already finalized".into()));
        }
        let definition = code_mode::definition();
        definition.validate()?;
        self.tool_mode = ToolMode::Code;
        self.insert(RegisteredTool {
            definition,
            exposure: ToolExposure::Direct,
            execution_mode: ExecutionMode::Exclusive,
            approval: ApprovalRequirement::Never,
            cancel_on_input: false,
            read_only: false,
            polls: false,
            handler: RegisteredHandler::CodeMode,
        })
    }

    /// Freezes the registry after all tool owners have registered their handlers.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn finalize(&mut self) -> Result<()> {
        if self.finalized {
            return Err(Error::Internal("tool catalog is already finalized".into()));
        }
        let has_deferred = self
            .tools
            .iter()
            .any(|tool| tool.exposure == ToolExposure::Deferred);
        let has_search = self.tools.contains(TOOLS_SEARCH_NAME);
        if has_deferred && !has_search {
            return Err(Error::Internal(
                "deferred tools require an owning tools_search middleware".into(),
            ));
        }
        if !has_deferred && has_search {
            self.tools.remove(TOOLS_SEARCH_NAME);
        }
        self.refresh_definitions();
        self.deferred_search = build_deferred_search(&self.deferred_definitions);
        self.revision = catalog_revision(&self.tools);
        self.finalized = true;
        Ok(())
    }

    pub(crate) fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|tool| tool.definition.name.as_str())
    }

    fn insert(&mut self, entry: RegisteredTool) -> Result<()> {
        if let Some(existing) = self.tools.get(entry.definition.name.as_str()) {
            return Err(Error::Duplicate(format!(
                "tool `{}`",
                existing.definition.name
            )));
        }
        self.tools.insert(entry);
        Ok(())
    }

    fn refresh_definitions(&mut self) {
        let mut schema_bytes = HashMap::with_capacity(self.tools.len());
        let mut registered = Vec::with_capacity(self.tools.len());
        let mut direct = Vec::new();
        let mut deferred = Vec::new();
        for tool in &self.tools {
            if !(self.tool_mode == ToolMode::Code && tool.definition.name == EXECUTE_CODE_NAME)
                && let Ok(len) = crate::serialized_len(&tool.definition)
            {
                schema_bytes.insert(tool.definition.name.clone(), len); // rules-allow: cached schema length map keys by tool name
            }
            registered.push(Arc::clone(&tool.definition));
            match tool.exposure {
                ToolExposure::Direct => direct.push(Arc::clone(&tool.definition)),
                ToolExposure::Deferred => deferred.push(Arc::clone(&tool.definition)),
                ToolExposure::Hidden => {}
            }
        }
        self.schema_bytes = Arc::new(schema_bytes);
        self.registered_definitions = registered.into();
        self.direct_definitions = direct.into();
        self.deferred_definitions = deferred.into();
    }

    /// Returns all registered definitions in stable name order.
    #[must_use]
    pub fn registered_definitions(&self) -> Arc<[Arc<ToolDefinition>]> {
        if self.finalized {
            return Arc::clone(&self.registered_definitions);
        }
        self.tools
            .iter()
            .map(|tool| Arc::clone(&tool.definition))
            .collect::<Vec<_>>()
            .into()
    }

    /// Returns definitions included in every model request in stable name order.
    #[must_use]
    pub fn direct_definitions(&self) -> Arc<[Arc<ToolDefinition>]> {
        if self.finalized {
            return Arc::clone(&self.direct_definitions);
        }
        self.tools
            .iter()
            .filter(|tool| tool.exposure == ToolExposure::Direct)
            .map(|tool| Arc::clone(&tool.definition))
            .collect::<Vec<_>>()
            .into()
    }

    /// Returns discoverable definitions in stable name order.
    #[must_use]
    pub fn deferred_definitions(&self) -> Arc<[Arc<ToolDefinition>]> {
        if self.finalized {
            return Arc::clone(&self.deferred_definitions);
        }
        self.tools
            .iter()
            .filter(|tool| tool.exposure == ToolExposure::Deferred)
            .map(|tool| Arc::clone(&tool.definition))
            .collect::<Vec<_>>()
            .into()
    }

    /// Returns the stable schema and exposure fingerprint of this finalized catalog.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn revision(&self) -> Result<&str> {
        if self.finalized {
            Ok(&self.revision)
        } else {
            Err(Error::Internal(
                "tool catalog must be finalized before reading its revision".into(),
            ))
        }
    }

    pub(crate) fn exposed_names(&self) -> BTreeSet<String> {
        self.tools
            .iter()
            .filter(|tool| matches!(tool.exposure, ToolExposure::Direct | ToolExposure::Deferred))
            .map(|tool| tool.definition.name.clone()) // rules-allow: callers receive an owned name set
            .collect()
    }

    pub(crate) fn prepare<'a>(
        &self,
        input: ModelInput<'_>,
        mut available: Cow<'a, BTreeSet<String>>,
    ) -> Result<PreparedToolSet<'a>> {
        let deferred = available_definitions(&self.deferred_definitions, &available);
        let searchable = deferred
            .iter()
            .map(|tool| tool.name.clone()) // rules-allow: the prepared step owns its searchable names
            .collect::<BTreeSet<_>>();
        if searchable.is_empty() && available.contains(TOOLS_SEARCH_NAME) {
            // Hide search only in this prepared view; borrowed caller availability stays unchanged.
            available.to_mut().remove(TOOLS_SEARCH_NAME);
        }
        let materialized = loaded_tools(input, self.revision()?, &searchable)?;
        let (direct, deferred) =
            if self.tool_mode == ToolMode::Code && available.contains(EXECUTE_CODE_NAME) {
                let callable = self.tools.iter().filter_map(|tool| {
                    let name = tool.definition.name.as_str();
                    if name == EXECUTE_CODE_NAME {
                        return None;
                    }
                    let visible = match tool.exposure {
                        ToolExposure::Direct => available.contains(name),
                        ToolExposure::Deferred => materialized.contains(name),
                        ToolExposure::Hidden => false,
                    };
                    visible.then_some(tool.definition.as_ref())
                });
                let projected = code_mode::project_definition(callable, !searchable.is_empty());
                (Arc::from([projected]), Arc::from([]))
            } else {
                (
                    available_definitions(&self.direct_definitions, &available),
                    deferred,
                )
            };
        Ok(PreparedToolSet {
            direct,
            deferred,
            schema_bytes: Arc::clone(&self.schema_bytes),
            available,
            searchable,
            materialized,
            catalog_revision: self.revision()?.into(),
        })
    }

    /// Validates and normalizes a call in place; the returned binding executes it later.
    pub(crate) fn bind_in_place(
        &self,
        call: &mut ToolCall,
        tools: &PreparedToolSet<'_>,
    ) -> Result<ToolBinding> {
        tools.require_available(&call.name)?;
        if self.tool_mode == ToolMode::Code
            && tools.available.contains(EXECUTE_CODE_NAME)
            && call.name.as_ref() != EXECUTE_CODE_NAME
        {
            return Err(Error::Tool(format!(
                "tool mode is `code`; call `{}` inside `{EXECUTE_CODE_NAME}`",
                call.name
            )));
        }
        self.binding_with_available(
            call,
            &tools.materialized,
            &tools.searchable,
            Some(&tools.available),
        )
    }

    /// Binds each call with `bind`, splitting callable calls from rejected results.
    pub(crate) fn bind_batch<'a>(
        calls: impl IntoIterator<Item = &'a ToolCall>,
        mut bind: impl FnMut(&mut ToolCall) -> Result<ToolBinding>,
        output_limit: usize,
    ) -> (Vec<BoundToolCall>, Vec<&'a ToolCall>, Vec<ToolResult>) {
        let calls = calls.into_iter();
        let mut bound = Vec::with_capacity(calls.size_hint().0);
        let mut callable = Vec::with_capacity(calls.size_hint().0);
        let mut rejected = Vec::new();
        for call in calls {
            let mut owned = call.clone(); // rules-allow: the bound call is owned while callers keep the borrowed call
            match bind(&mut owned) {
                Ok(binding) => {
                    bound.push(binding.bind(owned));
                    callable.push(call);
                }
                Err(error) => {
                    rejected.push(ToolResult::error(call, error.to_string(), output_limit));
                }
            }
        }
        (bound, callable, rejected)
    }

    /// Searches currently deferred tools using BM25 relevance ranking.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn search_deferred(
        &self,
        query: &str,
        searchable: &BTreeSet<String>,
    ) -> Result<Vec<Arc<ToolDefinition>>> {
        let query = query.trim();
        validate_tool_text("tools_search query", query, MAX_TOOL_SEARCH_QUERY_BYTES)?;
        if let Some(engine) = &self.deferred_search
            && self
                .deferred_definitions
                .iter()
                .all(|definition| searchable.contains(&definition.name))
        {
            return Ok(engine
                .search(query, MAX_TOOL_SEARCH_RESULTS)
                .into_iter()
                .filter_map(|result| {
                    self.deferred_definitions
                        .get(result.document.id)
                        .map(Arc::clone)
                })
                .collect());
        }
        let definitions = self
            .tools
            .iter()
            .filter(|tool| {
                tool.exposure == ToolExposure::Deferred
                    && searchable.contains(&tool.definition.name)
            })
            .map(|tool| &tool.definition)
            .collect::<Vec<_>>();
        if definitions.is_empty() {
            return Ok(Vec::new());
        }
        let documents = definitions
            .iter()
            .map(|definition| tool_search_text(definition));

        Ok(rank_bm25(documents, query, MAX_TOOL_SEARCH_RESULTS)
            .into_iter()
            .filter_map(|index| {
                definitions
                    .get(index)
                    .map(|definition| Arc::clone(definition))
            })
            .collect())
    }

    /// Validates a model-returned call against this catalog and its step materialization.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn bind_call(
        &self,
        mut call: ToolCall,
        materialized: &BTreeSet<String>,
        searchable: &BTreeSet<String>,
    ) -> Result<BoundToolCall> {
        Ok(self
            .binding_with_available(&mut call, materialized, searchable, None)?
            .bind(call))
    }

    fn binding_with_available(
        &self,
        call: &mut ToolCall,
        materialized: &BTreeSet<String>,
        searchable: &BTreeSet<String>,
        available: Option<&BTreeSet<String>>,
    ) -> Result<ToolBinding> {
        let tool = self.validate_call(call, materialized, searchable)?;
        let repaired = arguments::normalize(&mut call.arguments, &tool.definition.parameters)
            .map_err(|error| Error::Tool(format!("tool `{}` arguments: {error}", call.name)))?;
        let scope = match &tool.handler {
            RegisteredHandler::Tool(_) => BindingScope::None,
            RegisteredHandler::Search => BindingScope::Search(
                searchable
                    .iter()
                    .map(|name| name.as_str().to_owned())
                    .collect(),
            ),
            RegisteredHandler::CodeMode => {
                let mut available_names: BTreeSet<String> = match available {
                    Some(names) => names
                        .iter()
                        .filter(|name| name.as_str() != EXECUTE_CODE_NAME)
                        .map(|name| name.as_str().to_owned())
                        .collect(),
                    None => self
                        .exposed_names()
                        .into_iter()
                        .filter(|name| name != EXECUTE_CODE_NAME)
                        .collect(),
                };
                if searchable.is_empty() {
                    available_names.remove(TOOLS_SEARCH_NAME);
                }
                BindingScope::CodeMode(CodeModeScope {
                    available: available_names,
                    searchable: searchable
                        .iter()
                        .map(|name| name.as_str().to_owned())
                        .collect(),
                    materialized: materialized
                        .iter()
                        .map(|name| name.as_str().to_owned())
                        .collect(),
                })
            }
        };
        Ok(ToolBinding { repaired, scope })
    }

    fn validate_call(
        &self,
        call: &ToolCall,
        materialized: &BTreeSet<String>,
        searchable: &BTreeSet<String>,
    ) -> Result<&RegisteredTool> {
        if !self.finalized {
            return Err(Error::Internal(
                "tool catalog must be finalized before binding calls".into(),
            ));
        }
        if let Some(error) = call
            .arguments
            .get(crate::backend::model::INVALID_TOOL_ARGUMENTS)
        {
            return Err(Error::Tool(format!(
                "tool `{}` arguments were not a valid JSON object ({error}); resend the call with a JSON object",
                call.name
            )));
        }
        let Some(tool) = self.get(&call.name) else {
            return Err(Error::Tool(format!("unknown tool `{}`", call.name)));
        };
        match tool.exposure {
            ToolExposure::Direct => {}
            ToolExposure::Deferred if !searchable.contains(&*call.name) => {
                return Err(Error::Tool(format!(
                    "tool `{}` is not available for this model step",
                    call.name
                )));
            }
            ToolExposure::Deferred if materialized.contains(&*call.name) => {}
            ToolExposure::Deferred => {
                return Err(Error::Tool(format!(
                    "tool `{}` was not materialized for this model step",
                    call.name
                )));
            }
            ToolExposure::Hidden => {
                return Err(Error::Tool(format!(
                    "tool `{}` is hidden from the model",
                    call.name
                )));
            }
        }
        Ok(tool)
    }

    /// Returns whether the named tool requires approval.
    #[must_use]
    pub fn requires_approval(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.approval == ApprovalRequirement::Always)
    }

    /// Returns whether a specific tool call requires approval.
    #[must_use]
    pub fn call_requires_approval(&self, call: &ToolCall) -> bool {
        let Some(tool) = self.tools.get(call.name.as_ref()) else {
            return false;
        };
        match &tool.handler {
            RegisteredHandler::Tool(handler) => {
                handler.approval_for(&call.arguments) == ApprovalRequirement::Always
            }
            RegisteredHandler::Search => false,
            RegisteredHandler::CodeMode => code_mode::requires_approval(self, &call.arguments),
        }
    }

    /// Returns whether the named tool declares itself read-only.
    #[must_use]
    pub fn is_read_only(&self, name: &str) -> bool {
        self.get(name).is_some_and(|tool| tool.read_only)
    }

    /// Returns whether a specific tool call only inspects state.
    #[must_use]
    pub fn call_is_read_only(&self, call: &ToolCall) -> bool {
        let Some(tool) = self.tools.get(call.name.as_ref()) else {
            return false;
        };
        match &tool.handler {
            RegisteredHandler::Tool(handler) => handler.read_only_for(&call.arguments),
            RegisteredHandler::Search => true,
            RegisteredHandler::CodeMode => code_mode::is_read_only(self, &call.arguments),
        }
    }

    fn polls(&self, name: &str) -> bool {
        self.get(name).is_some_and(|tool| tool.polls)
    }

    pub(crate) fn cancels_on_input<'a>(
        &self,
        calls: impl IntoIterator<Item = &'a ToolCall>,
    ) -> bool {
        let mut calls = calls.into_iter().peekable();
        calls.peek().is_some()
            && calls.all(|call| {
                self.tools
                    .get(call.name.as_ref())
                    .is_some_and(|tool| tool.cancel_on_input)
            })
    }

    pub(crate) fn execution_mode(&self, name: &str) -> ExecutionMode {
        self.get(name)
            .map_or(ExecutionMode::Exclusive, |tool| tool.execution_mode)
    }

    pub(crate) fn hook_tool(&self, call: &ToolCall, description: Option<&str>) -> HookTool {
        let registered = self.get(&call.name);
        let handler = registered.and_then(|tool| match &tool.handler {
            RegisteredHandler::Tool(handler) => Some(handler),
            RegisteredHandler::Search | RegisteredHandler::CodeMode => None,
        });
        let identity = handler.and_then(|handler| handler.hook_identity());
        let name = identity.map_or_else(|| call.name.to_string(), |identity| identity.name.into()); // rules-allow: the hook payload owns the tool name
        let subjects = identity.map_or_else(
            || vec![Arc::clone(&call.name)],
            |identity| {
                identity
                    .subjects
                    .iter()
                    .map(|subject| (*subject).into())
                    .collect()
            },
        );
        let mut input = handler.map_or_else(
            || call.arguments.clone(), // rules-allow: the hook payload is an owned copy of borrowed arguments
            |handler| handler.hook_input(&call.arguments),
        );
        if let Some(description) = description
            && let Some(input) = input.as_object_mut()
        {
            input
                .entry("description")
                .or_insert_with(|| Value::String(description.into()));
        }
        HookTool {
            name,
            input,
            subjects,
        }
    }

    pub(crate) fn rewrite_hook_input(&self, name: &str, input: Value) -> Result<Value> {
        match self.get(name).map(|tool| &tool.handler) {
            Some(RegisteredHandler::Tool(handler)) => handler.rewrite_hook_input(input),
            Some(RegisteredHandler::Search | RegisteredHandler::CodeMode) | None => Ok(input),
        }
    }

    fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.tools.get(name)
    }
}

fn available_definitions(
    definitions: &Arc<[Arc<ToolDefinition>]>,
    available: &BTreeSet<String>,
) -> Arc<[Arc<ToolDefinition>]> {
    if definitions
        .iter()
        .all(|tool| available.contains(&tool.name))
    {
        return Arc::clone(definitions);
    }
    definitions
        .iter()
        .filter(|tool| available.contains(&tool.name))
        .map(Arc::clone)
        .collect()
}

fn build_deferred_search(definitions: &[Arc<ToolDefinition>]) -> Option<SearchEngine<usize>> {
    if definitions.is_empty() {
        return None;
    }
    let documents = definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| Document::new(index, tool_search_text(definition)))
        .collect::<Vec<_>>();
    Some(SearchEngineBuilder::<usize>::with_documents(Language::English, documents).build())
}

/// Ranks text with the same BM25 setup used by deferred tool discovery.
pub(crate) fn rank_bm25(
    documents: impl IntoIterator<Item = impl Into<String>>,
    query: &str,
    limit: usize,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    // ponytail: rebuild the small index per query; persist one if catalogs become large.
    let documents = documents
        .into_iter()
        .enumerate()
        .map(|(index, contents)| Document::new(index, contents))
        .collect::<Vec<_>>();
    if documents.is_empty() {
        return Vec::new();
    }
    SearchEngineBuilder::<usize>::with_documents(Language::English, documents)
        .build()
        .search(query, limit)
        .into_iter()
        .map(|result| result.document.id)
        .collect()
}

fn validate_tool_text(name: &str, value: &str, max_bytes: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::Tool(format!("{name} cannot be empty")));
    }
    if value.len() > max_bytes {
        return Err(Error::Tool(format!("{name} exceeds {max_bytes} bytes")));
    }
    Ok(())
}

fn tool_search_text(definition: &ToolDefinition) -> String {
    let mut parts = Vec::new();
    push_search_part(&mut parts, &definition.name);
    push_search_part(&mut parts, &definition.name.replace('_', " "));
    push_search_part(&mut parts, &definition.description);
    append_schema_search_text(&definition.parameters, &mut parts);
    parts.join(" ")
}

fn append_schema_search_text(schema: &Value, parts: &mut Vec<String>) {
    if let Some(description) = schema.get("description").and_then(Value::as_str) {
        push_search_part(parts, description);
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, schema) in properties {
            push_search_part(parts, name);
            append_schema_search_text(schema, parts);
        }
    }
    if let Some(items) = schema.get("items") {
        append_schema_search_text(items, parts);
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        for variant in variants {
            append_schema_search_text(variant, parts);
        }
    }
}

fn push_search_part(parts: &mut Vec<String>, part: &str) {
    let part = part.trim();
    if !part.is_empty() {
        parts.push(part.into());
    }
}

fn catalog_revision(tools: &BTreeSet<RegisteredTool>) -> String {
    let mut hasher = Sha256::new();
    for tool in tools {
        hasher.update([match tool.exposure {
            ToolExposure::Direct => 0,
            ToolExposure::Deferred => 1,
            ToolExposure::Hidden => 2,
        }]);
        hash_field(&mut hasher, tool.definition.name.as_bytes());
        hash_field(&mut hasher, tool.definition.description.as_bytes());
        hash_field(
            &mut hasher,
            tool.definition.parameters.to_string().as_bytes(),
        );
    }
    crate::hex_lower(&hasher.finalize())
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

pub(super) fn loaded_tools<S: std::borrow::Borrow<str> + Ord>(
    input: ModelInput<'_>,
    catalog_revision: &str,
    searchable: &BTreeSet<S>,
) -> Result<BTreeSet<String>> {
    let mut loaded = BTreeSet::new();
    for item in input.iter() {
        let Some(selection) = ToolLoad::from_input(item)? else {
            continue;
        };
        if selection.catalog_revision == catalog_revision {
            loaded.extend(
                selection
                    .tools
                    .into_iter()
                    .filter(|name| searchable.contains(name.as_str())),
            );
        }
    }
    Ok(loaded)
}

fn materialization_effects(
    catalog_revision: &str,
    tools: impl IntoIterator<Item = String>,
    turn_id: &str,
    load_id: &str,
) -> ToolEffects {
    let tools = tools.into_iter().collect::<Vec<_>>();
    if tools.is_empty() {
        return ToolEffects::default();
    }
    let load = ToolLoad {
        catalog_revision: catalog_revision.into(),
        tools,
    };
    ToolEffects {
        input: vec![load.to_input()],
        events: vec![EventMsg::ToolLoad(ToolLoadEvent {
            turn_id: turn_id.into(),
            load_id: load_id.into(),
            catalog_revision: load.catalog_revision,
            tools: load.tools,
        })],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BindingScope {
    None,
    Search(BTreeSet<String>),
    CodeMode(CodeModeScope),
}

/// A tool call proven callable for one model step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundToolCall {
    call: ToolCall,
    scope: BindingScope,
}

impl BoundToolCall {
    /// Returns the normalized call for hooks, approvals, and events.
    #[must_use]
    pub fn as_call(&self) -> &ToolCall {
        &self.call
    }
}

/// Proof that a normalized call passed catalog validation for one model step.
#[derive(Debug)]
pub(crate) struct ToolBinding {
    /// Whether normalization changed the call's arguments.
    pub(crate) repaired: bool,
    scope: BindingScope,
}

impl ToolBinding {
    pub(crate) fn bind(self, call: ToolCall) -> BoundToolCall {
        BoundToolCall {
            call,
            scope: self.scope,
        }
    }
}

/// Returns the core discovery tool schema.
#[must_use]
pub fn tools_search_definition() -> Arc<ToolDefinition> {
    Arc::clone(&text::DEFINITION.search)
}

fn limit_search(definition: &mut text::Definition) {
    limit_schema(
        &mut definition.search,
        [(
            "/properties/query",
            "maxLength",
            MAX_TOOL_SEARCH_QUERY_BYTES.into(),
        )],
    );
}

/// Replaces `{max_bytes}` in the schema description at `pointer` of a freshly decoded
/// definition.
pub(crate) fn fill_max_bytes(
    definition: &mut Arc<ToolDefinition>,
    pointer: &str,
    max_bytes: usize,
) {
    if let Some(description) = Arc::make_mut(definition).parameters.pointer_mut(pointer)
        && let Some(filled) = description
            .as_str()
            .map(|text| text.replace("{max_bytes}", &max_bytes.to_string()))
    {
        *description = filled.into();
    }
}

/// Inserts `key: limit` into each schema object at `pointer` of a freshly decoded
/// definition, so the provider-facing schema advertises the bound its tool enforces.
pub(crate) fn limit_schema<const N: usize>(
    definition: &mut Arc<ToolDefinition>,
    limits: [(&str, &str, Value); N],
) {
    let parameters = &mut Arc::make_mut(definition).parameters;
    for (pointer, key, limit) in limits {
        if let Some(schema) = parameters
            .pointer_mut(pointer)
            .and_then(Value::as_object_mut)
        {
            schema.insert(key.into(), limit);
        }
    }
}

/// The result returned to the model for one tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    /// The call identifier.
    pub call_id: Arc<str>,
    /// The name.
    pub name: Arc<str>,
    /// The output.
    pub output: crate::protocol::ToolContent,
    /// The is error.
    pub is_error: bool,
    pub(crate) usage: Vec<ReportedToolUsage>,
    pub(crate) handler_executed: bool,
    pub(crate) additional_input: Vec<Value>,
    pub(crate) events: Vec<EventMsg>,
    output_limit: usize,
}

impl ToolResult {
    pub(crate) fn error(call: &ToolCall, output: impl AsRef<str>, output_limit: usize) -> Self {
        Self::failure(
            Arc::clone(&call.call_id),
            Arc::clone(&call.name),
            output.as_ref(),
            false,
            output_limit,
        )
    }

    fn failure(
        call_id: Arc<str>,
        name: Arc<str>,
        output: &str,
        handler_executed: bool,
        output_limit: usize,
    ) -> Self {
        Self {
            call_id,
            name,
            output: capped(output, output_limit).into(),
            is_error: true,
            usage: Vec::new(),
            handler_executed,
            additional_input: Vec::new(),
            events: Vec::new(),
            output_limit,
        }
    }

    pub(crate) fn replace(&mut self, output: impl AsRef<str>) {
        self.output = capped(output.as_ref(), self.output_limit).into();
    }

    fn with_usage(mut self, pending_usage: &ToolUsage) -> Self {
        match pending_usage.take() {
            Ok(Some(usage)) => self.usage.push(usage),
            Ok(None) => {}
            Err(error) => {
                self.replace(error.to_string());
                self.is_error = true;
            }
        }
        self
    }

    fn with_events(mut self, pending_events: &ToolEvents) -> Self {
        if self.is_error {
            return self;
        }
        match pending_events.take() {
            Ok(mut events) => self.events.append(&mut events),
            Err(error) => {
                self.replace(error.to_string());
                self.is_error = true;
            }
        }
        self
    }
}

/// Shared execution provenance for calls from one provider response.
pub(crate) struct ToolStep<'a> {
    pub(crate) turn_id: &'a Arc<str>,
    pub(crate) model_step_id: Option<&'a Arc<str>>,
    pub(crate) model_route: &'a Arc<str>,
    pub(crate) author: &'a Arc<crate::protocol::MessageAuthor>,
}

/// Executes maximal runs of parallel-safe calls concurrently.
/// Exclusive calls form barriers and execute alone.
pub(crate) async fn execute_batch(
    catalog: &Catalog,
    calls: impl IntoIterator<Item = BoundToolCall>,
    sandbox: Arc<Sandbox>,
    permissions: &SandboxPermissions,
    step: &ToolStep<'_>,
) -> Vec<ToolResult> {
    let mut calls = calls.into_iter().peekable();
    let mut results = Vec::with_capacity(calls.size_hint().0);
    while let Some(call) = calls.next() {
        if is_parallel(catalog, &call) {
            let mut batch = vec![call];
            while let Some(call) = calls.next_if(|call| is_parallel(catalog, call)) {
                batch.push(call);
            }
            // ModelOutput validation bounds every batch to 128 calls.
            results.extend(
                join_all(
                    batch
                        .into_iter()
                        .map(|call| execute_call(catalog, call, &sandbox, permissions, step)),
                )
                .await,
            );
        } else {
            results.push(execute_call(catalog, call, &sandbox, permissions, step).await);
        }
    }
    results
}

fn is_parallel(catalog: &Catalog, call: &BoundToolCall) -> bool {
    catalog.execution_mode(&call.as_call().name) == ExecutionMode::Parallel
}

/// Runs one call unless an earlier call this turn hit the repeat limit. Calls that already
/// started finish and count; a skipped call still returns a result, in its place.
pub(crate) async fn execute_call(
    catalog: &Catalog,
    call: BoundToolCall,
    sandbox: &Arc<Sandbox>,
    permissions: &SandboxPermissions,
    step: &ToolStep<'_>,
) -> ToolResult {
    let output_limit = sandbox.output_limit();
    let repeats = &catalog.repeats;
    let tool_call = call.as_call();
    match repeats.should_stop(step.turn_id) {
        Ok(false) => {}
        Ok(true) => {
            return ToolResult::error(tool_call, &text::DEFINITION.repeat_skipped, output_limit);
        }
        Err(error) => return ToolResult::error(tool_call, error.to_string(), output_limit),
    }
    let identity = (!catalog.polls(&tool_call.name))
        .then(|| repeats::RepeatGuard::call_identity(&tool_call.name, &tool_call.arguments));
    let mut result = run_call(catalog, call, sandbox, permissions, step).await;
    if let Some(identity) = identity.filter(|_| result.handler_executed) {
        match repeats.observe(
            step.turn_id,
            Some(identity),
            Some(repeats::RepeatGuard::result_fingerprint(&result.output)),
            None,
        ) {
            Ok(RepeatDecision::Continue | RepeatDecision::Duplicate | RepeatDecision::Stop) => {}
            Ok(RepeatDecision::Warn) => result.additional_input.push(repeat_notice()),
            Err(error) => tracing::warn!(%error, "repeat guard could not count a tool call"),
        }
    }
    result
}

async fn run_call(
    catalog: &Catalog,
    call: BoundToolCall,
    sandbox: &Arc<Sandbox>,
    permissions: &SandboxPermissions,
    step: &ToolStep<'_>,
) -> ToolResult {
    let output_limit = sandbox.output_limit();
    let BoundToolCall { call, scope } = call;
    let Some(tool) = catalog.get(&call.name) else {
        return ToolResult::error(&call, format!("unknown tool `{}`", call.name), output_limit);
    };
    let catalog_revision = match catalog.revision() {
        Ok(revision) => revision,
        Err(error) => return ToolResult::error(&call, error.to_string(), output_limit),
    };
    let call_permissions = permissions.for_call(&call.call_id);
    if catalog.call_requires_approval(&call) && !call_permissions.allows_mutation() {
        return ToolResult::error(
            &call,
            "tool call is not authorized to mutate state",
            output_limit,
        );
    }
    let ToolCall {
        call_id,
        name,
        arguments,
    } = call;
    let pending_usage = ToolUsage::default();
    let pending_events = ToolEvents::default();
    let result = match &tool.handler {
        RegisteredHandler::Tool(handler) => {
            let context = ToolContext {
                sandbox: Arc::clone(sandbox),
                permissions: call_permissions,
                turn_id: Arc::clone(step.turn_id),
                model_step_id: step.model_step_id.map(Arc::clone),
                model_route: Arc::clone(step.model_route),
                author: Arc::clone(step.author),
                call_id: Arc::clone(&call_id),
                frontend: catalog.frontend.as_ref().map(Arc::clone),
                usage: ToolUsage(Arc::clone(&pending_usage.0)),
                events: ToolEvents(Arc::clone(&pending_events.0)),
            };
            handler
                .call(context, arguments)
                .await
                .map(DispatchOutput::from)
        }
        RegisteredHandler::Search => match scope {
            BindingScope::Search(search_scope) => tools_search(catalog, &arguments, &search_scope),
            BindingScope::None | BindingScope::CodeMode(_) => {
                Err(Error::Tool("tools_search scope is unavailable".into()))
            }
        },
        RegisteredHandler::CodeMode => {
            let BindingScope::CodeMode(code_scope) = scope else {
                return ToolResult::failure(
                    call_id,
                    name,
                    "execute_code scope is unavailable",
                    true,
                    output_limit,
                );
            };
            return match Box::pin(code_mode::execute(
                catalog,
                &call_id,
                arguments,
                code_scope,
                sandbox,
                permissions,
                step,
            ))
            .await
            {
                Ok(output) => ToolResult {
                    call_id,
                    name,
                    output: cap_content(output.content, output_limit),
                    is_error: output.is_error,
                    usage: output.usage,
                    handler_executed: true,
                    additional_input: output.additional_input,
                    events: output.events,
                    output_limit,
                },
                Err(error) => {
                    ToolResult::failure(call_id, name, &error.to_string(), true, output_limit)
                }
            };
        }
    };
    match result {
        Ok(output) => {
            let effects = materialization_effects(
                catalog_revision,
                output.loaded_tools,
                step.turn_id,
                &call_id,
            );
            ToolResult {
                call_id,
                name,
                output: cap_content(output.content, output_limit),
                is_error: output.is_error,
                usage: Vec::new(),
                handler_executed: true,
                additional_input: effects.input,
                events: effects.events,
                output_limit,
            }
        }
        Err(error) => ToolResult::failure(call_id, name, &error.to_string(), true, output_limit),
    }
    .with_usage(&pending_usage)
    .with_events(&pending_events)
}

/// What an asynchronous call answers at once: the model reads that the result comes later.
fn pending_response(call_id: &str) -> crate::protocol::ToolContent {
    serde_json::json!({
        "status": "pending",
        "call_id": call_id,
        "note": text::DEFINITION.async_pending_note,
    })
    .to_string()
    .into()
}

/// Delivers an asynchronous call's result: a message from the tool, without user authority,
/// that steers `turn_id` when that turn is still running and otherwise starts a turn.
/// Producers send it once per call; `output` is the result the model reads, such as
/// `{"status":"answered",...}`, or `{"status":"no_answer"}` when none will come.
#[must_use]
pub fn async_tool_result(
    call: &crate::protocol::DeferredToolCall,
    tool: &str,
    output: &Value,
    turn_id: Option<String>,
) -> crate::protocol::Submission {
    use sha2::Digest as _;
    // Fit even a maximum-length provider call ID in the durable submission receipt.
    let receipt = sha2::Sha256::digest(call.id().as_bytes());
    let receipt: Arc<str> = format!("tool-result:{}", crate::hex_lower(&receipt)).into();
    crate::protocol::Submission {
        id: Arc::clone(&receipt),
        op: crate::protocol::Op::Message {
            message: crate::protocol::MessageSubmission {
                author: crate::protocol::MessageAuthor::Source {
                    message_id: receipt,
                    source: crate::protocol::MessageSource::Tool {
                        call_id: Arc::clone(&call.0),
                    },
                    cause_id: None,
                    ancestry: Vec::new(),
                    handle: tool.into(),
                    symbol: None,
                },
                text: output.to_string(),
                attachments: Vec::new(),
                reply: None,
                requested_delivery: Some(crate::protocol::ActiveMessageDelivery::Steer),
                target_turn_id: turn_id,
            },
        },
    }
}

struct DispatchOutput {
    content: crate::protocol::ToolContent,
    is_error: bool,
    loaded_tools: Vec<String>,
}

impl From<crate::protocol::ToolResponse> for DispatchOutput {
    fn from(response: crate::protocol::ToolResponse) -> Self {
        let (content, is_error) = match response {
            crate::protocol::ToolResponse::Completed { content, is_error } => (content, is_error),
            crate::protocol::ToolResponse::Deferred(call) => (pending_response(call.id()), false),
        };
        Self {
            content,
            is_error,
            loaded_tools: Vec::new(),
        }
    }
}

fn tools_search(
    catalog: &Catalog,
    arguments: &Value,
    searchable: &BTreeSet<String>,
) -> Result<DispatchOutput> {
    let Some(arguments) = arguments.as_object() else {
        return Err(Error::Tool(
            "tools_search arguments must be an object".into(),
        ));
    };
    if arguments.len() != 1 {
        return Err(Error::Tool(
            "tools_search accepts only the `query` argument".into(),
        ));
    }
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Tool("tools_search requires a string `query`".into()))?;
    let loaded_tools = catalog
        .search_deferred(query, searchable)?
        .into_iter()
        .map(|definition| definition.name.clone()) // rules-allow: definitions are shared, so the loaded list owns copies of their names
        .collect::<Vec<_>>();
    let content = serde_json::to_string(&serde_json::json!({
        "loaded_tools": &loaded_tools
    }))?;
    Ok(DispatchOutput {
        is_error: false,
        content: content.into(),
        loaded_tools,
    })
}

fn cap_content(
    mut content: crate::protocol::ToolContent,
    output_limit: usize,
) -> crate::protocol::ToolContent {
    let mut remaining = output_limit;
    for part in &mut content.0 {
        if let crate::protocol::ContentPart::Text { text } = part {
            *text = capped(text, remaining);
            remaining = remaining.saturating_sub(text.len());
        }
    }
    content
}

fn capped(output: &str, limit: usize) -> String {
    if output.len() <= limit {
        return output.to_owned();
    }

    // The widest possible count sizes the budget, so the final marker never overflows it.
    let marker = |omitted: usize| format!("…[{omitted} of {} bytes truncated]…", output.len());
    let Some(budget) = limit.checked_sub(marker(output.len()).len()) else {
        return crate::truncate_utf8(output, limit).to_owned();
    };
    let left_budget = budget / 2;
    let right_budget = budget - left_budget;
    let left = crate::truncate_utf8(output, left_budget);
    let right_start = output.ceil_char_boundary(output.len() - right_budget);
    let omitted = right_start - left.len();
    let right = output.get(right_start..).unwrap_or_default();
    format!("{left}{}{right}", marker(omitted))
}

fn formatted_tool_text(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_object() || value.is_array())
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| text.to_owned())
}

fn compact_output(output: &str) -> String {
    let total_lines = output.lines().count();
    if output.len() <= MAX_TOOL_UI_BYTES && total_lines <= MAX_TOOL_UI_LINES {
        return output.to_owned();
    }

    let kept_lines = if total_lines > MAX_TOOL_UI_LINES {
        MAX_TOOL_UI_LINES - 1
    } else {
        total_lines
    };
    let line_budget = MAX_TOOL_UI_BYTES / kept_lines.max(1);
    let mut preview = String::new();
    let mut first = true;
    let mut append = |line: &str| {
        if !first {
            preview.push('\n');
        }
        first = false;
        preview.push_str(&capped(line, line_budget));
    };

    if total_lines <= MAX_TOOL_UI_LINES {
        for line in output.lines() {
            append(line);
        }
        return preview;
    }

    let head_lines = (MAX_TOOL_UI_LINES - 1) / 2;
    for line in output.lines().take(head_lines) {
        append(line);
    }
    append(&format!(
        "… +{} lines",
        total_lines - (MAX_TOOL_UI_LINES - 1)
    ));
    let mut tail: Vec<&str> = output
        .lines()
        .rev()
        .take(MAX_TOOL_UI_LINES - 1 - head_lines)
        .collect();
    tail.reverse();
    for line in tail {
        append(line);
    }
    preview
}

/// Middleware that contributes an explicit list of tools.
pub struct Tools {
    tools: Vec<Arc<dyn Tool>>,
    tool_mode: ToolMode,
    repeat_warning_calls: usize,
    repeat_stop_calls: usize,
}

impl std::fmt::Debug for Tools {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Tools")
            .field("tool_mode", &self.tool_mode)
            .finish_non_exhaustive()
    }
}

impl Tools {
    /// Creates a tool middleware from explicit handlers.
    #[must_use]
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let (repeat_warning_calls, repeat_stop_calls) = repeats::RepeatGuard::default_limits();
        Self {
            tools,
            tool_mode: ToolMode::Direct,
            repeat_warning_calls,
            repeat_stop_calls,
        }
    }

    /// Selects how registered tools are exposed to the model.
    #[must_use]
    pub const fn tool_mode(mut self, mode: ToolMode) -> Self {
        self.tool_mode = mode;
        self
    }

    /// Sets warning and stop thresholds for repeated executions without observable progress.
    #[must_use]
    pub fn repeat_limits(
        mut self,
        warning_at: std::num::NonZeroUsize,
        stop_at: std::num::NonZeroUsize,
    ) -> Self {
        self.repeat_warning_calls = warning_at.get();
        self.repeat_stop_calls = stop_at.get();
        self
    }

    /// Creates the ordinary read-only file and image tools.
    #[must_use]
    pub fn reading(files: impl Into<Arc<crate::backend::session_files::SessionFileStore>>) -> Self {
        Self::new(vec![Arc::new(ReadFile {
            store: files.into(),
        })])
    }

    /// Creates the default file and command tools.
    #[must_use]
    pub fn coding(files: impl Into<Arc<crate::backend::session_files::SessionFileStore>>) -> Self {
        Self::new(vec![
            Arc::new(ReadFile {
                store: files.into(),
            }),
            Arc::new(ApplyPatch),
            Arc::new(Bash),
            Arc::new(ManageCommand),
        ])
    }

    fn section(&self) -> PromptSection {
        let mut sections = vec![
            text::DEFINITION.prompt_safety.as_str(),
            text::DEFINITION.prompt_turns.as_str(),
        ];
        if self.tool_mode == ToolMode::Code {
            sections.push(code_mode::prompt_section());
        }
        sections.extend(self.tools.iter().filter_map(|tool| tool.prompt_section()));
        PromptSection::new(sections.join(" "))
    }
}

impl Middleware for Tools {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn register(&self, catalog: &mut Catalog, _runtime: &super::RuntimeContext) -> Result<()> {
        for tool in &self.tools {
            catalog.register(Arc::clone(tool))?;
        }
        catalog.repeats = Arc::new(repeats::RepeatGuard::new(
            self.repeat_warning_calls,
            self.repeat_stop_calls,
        ));
        if self.tool_mode == ToolMode::Code {
            catalog.register_code_mode()?;
        }
        catalog.register_search()
    }

    fn prompt_section(&self, _runtime: &super::RuntimeContext) -> Result<Option<PromptSection>> {
        Ok(Some(self.section()))
    }

    fn render(&self, event: &EventMsg, _session_id: &str) -> Option<FrontendBlock> {
        if let EventMsg::ToolLoad(load) = event {
            return Some(FrontendBlock {
                id: Some(format!("{}/{}/load", load.turn_id, load.load_id)),
                role: FrontendBlockRole::Tool,
                title: text::DEFINITION.render_load.clone(), // rules-allow: the block owns its title from static text
                text: load.tools.join("\n"),
                tone: FrontendTone::Success,
                ..Default::default()
            });
        }
        self.tools
            .iter()
            .find_map(|tool| tool.render(event))
            .or_else(|| code_mode::render_event(event))
            .or_else(|| {
                render_tool_event(
                    event,
                    |name| name == TOOLS_SEARCH_NAME,
                    |name, arguments| ToolHeading {
                        title: name.into(),
                        detail: preview_json(arguments),
                    },
                )
            })
    }
}

pub(super) fn tool_block_id(turn: &str, step: Option<&str>, call: &str) -> String {
    match step {
        Some(step) => format!("{turn}/{}", crate::protocol::scoped_call_id(step, call)),
        None => format!("{turn}/{call}"),
    }
}

/// Renders one named tool's lifecycle events with the default argument preview and result styling.
///
/// Returns `None` for other tools and unrelated events. Middleware can reuse the default
/// presentation without constructing a tool implementation or its JSON parameter schema.
#[must_use]
pub fn render_named_tool_event(event: &EventMsg, tool_name: &str) -> Option<FrontendBlock> {
    render_tool_event(
        event,
        |name| name == tool_name,
        |name, arguments| ToolHeading {
            title: name.into(),
            detail: preview_json(arguments),
        },
    )
}

pub(crate) fn render_tool_event(
    event: &EventMsg,
    owns: impl Fn(&str) -> bool,
    heading: impl Fn(&str, &Value) -> ToolHeading,
) -> Option<FrontendBlock> {
    match event {
        EventMsg::ToolCallBegin(call) if owns(&call.name) => {
            let heading = heading(&call.name, &call.arguments);
            Some(FrontendBlock {
                id: Some(tool_block_id(
                    &call.turn_id,
                    call.model_step_id.as_deref(),
                    &call.call_id,
                )),
                state: FrontendBlockState::Pending,
                role: FrontendBlockRole::Tool,
                title: heading.title,
                text: formatted_tool_text(&heading.detail),
                ..Default::default()
            })
        }
        EventMsg::ToolCallEnd(result) if owns(&result.name) => {
            let output = formatted_tool_text(&compact_output(&result.output.text()));
            Some(FrontendBlock {
                id: Some(tool_block_id(
                    &result.turn_id,
                    result.model_step_id.as_deref(),
                    &result.call_id,
                )),
                update: FrontendBlockUpdate::Append,
                role: FrontendBlockRole::Tool,
                title: heading(&result.name, &Value::Null).title,
                text: if result.output.files().next().is_some() {
                    String::new()
                } else {
                    output
                },
                content: if result.output.files().next().is_some() {
                    result.output.clone() // rules-allow: the block owns content copied from the borrowed event
                } else {
                    Default::default()
                },
                tone: if result.is_error {
                    FrontendTone::Error
                } else {
                    FrontendTone::Success
                },
                ..Default::default()
            })
        }
        _ => None,
    }
}

pub(crate) struct ToolHeading {
    pub(crate) title: String,
    pub(crate) detail: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolSpec {
    pub(crate) tool: Arc<ToolDefinition>,
    title: String,
    result_title: Option<String>,
    #[serde(default)]
    detail: String,
    // Argument whose array length is shown as the detail instead of `detail`.
    count: Option<String>,
    link_path: Option<String>,
    group: Option<String>,
    prompt: Option<String>,
}

impl ToolSpec {
    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn render(&self, event: &EventMsg) -> Option<FrontendBlock> {
        let mut block = render_tool_event(
            event,
            |name| name == self.tool.name,
            |_, arguments| {
                let title = if matches!(event, EventMsg::ToolCallEnd(_)) {
                    self.result_title.as_deref().unwrap_or(&self.title)
                } else {
                    &self.title
                };
                match &self.count {
                    Some(key) => ToolHeading {
                        title: title.into(),
                        detail: arguments
                            .get(key)
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len)
                            .to_string(),
                    },
                    None => labeled_tool_heading(title, &self.detail, arguments),
                }
            },
        )?;
        if let EventMsg::ToolCallBegin(call) = event
            && let Some(key) = &self.link_path
            && let Some(path) = call.arguments.get(key).and_then(Value::as_str)
            && let Some(link) = file_link(path)
        {
            block.links.push(link);
        }
        if let Some(group) = &self.group {
            let turn_id = match event {
                EventMsg::ToolCallBegin(call) => &call.turn_id,
                EventMsg::ToolCallEnd(result) => &result.turn_id,
                _ => return Some(block),
            };
            block.group = Some(format!("{group}:{turn_id}"));
        }
        Some(block)
    }
}

fn file_link(path: &str) -> Option<crate::protocol::FrontendLink> {
    let file = std::path::Path::new(path);
    let label = file.file_name()?.to_string_lossy().into_owned();
    let href = if file.is_absolute() {
        reqwest::Url::from_file_path(file).ok()?.to_string()
    } else {
        let mut url = reqwest::Url::parse("file:///").ok()?;
        url.path_segments_mut()
            .ok()?
            .extend(path.split('/').filter(|segment| !segment.is_empty()));
        url.path().strip_prefix('/')?.to_owned()
    };
    Some(crate::protocol::FrontendLink { label, href })
}

impl From<&str> for ToolHeading {
    fn from(title: &str) -> Self {
        Self {
            title: title.into(),
            detail: String::new(),
        }
    }
}

impl From<String> for ToolHeading {
    fn from(title: String) -> Self {
        Self {
            title,
            detail: String::new(),
        }
    }
}

pub(crate) fn labeled_tool_heading(label: &str, detail: &str, arguments: &Value) -> ToolHeading {
    ToolHeading {
        title: label.into(),
        detail: arguments
            .get(detail)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .into(),
    }
}

#[cfg(test)]
mod tests;
