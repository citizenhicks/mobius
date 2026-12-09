use mobius::SessionId;
use std::borrow::Cow;
use std::sync::Arc;

use mobius::backend::model::provider::BaseUrl;
pub use mobius::backend::model::provider::{
    ModelPreset as ProviderModel, ReasoningPreset as ReasoningChoice,
};

use super::{
    BTreeMap, BTreeSet, BotMemory, Deserialize, Event, FrontendContribution, FrontendPreviewUpdate,
    FrontendSettingOption, FrontendSettingValue, FrontendSymbol, FrontendWidget, HarnessConfig,
    HarnessDescriptor, HarnessKind, HistoryCursor, HostedWebSearch, MessageTarget,
    MiddlewareFeature, ModelChoice, Op, PathBuf, RunStats, Serialize, SessionConfiguredEvent,
    SessionFileLimits, StreamMetrics, TokenUsage, ToolDiscoveryMode, TranscriptPage, UsageLimit,
};

/// Optional gateway broadcasts a client may suppress on its connection.
/// Approvals, session events, errors, and request responses cannot be suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayNotification {
    /// Unsolicited conversation catalog and activity updates.
    Sessions,
    /// Unsolicited Bot catalog updates.
    Bots,
}

/// The computer view this connection can open.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerView {
    /// No interactive computer view is available.
    #[default]
    Unavailable,
    /// The local app renders the gateway's assigned browser page.
    EmbeddedBrowser,
    /// The gateway serves its desktop through an authenticated stream.
    RemoteDesktop,
}

/// How a guided automation recipe schedules or receives work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AutomationRecipeTrigger {
    /// Recurring private check separated by `every_seconds`.
    Interval {
        /// Seconds between private checks.
        every_seconds: u64,
    },
    /// Signed external watch event matching one gateway receiver preset.
    Watch {
        /// Identifier of the gateway receiver preset.
        preset_id: Arc<str>,
        /// Default named event for the watch binding.
        event_name: Arc<str>,
    },
}

/// One gateway-advertised guided automation recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRecipe {
    /// Stable recipe identifier (for example `proactive_agent` or `bot_email`).
    pub id: Arc<str>,
    /// Default human-readable recipe title.
    pub label: Arc<str>,
    /// Short summary of what the recipe does.
    pub description: Arc<str>,
    /// Example standing instruction shown during guided setup.
    pub default_instruction: Arc<str>,
    /// How this recipe wakes its private routine session.
    pub trigger: AutomationRecipeTrigger,
    /// Whether this gateway connection can enable the recipe now.
    pub available: bool,
    /// Why the recipe cannot be enabled on this connection, when unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<Arc<str>>,
}

/// Gateway-wide frontend-safe state sent after authentication.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyPayload {
    /// Release version of the connected gateway process.
    pub gateway_version: String,
    /// The machine name.
    pub machine_name: String,
    /// The interactive computer view available to this connection.
    pub computer_view: ComputerView,
    /// Watch sources available on this authenticated connection.
    #[serde(default)]
    pub watch_presets: Arc<[super::ReceiverPreset]>,
    /// Guided automation recipes advertised by this gateway connection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_recipes: Vec<AutomationRecipe>,
    /// The bots.
    pub bots: Vec<BotRecord>,
    /// The sessions.
    pub sessions: Vec<SessionRecord>,
    /// The background approvals.
    pub background_approvals: Vec<Arc<BackgroundApproval>>,
    /// The providers.
    pub providers: Vec<ProviderStatus>,
    /// The provider instances.
    pub provider_instances: Vec<ProviderInstance>,
    /// What möbius Bots can be composed from.
    pub agent_catalog: AgentCatalog,
    /// Every harness a Bot can run on.
    pub harnesses: Vec<HarnessDescriptor>,
    /// The max active sessions.
    pub max_active_sessions: usize,
    /// The session file limits.
    pub session_file_limits: SessionFileLimits,
    /// Content revision of each cacheable section.
    pub revisions: BTreeMap<ReadySection, String>,
    /// Sections sent empty because the client holds them at these revisions or skips them.
    pub omitted: BTreeSet<ReadySection>,
}

/// Explicit dictation preference. An absent preference selects automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DictationTarget {
    /// Use the client's local speech recognizer.
    OnDevice {},
    /// Transcribe using the named gateway route.
    Route {
        /// Instance-qualified model route.
        id: Arc<str>,
    },
}

/// A gateway-authored choice; separate text components support native localization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationChoice {
    /// Absent for the automatic choice.
    pub target: Option<DictationTarget>,
    /// Display title.
    pub label: Arc<str>,
    /// Ordered secondary labels.
    pub detail: Vec<Arc<str>>,
}

impl DictationChoice {
    /// Combines title and detail for single-line pickers.
    pub fn display(&self) -> String {
        let mut line = self.label.to_string();
        for part in &self.detail {
            line.push_str(" · ");
            line.push_str(part);
        }
        line
    }
}

/// One gateway's dictation settings and currently available execution target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationCatalog {
    /// Saved preference, including a retained unavailable pin.
    pub selection: Option<DictationTarget>,
    /// Effective target. Absent if an explicitly pinned route is unavailable.
    pub resolved: Option<DictationTarget>,
    /// Picker rows in display order.
    pub choices: Vec<DictationChoice>,
}

/// The models, middleware, extensions and defaults Bots are composed from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCatalog {
    /// The möbius composition new möbius Bots start from.
    pub bot_defaults: Option<VersionedAgentConfig<AgentComposition>>,
    /// What a chat composed from `bot_defaults` can do.
    pub default_capabilities: Option<BotCapabilities>,
    /// The models.
    pub models: Vec<ModelChoice>,
    /// The model providers.
    pub model_providers: BTreeMap<Arc<str>, String>,
    /// Selectable image model routes, keyed into `model_providers` like `models`.
    pub image_models: Vec<ModelChoice>,
    /// Selectable voice routes; each route's variant is its voice.
    pub voice_models: Vec<ModelChoice>,
    /// Selectable decision model routes, keyed into `model_providers` like `models`.
    pub decision_models: Vec<ModelChoice>,
    /// Gateway dictation choices and the destination currently usable by a composer.
    pub dictation: DictationCatalog,
    /// How new chats left on Auto pick their Bot and workspace.
    pub auto_routing: AutoRoutingCatalog,
    /// The middleware features.
    pub middleware_features: Vec<MiddlewareFeature>,
    /// The extensions.
    pub extensions: Vec<ExtensionRecord>,
    /// The contributions.
    pub contributions: Vec<FrontendContribution>,
    /// Bounds the gateway enforces on Bot and routine fields outside middleware settings.
    pub limits: CompositionLimits,
}

/// What Bot and routine forms may submit, so they render controls without copies of the
/// gateway's rules; the gateway still validates every submission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionLimits {
    /// The smallest maximum-model-steps value.
    pub min_model_steps: u64,
    /// What new Bots start with.
    pub default_model_steps: u64,
    /// A useful increment for the model-steps control.
    pub model_steps_step: u64,
    /// The largest system prompt.
    pub max_system_prompt_bytes: u64,
    /// The shortest routine interval.
    pub min_routine_interval_seconds: u64,
}

