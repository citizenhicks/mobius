//! Gateway snapshots and transcript pages for snapshot scenes and tests.
//! Scripted pages use the gateway's own reducer; production receives gateway records.

use mobius::SessionId;
use mobius::protocol::{
    AssistantContentDeltaEvent, AssistantMessageEvent, ErrorEvent, ErrorKind, Event, EventMsg,
    FrontendBlock, FrontendBlockFormat, FrontendBlockRole, FrontendBlockState, FrontendTone,
    MessageAuthor, MessageDelivery, MessageEvent, ModelStepContent, ModelStepContentPhase,
    RenderedBlock, SessionFileReference, ToolCallBeginEvent, ToolCallEndEvent, ToolContent,
    TurnCompleteEvent, TurnStartedEvent,
};
use mobius_gateway::TranscriptReducer;
use mobius_gateway::wire::TranscriptPage;

use super::TranscriptStore;

/// A loopback socket and the endpoint a real client uses to reach it.
#[cfg(test)]
pub(crate) async fn listener() -> (tokio::net::TcpListener, mobius_gateway::client::Endpoint) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    (listener, endpoint)
}

/// Accepts the initial client frame and authenticates the test socket.
#[cfg(test)]
pub(crate) async fn authenticate(
    listener: tokio::net::TcpListener,
) -> (
    mobius_gateway::wire::FrameReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    use mobius_gateway::wire::{
        ClientFrame, FrameReader, ServerFrame, ServerMessage, read_frame, write_frame,
    };
    let (socket, _) = listener.accept().await.unwrap();
    let (reader, mut writer) = socket.into_split();
    let mut reader = FrameReader::new(reader);
    read_frame::<ClientFrame>(&mut reader)
        .await
        .unwrap()
        .unwrap();
    write_frame(&mut writer, &ServerFrame::new(ServerMessage::Authenticated))
        .await
        .unwrap();
    (reader, writer)
}

/// Events in order, reduced as the gateway reduces them.
#[derive(Debug)]
pub struct Script {
    reducer: TranscriptReducer,
    session: SessionId,
    sequence: u64,
    base_ms: i64,
}

impl Default for Script {
    fn default() -> Self {
        Self::inherited(0)
    }
}

impl Script {
    /// History of the chat `depth` forks up, as a fork inherits it.
    pub fn inherited(depth: u32) -> Self {
        Self::inherited_at(depth, 1_790_000_000_000)
    }

    /// Scripted history starting from wall-clock `base_ms`.
    pub fn inherited_at(depth: u32, base_ms: i64) -> Self {
        Self {
            reducer: TranscriptReducer::new(depth),
            session: SessionId::generate(),
            sequence: 0,
            base_ms,
        }
    }

    /// One scripted event and its capability-owned presentation.
    fn apply(&mut self, submission: Option<&str>, msg: EventMsg, blocks: Vec<RenderedBlock>) {
        self.sequence += 1;
        let at = self.base_ms + self.sequence.cast_signed() * 4_000;
        let event = Event {
            submission_id: submission.map(Into::into),
            msg,
        };
        self.reducer.apply(self.sequence, at, &event, blocks);
    }

    /// Starts or ends the turn `id`.
    pub fn turn(&mut self, id: &str, start: bool) {
        let turn_id = id.into();
        let msg = if start {
            EventMsg::TurnStarted(TurnStartedEvent {
                idle: false,
                turn_id,
                model_context_window: None,
            })
        } else {
            EventMsg::TurnComplete(TurnCompleteEvent {
                idle: false,
                turn_id,
            })
        };
        self.apply(None, msg, Vec::new());
    }

    /// A user message, including its delivery mode and attachments.
    pub fn user(
        &mut self,
        id: &str,
        text: &str,
        delivery: MessageDelivery,
        files: Vec<SessionFileReference>,
    ) {
        self.message(
            id,
            MessageEvent {
                author: MessageAuthor::User,
                delivery,
                text: text.into(),
                attachments: files,
                reply: None,
                message_target: None,
            },
        );
    }

    /// One invocation with its capability-rendered block.
    pub fn tool(&mut self, tool: ToolFixture) {
        let ToolFixture { call, block } = tool;
        let event = if block.state == FrontendBlockState::Pending {
            EventMsg::ToolCallBegin(call)
        } else {
            EventMsg::ToolCallEnd(ToolCallEndEvent {
                model_step_id: None,
                turn_id: call.turn_id,
                call_id: call.call_id,
                name: call.name,
                output: ToolContent::default(),
                is_error: block.tone == FrontendTone::Error,
            })
        };
        self.apply(
            None,
            event,
            vec![RenderedBlock {
                capability: "tools".into(),
                block,
            }],
        );
    }

    /// A message under its submission id.
    pub fn message(&mut self, submission: &str, message: MessageEvent) {
        self.apply(Some(submission), EventMsg::Message(message), Vec::new());
    }

