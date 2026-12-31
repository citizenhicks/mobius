//! Frontend-neutral contribution and presentation records.

use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use super::EventMsg;
use super::ModelStepOutcome;
use super::Op;
use super::SessionFileReference;
use super::WebSearchAction;

/// Formats a signed or unsigned count with comma-separated groups of three digits.
///
/// ```
/// assert_eq!(mobius::protocol::grouped_count(-100_000), "-100,000");
/// ```
#[must_use]
pub fn grouped_count(value: impl Into<i128>) -> String {
    let value = value.into();
    let mut digits = value.to_string();
    let sign = usize::from(value.is_negative());
    let mut end = digits.len();
    while end - sign > 3 {
        end -= 3;
        digits.insert(end, ',');
    }
    digits
}

/// Finds the first visible reasoning heading, bounded to 160 Unicode scalar values, so a
/// live reasoning line stays anchored on its opening title until streaming finishes.
/// Clients normalize inline emphasis according to how they render streamed Markdown.
pub fn latest_reasoning_summary(
    text: &str,
    plain: impl Fn(&str) -> Option<std::borrow::Cow<'_, str>>,
) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with("<!--") {
            return None;
        }
        let title = plain(line.trim_start_matches('#').trim())?;
        (!title.is_empty()).then(|| title.chars().take(160).collect())
    })
}

/// A frontend command declared by a capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendCommand {
    /// The name.
    pub name: Arc<str>,
    /// The arguments.
    pub arguments: Arc<str>,
    /// The description.
    pub description: Arc<str>,
    /// Whether the frontend must wait for the current turn to finish before submitting this command.
    pub requires_idle: bool,
}

impl FrontendCommand {
    pub(crate) fn new(name: &str, arguments: &str, description: &str, requires_idle: bool) -> Self {
        Self {
            name: name.into(),
            arguments: arguments.into(),
            description: description.into(),
            requires_idle,
        }
    }
}

/// UI metadata exported by one capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendContribution {
    /// The capability.
    pub capability: Arc<str>,
    /// Optional capability-owned item count for generic summaries.
    pub count: Option<usize>,
    /// Capability-owned noun for `count`, so frontends can label it without knowing the
    /// capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_label: Option<FrontendCountLabel>,
    /// The commands.
    pub commands: Vec<FrontendCommand>,
    /// The widgets.
    pub widgets: Vec<Arc<FrontendWidget>>,
    /// The references.
    pub references: Vec<FrontendReference>,
}

/// Singular and plural nouns for a capability-owned count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendCountLabel {
    /// The noun used for exactly one item.
    pub one: String,
    /// The noun used for any other count.
    pub other: String,
}

/// One middleware entry and its frontend-neutral configuration controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiddlewareFeature {
    /// The identifier.
    pub id: String,
    /// The label.
    pub label: String,
    /// The description.
    pub description: String,
    /// The required.
    pub required: bool,
    /// What the capability's glyph stands for; a frontend shows its generic glyph without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<FrontendSymbol>,
    /// The settings.
    pub settings: Vec<FrontendSetting>,
    /// Advisory settings this middleware needs to work; frontends display them and do not
    /// block saving.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<FrontendSettingRequirement>,
}

/// One setting value another middleware needs before it can work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSettingRequirement {
    /// The middleware that owns the setting.
    pub middleware: String,
    /// The setting identifier.
    pub setting: String,
    /// The required value.
    pub value: Arc<str>,
    /// Why the value is required.
    pub reason: String,
}

/// One schema-advertised setting rendered by a thin frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSetting {
    /// The identifier.
    pub id: String,
    /// The label.
    pub label: String,
    /// The description.
    pub description: String,
    /// Whether thin frontends should expose this setting beside the message composer.
    pub composer: bool,
    #[serde(flatten)]
    /// The kind.
    pub kind: FrontendSettingKind,
}