impl ReadyPayload {
    /// Exchanges one cacheable section with `other`.
    pub fn swap_section(&mut self, other: &mut Self, section: ReadySection) {
        use std::mem::swap;
        match section {
            ReadySection::Config => {
                swap(&mut self.providers, &mut other.providers);
                swap(&mut self.provider_instances, &mut other.provider_instances);
                swap(&mut self.agent_catalog, &mut other.agent_catalog);
            }
            ReadySection::Bots => swap(&mut self.bots, &mut other.bots),
            ReadySection::Sessions => swap(&mut self.sessions, &mut other.sessions),
            ReadySection::Harnesses => swap(&mut self.harnesses, &mut other.harnesses),
        }
    }

    /// Moves the sections the gateway omitted back in from the catalog the client holds.
    pub fn restore_omitted(&mut self, held: &mut Self) {
        for section in std::mem::take(&mut self.omitted) {
            self.swap_section(held, section);
        }
    }

    /// Replaces this held catalog with a newer Ready, keeping the sections it omitted.
    pub fn update(&mut self, mut next: Self) {
        next.restore_omitted(self);
        *self = next;
    }

    /// Content revision of one section, comparable across connections to one gateway build.
    #[must_use]
    pub fn revision(&self, section: ReadySection) -> String {
        match section {
            ReadySection::Config => content_revision(&(
                &self.providers,
                &self.provider_instances,
                &self.agent_catalog,
            )),
            ReadySection::Bots => content_revision(&self.bots),
            ReadySection::Sessions => content_revision(&self.sessions),
            ReadySection::Harnesses => content_revision(&self.harnesses),
        }
    }
}

/// A stable digest of one catalog value's wire form.
#[must_use]
pub fn content_revision(value: &impl Serialize) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    // Serde emits short fragments. Feed larger blocks into the digest while
    // keeping memory bounded even when a session catalog is large.
    if let Err(error) = serde_json::to_writer(std::io::BufWriter::new(&mut hasher), value) {
        tracing::warn!(%error, "catalog revision covers a partially serialized record");
    }
    // The first 16 digest bytes, as 32 hex digits.
    format!("{:.32x}", hasher.finalize())
}

/// A cacheable part of the Ready catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadySection {
    /// Providers, models, Bot defaults, middleware, extensions and contributions.
    Config,
    /// The Bot catalog.
    Bots,
    /// The visible session catalog.
    Sessions,
    /// The harness descriptors.
    Harnesses,
}

/// Every section a Ready payload can omit.
pub const READY_SECTIONS: [ReadySection; 4] = [
    ReadySection::Config,
    ReadySection::Bots,
    ReadySection::Sessions,
    ReadySection::Harnesses,
];

/// What a client already holds of the Ready catalog, sent with `authenticate`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogHint {
    /// Sections the client holds, by the revision the gateway reported.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub known: BTreeMap<ReadySection, String>,
    /// Sections this connection never needs, such as on a file-transfer connection.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skip: BTreeSet<ReadySection>,
}

impl CatalogHint {
    /// A hint that names no section.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.known.is_empty() && self.skip.is_empty()
    }
}

/// One position of the session catalog in a [`ServerMessage::SessionsChanged`](crate::wire::ServerMessage::SessionsChanged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionSlot<Id = SessionId, Record = Box<SessionRecord>> {
    /// A session unchanged since the catalog this connection last received, by ID.
    Unchanged(Id),
    /// A new or changed session.
    Changed(Record),
}

/// Rebuilds the catalog `sessions` held from a [`ServerMessage::SessionsChanged`](crate::wire::ServerMessage::SessionsChanged).
pub fn apply_session_changes(sessions: &mut Vec<SessionRecord>, changes: Vec<SessionSlot>) {
    let mut held: Vec<_> = std::mem::take(sessions).into_iter().map(Some).collect();
    let mut first = 0;
    let mut scan_budget = held.len().saturating_mul(8);
    let mut reordered = None;
    *sessions = changes
        .into_iter()
        .filter_map(|slot| {
            let id = match slot {
                SessionSlot::Unchanged(id) => id,
                SessionSlot::Changed(record) => return Some(*record),
            };
            let remaining = held.get_mut(first..)?;
            let matches =
                |row: &Option<SessionRecord>| row.as_ref().is_some_and(|r| r.session_id == id);
            if reordered.is_none() {
                if remaining.first().is_some_and(matches) {
                    first += 1;
                    return remaining.first_mut()?.take();
                }
                // Bound repeated scans while letting small or sparse deltas skip the index.
                if scan_budget >= remaining.len() {
                    scan_budget -= remaining.len();
                    return remaining
                        .iter_mut()
                        .find(|row| matches(row))
                        .and_then(Option::take);
                }
            }
            let positions = reordered.get_or_insert_with(|| {
                let mut positions =
                    std::collections::HashMap::<_, Vec<_>>::with_capacity(remaining.len());
                for (i, row) in remaining.iter().enumerate().rev() {
                    if let Some(row) = row {
                        positions.entry(row.session_id.share()).or_default().push(i);
                    }
                }
                positions
            });
            remaining.get_mut(positions.get_mut(&id)?.pop()?)?.take()
        })
        .collect();
}

/// `+added −removed` lines of a Git diff, as Git's `--numstat` counts them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffTotals {
    /// Added lines.
    pub additions: u64,
    /// Removed lines.
    pub deletions: u64,
}

/// One hidden Bot conversation currently waiting for a human execution decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundApproval {
    /// The session identifier.
    pub session_id: SessionId,
    /// The bot identifier.
    pub bot_id: Arc<str>,
    /// The turn identifier.
    pub turn_id: Arc<str>,
    /// The request identifier.
    pub request_id: Arc<str>,
}

/// Frontend-safe state for one opened session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReadyPayload {
    /// The active turn identifiers.
    pub active_turn_ids: Vec<Arc<str>>,
    /// The pending approvals.
    pub pending_approvals: Vec<mobius::protocol::ExecApprovalRequestEvent>,
    /// The latest sequence.
    pub latest_sequence: u64,
    /// The workspace.
    pub workspace: Option<WorkspaceInfo>,
    /// The attached folders.
    pub attached_folders: Vec<PathBuf>,
    /// The git.
    pub git: Option<GitStatus>,
    /// The session.
    pub session: Arc<SessionConfiguredEvent>,
    /// The contributions.
    pub contributions: Vec<FrontendContribution>,
    /// The widgets.
    pub widgets: Vec<SessionWidget>,
    /// The only denominator for a usage meter; clients do not read `model_context_window`.
    pub context_limit_tokens: Option<i64>,
    /// The latest token count, which event replay does not deliver to a fresh open.
    pub token_usage: Option<Arc<mobius::protocol::TokenUsageInfo>>,
    /// The active message delivery.
    pub active_message_delivery: mobius::protocol::ActiveMessageDelivery,
    /// The run stats.
    pub run_stats: Arc<RunStats>,
    /// Assistant messages the user pinned, in transcript order.
    pub pinned_messages: BTreeSet<MessageTarget>,
    /// This chat's memory override; `None` follows the Bot's `capabilities.memory.enabled`.
    pub memory: Option<bool>,
}

/// One currently mounted capability widget and its owning namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWidget {
    /// The capability.
    pub capability: Arc<str>,
    /// The item.
    pub item: Arc<FrontendWidget>,
}

