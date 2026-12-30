//! Chat catalog, durable forking, and bounded owner-scoped history retrieval.

use crate::SessionId;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Middleware;
use super::MiddlewareCommandContext;
use super::MiddlewareCommandOutput;
use super::RuntimeContext;
use super::SessionStartContext;
use super::SessionStartSource;
use super::memory::{MemoryOwner, MemoryPages};
use super::tools::{Catalog, ExecutionMode, Tool, ToolContext, rank_bm25};
use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::backend::checkpoint::Checkpoint;
use crate::backend::checkpoint::SessionCursor;
use crate::backend::checkpoint::SessionPage;
use crate::backend::checkpoint::SessionPageRequest;
use crate::backend::checkpoint::SessionSummary;
use crate::backend::checkpoint::TranscriptPageRequest;
use crate::backend::model::ToolDefinition;
use crate::protocol::EventMsg;
use crate::protocol::FrontendBlock;
use crate::protocol::FrontendCommand;
use crate::protocol::FrontendContribution;
use crate::protocol::FrontendEvent;
use crate::protocol::FrontendPickerOption;
use crate::protocol::FrontendSlot;
use crate::protocol::FrontendSymbol;
use crate::protocol::FrontendTone;
use crate::protocol::FrontendWidget;
use crate::protocol::MessageTarget;
use crate::protocol::Op;
use crate::protocol::history_text;
use crate::protocol::replay_events;
use crate::protocol::strip_attachment_references;

mod text {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Definition {
        pub(super) read_memory: crate::middleware::tools::ToolSpec,
        pub(super) search_memory: crate::middleware::tools::ToolSpec,
        pub(super) message_chat: crate::middleware::tools::ToolSpec,
        pub(super) list_chats: crate::middleware::tools::ToolSpec,
        pub(super) emit_hook: crate::middleware::tools::ToolSpec,
        #[serde(deserialize_with = "crate::middleware::manifest::deserialize_settings")]
        pub(super) settings: Vec<crate::middleware::manifest::MiddlewareSettingManifest>,
        pub(super) default_enabled: bool,
        pub(super) command_fork_description: String,
        pub(super) command_resume_description: String,
        pub(super) manifest_description: String,
        pub(super) manifest_label: String,
        pub(super) manifest_symbol: crate::protocol::FrontendSymbol,
        pub(super) prompt_history: String,
        pub(super) prompt_chats: String,
        pub(super) message_fork_usage: String,
        pub(super) message_forked: String,
        pub(super) message_no_fork_messages: String,
        pub(super) message_no_saved_chats: String,
        pub(super) message_resume_usage: String,
        pub(super) picker_assistant_message: String,
        pub(super) picker_chat_label: String,
        pub(super) picker_created_at: String,
        pub(super) picker_fork_label: String,
        pub(super) picker_fork_chat_from_message: String,
        pub(super) picker_resume_chat: String,
        pub(super) picker_user_message: String,
        pub(super) widget_fork_chat: String,
        pub(super) widget_more_chats: String,
    }
    crate::embedded_config! { pub(super) static DEFINITION: Definition = include_str!("sessions.toml") => super::limit_schema; }
}
const MAX_HISTORY_QUERY_BYTES: usize = 512;
const MAX_HISTORY_CURSOR_BYTES: usize = 8_192;
const MAX_HISTORY_RESULTS: usize = 6;
const MAX_HISTORY_PAGES: usize = 32;
const MAX_HISTORY_ITEMS: usize = 128;
const MAX_HISTORY_SCAN_CHARS: usize = 64_000;
const HISTORY_CHUNK_CHARS: usize = 8_000;
const HISTORY_EXCERPT_CHARS: usize = 600;
const DEFAULT_HISTORY_READ_CHARS: usize = 4_000;
const MAX_HISTORY_READ_CHARS: usize = 16_000;
const MAX_PAGE_RESULTS: usize = 4;

fn limit_schema(definition: &mut text::Definition) {
    super::tools::limit_schema(
        &mut definition.search_memory.tool,
        [
            (
                "/properties/query",
                "maxLength",
                MAX_HISTORY_QUERY_BYTES.into(),
            ),
            (
                "/properties/cursor",
                "maxLength",
                MAX_HISTORY_CURSOR_BYTES.into(),
            ),
        ],
    );
    super::tools::limit_schema(
        &mut definition.read_memory.tool,
        [(
            "/properties/max_chars",
            "maximum",
            MAX_HISTORY_READ_CHARS.into(),
        )],
    );
}
const MAX_HANDLE_TITLE_BYTES: usize = 64;

super::manifest::middleware_manifest! {
/// Configuration and presentation metadata for durable sessions.
    "sessions", text::DEFINITION, required: true, settings: &text::DEFINITION.settings
}

/// One open chat that can receive peer messages from another chat.
#[derive(Debug, PartialEq, Eq)]
pub struct LiveChat {
    /// The durable chat identifier.
    pub session_id: SessionId,
    /// Optional Bot handle when cross-Bot coordination is enabled.
    pub bot: Option<Arc<str>>,
    /// The user-visible chat title.
    pub title: Option<String>,
    /// The workspace label.
    pub workspace: Option<String>,
    /// Whether the chat has an active turn; an idle chat starts one for a message.
    pub running: bool,
    /// Active turn identity, used to interrupt only that turn.
    pub turn_id: Option<Arc<str>>,
}