/// Generic control metadata for a schema-advertised setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FrontendSettingKind {
    /// Selects the integer case.
    Integer {
        /// The min.
        min: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The max.
        max: Option<i64>,
        /// The step.
        step: i64,
    },
    /// Selects the select case.
    Select {
        /// The options.
        options: Vec<FrontendSettingOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The unset label.
        unset_label: Option<String>,
    },
    /// Free text, such as a question a model is asked.
    Text {
        /// The longest accepted value.
        max_bytes: usize,
    },
}

/// One exact value in a schema-advertised select control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSettingOption {
    /// The value.
    pub value: Arc<str>,
    /// The label.
    pub label: Arc<str>,
    /// The description.
    pub description: Arc<str>,
    /// The symbol.
    pub symbol: Option<FrontendSymbol>,
    /// The tone.
    pub tone: FrontendTone,
    /// Optional capabilities excluded while this choice is active.
    pub disables: Arc<[String]>,
}

/// Scalar value accepted by the generic setting controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FrontendSettingValue {
    /// Selects the integer case.
    Integer(i64),
    /// Selects the string case.
    String(String),
}

/// One chat reference supplied by a capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendReference {
    /// The trigger.
    pub trigger: char,
    /// The value.
    pub value: Arc<str>,
    /// The description.
    pub description: Arc<str>,
}

/// One capability-rendered view mounted into a standard frontend slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendWidget {
    /// The identifier.
    pub id: Arc<str>,
    /// The slot.
    pub slot: FrontendSlot,
    /// The text.
    pub text: String,
    /// The tone.
    pub tone: FrontendTone,
    /// The symbol.
    pub symbol: Option<FrontendSymbol>,
    /// The icon only.
    pub icon_only: bool,
    /// The progress.
    pub progress: Option<FrontendProgress>,
    /// The content.
    pub content: Option<FrontendWidgetContent>,
    /// Optional operation invoked when a frontend activates this widget.
    pub action: Option<Op>,
    /// Optional item count summarized by `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    /// The priority.
    #[serde(default)]
    pub priority: FrontendPriority,
}

/// How prominently a frontend shows a widget.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendPriority {
    /// Selects the primary case.
    #[default]
    Primary,
    /// Secondary widgets show like primary ones; only compact layouts may hide them.
    Secondary,
}

impl FrontendWidget {
    /// Counted icon-only widgets keep their details available when their last live item ends.
    pub fn shows_slot_indicator(&self) -> bool {
        !(self.icon_only && self.count == Some(0))
    }

    /// A neutral, primary text widget with no symbol, progress, content, action, or count.
    pub fn new(id: impl Into<Arc<str>>, slot: FrontendSlot, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            slot,
            text: text.into(),
            tone: FrontendTone::Neutral,
            symbol: None,
            icon_only: false,
            progress: None,
            content: None,
            action: None,
            count: None,
            priority: FrontendPriority::Primary,
        }
    }

    /// Pending decisions contributed by an attention widget.
    pub fn pending_attention_items(&self) -> impl Iterator<Item = &FrontendActionListItem> {
        let items = match (&self.slot, &self.content) {
            (FrontendSlot::Attention, Some(FrontendWidgetContent::ActionList { items, .. })) => {
                items.as_slice()
            }
            _ => &[],
        };
        items
            .iter()
            .filter(|item| item.state == FrontendListItemState::Pending)
    }
}

/// Determinate progress rendered by a frontend widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendProgress {
    /// The completed.
    pub completed: usize,
    /// The total.
    pub total: usize,
}

/// Capability-owned content shown when a frontend widget is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrontendWidgetContent {
    /// Selects the action list case.
    ActionList {
        /// The title.
        title: String,
        /// The items.
        items: Vec<FrontendActionListItem>,
        /// Actions on the whole list, such as adding an item.
        actions: Vec<FrontendAction>,
    },
}