/// Applies a widget insertion, update or removal, keeping its position on updates.
pub fn apply_session_widget_event(
    widgets: &mut Vec<SessionWidget>,
    event: &mobius::protocol::EventMsg,
) {
    use mobius::protocol::{EventMsg, FrontendEvent};
    match event {
        EventMsg::Frontend(FrontendEvent::Widget { capability, item }) => {
            if let Some(current) = widgets
                .iter_mut()
                .find(|widget| widget.capability == *capability && widget.item.id == item.id)
            {
                current.item = Arc::clone(item);
            } else {
                widgets.push(SessionWidget {
                    capability: Arc::clone(capability),
                    item: Arc::clone(item),
                });
            }
        }
        EventMsg::Frontend(FrontendEvent::RemoveWidget { capability, id }) => {
            widgets.retain(|widget| widget.capability != *capability || *widget.item.id != **id);
        }
        _ => {}
    }
}

/// One visible session with gateway-owned catalog presentation metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// The session identifier.
    pub session_id: SessionId,
    /// The session context.
    pub session_context: mobius::protocol::SessionContext,
    /// The parent session identifier.
    pub parent_session_id: Option<SessionId>,
    /// The parent sequence.
    pub parent_sequence: Option<u64>,
    /// The sequence.
    pub sequence: u64,
    /// The first user message.
    pub first_user_message: Option<String>,
    /// The execution stats.
    pub execution_stats: mobius::backend::checkpoint::ExecutionStats,
    /// The title.
    pub title: Option<String>,
    /// The pinned.
    pub pinned: bool,
    /// The activity.
    pub activity: SessionActivity,
    /// The created at.
    pub created_at: i64,
    /// The updated at.
    pub updated_at: i64,
}

/// Gateway-observed lifecycle state for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    /// Pending capability attention items, independent of turn activity.
    pub attention: u32,
    /// Shell commands still executing in this session, including between turns.
    #[serde(default)]
    pub running_commands: u32,
    /// The state.
    pub state: SessionActivityState,
    /// The turn identifier.
    pub turn_id: Option<Arc<str>>,
    /// The approval request identifier.
    pub approval_request_id: Option<Arc<str>>,
    /// The started at.
    pub started_at: Option<i64>,
    /// The last outcome.
    pub last_outcome: Option<mobius::backend::checkpoint::ExecutionOutcome>,
    /// The message.
    pub message: Option<Arc<str>>,
    /// Why a model provider call failed the last turn, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<mobius::FailureClass>,
}

/// Current work state advertised in the session catalog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityState {
    /// Selects the idle case.
    #[default]
    Idle,
    /// Selects the running case.
    Running,
    /// Selects the awaiting approval case.
    AwaitingApproval,
}

/// Canonical workspace identity and path for one chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    /// The identifier.
    pub id: String,
    /// The path.
    pub path: PathBuf,
}

/// Local branch state for a Git-backed workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    /// The current branch.
    pub current_branch: String,
    /// The branches.
    pub branches: Vec<String>,
}

/// Public metadata for one SSH identity found on the gateway host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshIdentityRecord {
    /// The label.
    pub label: String,
    /// The algorithm.
    pub algorithm: String,
    /// The fingerprint.
    pub fingerprint: String,
}

/// One explicit Git patch selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffScope {
    /// Selects the staged case.
    Staged,
    /// Selects the unstaged case.
    Unstaged,
    /// Selects the committed case.
    Committed,
}

/// Which openable files to include in a workspace catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceFileScope {
    /// Selects the modified case.
    Modified,
    /// Selects the all case.
    All,
}

/// One regular file confined to the selected chat workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileRecord {
    /// The path.
    pub path: String,
    /// The size.
    pub size: u64,
}

/// One bounded folder listing from the gateway host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListing {
    /// The path.
    pub path: PathBuf,
    /// The parent.
    pub parent: Option<PathBuf>,
    /// The entries.
    pub entries: Vec<DirectoryEntry>,
}

/// A selectable child folder on the gateway host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryEntry {
    /// The name.
    pub name: String,
    /// The path.
    pub path: PathBuf,
    /// The is directory.
    pub is_directory: bool,
}

/// A frontend-safe agent configuration guarded by an optimistic revision: a Bot's
/// [`HarnessConfig`], or the möbius composition of the Bot defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedAgentConfig<C = HarnessConfig> {
    /// The revision.
    pub revision: u64,
    /// The config.
    pub config: C,
}

/// Runtime settings an authenticated client may read and replace atomically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentComposition {
    /// The provider.
    pub provider: ProviderConfig,
    /// The middleware.
    pub middleware: MiddlewareConfig,
    /// The extensions.
    pub extensions: BTreeSet<String>,
    /// The system prompt.
    pub system_prompt: String,
    /// The max model steps.
    pub max_model_steps: u64,
}

/// Package format of one gateway-managed extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionKind {
    /// Selects the skill case.
    Skill,
    /// Selects the plugin case.
    Plugin,
}

impl ExtensionKind {
    /// Returns the kind's ID prefix and display name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Plugin => "plugin",
        }
    }
}

/// One executable plugin hook shown before digest-bound trust is granted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionHookRecord {
    /// The event.
    pub event: String,
    /// The matcher.
    pub matcher: Option<String>,
    /// The command.
    pub command: String,
    /// The timeout seconds.
    pub timeout_seconds: u64,
}

/// Frontend-safe metadata for one installed extension snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionRecord {
    /// The identifier.
    pub id: Arc<str>,
    /// The capability.
    pub capability: Cow<'static, str>,
    /// The kind.
    pub kind: ExtensionKind,
    /// The name.
    pub name: Arc<str>,
    /// The description.
    pub description: Arc<str>,
    /// The version.
    pub version: Option<Arc<str>>,
    /// The source.
    pub source: Arc<str>,
    /// The reference.
    pub reference: Option<Arc<str>>,
    /// The subdirectory.
    pub subdirectory: Option<Arc<str>>,
    /// The resolved revision.
    pub resolved_revision: Arc<str>,
    /// The digest.
    pub digest: Arc<str>,
    /// The skills.
    pub skills: Arc<[String]>,
    /// The hooks.
    pub hooks: Arc<[ExtensionHookRecord]>,
    /// The hooks trusted.
    pub hooks_trusted: bool,
}

/// Provider and model settings. Credentials are resolved only on the gateway host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Stable identity of one configured setup of `provider`. A gateway may hold
    /// several instances of the same provider with separate credentials.
    pub instance: String,
    /// The provider.
    pub provider: String,
    /// The model.
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The base URL.
    pub base_url: Option<BaseUrl>,
    /// The endpoint auth.
    pub endpoint_auth: ProviderEndpointAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The reasoning effort.
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional native Responses processing tier.
    pub service_tier: Option<String>,
    /// Provider-level tool discovery override; omission uses the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_discovery: Option<ToolDiscoveryMode>,
    /// The web search.
    pub web_search: HostedWebSearch,
}

/// Authentication applied when calling one configured provider endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEndpointAuth {
    /// Selects the provider default case.
    ProviderDefault,
    /// Selects the credentialless case.
    Credentialless,
}

pub use mobius::backend::model::endpoints::{ModelEndpointApi, ProviderModelKind};

/// The configured operation for one catalog group in a provider instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupEndpointOverride {
    /// The model catalog section.
    pub kind: ProviderModelKind,
    /// Compatible provider protocol.
    pub api: String,
    /// Operation suffix under the instance master URL.
    pub path: String,
}

/// A display value selected by the current values of group fields, in priority order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDisplayCase {
    /// Every named group field must match for this value to apply.
    pub when: BTreeMap<String, String>,
    /// Display text for this combination.
    pub value: FrontendSettingValue,
}