impl LiveChat {
    /// Returns the peer identity recipients see; its `#id` addresses this chat.
    #[must_use]
    pub fn handle(&self) -> String {
        let id = compact_id(&self.session_id);
        let name = match &self.title {
            Some(title) => format!(
                "{} #{id}",
                title
                    .get(..title.floor_char_boundary(MAX_HANDLE_TITLE_BYTES))
                    .unwrap_or(title)
            ),
            None => format!("chat #{id}"),
        };
        match &self.bot {
            Some(bot) => format!("@{bot} {name}"),
            None => name,
        }
    }

    /// Reports whether a `message_chat` target names this chat.
    #[must_use]
    pub fn is_target(&self, target: &str) -> bool {
        let target = target.trim_prefix('#');
        *target == *self.session_id || target == compact_id(&self.session_id)
    }
}

/// Destination for an existing chat command or a new project's first message.
#[derive(Debug)]
pub enum ChatTarget<'a> {
    /// One existing chat identified by its session ID or sender handle.
    Existing(&'a str),
    /// A new chat in an existing workspace directory.
    Workspace(&'a std::path::Path),
}

/// One `message_chat` operation, validated where the tool parses its arguments.
#[derive(Debug)]
pub enum PeerCommand<'a> {
    /// A text message to an existing chat or a new workspace chat.
    Message {
        /// The destination chat.
        target: ChatTarget<'a>,
        /// The message text.
        text: String,
        /// How the message reaches a running recipient.
        delivery: crate::protocol::ActiveMessageDelivery,
    },
    /// Interrupts one active turn of an existing chat.
    Interrupt {
        /// The session ID or sender handle of the chat.
        target: &'a str,
        /// The observed turn to interrupt.
        turn_id: String,
    },
}

/// Host access to the other chats of a chat's owner.
pub trait LiveChats: Send + Sync {
    /// Lists the owner's open chats other than `session_id`.
    /// # Errors
    ///
    /// Returns an error if the host cannot read its open chats.
    fn list<'a>(&'a self, session_id: &'a SessionId) -> BoxFuture<'a, Result<Vec<LiveChat>>>;

    /// Delivers a message or interrupt, returning the destination's session ID.
    /// # Errors
    ///
    /// Returns an error if the target or workspace is unavailable, the
    /// initiating turn cannot authorize it, or the destination rejects it.
    fn send<'a>(
        &'a self,
        session_id: &'a SessionId,
        command: PeerCommand<'a>,
        initiating_author: &'a crate::protocol::MessageAuthor,
        command_id: &'a str,
    ) -> BoxFuture<'a, Result<SessionId>>;
}

/// Adds chat discovery and branching without changing the core loop.
pub struct Sessions {
    page_size: usize,
    files: Option<Arc<crate::backend::session_files::SessionFileStore>>,
    live_chats: Option<Arc<dyn LiveChats>>,
    pages: Option<MemoryPages>,
}

impl Sessions {
    /// Creates session middleware with a bounded catalog page size, the durable media
    /// storage a fork is granted its observations from, and, for hosts that have them,
    /// the owner's other open chats that main chats may list and message.
    #[must_use]
    pub fn new(
        page_size: std::num::NonZeroUsize,
        files: Option<Arc<crate::backend::session_files::SessionFileStore>>,
        live_chats: Option<Arc<dyn LiveChats>>,
    ) -> Self {
        Self {
            page_size: page_size.get(),
            files,
            live_chats,
            pages: None,
        }
    }

    /// Lets `search_memory` and `read_memory` reach the chat's visible memory pages too.
    #[must_use]
    pub fn memory_pages(mut self, pages: MemoryPages) -> Self {
        self.pages = Some(pages);
        self
    }
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sessions")
            .field("page_size", &self.page_size)
            .finish_non_exhaustive()
    }
}

enum Command {
    Resume,
    Fork,
}

impl Command {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Fork => "fork",
        }
    }
}

impl Middleware for Sessions {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn register(&self, catalog: &mut Catalog, runtime: &RuntimeContext) -> Result<()> {
        let history = Arc::new(History {
            checkpoints: Arc::clone(&runtime.checkpoints),
            session_id: runtime.session_id.share(),
            owner_id: Arc::clone(&runtime.session_context.owner_id),
            pages: self.pages.as_ref().map(|pages| {
                (
                    pages.share(),
                    Arc::new(MemoryOwner::of(&runtime.session_context)),
                )
            }),
        });
        catalog.register(Arc::new(SearchMemory(Arc::clone(&history))))?;
        catalog.register(Arc::new(ReadMemory(Arc::clone(&history))))?;
        catalog.register(Arc::new(EmitHook))?;
        let (Some(chats), crate::agent::AgentRole::Main) = (&self.live_chats, &runtime.role) else {
            return Ok(());
        };
        let chats = Arc::new(OpenChats {
            history,
            chats: Arc::clone(chats),
        });
        catalog.register(Arc::new(ListChats(Arc::clone(&chats))))?;
        catalog.register(Arc::new(MessageChat(chats)))
    }

    fn prompt_section(&self, runtime: &RuntimeContext) -> Result<Option<super::PromptSection>> {
        let chats =
            self.live_chats.is_some() && matches!(runtime.role, crate::agent::AgentRole::Main);
        Ok(Some(super::PromptSection::new(if chats {
            text::DEFINITION.prompt_chats.as_str()
        } else {
            text::DEFINITION.prompt_history.as_str()
        })))
    }