/// Stable locations a thin frontend shell makes available to capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendSlot {
    /// Selects the header case.
    Header,
    /// Selects the composer header case.
    ComposerHeader,
    /// Selects the composer footer case.
    ComposerFooter,
    /// Selects the message actions case.
    MessageActions,
    /// A transient capability-owned item after the live transcript.
    TranscriptTail,
    /// A capability destination mounted by the frontend shell.
    Navigation,
    /// A capability action mounted in the current chat's menu.
    ChatMenu,
    /// Pending decisions contributed by capabilities.
    Attention,
}

/// Blocks whose ID starts with this are delivered live and never kept in session history.
pub(crate) const TRANSIENT_BLOCK_ID_PREFIX: &str = "transient:";

/// Capability-rendered transcript content with frontend-neutral formatting and tone.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendBlock {
    /// The identifier.
    pub id: Option<String>,
    /// Blocks sharing a group belong together, such as a turn's activity or every row
    /// about one background command (its command ID), so a frontend can join them without
    /// knowing which tool rendered them. A `None` update keeps the previous group.
    pub group: Option<String>,
    /// The update.
    pub update: FrontendBlockUpdate,
    /// The state.
    pub state: FrontendBlockState,
    /// The role.
    pub role: FrontendBlockRole,
    /// Compact, standalone row label. Frontends must not derive this from `text`.
    pub title: String,
    /// Expandable body or artifact content.
    pub text: String,
    /// The symbol.
    pub symbol: Option<FrontendSymbol>,
    /// Inline resource links displayed beside the compact row label.
    /// Append updates retain previous links and add these; Replace updates set the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<FrontendLink>,
    /// Downloadable files owned by the session rendering this block.
    pub files: Vec<SessionFileReference>,
    /// Ordered observations rendered after the block summary.
    pub content: super::ToolContent,
    /// The format.
    pub format: FrontendBlockFormat,
    /// The tone.
    pub tone: FrontendTone,
    /// Native interface document, headed by `title`, rendered when `format` is `Ui`.
    /// Append updates retain previous blocks and add these; an empty Append title keeps the
    /// previous title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui: Vec<super::UiBlock>,
}

/// A capability-owned link to a file or web resource, independent of body formatting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendLink {
    /// Compact visible text, such as a file name.
    pub label: String,
    /// URI reference: relative file URI, absolute `file:` URI, or HTTP(S) URL.
    pub href: String,
}

/// A block together with its explicit semantic owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedBlock {
    /// The capability.
    pub capability: String,
    /// The block.
    pub block: FrontendBlock,
}

/// How a block changes the matching capability-scoped ID.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendBlockUpdate {
    /// Selects the replace case.
    #[default]
    Replace,
    /// Append a block, separating nonempty text with a newline unless a boundary already has one.
    Append,
}

impl FrontendBlockUpdate {
    /// Applies a rendered text block without removing meaningful whitespace.
    pub fn apply(self, current: &mut String, text: &str) {
        if self == Self::Replace {
            current.clear();
        } else if !current.is_empty()
            && !text.is_empty()
            && !current.ends_with('\n')
            && !text.starts_with('\n')
        {
            current.push('\n');
        }
        current.push_str(text);
    }
}

/// Lifecycle state of one rendered transcript block.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendBlockState {
    /// Selects the pending case.
    Pending,
    /// Selects the complete case.
    #[default]
    Complete,
}

/// Semantic category used for grouping, summaries, filtering, and icons.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendBlockRole {
    /// Selects the activity case.
    #[default]
    Activity,
    /// Selects the tool case.
    Tool,
    /// Selects the web search case.
    WebSearch,
    /// Selects the artifact case.
    Artifact,
    /// Selects the approval case.
    Approval,
    /// Selects the notice case.
    Notice,
}

/// Frontend-neutral structure carried by a transcript block.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendBlockFormat {
    /// Selects the plain text case.
    #[default]
    PlainText,
    /// Displays Markdown in the block’s details.
    Markdown,
    /// Selects the unified diff case.
    UnifiedDiff,
    /// Displays a generated image or its pending placeholder.
    Image,
    /// Displays the block's native interface document.
    Ui,
}