/// A gateway-owned setting with its effective value and editing permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderField {
    /// Read-only display values that depend on unsaved group fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_cases: Vec<ProviderDisplayCase>,
    /// Dependent field defaults keyed by a newly selected value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub on_change: BTreeMap<String, BTreeMap<String, FrontendSettingValue>>,
    /// Renderer, accessible label, validation bounds and options.
    #[serde(flatten)]
    pub setting: mobius::protocol::FrontendSetting,
    /// Effective value displayed before editing.
    pub value: FrontendSettingValue,
    /// Whether this particular setup accepts edits.
    pub editable: bool,
}

impl ProviderField {
    /// Applies the first advertised display condition that matches the current form.
    pub fn display_override(
        &self,
        mut matches: impl FnMut(&str, &str) -> bool,
    ) -> Option<&FrontendSettingValue> {
        self.display_cases
            .iter()
            .find(|case| case.when.iter().all(|(key, value)| matches(key, value)))
            .map(|case| &case.value)
    }
}

/// Fields for one configured model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelFields {
    /// Catalog display name when it differs from the model identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Stable model identifier.
    pub id: String,
    /// Ordered fields for this model.
    pub fields: Vec<ProviderField>,
}

/// A complete provider settings draft can be saved, or tested without publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderForm {
    /// Provider identity, base URL and authentication selection.
    pub config: ProviderConfig,
    /// Display name.
    pub label: Option<String>,
    /// Display tint.
    pub tint: Option<ProviderTint>,
    /// Edited groups keyed by their advertised identity.
    pub groups: BTreeMap<ProviderModelKind, ProviderGroupDraft>,
}

/// Edits are keyed by the opaque identifiers advertised in the settings schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderGroupDraft {
    /// Group-wide field values.
    #[serde(default)]
    pub values: BTreeMap<String, FrontendSettingValue>,
    /// Configured models, in display and selection order.
    pub models: Vec<ProviderModelDraft>,
}

impl ProviderGroupDraft {
    /// Resolves a field's advertised display value against the edited group settings.
    pub fn display_override<'a>(
        &self,
        group: &ProviderModelGroup,
        field: &'a ProviderField,
    ) -> Option<&'a FrontendSettingValue> {
        field.display_override(|key, expected| {
            self.values
                .get(key)
                .or_else(|| {
                    group
                        .fields
                        .iter()
                        .find(|f| f.setting.id == key)
                        .map(|f| &f.value)
                })
                .is_some_and(|v| matches!(v, FrontendSettingValue::String(s) if s == expected))
        })
    }
}

/// Submitted settings for an individual model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModelDraft {
    /// Model identifier.
    pub id: String,
    /// Field values as edited in the form.
    #[serde(default)]
    pub values: BTreeMap<String, FrontendSettingValue>,
}

/// Presentation and editing capabilities of a provider catalog section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelGroup {
    /// Scope of the provider test, absent when the group cannot be tested.
    pub test_description: Option<Arc<str>>,
    /// Icon from the shared semantic SVG catalog.
    pub symbol: FrontendSymbol,
    /// Group-level fields in presentation order.
    pub fields: Vec<ProviderField>,
    /// Individual models with their resolved settings.
    pub models: Vec<ProviderModelFields>,
    /// Fields for known IDs that may be added, without registering them as configured models.
    pub model_presets: Vec<ProviderModelFields>,
    /// Fields used when entering a new model.
    pub new_model_fields: Vec<ProviderField>,
    /// Stable kind independent of its displayed name.
    pub kind: ProviderModelKind,
    /// Display name.
    pub label: String,
    /// Whether this provider supports the capability.
    pub supported: bool,
    /// Whether this setup accepts an explicit list of model IDs.
    pub editable: bool,
}

/// Presentation of the shared provider setup section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSectionHeader {
    /// Display name.
    pub label: String,
    /// Semantic icon used by native settings.
    pub symbol: FrontendSymbol,
}

/// Credential availability exposed without returning credential material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    /// Header for settings shared by the provider's model groups.
    pub general_section: ProviderSectionHeader,
    /// The provider.
    pub provider: String,
    /// The label.
    pub label: String,
    /// The symbol.
    pub symbol: FrontendSymbol,
    /// The description.
    pub description: String,
    /// Provider model sections, including unavailable capabilities.
    pub model_groups: Vec<ProviderModelGroup>,
    /// The auth.
    pub auth: ProviderAuthKind,
    /// The default base URL.
    pub default_base_url: BaseUrl,
    /// The models.
    pub models: Vec<ProviderModel>,
    /// The web search.
    pub web_search: Vec<FrontendSettingOption>,
    /// The tool discovery.
    pub tool_discovery: ToolDiscoveryMode,
    /// Discovery modes implemented by the provider adapter.
    pub supported_tool_discovery: Vec<ToolDiscoveryMode>,
    /// The custom endpoint tool discovery.
    pub custom_endpoint_tool_discovery: Option<ToolDiscoveryMode>,
}

/// What Auto routing can choose for a new chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTarget {
    /// The Bot the chat runs as.
    Bot,
    /// The workspace the chat runs in.
    Workspace,
}

impl RouteTarget {
    /// Every target, in wire order.
    pub const ALL: [Self; 2] = [Self::Bot, Self::Workspace];

    /// The target's wire name, which also keys its routing question.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Bot => "bot",
            Self::Workspace => "workspace",
        }
    }
}

/// Auto routing's settings, rendered like any capability's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRoutingCatalog {
    /// The settings schema.
    pub feature: mobius::protocol::MiddlewareFeature,
    /// Every setting's current value.
    pub values: BTreeMap<String, mobius::protocol::FrontendSettingValue>,
    /// The targets a new chat starts on Auto for.
    pub targets: std::collections::BTreeSet<RouteTarget>,
}

/// User-chosen accent for distinguishing provider instances in model selectors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTint {
    #[default]
    /// Selects the blue case.
    Blue,
    /// Selects the teal case.
    Teal,
    /// Selects the green case.
    Green,
    /// Selects the yellow case.
    Yellow,
    /// Selects the orange case.
    Orange,
    /// Selects the red case.
    Red,
    /// Selects the purple case.
    Purple,
    /// Selects the white case.
    White,
}

/// The silhouette of a Bot's face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotShape {
    /// Selects the circle case.
    Circle,
    /// Selects the squircle case.
    Squircle,
    /// Selects the triangle case.
    Triangle,
    /// Selects the diamond case.
    Diamond,
    /// Selects the hexagon case.
    Hexagon,
    /// Selects the star case.
    Star,
    /// Selects the flower case.
    Flower,
    /// Selects the cross case: four lobes in an X.
    Cross,
    /// Selects the pill case.
    Pill,
    /// Selects the mouse case: a head with two large flat ears.
    Mouse,
    /// Selects the rabbit case: a head with two upright ears.
    Rabbit,
    /// Selects the bear case: a head with two small ears and a muzzle.
    Bear,
}

impl BotShape {
    /// Every shape, in the order pickers show them.
    pub const ALL: [Self; 12] = [
        Self::Circle,
        Self::Squircle,
        Self::Triangle,
        Self::Diamond,
        Self::Hexagon,
        Self::Star,
        Self::Flower,
        Self::Cross,
        Self::Pill,
        Self::Mouse,
        Self::Rabbit,
        Self::Bear,
    ];
}