    fn frontend(&self, _session_id: &str) -> FrontendContribution {
        FrontendContribution {
            capability: MANIFEST.id.into(),
            commands: [
                (
                    Command::Resume,
                    &text::DEFINITION.command_resume_description,
                ),
                (Command::Fork, &text::DEFINITION.command_fork_description),
            ]
            .into_iter()
            .map(|(command, description)| {
                FrontendCommand::new(command.as_str(), "", description, true)
            })
            .collect(),
            widgets: vec![Arc::new(FrontendWidget {
                priority: crate::protocol::FrontendPriority::Secondary,
                symbol: Some(FrontendSymbol::Branch),
                icon_only: true,
                action: Some(Op::command(
                    MANIFEST.id,
                    Command::Fork.as_str(),
                    String::new(),
                )),
                ..FrontendWidget::new(
                    Command::Fork.as_str(),
                    FrontendSlot::MessageActions,
                    text::DEFINITION.widget_fork_chat.as_str(),
                )
            })],
            ..Default::default()
        }
    }

    fn render(&self, event: &EventMsg, _session_id: &str) -> Option<FrontendBlock> {
        [
            &text::DEFINITION.read_memory,
            &text::DEFINITION.search_memory,
            &text::DEFINITION.message_chat,
            &text::DEFINITION.list_chats,
            &text::DEFINITION.emit_hook,
        ]
        .into_iter()
        .find_map(|spec| spec.render(event))
    }

    fn session_start<'a>(
        &'a self,
        context: &'a mut SessionStartContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if context.source() == SessionStartSource::Compact {
                context.materialize_tools(&[
                    text::DEFINITION.search_memory.tool.name.as_str(),
                    text::DEFINITION.read_memory.tool.name.as_str(),
                ])?;
            }
            Ok(())
        })
    }

    fn command<'a>(
        &'a self,
        context: MiddlewareCommandContext<'a>,
    ) -> BoxFuture<'a, Result<MiddlewareCommandOutput>> {
        Box::pin(async move {
            // The stack admits only declared commands: `resume` and `fork`.
            if context.command == Command::Fork.as_str() {
                fork(context, self.files.as_deref(), self.page_size).await
            } else {
                resume(context, self.page_size).await
            }
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HistoryScope {
    /// Memory pages, then every chat of this owner, newest first.
    #[default]
    All,
    Pages,
    ThisChat,
    OtherChats,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchHistoryArgs {
    query: String,
    #[serde(default)]
    scope: HistoryScope,
    cursor: Option<String>,
}

/// Compact scalar encoding (`<sequence>:<item>`) for history items in `search_memory`
/// and `read_memory` tool payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HistoryTarget(MessageTarget);

impl std::fmt::Display for HistoryTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}:{}",
            self.0.checkpoint_sequence, self.0.batch_item_count
        )
    }
}

impl std::str::FromStr for HistoryTarget {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        const EXPECTED: &str =
            "history target must have the form `<sequence>:<item>` from search_memory";
        let (sequence, item) = text
            .split_once(':')
            .filter(|(_, rest)| !rest.contains(':'))
            .ok_or_else(|| Error::Tool(EXPECTED.into()))?;
        let checkpoint_sequence = sequence
            .parse::<u64>()
            .map_err(|error| Error::Tool(format!("{EXPECTED}: {error}")))?;
        let batch_item_count = item
            .parse::<std::num::NonZeroUsize>()
            .map_err(|error| Error::Tool(format!("{EXPECTED}: {error}")))?;
        Ok(Self(MessageTarget {
            checkpoint_sequence,
            batch_item_count,
        }))
    }
}