/// One selectable action supplied by a capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendPickerOption {
    /// The label.
    pub label: String,
    /// The description.
    pub description: String,
    /// The detail.
    pub detail: String,
    /// The symbol.
    pub symbol: Option<FrontendSymbol>,
    /// The op.
    pub op: Op,
}

/// One compact status row with optional trailing actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendActionListItem {
    /// The identifier.
    pub id: Arc<str>,
    /// The text.
    pub text: String,
    /// The result of a decision, separate from the original prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The state.
    pub state: FrontendListItemState,
    /// The actions.
    pub actions: Vec<FrontendAction>,
}

/// Semantic state for one compact list row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendListItemState {
    /// Selects the plain case.
    Plain,
    /// Selects the pending case.
    Pending,
    /// Selects the in progress case.
    InProgress,
    /// Selects the completed case.
    Completed,
    /// Selects the failed case.
    Failed,
    /// Selects the interrupted case.
    Interrupted,
}

/// One labeled, icon-forward action attached to a list item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendAction {
    /// The identifier.
    pub id: String,
    /// The label.
    pub label: String,
    /// The symbol.
    pub symbol: FrontendSymbol,
    /// The tone.
    pub tone: FrontendTone,
    /// The op.
    pub op: Op,
    /// Submit the label as capability input instead of storing a duplicate in the operation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input_from_label: bool,
    /// Optional capability-owned copy for editing input before submitting the action.
    pub editor: Option<FrontendEditor>,
}

impl FrontendAction {
    /// Resolves label-backed input, moving the label into the submitted operation.
    pub fn into_operation(self) -> Op {
        Self::resolve_operation(self.op, self.input_from_label.then_some(self.label))
    }

    /// Builds a submission while the widget retains its action and editor.
    #[must_use]
    pub fn operation(&self) -> Op {
        let op = self.op.clone(); // rules-allow: the retained action and the submitted operation have independent owners
        Self::resolve_operation(op, self.input_from_label.then_some(self.label.as_str()))
    }

    fn resolve_operation(mut op: Op, label: Option<impl Into<String>>) -> Op {
        if let (Op::CapabilityCommand { input, .. }, Some(label)) = (&mut op, label) {
            *input = Some(label.into());
        }
        op
    }
}

/// Labels for a frontend-native single-text-input editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendEditor {
    /// The title.
    pub title: String,
    /// The label.
    pub label: String,
    /// The description.
    pub description: String,
    /// The submit label.
    pub submit_label: String,
}

/// One timestamped semantic event shown inside a capability preview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrontendPreviewEvent {
    /// The previewed chat's journal sequence, which orders and identifies its transcript
    /// entries across preview pages.
    pub sequence: u64,
    /// Canonical message identity retained from the recorded event.
    pub submission_id: Option<Arc<str>>,
    /// The recorded at milliseconds.
    pub recorded_at_ms: i64,
    /// The event.
    pub event: EventMsg,
}

/// Generic capability UI updates understood by every frontend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "frontend_type", rename_all = "snake_case")]
pub enum FrontendEvent {
    /// Selects the render case.
    Render {
        /// The capability.
        capability: String,
        /// The block.
        block: FrontendBlock,
    },
    /// Selects the widget case.
    Widget {
        /// The capability.
        capability: Arc<str>,
        /// The item.
        item: Arc<FrontendWidget>,
    },
    /// Selects the remove widget case.
    RemoveWidget {
        /// The capability.
        capability: Arc<str>,
        /// The identifier.
        id: String,
    },
    /// Selects the picker case.
    Picker {
        /// The title.
        title: String,
        /// The options.
        options: Vec<FrontendPickerOption>,
    },
    /// Selects the preview case.
    Preview {
        /// What the preview shows.
        kind: FrontendPreviewKind,
        /// The previewed item's state, when it has one.
        #[serde(default)]
        state: Option<FrontendListItemState>,
        /// The semantic preview symbol.
        symbol: Option<FrontendSymbol>,
        /// Accumulated duration of completed activity, in milliseconds.
        duration_ms: Option<u64>,
        /// Start of the current activity, when still running.
        started_at_ms: Option<i64>,
        /// The identifier.
        id: Arc<str>,
        /// The title.
        title: Arc<str>,
        /// The subtitle.
        subtitle: Arc<str>,
        /// The page identifier.
        page_id: Arc<str>,
        /// The update.
        update: FrontendPreviewUpdate,
        /// The events.
        events: Vec<FrontendPreviewEvent>,
        /// The next.
        next: Option<Op>,
    },
    /// Asks the frontend to open a session the capability just created.
    OpenSession {
        /// The session identifier.
        session_id: crate::SessionId,
    },
}