/// One durable setup of a provider. Several may share one `provider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInstance {
    /// The label.
    pub label: String,
    /// The tint.
    pub tint: ProviderTint,
    /// The configured.
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The credential hint.
    pub credential_hint: Option<String>,
    /// The selection.
    pub selection: ProviderConfig,
    /// Model groups available at this configured endpoint.
    pub model_groups: Vec<ProviderModelGroup>,
    /// Effective language catalog for this setup, including inherited provider presets.
    pub models: Vec<ProviderModel>,
    /// Credential and usage limits are supplied by the gateway operator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub operator_managed: bool,
    /// How the selected model receives tools found mid-turn, after endpoint, model and
    /// provider defaults are applied.
    pub tool_discovery: ToolDiscoveryMode,
}

/// What one authenticated connection does for the gateway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientCapabilities {
    /// A person's app: presence hooks, access admission, client lists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub presence: bool,
    /// Renders gateway-assigned browser pages locally (`SetBrowserRuntime`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub browser_renderer: bool,
    /// Hosts desktop control for the gateway machine (`SetDesktopRuntime`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desktop_host: bool,
    /// Views the gateway's remote desktop stream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_desktop_viewer: bool,
}

/// One paired client and its current connection state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientStatus {
    /// The client identifier.
    pub client_id: String,
    /// The label.
    pub label: String,
    /// The connections.
    pub connections: usize,
}

impl ProviderStatus {
    #[must_use]
    /// Returns the default model.
    pub fn default_model(&self) -> Option<&ProviderModel> {
        self.models.first()
    }
}

/// Model edits; optional metadata is accepted only from the gateway operator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfiguredModel {
    /// Provider model identifier.
    pub id: String,
    /// Omit to retain choices; an empty list explicitly clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    /// Required member of a nonempty reasoning list; absent when the list is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning: Option<String>,
    /// Operator-only display label; omission preserves the stored value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Operator-only description; omission preserves the stored value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Context window in tokens; omission preserves the stored value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
}

/// Frontend-safe provider authentication mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthKind {
    /// Selects the API key case.
    ApiKey,
    /// Selects the device code case.
    DeviceCode,
}

/// Enabled optional middleware IDs and their schema-backed settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiddlewareConfig {
    pub(crate) enabled: BTreeSet<String>,
    /// The settings.
    pub settings: BTreeMap<String, BTreeMap<String, FrontendSettingValue>>,
}

impl MiddlewareConfig {
    /// Returns the selected policy that excludes an optional capability.
    #[must_use]
    pub fn disabled_by<'a>(
        &self,
        features: &'a [mobius::protocol::MiddlewareFeature],
        id: &str,
    ) -> Option<&'a str> {
        self.find_selected_option(features, |_, option| {
            option
                .disables
                .iter()
                .any(|disabled| disabled == id)
                .then_some(&*option.label)
        })
    }

    /// Finds a selected option on an active feature, in catalog order.
    pub fn find_selected_option<'f, T>(
        &self,
        features: &'f [MiddlewareFeature],
        mut find: impl FnMut(
            &'f mobius::protocol::FrontendSetting,
            &'f FrontendSettingOption,
        ) -> Option<T>,
    ) -> Option<T> {
        for feature in features
            .iter()
            .filter(|feature| feature.required || self.enabled(&feature.id))
        {
            for setting in &feature.settings {
                if let mobius::protocol::FrontendSettingKind::Select { options, .. } = &setting.kind
                    && let Some(FrontendSettingValue::String(value)) =
                        self.setting(&feature.id, &setting.id)
                    && let Some(found) = options
                        .iter()
                        .filter(|option| *option.value == **value)
                        .find_map(|option| find(setting, option))
                {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Applies exclusions advertised by the currently selected policies.
    pub fn reconcile(&mut self, features: &[mobius::protocol::MiddlewareFeature]) {
        // Evaluate all exclusions against the unchanged enabled set before removing any selected IDs.
        let excluded = self
            .enabled
            .iter()
            .map(|id| self.disabled_by(features, id).is_some())
            .collect::<Vec<_>>();
        // `retain` visits the set in the same ascending order as `iter`.
        let mut index = 0;
        self.enabled.retain(|_| {
            let keep = !excluded.get(index).copied().unwrap_or_default();
            index += 1;
            keep
        });
    }

    /// Returns whether one advertised optional middleware is enabled.
    #[must_use]
    pub fn enabled(&self, id: &str) -> bool {
        self.enabled.contains(id)
    }

    /// Updates one advertised optional middleware before gateway validation.
    pub fn set_enabled(&mut self, id: impl Into<String>, enabled: bool) {
        let id = id.into();
        if enabled {
            self.enabled.insert(id);
        } else {
            self.enabled.remove(&id);
        }
    }

    /// Returns one advertised middleware setting.
    #[must_use]
    pub fn setting(&self, middleware: &str, setting: &str) -> Option<&FrontendSettingValue> {
        self.settings.get(middleware)?.get(setting)
    }

    /// Sets or clears one advertised middleware setting before gateway validation.
    pub fn set_setting(
        &mut self,
        middleware: impl Into<String>,
        setting: impl Into<String>,
        value: Option<FrontendSettingValue>,
    ) {
        let middleware = middleware.into();
        let setting = setting.into();
        if let Some(value) = value {
            self.settings
                .entry(middleware)
                .or_default()
                .insert(setting, value);
        } else if let Some(settings) = self.settings.get_mut(&middleware) {
            settings.remove(&setting);
            if settings.is_empty() {
                self.settings.remove(&middleware);
            }
        }
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &str> {
        self.enabled.iter().map(String::as_str)
    }
}

/// A capability preview as a client sees it: the header the event carries plus the
/// gateway-reduced page sent beside it. Built with [`RecordedEvent::take_preview`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPreview {
    /// What the preview shows.
    pub kind: mobius::protocol::FrontendPreviewKind,
    /// The previewed item's state, when it has one.
    pub state: Option<mobius::protocol::FrontendListItemState>,
    /// The semantic preview symbol.
    pub symbol: Option<FrontendSymbol>,
    /// Accumulated completed duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Start of the current activity, when still running.
    pub started_at_ms: Option<i64>,
    /// The identifier.
    pub id: Arc<str>,
    /// The title.
    pub title: Arc<str>,
    /// The subtitle.
    pub subtitle: Arc<str>,
    /// The page identifier.
    pub page_id: Arc<str>,
    /// The update.
    pub update: FrontendPreviewUpdate,
    /// The previewed transcript page.
    pub transcript: TranscriptPage,
    /// The next.
    pub next: Option<Op>,
}

/// One timestamped semantic event and its deterministic presentation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedEvent {
    /// The sequence.
    pub sequence: u64,
    /// The recorded at milliseconds.
    pub recorded_at_ms: i64,
    /// The event.
    pub event: Event,
    /// The stream metrics.
    pub stream_metrics: Vec<StreamMetrics>,
    /// The reduced page of a `Preview` event, whose header stays in `event`.
    pub preview: Option<TranscriptPage>,
}

impl RecordedEvent {
    /// Joins a preview event's header with its reduced page, leaving the event's
    /// `next` operation empty. Returns `None` for events without a preview page.
    pub fn take_preview(&mut self) -> Option<RenderedPreview> {
        let mobius::protocol::EventMsg::Frontend(mobius::protocol::FrontendEvent::Preview {
            kind,
            state,
            symbol,
            duration_ms,
            started_at_ms,
            id,
            title,
            subtitle,
            page_id,
            update,
            next,
            ..
        }) = &mut self.event.msg
        else {
            return None;
        };
        Some(RenderedPreview {
            kind: *kind,
            state: *state,
            symbol: symbol.take(),
            duration_ms: *duration_ms,
            started_at_ms: *started_at_ms,
            id: Arc::clone(id),
            title: Arc::clone(title),
            subtitle: Arc::clone(subtitle),
            page_id: Arc::clone(page_id),
            update: *update,
            transcript: self.preview.take()?,
            next: next.take(),
        })
    }
}

impl RenderedPreview {
    /// Splits a preview into the event that carries its header and the page sent beside
    /// it, the inverse of [`RecordedEvent::take_preview`].
    #[must_use]
    pub fn into_parts(self) -> (mobius::protocol::EventMsg, TranscriptPage) {
        (
            mobius::protocol::EventMsg::Frontend(mobius::protocol::FrontendEvent::Preview {
                kind: self.kind,
                state: self.state,
                symbol: self.symbol,
                duration_ms: self.duration_ms,
                started_at_ms: self.started_at_ms,
                id: self.id,
                title: self.title,
                subtitle: self.subtitle,
                page_id: self.page_id,
                update: self.update,
                events: Vec::new(),
                next: self.next,
            }),
            self.transcript,
        )
    }
}

/// Gateway-owned profile and aggregate usage information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSnapshot {
    /// The user name.
    pub user_name: Option<String>,
    /// The daily usage.
    pub daily_usage: Vec<DailyUsage>,
    /// Remote subscription usage, shared by every client for a short freshness window.
    pub provider_usage: Arc<[ProviderUsage]>,
    /// Run totals across every session; empty unless requested.
    pub run_stats: RunStats,
}

/// The parts of a profile a client asks for beyond its identity and token usage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileParts {
    /// Remote subscription quotas, one provider round trip when not fresh.
    pub provider_usage: bool,
    /// Run totals, a scan of every stored session.
    pub run_stats: bool,
}