impl Serialize for HistoryTarget {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HistoryTarget {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct TargetVisitor;
        impl serde::de::Visitor<'_> for TargetVisitor {
            type Value = HistoryTarget;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter
                    .write_str("a history target string `<sequence>:<item>` from search_memory")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                value.parse().map_err(E::custom)
            }
        }
        deserializer.deserialize_str(TargetVisitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadHistoryArgs {
    page: Option<String>,
    #[serde(default)]
    global: bool,
    session_id: Option<SessionId>,
    target: Option<HistoryTarget>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_read_chars")]
    max_chars: usize,
}

const fn default_read_chars() -> usize {
    DEFAULT_HISTORY_READ_CHARS
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HistoryCursor {
    scope: HistoryScope,
    query: String,
    catalog: Option<SessionCursor>,
    session_id: Option<SessionId>,
    before_sequence: Option<u64>,
    remaining_items: Option<usize>,
    offset: usize,
}

#[derive(Serialize)]
struct HistoryHit<'a> {
    session_id: &'a SessionId,
    target: HistoryTarget,
    kind: &'static str,
    offset: usize,
    excerpt: String,
}

struct HistoryDocument {
    session_id: SessionId,
    target: MessageTarget,
    kind: &'static str,
    offset: usize,
    text: String,
}

struct History {
    checkpoints: Arc<dyn crate::backend::checkpoint::CheckpointStore>,
    session_id: SessionId,
    owner_id: Arc<str>,
    pages: Option<(MemoryPages, Arc<MemoryOwner>)>,
}

struct SearchMemory(Arc<History>);
struct ReadMemory(Arc<History>);

struct OpenChats {
    history: Arc<History>,
    chats: Arc<dyn LiveChats>,
}

struct ListChats(Arc<OpenChats>);
struct MessageChat(Arc<OpenChats>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageChatArgs {
    target: Option<String>,
    workspace: Option<std::path::PathBuf>,
    text: Option<String>,
    delivery: Option<crate::protocol::ActiveMessageDelivery>,
    interrupt_turn_id: Option<String>,
}

impl MessageChatArgs {
    fn command(&mut self) -> Result<PeerCommand<'_>> {
        let target = match (self.target.as_deref(), self.workspace.as_deref()) {
            (Some(target), None) => ChatTarget::Existing(target),
            (None, Some(workspace)) => ChatTarget::Workspace(workspace),
            _ => {
                return Err(Error::Tool(
                    "provide exactly one of target or workspace".into(),
                ));
            }
        };
        match (
            target,
            self.text.take(),
            self.interrupt_turn_id.take(),
            self.delivery,
        ) {
            (target, Some(text), None, delivery) => Ok(PeerCommand::Message {
                target,
                text,
                delivery: delivery.unwrap_or(crate::protocol::ActiveMessageDelivery::Steer),
            }),
            (ChatTarget::Existing(target), None, Some(turn_id), None) => {
                Ok(PeerCommand::Interrupt { target, turn_id })
            }
            _ => Err(Error::Tool(
                "provide text with optional delivery, or interrupt_turn_id with an existing target"
                    .into(),
            )),
        }
    }
}

struct EmitHook;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitHookArgs {
    name: String,
    data: Value,
}

impl Tool for EmitHook {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.emit_hook.tool
    }

    fn call(
        &self,
        context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            let args: EmitHookArgs = serde_json::from_value(arguments)?;
            let name = args.name.trim();
            if name.is_empty()
                || name.len() > crate::protocol::MAX_HOOK_NAME_BYTES
                || name.chars().any(char::is_control)
            {
                return Err(Error::Tool(format!(
                    "hook name must contain 1–{} single-line UTF-8 bytes",
                    crate::protocol::MAX_HOOK_NAME_BYTES
                )));
            }
            if crate::serialized_len(&args.data)? > crate::protocol::MAX_HOOK_DATA_BYTES {
                return Err(Error::Tool(format!(
                    "hook data exceeds {} bytes",
                    crate::protocol::MAX_HOOK_DATA_BYTES
                )));
            }
            let name: Arc<str> = name.into();
            context.emit_event(EventMsg::HookEmitted(crate::protocol::HookEmittedEvent {
                turn_id: Arc::clone(&context.turn_id),
                call_id: Arc::clone(&context.call_id),
                name: Arc::clone(&name),
                data: args.data,
            }))?;
            Ok(serde_json::json!({ "emitted": true, "name": name })
                .to_string()
                .into())
        })
    }
}

impl Tool for ListChats {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.list_chats.tool
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn call(
        &self,
        _context: ToolContext,
        _arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            let chats = self.0.chats.list(&self.0.history.session_id).await?;
            let chats = chats
                .iter()
                .map(|chat| {
                    serde_json::json!({
                        "target": chat.session_id,
                        "bot": chat.bot,
                        "title": chat.title,
                        "workspace": chat.workspace,
                        "running": chat.running,
                        "turn_id": chat.turn_id,
                    })
                })
                .collect::<Vec<_>>();
            Ok(serde_json::json!({ "chats": chats }).to_string().into())
        })
    }
}

impl Tool for MessageChat {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.message_chat.tool
    }

    fn call(
        &self,
        context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            let mut args: MessageChatArgs = serde_json::from_value(arguments)?;
            let command = args.command()?;
            let target = self
                .0
                .chats
                .send(
                    &self.0.history.session_id,
                    command,
                    &context.author,
                    &context.call_id,
                )
                .await?;
            Ok(serde_json::json!({"target": target}).to_string().into())
        })
    }
}

impl Tool for SearchMemory {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.search_memory.tool
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn call(
        &self,
        _context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            self.0
                .search(serde_json::from_value(arguments)?)
                .await
                .map(Into::into)
        })
    }
}

impl Tool for ReadMemory {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &text::DEFINITION.read_memory.tool
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn call(
        &self,
        _context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            self.0
                .read(serde_json::from_value(arguments)?)
                .await
                .map(Into::into)
        })
    }
}

impl History {
    async fn page(
        &self,
        session_id: &SessionId,
        before_sequence: Option<u64>,
    ) -> Result<crate::backend::checkpoint::TranscriptPage> {
        self.checkpoints
            .transcript_page(
                session_id,
                TranscriptPageRequest {
                    before_sequence,
                    max_batches: 1,
                },
            )
            .await
    }
    async fn authorize(&self, session_id: &SessionId) -> Result<()> {
        let checkpoint = self.checkpoints.load(session_id).await?;
        if checkpoint.is_none_or(|checkpoint| checkpoint.session_context.owner_id != self.owner_id)
        {
            return Err(Error::Tool(
                "history chat is unavailable to this owner".into(),
            ));
        }
        Ok(())
    }