    /// Streams `text` onto the phase of `turn`'s model step `step`.
    pub fn text(&mut self, turn: &str, step: &str, phase: ModelStepContentPhase, text: &str) {
        let msg = EventMsg::AssistantContentDelta(AssistantContentDeltaEvent {
            session_id: self.session.share(),
            turn_id: turn.into(),
            model_step_id: step.into(),
            delta: text.into(),
            phase,
        });
        self.apply(None, msg, Vec::new());
    }

    /// Records a completed assistant message at an explicit wall-clock timestamp.
    pub fn assistant_message(
        &mut self,
        turn: &str,
        step: &str,
        phase: ModelStepContentPhase,
        text: &str,
        at_ms: i64,
    ) {
        self.sequence += 1;
        let event = Event {
            submission_id: None,
            msg: EventMsg::AssistantMessage(AssistantMessageEvent {
                session_id: self.session.share(),
                turn_id: turn.into(),
                model_step_id: step.into(),
                content: vec![ModelStepContent {
                    output_index: 0,
                    part_index: 0,
                    phase,
                    text: text.into(),
                    annotations: Vec::new(),
                }],
                message_target: None,
            }),
        };
        self.reducer.apply(self.sequence, at_ms, &event, Vec::new());
    }

    /// A capability's block, replacing the block with its id.
    pub fn block(&mut self, capability: &str, block: FrontendBlock) {
        let rendered = RenderedBlock {
            capability: capability.into(),
            block,
        };
        self.apply(None, EventMsg::ContextCompacted, vec![rendered]);
    }

    /// An error no capability rendered.
    #[cfg_attr(
        not(feature = "snapshot"),
        expect(dead_code, reason = "only snapshot scenes build this")
    )]
    pub fn error(&mut self, text: &str, failure: Option<mobius::FailureClass>) {
        let msg = EventMsg::Error(ErrorEvent {
            kind: ErrorKind::Provider,
            message: text.into(),
            retryable: true,
            status: None,
            retry_after: None,
            reply_retry: None,
            failure,
        });
        self.apply(None, msg, Vec::new());
    }

    /// Where a fork of `parent` begins, above its own history.
    #[cfg_attr(
        not(feature = "snapshot"),
        expect(dead_code, reason = "only snapshot scenes build this")
    )]
    pub fn fork_point(&mut self, parent: SessionId) {
        self.reducer.fork_point(parent);
    }

    /// The page the gateway would send for these events.
    pub fn page(self) -> TranscriptPage {
        self.reducer.page()
    }

    pub fn store(self) -> TranscriptStore {
        TranscriptStore::from(self.page())
    }
}

/// A tool invocation paired with the presentation a scene can customize.
#[derive(Debug)]
pub struct ToolFixture {
    call: ToolCallBeginEvent,
    pub block: FrontendBlock,
}

/// One completed tool call with the supplied stable call/turn identities.
pub fn tool(
    id: &str,
    turn: &str,
    title: &str,
    text: &str,
    format: FrontendBlockFormat,
) -> ToolFixture {
    ToolFixture {
        call: ToolCallBeginEvent {
            output_index: None,
            model_step_id: None,
            turn_id: turn.into(),
            call_id: id.into(),
            name: "fixture_tool".into(),
            arguments: serde_json::json!({}),
        },
        block: FrontendBlock {
            id: Some(id.into()),
            group: Some(turn.into()),
            role: FrontendBlockRole::Tool,
            title: title.into(),
            text: text.into(),
            format,
            ..FrontendBlock::default()
        },
    }
}

#[cfg(test)]
pub(crate) fn user_message(
    id: impl Into<std::sync::Arc<str>>,
    text: &str,
) -> mobius_gateway::wire::TranscriptItem {
    use mobius_gateway::wire::{TranscriptItem, TranscriptItemContent, TranscriptItemState};
    TranscriptItem {
        id: id.into(),
        turn_id: Some("turn".into()),
        recorded_at_ms: 0,
        state: TranscriptItemState::Complete,
        terminal: false,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Message {
            message: MessageEvent {
                author: MessageAuthor::User,
                delivery: MessageDelivery::Turn,
                text: text.into(),
                attachments: Vec::new(),
                reply: None,
                message_target: None,
            },
        },
    }
}

#[cfg(test)]
pub(crate) fn opened(session: &str, latest: u64) -> mobius_gateway::wire::ServerMessage {
    let frame: mobius_gateway::wire::ServerFrame = serde_json::from_value(serde_json::json!({
        "wire": mobius_gateway::wire::WIRE,
        "type": "session_opened",
        "request_id": "open",
        "payload": {
            "active_turn_ids": [], "pending_approvals": [], "latest_sequence": latest,
            "attached_folders": [],
            "workspace": {"id": "workspace", "path": "/workspace"}, "git": null,
            "session": {
                "session_id": session, "context": {"owner_id": "bot"},
                "model": {
                    "route": "default", "model": "model",
                    "reasoning_effort": null, "model_context_window": null
                }
            },
            "contributions": [], "widgets": [],
            "context_limit_tokens": null, "active_message_delivery": "steer",
            "run_stats": mobius_gateway::wire::RunStats::default(),
            "pinned_messages": []
        }
    }))
    .unwrap();
    frame.message
}