/// One configured provider's remote subscription usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsage {
    /// The provider.
    pub provider: String,
    /// The limits.
    pub limits: Option<Vec<UsageLimit>>,
    /// The error.
    pub error: Option<String>,
}

/// Usage accrued during one Unix day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyUsage {
    /// The unix day.
    pub unix_day: u64,
    /// The provider.
    pub provider: String,
    /// The usage.
    pub usage: TokenUsage,
}

/// One durable Bot profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotRecord {
    /// Canonical project-free conversation, opened through the ordinary session API.
    pub conversation_session_id: SessionId,
    /// The identifier.
    pub id: Arc<str>,
    /// The handle.
    pub handle: Arc<str>,
    /// The name.
    pub name: Arc<str>,
    /// The description.
    pub description: Arc<str>,
    /// The tint.
    pub tint: ProviderTint,
    /// The face's silhouette.
    pub shape: BotShape,
    /// The harness this Bot runs on, the same as its config's tag.
    pub harness: HarnessKind,
    /// The config.
    pub config: Arc<VersionedAgentConfig>,
    /// What chats with this Bot can do.
    pub capabilities: BotCapabilities,
    /// The routine interaction policy.
    pub routine_interaction_policy: RoutineInteractionPolicy,
    /// The built-in @mobius Bot: never deleted, and where new chats go by default.
    pub built_in: bool,
}

/// What chats composed from one configuration can do, resolved by the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotCapabilities {
    /// Whether messages may carry file attachments.
    pub attachments: bool,
    /// Whether computer control is on.
    pub computer: bool,
    /// Whether and how voice calls start.
    pub voice: VoiceCapability,
    /// What its chats remember.
    pub memory: BotMemory,
}

/// Voice calls for one configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VoiceCapability {
    /// Voice is turned off.
    Off,
    /// Voice is on but its route is not offered.
    Unavailable {
        /// Why no call can start.
        reason: Arc<str>,
    },
    /// Calls start on `route`.
    Ready {
        /// The voice route.
        route: Arc<str>,
        /// Whether audio waits for the provider's session-started event.
        waits_for_session_started: bool,
    },
}

/// Whether unattended routine work can stop for a human execution decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineInteractionPolicy {
    /// Selects the unattended case.
    Unattended,
    /// Selects the may pause for approval case.
    MayPauseForApproval,
}

/// Where an automation executes its saved instruction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutineDestination {
    /// Start a fresh workspace run and retain its transcript.
    #[default]
    Run,
    /// Queue one turn in the Bot's persistent conversation.
    Bot,
    /// Queue one turn in an owned chat.
    Chat {
        /// Root session owned by the Bot.
        session_id: SessionId,
    },
}

/// How a private routine run (`answer_in = run`) may reach the user after succeeding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutineCompletionPolicy {
    /// Require the private run to conclude explicitly as `silent` or `notify_user`;
    /// validated notifications append one Bot-authored message to the owning Bot's
    /// persistent conversation without starting an extra model turn.
    NotifyPersistentChat {
        /// Optional guided recipe identifier bound to this routine (at most one instance per Bot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipe: Option<Arc<str>>,
    },
}

/// One recipient-visible source reference attached to a routine notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineEvidenceRef {
    /// Short human-readable label for the source.
    pub label: Arc<str>,
    /// Source locator such as a URL, message identifier, or reference.
    pub locator: Arc<str>,
}

/// Source-grounded identity and material version of one finding for deduplication across wakes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineFindingRef {
    /// Stable source-grounded finding key.
    pub key: Arc<str>,
    /// Material version token; only a changed version warrants an update notification.
    pub version: Arc<str>,
}

/// Validated typed outcome of a private routine run with conditional completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutineRunOutcome {
    /// The check finished quietly and left user chat undisturbed.
    Silent {
        /// Explanation recorded in private run history.
        reason: Arc<str>,
    },
    /// The check proposed a user-facing notification for the owning Bot's persistent chat.
    NotifyUser {
        /// Concise Bot-authored message selected for the user.
        text: Arc<str>,
        /// Source-grounded finding identity and version.
        finding: RoutineFindingRef,
        /// Recipient-visible source references.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<RoutineEvidenceRef>,
        /// Whether the gateway suppressed delivery before admission.
        #[serde(default)]
        suppressed: bool,
        /// Why the gateway suppressed delivery, when `suppressed` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suppressed_reason: Option<Arc<str>>,
    },
}

/// Durable delivery state of one committed routine notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineNotificationDelivery {
    /// Stable idempotent delivery identifier shared with the recipient session receipt.
    pub delivery_id: Arc<str>,
    /// Target persistent conversation session identifier.
    pub session_id: SessionId,
    /// Whether the notification is pending, delivered, or failed.
    pub status: RoutineDeliveryStatus,
    /// Unix seconds when delivery was queued or last updated.
    pub at: i64,
    /// Committed journal sequence in the recipient session once delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sequence: Option<u64>,
    /// Latest delivery error when `status` is failed or retrying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One Bot-owned routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    /// Latest triggered chat delivery, including its admission outcome.
    pub last_delivery: Option<RoutineDelivery>,
    /// Destination selected by the creator.
    pub answer_in: RoutineDestination,
    /// The identifier.
    pub id: Arc<str>,
    /// The bot identifier.
    pub bot_id: Arc<str>,
    /// The workspace.
    pub workspace: PathBuf,
    /// The instructions.
    pub instructions: String,
    /// User-authored event and timer bindings.
    pub bindings: Vec<RoutineBinding>,
    /// Optional conditional completion policy for private routine runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_policy: Option<RoutineCompletionPolicy>,
    /// The enabled.
    pub enabled: bool,
    /// The finished.
    pub finished: bool,
    /// The next run at.
    pub next_run_at: Option<i64>,
}