    fn cursor(&self, arguments: SearchHistoryArgs) -> Result<HistoryCursor> {
        let query = arguments.query.trim();
        if query.is_empty() || query.len() > MAX_HISTORY_QUERY_BYTES {
            return Err(Error::Tool(format!(
                "history query must be 1–{MAX_HISTORY_QUERY_BYTES} bytes"
            )));
        }
        let Some(value) = arguments.cursor else {
            return Ok(HistoryCursor {
                scope: arguments.scope,
                query: query.into(),
                catalog: None,
                session_id: (arguments.scope == HistoryScope::ThisChat)
                    .then(|| self.session_id.share()),
                before_sequence: None,
                remaining_items: None,
                offset: 0,
            });
        };
        if arguments.scope == HistoryScope::Pages {
            return Err(Error::Tool("page results have no cursor".into()));
        }
        if value.len() > MAX_HISTORY_CURSOR_BYTES {
            return Err(Error::Tool("history cursor is too large".into()));
        }
        let cursor: HistoryCursor = serde_json::from_str(&value)?;
        if cursor.scope != arguments.scope
            || cursor.query != query
            || cursor.remaining_items == Some(0)
            || (cursor.remaining_items.is_some() && cursor.before_sequence.is_none())
            || (cursor.remaining_items.is_none() && cursor.offset != 0)
            || (cursor.scope == HistoryScope::ThisChat
                && (cursor.session_id.as_ref() != Some(&self.session_id)
                    || cursor.catalog.is_some()))
            || (cursor.scope == HistoryScope::OtherChats
                && cursor.session_id.as_ref() == Some(&self.session_id))
        {
            return Err(Error::Tool(
                "history cursor does not match this query and scope".into(),
            ));
        }
        if let Some(catalog) = &cursor.catalog {
            validate_history_sequence(catalog.sequence)?;
        }
        if let Some(sequence) = cursor.before_sequence {
            validate_history_sequence(sequence)?;
        }
        Ok(cursor)
    }

    /// The best visible memory pages for `query`; they rank above every chat hit.
    async fn search_pages(&self, query: &str) -> Result<Vec<Value>> {
        let Some((pages, owner)) = &self.pages else {
            return Ok(Vec::new());
        };
        let documents = pages.documents(owner).await?;
        let searchable = documents.iter().map(|document| {
            format!(
                "{} {} {}",
                document.name.replace('-', " "),
                document.description,
                document.body
            )
        });
        Ok(rank_bm25(searchable, query, MAX_PAGE_RESULTS)
            .into_iter()
            .filter_map(|index| documents.get(index))
            .map(|document| {
                serde_json::json!({
                    "page": document.name, "global": document.global,
                    "description": document.description, "updated_at": document.updated_at,
                    "excerpt": history_excerpt(&document.body, query).1, "links": document.links,
                })
            })
            .collect())
    }

    async fn search(&self, arguments: SearchHistoryArgs) -> Result<String> {
        let first = arguments.cursor.is_none();
        let mut cursor = self.cursor(arguments)?;
        let pages = if first && matches!(cursor.scope, HistoryScope::All | HistoryScope::Pages) {
            self.search_pages(&cursor.query).await?
        } else {
            Vec::new()
        };
        if cursor.scope == HistoryScope::Pages {
            return Ok(serde_json::to_string(&serde_json::json!({
                "pages": pages, "hits": [], "next_cursor": null,
            }))?);
        }
        if let Some(session_id) = &cursor.session_id {
            self.authorize(session_id).await?;
        }
        if let Some(catalog) = &cursor.catalog {
            self.authorize(&catalog.session_id).await?;
        }
        let mut documents = Vec::new();
        let mut scanned_chars = 0;
        let mut scanned_items = 0;
        let mut complete = false;
        // ponytail: scan bounded transcript batches on demand; add an index only if measured latency warrants it.
        for _ in 0..MAX_HISTORY_PAGES {
            let Some(session_id) = cursor.session_id.as_ref() else {
                if !self.advance_session(&mut cursor).await? {
                    complete = true;
                    break;
                }
                continue;
            };
            let session_id = session_id.share();
            let page = self.page(&session_id, cursor.before_sequence).await?;
            let Some(batch) = page.batches.into_iter().next() else {
                if cursor.scope == HistoryScope::ThisChat {
                    complete = true;
                    break;
                }
                cursor.session_id = None;
                cursor.before_sequence = None;
                cursor.remaining_items = None;
                cursor.offset = 0;
                continue;
            };
            scan_history_batch(
                &batch,
                &session_id,
                &mut cursor,
                &mut documents,
                &mut scanned_items,
                &mut scanned_chars,
            )?;
            if scanned_items >= MAX_HISTORY_ITEMS
                || MAX_HISTORY_SCAN_CHARS - scanned_chars <= MAX_HISTORY_QUERY_BYTES
            {
                break;
            }
        }
        let searchable = documents.iter().map(|document| document.text.as_str());
        let hits = rank_bm25(searchable, &cursor.query, MAX_HISTORY_RESULTS)
            .into_iter()
            .filter_map(|index| documents.get(index))
            .map(|document| {
                let (offset, excerpt) = history_excerpt(&document.text, &cursor.query);
                HistoryHit {
                    session_id: &document.session_id,
                    target: HistoryTarget(document.target),
                    kind: document.kind,
                    offset: document.offset + offset,
                    excerpt,
                }
            })
            .collect::<Vec<_>>();
        let next_cursor = (!complete)
            .then(|| serde_json::to_string(&cursor))
            .transpose()?;
        Ok(serde_json::to_string(&serde_json::json!({
            "pages": pages, "hits": hits, "next_cursor": next_cursor,
            "scanned_items": scanned_items, "scanned_chars": scanned_chars,
        }))?)
    }