/// What a capability preview shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendPreviewKind {
    /// A subagent's conversation.
    Agent,
    /// A voice call's transcript.
    Call,
}

/// How one preview page changes the matching frontend preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendPreviewUpdate {
    /// Selects the replace case.
    Replace,
    /// Selects the prepend case.
    Prepend,
}

/// A presentation hint rather than a terminal-specific color.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendTone {
    /// Selects the neutral case.
    #[default]
    Neutral,
    /// Selects the success case.
    Success,
    /// Selects the warning case.
    Warning,
    /// Selects the error case.
    Error,
}

impl EventMsg {
    /// Renders framework-owned semantic events without frontend prose parsing.
    #[must_use]
    pub fn presentation(&self) -> Option<RenderedBlock> {
        let mut capability = "agent";
        let block = match self {
            Self::Error(error) => {
                // Typed provider and retryable errors stay structured notices rather than plain blocks.
                if error.failure.is_some() || error.reply_retry.is_some() {
                    return None;
                }
                FrontendBlock {
                    role: FrontendBlockRole::Notice,
                    title: "Error".into(),
                    text: error.message.to_string(),
                    tone: FrontendTone::Error,
                    ..Default::default()
                }
            }
            Self::Warning(warning) => FrontendBlock {
                role: FrontendBlockRole::Notice,
                title: "Warning".into(),
                text: warning.message.to_string(),
                tone: FrontendTone::Warning,
                ..Default::default()
            },
            Self::TurnAborted(turn) => FrontendBlock {
                group: Some(turn.turn_id.to_string()),
                role: FrontendBlockRole::Notice,
                title: "Turn aborted".into(),
                text: turn.reason.to_string(),
                tone: FrontendTone::Warning,
                ..Default::default()
            },
            Self::ModelStepCompleted(step) if step.outcome == ModelStepOutcome::Retrying => {
                FrontendBlock {
                    id: Some(format!("{}/retry", step.model_step_id)),
                    group: Some(step.turn_id.to_string()),
                    role: FrontendBlockRole::Notice,
                    title: "Reconnecting…".into(),
                    tone: FrontendTone::Warning,
                    ..Default::default()
                }
            }
            Self::WebSearchBegin(search) => {
                capability = "web_search";
                FrontendBlock {
                    id: Some(
                        super::scoped_call_id(&search.model_step_id, &search.call_id).to_string(),
                    ),
                    group: Some(search.turn_id.to_string()),
                    state: FrontendBlockState::Pending,
                    role: FrontendBlockRole::WebSearch,
                    title: "Searching the web".into(),
                    symbol: Some(FrontendSymbol::Search),
                    ..Default::default()
                }
            }
            Self::WebSearchEnd(search) => {
                capability = "web_search";
                let (title, text, tone) = match &search.action {
                    WebSearchAction::Search { queries } => (
                        "Searched the web",
                        queries.join("\n"),
                        FrontendTone::Success,
                    ),
                    WebSearchAction::OpenPage { url } => (
                        "Opened a web page",
                        url.clone().unwrap_or_default(), // rules-allow: presentation returns an owned block from a borrowed event
                        FrontendTone::Success,
                    ),
                    WebSearchAction::FindInPage { url, pattern } => {
                        let text = match (url, pattern) {
                            (Some(url), Some(pattern)) => format!("{pattern}\n{url}"),
                            (Some(url), None) => url.clone(), // rules-allow: presentation returns an owned block from a borrowed event
                            (None, Some(pattern)) => pattern.clone(), // rules-allow: presentation returns an owned block from a borrowed event
                            (None, None) => String::new(),
                        };
                        ("Searched a web page", text, FrontendTone::Success)
                    }
                    WebSearchAction::Interrupted => (
                        "Web search interrupted",
                        String::new(),
                        FrontendTone::Warning,
                    ),
                    WebSearchAction::Other => {
                        ("Web search complete", String::new(), FrontendTone::Success)
                    }
                };
                FrontendBlock {
                    id: Some(
                        super::scoped_call_id(&search.model_step_id, &search.call_id).to_string(),
                    ),
                    group: Some(search.turn_id.to_string()),
                    role: FrontendBlockRole::WebSearch,
                    title: title.into(),
                    text,
                    symbol: Some(FrontendSymbol::Search),
                    tone,
                    ..Default::default()
                }
            }
            Self::Frontend(FrontendEvent::Render { capability, block }) => {
                return Some(RenderedBlock {
                    capability: capability.clone(), // rules-allow: presentation returns an owned block from a borrowed event
                    block: block.clone(), // rules-allow: presentation returns an owned block from a borrowed event
                });
            }
            Self::MessageDelta(_)
            | Self::SubmissionRejected(_)
            | Self::SessionConfigured(_)
            | Self::TurnStarted(_)
            | Self::TurnComplete(_)
            | Self::HookEmitted(_)
            | Self::Message(_)
            | Self::AssistantMessage(_)
            | Self::AssistantContentDelta(_)
            | Self::ModelStepStarted(_)
            | Self::ModelStepCompleted(_)
            | Self::SessionHistory(_)
            | Self::ModelChanged(_)
            | Self::SessionResumeRequested(_)
            | Self::ToolCallBegin(_)
            | Self::ToolCallEnd(_)
            | Self::ToolLoad(_)
            | Self::ExecApprovalRequest(_)
            | Self::ExecApprovalDecided(_)
            | Self::TokenCount(_)
            | Self::ContextCompacted
            | Self::Frontend(_) => return None,
        };
        Some(RenderedBlock {
            capability: capability.into(),
            block,
        })
    }
}