/// Receipt for one delivery into a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineDelivery {
    /// Unix seconds when the triggering event was recorded.
    pub at: i64,
    /// Whether the destination admitted the delivery.
    pub status: RoutineDeliveryStatus,
    /// Latest admission error when present.
    pub error: Option<String>,
}

/// Admission state of a triggered report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineDeliveryStatus {
    /// Awaiting initial admission or a retry.
    Pending,
    /// Message accepted by the target session.
    Delivered,
    /// Delivery ended before admission.
    Failed,
}

/// A user-selected scheduling rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineSchedule {
    /// The kind.
    pub kind: RoutineScheduleKind,
    /// The at.
    pub at: Option<i64>,
    /// The every seconds.
    pub every_seconds: Option<u64>,
    /// The expression.
    pub expression: Option<String>,
    /// The time zone.
    pub time_zone: Option<String>,
}

impl RoutineSchedule {
    fn new(kind: RoutineScheduleKind) -> Self {
        Self {
            kind,
            at: None,
            every_seconds: None,
            expression: None,
            time_zone: None,
        }
    }

    /// Schedules a single run at the supplied Unix timestamp.
    #[must_use]
    pub fn once(at: i64) -> Self {
        Self {
            at: Some(at),
            ..Self::new(RoutineScheduleKind::Once)
        }
    }

    /// Schedules recurring runs separated by the supplied number of seconds.
    #[must_use]
    pub fn interval(every_seconds: u64) -> Self {
        Self {
            every_seconds: Some(every_seconds),
            ..Self::new(RoutineScheduleKind::Interval)
        }
    }

    /// Schedules recurring runs using the supplied cron expression and time zone.
    #[must_use]
    pub fn cron(expression: impl Into<String>, time_zone: impl Into<String>) -> Self {
        Self {
            expression: Some(expression.into()),
            time_zone: Some(time_zone.into()),
            ..Self::new(RoutineScheduleKind::Cron)
        }
    }
}

/// The supported scheduling rule families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineScheduleKind {
    /// Selects the once case.
    Once,
    /// Selects the interval case.
    Interval,
    /// Selects the cron case.
    Cron,
}

/// A read-only page of a Bot routine transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineRunPreview {
    /// The routine.
    pub routine: Routine,
    /// The run.
    pub run: RoutineRun,
    /// The run's transcript page.
    pub page: TranscriptPage,
    /// The cursor of the next older page.
    pub next: Option<HistoryCursor>,
}

/// How many Bots a model switch looked at and changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotModelSwitch {
    /// The Bots looked at.
    pub bots: usize,
    /// The Bots saved with the new model.
    pub bots_changed: usize,
    /// Whether the Bot defaults changed.
    pub defaults_changed: bool,
}

/// A routine or run as a committed change left it, broadcast to every client in place
/// of a catalog refetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RoutineChange {
    /// A routine was created or changed.
    Saved {
        /// The routine now.
        routine: Routine,
    },
    /// A routine and its runs were removed.
    Deleted {
        /// The removed routine.
        routine_id: Arc<str>,
    },
    /// A run started, finished or was skipped.
    Ran {
        /// The routine now.
        routine: Routine,
        /// The run now.
        run: RoutineRun,
    },
    /// A finished run was removed.
    RunDeleted {
        /// The removed run.
        run_id: Arc<str>,
    },
}

/// One completed or active invocation of a Bot routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineRun {
    /// The identifier.
    pub id: Arc<str>,
    /// The routine identifier.
    pub routine_id: Arc<str>,
    /// The bot identifier.
    pub bot_id: Arc<str>,
    /// The started at.
    pub started_at: i64,
    /// The finished at.
    pub finished_at: Option<i64>,
    /// The status.
    pub status: RoutineRunStatus,
    /// The session identifier.
    pub session_id: Option<SessionId>,
    /// The message.
    pub message: Option<Arc<str>>,
    /// Why a model provider call failed the run, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<mobius::FailureClass>,
    /// Validated typed outcome when this run used conditional completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Box<RoutineRunOutcome>>,
    /// Delivery state of the notification queued by this run, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Box<RoutineNotificationDelivery>>,
}

/// Durable state of one routine invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineRunStatus {
    /// Selects the running case.
    Running,
    /// Selects the succeeded case.
    Succeeded,
    /// Selects the failed case.
    Failed,
    /// Selects the skipped case.
    Skipped,
    /// The user stopped the invocation.
    Cancelled,
}

/// Editable routine content and its user-authorized bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineDefinition {
    /// Destination selected by the creator.
    pub answer_in: RoutineDestination,
    /// Explicit execution workspace.
    pub workspace: PathBuf,
    /// Saved task instructions.
    pub instructions: String,
    /// Event and timer triggers with exact actions.
    pub bindings: Vec<RoutineBinding>,
    /// Optional conditional completion policy for private routine runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_policy: Option<RoutineCompletionPolicy>,
}

/// One user-authored trigger on its containing routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookBinding<A> {
    /// Stable binding identity within the routine.
    pub id: Arc<str>,
    /// Exact event or timer trigger.
    pub on: HookSelector,
    /// Action on this routine.
    pub action: A,
}

/// A trigger whose action addresses its containing routine.
pub type RoutineBinding = HookBinding<RoutineAction>;

/// Typed actions shared by reporting and control subscriptions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BotAction {
    /// Deliver the event and the saved reporting mandate to one conversation.
    Report {
        /// User-authored mandate.
        instruction: String,
        /// Owned session that receives the report; the Bot conversation when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        /// Delivery when the conversation is mid-turn; queued for the next turn when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<mobius::protocol::ActiveMessageDelivery>,
    },
    /// Invoke the ordinary routine command handler.
    Routine {
        /// Addressed command.
        command: RoutineCommand,
    },
    /// Submit an ordinary message or interrupt to an owned session.
    Session {
        /// Owned destination.
        session_id: SessionId,
        /// Existing core operation.
        op: Box<mobius::protocol::Op>,
    },
}

/// Finite commands shared by UI, tools, timers and event bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutineAction {
    /// Start one invocation.
    Start,
    /// Stop only the identified invocation.
    Stop {
        /// Invocation identity.
        run_id: Arc<str>,
    },
    /// Disable future starts without stopping an active run.
    Pause,
    /// Enable future starts from the current time.
    Resume,
    /// Delete this routine through the ordinary cleanup path.
    Delete,
    /// Replace the editable definition.
    Update {
        /// Validated replacement.
        definition: RoutineDefinition,
    },
}

/// A command addressed to one routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineCommand {
    /// Target routine identity.
    pub routine_id: Arc<str>,
    /// Typed action.
    pub action: RoutineAction,
}

/// Gateway-established origin of a committed hook event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookSource {
    /// A Bot command.
    Bot {
        /// Owner identity.
        bot_id: Arc<str>,
    },
    /// An owned routine.
    Routine {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// An owned session.
    Session {
        /// Session identity.
        session_id: SessionId,
    },
    /// A timer on an owned routine.
    Schedule {
        /// Routine identity.
        routine_id: Arc<str>,
        /// Binding identity.
        binding_id: Arc<str>,
    },
    /// A gateway lifecycle operation.
    Gateway,
    /// An authenticated client.
    Client {
        /// Paired client identity.
        client_id: String,
    },
}