    async fn advance_session(&self, cursor: &mut HistoryCursor) -> Result<bool> {
        let page = self
            .checkpoints
            .list_sessions_page(SessionPageRequest {
                owner_id: Some(Arc::clone(&self.owner_id)),
                cursor: cursor.catalog.take(),
                limit: 1,
            })
            .await?;
        let Some(summary) = page.sessions.into_iter().next() else {
            return Ok(false);
        };
        if summary.session_context.owner_id != self.owner_id {
            return Err(Error::Checkpoint(
                "session catalog returned another owner's chat".into(),
            ));
        }
        cursor.catalog = Some(SessionCursor {
            updated_at: summary.updated_at,
            sequence: summary.sequence,
            session_id: summary.session_id.share(),
        });
        if cursor.scope == HistoryScope::All || summary.session_id != self.session_id {
            cursor.session_id = Some(summary.session_id);
        }
        Ok(true)
    }

    async fn read(&self, arguments: ReadHistoryArgs) -> Result<String> {
        let target = match (arguments.page.as_deref(), arguments.target) {
            (Some(page), None) if arguments.session_id.is_none() => {
                let Some((pages, owner)) = &self.pages else {
                    return Err(Error::Tool("memory pages are off for this chat".into()));
                };
                return pages.read(owner, page, arguments.global).await;
            }
            (None, Some(target)) if !arguments.global => target,
            _ => {
                return Err(Error::Tool(
                    "read either a page, or a history target from search_memory".into(),
                ));
            }
        };
        if arguments.max_chars == 0 || arguments.max_chars > MAX_HISTORY_READ_CHARS {
            return Err(Error::Tool(format!(
                "max_chars must be 1–{MAX_HISTORY_READ_CHARS}"
            )));
        }
        let session_id = arguments.session_id.as_ref().unwrap_or(&self.session_id);
        self.authorize(session_id).await?;
        let before_sequence = target
            .0
            .checkpoint_sequence
            .checked_add(1)
            .ok_or_else(|| Error::Tool("history target sequence is too large".into()))?;
        validate_history_sequence(before_sequence)?;
        let page = self.page(session_id, Some(before_sequence)).await?;
        let item = page
            .batches
            .first()
            .filter(|batch| batch.sequence == target.0.checkpoint_sequence)
            .and_then(|batch| batch.items.get(target.0.batch_item_count.get() - 1))
            .and_then(history_text)
            .ok_or_else(|| {
                Error::Tool("history target is not a readable transcript item".into())
            })?;
        let (content, next_offset) = history_chunk(&item.1, arguments.offset, arguments.max_chars)?;
        Ok(serde_json::to_string(&serde_json::json!({
            "session_id": session_id, "target": target, "kind": item.0,
            "offset": arguments.offset, "text": content, "next_offset": next_offset,
        }))?)
    }
}

fn validate_history_sequence(sequence: u64) -> Result<()> {
    if i64::try_from(sequence).is_err() {
        return Err(Error::Tool(
            "history sequence exceeds the supported range".into(),
        ));
    }
    Ok(())
}

fn scan_history_batch(
    batch: &crate::backend::checkpoint::TranscriptBatch,
    session_id: &SessionId,
    cursor: &mut HistoryCursor,
    documents: &mut Vec<HistoryDocument>,
    scanned_items: &mut usize,
    scanned_chars: &mut usize,
) -> Result<()> {
    let mut remaining = cursor.remaining_items.unwrap_or(batch.items.len());
    if remaining > batch.items.len()
        || (cursor.remaining_items.is_some()
            && cursor.before_sequence != batch.sequence.checked_add(1))
    {
        return Err(Error::Tool(
            "history cursor no longer identifies a transcript item".into(),
        ));
    }
    while remaining > 0
        && *scanned_items < MAX_HISTORY_ITEMS
        && MAX_HISTORY_SCAN_CHARS - *scanned_chars > MAX_HISTORY_QUERY_BYTES
    {
        *scanned_items += 1;
        let next_offset =
            if let Some((kind, text)) = batch.items.get(remaining - 1).and_then(history_text) {
                let limit = HISTORY_CHUNK_CHARS.min(MAX_HISTORY_SCAN_CHARS - *scanned_chars);
                let (chunk, next) = history_chunk(&text, cursor.offset, limit)?;
                *scanned_chars += chunk.chars().count();
                documents.push(HistoryDocument {
                    session_id: session_id.share(),
                    target: MessageTarget {
                        checkpoint_sequence: batch.sequence,
                        batch_item_count: std::num::NonZeroUsize::MIN.saturating_add(remaining - 1),
                    },
                    kind,
                    offset: cursor.offset,
                    text: chunk,
                });
                // Overlap the query length so chunk boundaries cannot hide a literal search phrase.
                next.map(|offset| offset - cursor.query.chars().count())
            } else {
                None
            };
        if let Some(offset) = next_offset {
            cursor.offset = offset;
        } else {
            remaining -= 1;
            cursor.offset = 0;
        }
    }
    cursor.before_sequence = Some(if remaining == 0 {
        batch.sequence
    } else {
        batch
            .sequence
            .checked_add(1)
            .ok_or_else(|| Error::Tool("history sequence is too large".into()))?
    });
    cursor.remaining_items = (remaining > 0).then_some(remaining);
    Ok(())
}