/// A presentation hint rather than a name from any one icon set, the same way
/// [`FrontendTone`] names a role instead of a color.
///
/// A gateway does not know whether the frontend draws SF Symbols, terminal glyphs, or
/// SVGs, so it names what a glyph stands for and each frontend supplies its own artwork.
/// [`Self::Custom`] carries anything outside this list so a plugin can still ship a glyph
/// this enum has never heard of. It is explicitly best-effort: a frontend that cannot
/// resolve the name falls back to a placeholder. Provider manifests use it for their own
/// brand tokens so adding a provider does not expand this semantic enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontendSymbol {
    /// Selects the agent case.
    Agent,
    /// Selects the brain case.
    Brain,
    /// Selects the branch case.
    Branch,
    /// Selects the chat case.
    Chat,
    /// Selects the delete case.
    Delete,
    /// Selects the edit case.
    Edit,
    /// Selects the progress case.
    Progress,
    /// Selects the promote case.
    Promote,
    /// Selects the route case.
    Route,
    /// Selects the search case.
    Search,
    /// Selects the shield case.
    Shield,
    /// Selects the shield alert case.
    ShieldAlert,
    /// Selects the shield check case.
    ShieldCheck,
    /// Selects the shield off case.
    ShieldOff,
    /// Selects the sparkle case.
    Sparkle,
    /// Selects the storage case.
    Storage,
    /// Selects the task case.
    Task,
    /// Selects the voice case.
    Voice,
    /// Selects the steer case.
    Steer,
    /// Selects the queue case.
    Queue,
    /// Selects the question case.
    Question,
    /// Selects the plus case.
    Plus,
    /// Selects the compaction case.
    Compaction,
    /// A capability with no glyph of its own.
    Capability,
    /// Time and reminders.
    Clock,
    /// Folding content away.
    Collapse,
    /// A composed interface.
    DashboardSquare02,
    /// A written document.
    Document,
    /// A file handed to the reader.
    FileDownload,
    /// A file handed to the agent.
    FileUpload,
    /// Written messages.
    MessageSquareText,
    /// Speaking to the agent.
    Microphone,
    /// A kept note.
    Note,
    /// Operating a pointer.
    PointerClick,
    /// Working tools.
    Repair,
    /// Several agents together.
    UserGroup,
    /// A frontend-provided glyph name.
    Custom(String),
}