/// Exact trigger shared by routine bindings and reporting consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookSelector {
    /// The existing schedule model, owned by this binding.
    Schedule {
        /// Timer rule.
        schedule: RoutineSchedule,
        /// Optional cutoff.
        ends_at: Option<i64>,
    },
    /// An exact source and typed boundary, with applicable outcome filters.
    Event {
        /// Source identity.
        source: HookSource,
        /// Boundary.
        kind: HookKind,
        /// Optional terminal routine outcome.
        routine_outcome: Option<RoutineRunStatus>,
        /// Optional terminal session outcome.
        session_outcome: Option<mobius::backend::checkpoint::ExecutionOutcome>,
        /// Optional custom event name.
        custom_name: Option<String>,
    },
}

/// Finite lifecycle boundaries; source payloads cannot introduce commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    /// Routine registered.
    RoutineCreated,
    /// Routine definition replaced.
    RoutineUpdated,
    /// Routine disabled.
    RoutinePaused,
    /// Routine enabled.
    RoutineResumed,
    /// Routine removed.
    RoutineDeleted,
    /// Invocation reserved.
    RunStarted,
    /// Invocation completed, failed or was cancelled.
    RunFinished,
    /// Invocation skipped before starting.
    RunSkipped,
    /// A binding's timer became due.
    ScheduleDue,
    /// Session created.
    SessionCreated,
    /// A turn began.
    SessionTurnStarted,
    /// A turn reached a durable outcome.
    SessionTurnFinished,
    /// A turn awaits a human decision.
    SessionApproval,
    /// A capability requests a new user decision.
    SessionAttention,
    /// Session deleted.
    SessionDeleted,
    /// Session owner changed.
    SessionOwnerChanged,
    /// Client authenticated.
    ClientConnected,
    /// Client disconnected.
    ClientDisconnected,
    /// A Bot emitted a named event.
    CustomReceived,
}

/// One durable gateway event used by all hook consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEvent {
    /// Stable event identity.
    pub id: Arc<str>,
    /// Authenticated or internally established source.
    pub source: HookSource,
    /// Immediate causing event, if any.
    pub cause_id: Option<Arc<str>>,
    /// Bounded prior event chain used to prevent feedback.
    pub ancestry: Vec<Arc<str>>,
    /// Owning Bot.
    pub bot_id: Arc<str>,
    /// Unix timestamp in seconds.
    pub occurred_at: i64,
    /// Small typed lifecycle fact.
    pub data: HookData,
}

/// Typed event facts, without executable source-provided instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookData {
    /// Routine registered.
    RoutineCreated {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// Routine definition changed.
    RoutineUpdated {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// Routine disabled.
    RoutinePaused {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// Routine enabled.
    RoutineResumed {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// Routine removed.
    RoutineDeleted {
        /// Routine identity.
        routine_id: Arc<str>,
    },
    /// Invocation reserved.
    RunStarted {
        /// Routine identity.
        routine_id: Arc<str>,
        /// Invocation identity.
        run_id: Arc<str>,
        /// Execution transcript.
        session_id: Option<SessionId>,
    },
    /// Invocation completed, failed or was cancelled.
    RunFinished {
        /// Routine identity.
        routine_id: Arc<str>,
        /// Invocation identity.
        run_id: Arc<str>,
        /// Terminal outcome.
        status: RoutineRunStatus,
        /// Execution transcript.
        session_id: Option<SessionId>,
        /// Failure or cancellation reason.
        reason: Option<Arc<str>>,
    },
    /// An overlapping or unavailable invocation was skipped.
    RunSkipped {
        /// Routine identity.
        routine_id: Arc<str>,
        /// Skipped invocation identity.
        run_id: Arc<str>,
        /// Saved reason.
        reason: String,
    },
    /// A binding's timer became due.
    ScheduleDue {
        /// Binding identity.
        binding_id: Arc<str>,
    },
    /// A session was created.
    SessionCreated {
        /// Session identity.
        session_id: SessionId,
    },
    /// A session turn began.
    SessionTurnStarted {
        /// Session identity.
        session_id: SessionId,
        /// Turn identity.
        turn_id: Arc<str>,
    },
    /// A session turn reached its committed outcome.
    SessionTurnFinished {
        /// Session identity.
        session_id: SessionId,
        /// Turn identity.
        turn_id: Arc<str>,
        /// Core execution outcome.
        outcome: mobius::backend::checkpoint::ExecutionOutcome,
    },
    /// A session awaits an execution decision.
    SessionApproval {
        /// Session identity.
        session_id: SessionId,
        /// Turn identity.
        turn_id: Arc<str>,
        /// Approval identity.
        request_id: Arc<str>,
    },
    /// A capability requests a user decision.
    SessionAttention {
        /// Session identity.
        session_id: SessionId,
        /// Owning capability.
        capability: Arc<str>,
        /// Stable item identity.
        item_id: Arc<str>,
        /// Bounded user-facing question or decision.
        text: String,
    },
    /// Session removed.
    SessionDeleted {
        /// Session identity.
        session_id: SessionId,
    },
    /// Session transferred to another Bot.
    SessionOwnerChanged {
        /// Session identity.
        session_id: SessionId,
        /// Previous Bot identity.
        previous_bot_id: Arc<str>,
    },
    /// Paired client authenticated.
    ClientConnected {
        /// Paired client identity.
        client_id: String,
    },
    /// Paired client disconnected.
    ClientDisconnected {
        /// Paired client identity.
        client_id: String,
    },
    /// A Bot emitted a named JSON event.
    CustomReceived {
        /// User-selected event name.
        name: String,
        /// Bounded untrusted JSON evidence.
        data: serde_json::Value,
    },
}

impl HookData {
    /// The selector boundary for this fact.
    #[must_use]
    pub fn kind(&self) -> HookKind {
        match self {
            Self::RoutineCreated { .. } => HookKind::RoutineCreated,
            Self::RoutineUpdated { .. } => HookKind::RoutineUpdated,
            Self::RoutinePaused { .. } => HookKind::RoutinePaused,
            Self::RoutineResumed { .. } => HookKind::RoutineResumed,
            Self::RoutineDeleted { .. } => HookKind::RoutineDeleted,
            Self::RunStarted { .. } => HookKind::RunStarted,
            Self::RunFinished { .. } => HookKind::RunFinished,
            Self::RunSkipped { .. } => HookKind::RunSkipped,
            Self::ScheduleDue { .. } => HookKind::ScheduleDue,
            Self::SessionCreated { .. } => HookKind::SessionCreated,
            Self::SessionTurnStarted { .. } => HookKind::SessionTurnStarted,
            Self::SessionTurnFinished { .. } => HookKind::SessionTurnFinished,
            Self::SessionApproval { .. } => HookKind::SessionApproval,
            Self::SessionAttention { .. } => HookKind::SessionAttention,
            Self::SessionDeleted { .. } => HookKind::SessionDeleted,
            Self::SessionOwnerChanged { .. } => HookKind::SessionOwnerChanged,
            Self::ClientConnected { .. } => HookKind::ClientConnected,
            Self::ClientDisconnected { .. } => HookKind::ClientDisconnected,
            Self::CustomReceived { .. } => HookKind::CustomReceived,
        }
    }
}

/// User-authored reporting consumer of the same typed hook stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotSubscription {
    /// Owning Bot.
    pub bot_id: Arc<str>,
    /// Exact trigger and its saved action.
    pub binding: HookBinding<BotAction>,
    /// Whether future matching facts should report.
    pub enabled: bool,
}