fn history_chunk(text: &str, offset: usize, max_chars: usize) -> Result<(String, Option<usize>)> {
    let start = text
        .char_indices()
        .map(|(index, _)| index)
        .nth(offset)
        .or_else(|| (text.chars().count() == offset).then_some(text.len()))
        .ok_or_else(|| Error::Tool("history offset exceeds the item length".into()))?;
    let mut chars = text
        .get(start..)
        .ok_or_else(|| Error::Tool("history offset exceeds the item length".into()))?
        .chars();
    let content = chars.by_ref().take(max_chars).collect::<String>();
    let next = chars.next().is_some().then(|| offset + max_chars);
    Ok((content, next))
}

fn history_excerpt(text: &str, query: &str) -> (usize, String) {
    let lower = text.to_ascii_lowercase();
    let query = query.to_ascii_lowercase();
    let found = lower
        .find(&query)
        .or_else(|| query.split_whitespace().find_map(|term| lower.find(term)));
    let offset = found
        .and_then(|index| text.get(..index))
        .map_or(0, |prefix| prefix.chars().count().saturating_sub(100));
    (
        offset,
        text.chars()
            .skip(offset)
            .take(HISTORY_EXCERPT_CHARS)
            .collect(),
    )
}

async fn fork(
    context: MiddlewareCommandContext<'_>,
    files: Option<&crate::backend::session_files::SessionFileStore>,
    page_size: usize,
) -> Result<MiddlewareCommandOutput> {
    if !context.arguments.trim().is_empty() {
        return Ok(MiddlewareCommandOutput::render(
            MANIFEST.id,
            text::DEFINITION.message_fork_usage.as_str(),
            FrontendTone::Warning,
        ));
    }
    let target = context.target;
    let through_sequence = target
        .as_ref()
        .map_or(context.checkpoint.sequence, |target| {
            target.checkpoint_sequence
        });
    let items = transcript_items_through(&context, through_sequence, page_size).await?;
    let Some(target) = target else {
        let options = fork_options(&items, context.session_id);
        if options.is_empty() {
            return Ok(MiddlewareCommandOutput::render(
                MANIFEST.id,
                text::DEFINITION.message_no_fork_messages.as_str(),
                FrontendTone::Neutral,
            ));
        }
        return Ok(MiddlewareCommandOutput::events(vec![
            FrontendEvent::Picker {
                title: text::DEFINITION.picker_fork_chat_from_message.clone(), // rules-allow: the picker record owns a copy of the embedded text
                options,
            },
        ]));
    };
    let transcript = fork_prefix(items, &target, context.session_id)?;
    let checkpoint = manual_fork_checkpoint(context.checkpoint, transcript);
    crate::backend::session_files::grant_context(
        files,
        context.session_id,
        &checkpoint.session_id,
        &checkpoint.context,
    )
    .await?;
    let session_id = checkpoint.session_id.share();
    context
        .checkpoints
        .fork(
            &context.checkpoint.session_id,
            target.checkpoint_sequence,
            checkpoint,
        )
        .await?;
    // A picker here waits for a choice the reader has already made. The fork is listed with
    // every other chat, so a confirmation that scrolls away is enough.
    let mut output = MiddlewareCommandOutput::render(
        MANIFEST.id,
        text::DEFINITION
            .message_forked
            .replace("{id}", compact_id(&session_id)),
        FrontendTone::Success,
    );
    output
        .events
        .push(FrontendEvent::OpenSession { session_id });
    Ok(output)
}

async fn transcript_items_through(
    context: &MiddlewareCommandContext<'_>,
    through_sequence: u64,
    page_size: usize,
) -> Result<Vec<(MessageTarget, serde_json::Value)>> {
    let mut before_sequence =
        Some(through_sequence.checked_add(1).ok_or_else(|| {
            Error::Checkpoint("fork sequence exceeds the supported range".into())
        })?);
    let mut pages = Vec::new();
    loop {
        let page = context
            .checkpoints
            .transcript_page(
                context.session_id,
                TranscriptPageRequest {
                    before_sequence,
                    max_batches: page_size,
                },
            )
            .await?;
        before_sequence = page.next_before_sequence;
        pages.push(page.into_positioned_items_chronological());
        if before_sequence.is_none() {
            break;
        }
    }
    Ok(pages.into_iter().rev().flatten().collect())
}

fn fork_options(
    items: &[(MessageTarget, serde_json::Value)],
    session_id: &SessionId,
) -> Vec<FrontendPickerOption> {
    replay_events(items, session_id)
        .into_iter()
        .rev()
        .filter_map(|event| {
            let (description, message, target) = match event {
                EventMsg::Message(message) => (
                    text::DEFINITION.picker_user_message.as_str(),
                    message.text,
                    message.message_target?,
                ),
                EventMsg::AssistantMessage(message) => (
                    text::DEFINITION.picker_assistant_message.as_str(),
                    assistant_message_text(&message.content)?,
                    message.message_target?,
                ),
                _ => return None,
            };
            Some(FrontendPickerOption {
                label: compact_message(&message),
                description: description.into(),
                detail: String::new(),
                symbol: None,
                op: Op::CapabilityCommand {
                    capability: MANIFEST.id.into(),
                    command: Command::Fork.as_str().into(),
                    arguments: String::new(),
                    input: None,
                    target: Some(target),
                },
            })
        })
        .collect()
}