impl FrontendSymbol {
    /// The wire name. Also the stable token capabilities build action ids from.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Agent => "agent",
            Self::Brain => "brain",
            Self::Branch => "branch",
            Self::Chat => "chat",
            Self::Delete => "delete",
            Self::Edit => "edit",
            Self::Progress => "progress",
            Self::Promote => "promote",
            Self::Route => "route",
            Self::Search => "search",
            Self::Shield => "shield",
            Self::ShieldAlert => "shield_alert",
            Self::ShieldCheck => "shield_check",
            Self::ShieldOff => "shield_off",
            Self::Sparkle => "sparkle",
            Self::Storage => "storage",
            Self::Task => "task",
            Self::Voice => "voice",
            Self::Steer => "steer",
            Self::Queue => "queue",
            Self::Question => "question",
            Self::Plus => "plus",
            Self::Compaction => "compaction",
            Self::Capability => "capability",
            Self::Clock => "clock",
            Self::Collapse => "collapse",
            Self::DashboardSquare02 => "dashboard_square_02",
            Self::Document => "document",
            Self::FileDownload => "file_download",
            Self::FileUpload => "file_upload",
            Self::MessageSquareText => "message_square_text",
            Self::Microphone => "microphone",
            Self::Note => "note",
            Self::PointerClick => "pointer_click",
            Self::Repair => "repair",
            Self::UserGroup => "user_group",
            Self::Custom(name) => name,
        }
    }

    /// Unknown names become [`Self::Custom`] rather than an error: a frontend rendering a
    /// placeholder is a better outcome than a gateway refusing to decode a whole frame.
    pub(crate) fn from_wire(name: &str) -> Self {
        Self::NAMED
            .into_iter()
            .find(|symbol| symbol.as_str() == name)
            .unwrap_or_else(|| Self::Custom(name.to_owned()))
    }

    /// Every named symbol; `as_str` holds the one name table.
    const NAMED: [Self; 36] = [
        Self::Agent,
        Self::Brain,
        Self::Branch,
        Self::Chat,
        Self::Delete,
        Self::Edit,
        Self::Progress,
        Self::Promote,
        Self::Route,
        Self::Search,
        Self::Shield,
        Self::ShieldAlert,
        Self::ShieldCheck,
        Self::ShieldOff,
        Self::Sparkle,
        Self::Storage,
        Self::Task,
        Self::Voice,
        Self::Steer,
        Self::Queue,
        Self::Question,
        Self::Plus,
        Self::Compaction,
        Self::Capability,
        Self::Clock,
        Self::Collapse,
        Self::DashboardSquare02,
        Self::Document,
        Self::FileDownload,
        Self::FileUpload,
        Self::MessageSquareText,
        Self::Microphone,
        Self::Note,
        Self::PointerClick,
        Self::Repair,
        Self::UserGroup,
    ];
}

impl std::fmt::Display for FrontendSymbol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for FrontendSymbol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for FrontendSymbol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A known name round-trips out of `Custom` on the way back in, so the two spellings
        // of the same glyph cannot drift apart once a frame has crossed the wire.
        String::deserialize(deserializer).map(|name| Self::from_wire(&name))
    }
}