fn fork_prefix(
    items: Vec<(MessageTarget, serde_json::Value)>,
    target: &MessageTarget,
    session_id: &SessionId,
) -> Result<Vec<serde_json::Value>> {
    let index = items
        .iter()
        .position(|(position, _)| position == target)
        .ok_or_else(invalid_fork_target)?;
    let prefix = items.get(..=index).ok_or_else(invalid_fork_target)?;
    if !replay_events(prefix, session_id)
        .into_iter()
        .any(|event| match event {
            EventMsg::Message(message) => message.message_target.as_ref() == Some(target),
            EventMsg::AssistantMessage(message) => message.message_target.as_ref() == Some(target),
            _ => false,
        })
    {
        return Err(invalid_fork_target());
    }
    Ok(items
        .into_iter()
        .take(index + 1)
        .map(|(_, item)| item)
        .collect())
}

fn invalid_fork_target() -> Error {
    Error::Checkpoint("fork target is not a safe durable message boundary".into())
}

fn assistant_message_text(content: &[crate::protocol::ModelStepContent]) -> Option<String> {
    [
        crate::protocol::ModelStepContentPhase::FinalAnswer,
        crate::protocol::ModelStepContentPhase::Commentary,
    ]
    .into_iter()
    .find_map(|phase| {
        let text = content
            .iter()
            .filter(|item| item.phase == phase)
            .map(|item| item.text.as_str())
            .collect::<String>();
        (!text.is_empty()).then_some(text)
    })
}

fn compact_message(message: &str) -> String {
    message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(42)
        .collect::<String>()
        .trim_end()
        .into()
}

fn manual_fork_checkpoint(parent: &Checkpoint, context: Vec<serde_json::Value>) -> Checkpoint {
    let mut checkpoint = Checkpoint::empty(SessionId::generate());
    let mut context = context.into_iter().map(Arc::new).collect();
    strip_attachment_references(&mut context);
    checkpoint.context = Arc::new(context);
    checkpoint
        .first_user_message
        .clone_from(&parent.first_user_message);
    checkpoint.model_route.clone_from(&parent.model_route);
    checkpoint.session_context = Arc::clone(&parent.session_context);
    checkpoint.metadata.clone_from(&parent.metadata);
    Arc::make_mut(&mut checkpoint.session_context).origin_label = None;
    checkpoint
}

async fn resume(
    context: MiddlewareCommandContext<'_>,
    page_size: usize,
) -> Result<MiddlewareCommandOutput> {
    let arguments = context.arguments.trim();
    let cursor = if arguments.is_empty() {
        None
    } else {
        match serde_json::from_str(arguments) {
            Ok(cursor) => Some(cursor),
            Err(_) => {
                return Ok(MiddlewareCommandOutput::render(
                    MANIFEST.id,
                    text::DEFINITION.message_resume_usage.as_str(),
                    FrontendTone::Warning,
                ));
            }
        }
    };
    let options = resume_options(&context, cursor, page_size).await?;
    if options.is_empty() {
        return Ok(MiddlewareCommandOutput::render(
            MANIFEST.id,
            text::DEFINITION.message_no_saved_chats.as_str(),
            FrontendTone::Neutral,
        ));
    }
    Ok(MiddlewareCommandOutput::events(vec![
        FrontendEvent::Picker {
            title: text::DEFINITION.picker_resume_chat.clone(), // rules-allow: the picker record owns a copy of the embedded text
            options,
        },
    ]))
}

fn compact_id(id: &str) -> &str {
    crate::truncate_utf8(id, 8)
}

async fn resume_options(
    context: &MiddlewareCommandContext<'_>,
    cursor: Option<SessionCursor>,
    page_size: usize,
) -> Result<Vec<FrontendPickerOption>> {
    let page = context
        .checkpoints
        .list_sessions_page(SessionPageRequest {
            owner_id: None,
            cursor,
            limit: page_size,
        })
        .await?;
    resume_page_options(page, &context.checkpoint.session_id)
}

fn resume_page_options(
    page: SessionPage,
    current_session_id: &SessionId,
) -> Result<Vec<FrontendPickerOption>> {
    let mut options = page
        .sessions
        .into_iter()
        .filter_map(|session| resume_option(session, current_session_id))
        .collect::<Vec<_>>();
    if let Some(cursor) = page.next_cursor {
        options.push(FrontendPickerOption {
            label: text::DEFINITION.widget_more_chats.clone(), // rules-allow: the picker record owns a copy of the embedded text
            description: String::new(),
            detail: String::new(),
            symbol: None,
            op: Op::command(
                MANIFEST.id,
                Command::Resume.as_str(),
                serde_json::to_string(&cursor)?,
            ),
        });
    }
    Ok(options)
}

fn resume_option(
    session: SessionSummary,
    current_session_id: &SessionId,
) -> Option<FrontendPickerOption> {
    if !session.catalog_visible || session.session_id == *current_session_id {
        return None;
    }
    let description = session_description(&session);
    let label = session.first_user_message.map_or_else(
        || {
            if session.parent_session_id.is_some() {
                &text::DEFINITION.picker_fork_label
            } else {
                &text::DEFINITION.picker_chat_label
            }
            .replace("{id}", compact_id(&session.session_id))
        },
        |message| compact_message(&message),
    );
    Some(FrontendPickerOption {
        label,
        description,
        detail: String::new(),
        symbol: None,
        op: Op::ResumeSession {
            session_id: session.session_id,
        },
    })
}

fn session_description(session: &SessionSummary) -> String {
    let created = text::DEFINITION
        .picker_created_at
        .replace("{time}", &session.created_at.to_string());
    [
        session.session_context.workspace_label.as_deref(),
        session.session_context.origin_label.as_deref(),
        Some(created.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

#[cfg(test)]
mod tests;
