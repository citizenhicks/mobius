use std::collections::BTreeMap;
use std::sync::Arc;

use mobius::SessionId;
use mobius::protocol::{
    AssistantContentDeltaEvent, AssistantMessageEvent, ContentPart, ErrorEvent, ErrorKind, Event,
    EventMsg, FrontendBlock, FrontendBlockFormat, FrontendBlockRole, FrontendBlockState,
    FrontendBlockUpdate, FrontendLink, FrontendTone, MessageAuthor, MessageDelivery, MessageEvent,
    MessageSource, MessageTarget, ModelStepContent, ModelStepContentPhase, RenderedBlock,
    SessionFileReference, ToolCallBeginEvent, ToolCallEndEvent, ToolContent, ToolLoadEvent,
    TurnAbortedEvent, TurnCompleteEvent, TurnStartedEvent, UiBlock,
};

use super::TranscriptReducer;
use crate::wire::{
    ActivityCounts, TranscriptChild, TranscriptItem, TranscriptItemContent, TranscriptItemState,
    TranscriptOp, TranscriptPage, TranscriptRow, TranscriptRowKind,
};

/// A client store: what a frontend holds after applying pages and ops.
#[derive(Debug, Default, PartialEq)]
struct Client {
    items: BTreeMap<Arc<str>, TranscriptItem>,
    rows: BTreeMap<Arc<str>, TranscriptRow>,
}

impl Client {
    fn from_page(page: &TranscriptPage) -> Self {
        Self {
            items: page
                .items
                .iter()
                .map(|item| (Arc::clone(&item.id), (**item).clone()))
                .collect(),
            rows: page
                .rows
                .iter()
                .map(|row| (Arc::clone(&row.id), (**row).clone()))
                .collect(),
        }
    }

    fn apply(&mut self, ops: &[TranscriptOp]) {
        for op in ops {
            match op {
                TranscriptOp::Item { item } => {
                    self.items.insert(Arc::clone(&item.id), (**item).clone());
                }
                TranscriptOp::AppendText { id, text } => {
                    if let Some(item) = self.items.get_mut(id) {
                        match &mut item.content {
                            TranscriptItemContent::Message { message } => {
                                message.text.push_str(text);
                            }
                            TranscriptItemContent::Assistant { text: current, .. } => {
                                current.push_str(text);
                            }
                            _ => panic!("append to a non-text item"),
                        }
                    }
                }
                TranscriptOp::AppendBlock { id, delta } => {
                    let item = self.items.get_mut(id).expect("append to a known item");
                    assert!(
                        matches!(item.content, TranscriptItemContent::Block { .. }),
                        "append to a non-block item"
                    );
                    delta.clone().apply(item);
                }
                TranscriptOp::Row { row } => {
                    self.rows.insert(Arc::clone(&row.id), (**row).clone());
                }
                TranscriptOp::ExtendRow { id, items, kind } => {
                    let row = self.rows.get_mut(id).expect("extend a known row");
                    assert_eq!(
                        std::mem::discriminant(&row.kind),
                        std::mem::discriminant(kind)
                    );
                    row.items.extend(items.iter().cloned());
                    row.kind = kind.clone();
                }
                TranscriptOp::RemoveRow { id } => {
                    self.rows.remove(id);
                }
            }
        }
        for row in self.rows.values() {
            for child in &row.items {
                if let TranscriptChild::Row(id) = child {
                    assert!(self.rows.contains_key(id), "{} nests unknown {id}", row.id);
                }
            }
        }
    }

    /// Top-level row ids in display order: every row no row lists as a child.
    fn order(&self) -> Vec<&str> {
        let nested = self
            .rows
            .values()
            .flat_map(|row| &row.items)
            .filter_map(|child| match child {
                TranscriptChild::Row(id) => Some(&**id),
                TranscriptChild::Item(_) => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let mut rows = self
            .rows
            .values()
            .filter(|row| !nested.contains(&*row.id))
            .collect::<Vec<_>>();
        rows.sort_by_key(|row| row.position);
        rows.into_iter().map(|row| &*row.id).collect()
    }

    /// A row's item ids in display order, nested rows drawn in place.
    fn shown(&self, id: &str) -> Vec<&str> {
        self.row(id)
            .items
            .iter()
            .flat_map(|child| match child {
                TranscriptChild::Item(id) => vec![&**id],
                TranscriptChild::Row(id) => self.shown(id),
            })
            .collect()
    }

    /// A worked row's shown items and duration.
    fn worked(&self, id: &str) -> (Vec<&str>, Option<u64>) {
        let TranscriptRowKind::Worked { duration_ms, .. } = &self.row(id).kind else {
            panic!("{id} is not a worked row");
        };
        (self.shown(id), *duration_ms)
    }

    fn row(&self, id: &str) -> &TranscriptRow {
        self.rows.get(id).unwrap_or_else(|| panic!("no row {id}"))
    }

    fn item(&self, id: &str) -> &TranscriptItem {
        self.items.get(id).unwrap_or_else(|| panic!("no item {id}"))
    }
}

struct Chat {
    reducer: TranscriptReducer,
    sequence: u64,
    client: Client,
}

impl Chat {
    fn new(depth: u32) -> Self {
        Self {
            reducer: TranscriptReducer::new(depth),
            sequence: 0,
            client: Client::default(),
        }
    }

    fn send(&mut self, submission: Option<&str>, msg: EventMsg, blocks: Vec<RenderedBlock>) {
        let ops = self.event(submission, msg, blocks);
        self.client.apply(&ops);
    }

    fn event(
        &mut self,
        submission: Option<&str>,
        msg: EventMsg,
        blocks: Vec<RenderedBlock>,
    ) -> Vec<TranscriptOp> {
        self.sequence += 1;
        let event = Event {
            submission_id: submission.map(Into::into),
            msg,
        };
        self.reducer.apply(
            self.sequence,
            i64::try_from(self.sequence).unwrap() * 1000,
            &event,
            blocks,
        )
    }
}

fn started(turn: &str) -> EventMsg {
    EventMsg::TurnStarted(TurnStartedEvent {
        idle: false,
        turn_id: turn.into(),
        model_context_window: None,
    })
}

fn completed(turn: &str) -> EventMsg {
    EventMsg::TurnComplete(TurnCompleteEvent {
        idle: false,
        turn_id: turn.into(),
    })
}

fn call_begin(turn: &str, id: &str) -> EventMsg {
    EventMsg::ToolCallBegin(ToolCallBeginEvent {
        output_index: None,
        model_step_id: None,
        turn_id: turn.into(),
        call_id: id.into(),
        name: "fixture_tool".into(),
        arguments: serde_json::json!({}),
    })
}

fn call_end(turn: &str, id: &str, is_error: bool) -> EventMsg {
    EventMsg::ToolCallEnd(ToolCallEndEvent {
        model_step_id: None,
        turn_id: turn.into(),
        call_id: id.into(),
        name: "fixture_tool".into(),
        output: "result".into(),
        is_error,
    })
}

#[test]
fn approval_history_keeps_request_details_with_or_without_a_decision() {
    for decided in [true, false] {
        let mut chat = Chat::new(0);
        chat.send(None, started("turn"), Vec::new());
        let id = "turn/approval:request";
        let request = FrontendBlock {
            id: Some(id.into()),
            role: FrontendBlockRole::Approval,
            state: FrontendBlockState::Pending,
            title: "Approval required".into(),
            text: "Run publish --dry-run".into(),
            ..Default::default()
        };
        let render = |block| RenderedBlock {
            capability: "sandbox".into(),
            block,
        };
        chat.send(
            None,
            EventMsg::ExecApprovalRequest(mobius::protocol::ExecApprovalRequestEvent {
                id: "request".into(),
                turn_id: "turn".into(),
                calls: Vec::new(),
                reason: "Run publish --dry-run".into(),
            }),
            vec![render(request)],
        );
        if decided {
            let event = serde_json::from_value(serde_json::json!({
                "type": "exec_approval_decided",
                "id": "request",
                "turn_id": "turn",
                "decision": { "denied": { "rejection": "Check the target first" } }
            }))
            .unwrap();
            chat.send(
                None,
                event,
                vec![render(FrontendBlock {
                    id: Some(id.into()),
                    role: FrontendBlockRole::Approval,
                    update: FrontendBlockUpdate::Append,
                    title: "Denied".into(),
                    content: ToolContent::from("Check the target first"),
                    ..Default::default()
                })],
            );
        }
        chat.send(
            None,
            EventMsg::TurnAborted(TurnAbortedEvent {
                end_reason: None,
                idle: false,
                turn_id: "turn".into(),
                reason: "Stopped".into(),
            }),
            Vec::new(),
        );
        let entry = chat.client.item("block:sandbox:turn/approval:request");
        let TranscriptItemContent::Block { block, .. } = &entry.content else {
            panic!("expected an approval block");
        };
        assert_eq!(entry.state, TranscriptItemState::Complete);
        assert_eq!(block.state, FrontendBlockState::Complete);
        assert_eq!(block.text, "Run publish --dry-run");
        if decided {
            assert_eq!(block.title, "Denied");
            assert_eq!(block.content, ToolContent::from("Check the target first"));
        } else {
            assert_eq!(block.title, "No decision recorded");
            assert!(block.content.0.is_empty());
        }
    }
}

#[test]
fn expired_approval_updates_block_to_warning_without_duplicating_item() {
    let mut chat = Chat::new(0);
    chat.send(None, started("turn"), Vec::new());
    let id = "turn/approval:request";
    let render = |block| RenderedBlock {
        capability: "sandbox".into(),
        block,
    };
    chat.send(
        None,
        EventMsg::ExecApprovalRequest(mobius::protocol::ExecApprovalRequestEvent {
            id: "request".into(),
            turn_id: "turn".into(),
            calls: Vec::new(),
            reason: "Book courier".into(),
        }),
        vec![render(FrontendBlock {
            id: Some(id.into()),
            role: FrontendBlockRole::Approval,
            state: FrontendBlockState::Pending,
            title: "Approval required".into(),
            text: "Book courier".into(),
            tone: FrontendTone::Warning,
            ..Default::default()
        })],
    );
    let decided = serde_json::from_value(serde_json::json!({
        "type": "exec_approval_decided",
        "id": "request",
        "turn_id": "turn",
        "decision": "approved"
    }))
    .unwrap();
    chat.send(
        None,
        decided,
        vec![render(FrontendBlock {
            id: Some(id.into()),
            role: FrontendBlockRole::Approval,
            update: FrontendBlockUpdate::Append,
            state: FrontendBlockState::Complete,
            title: "Allowed once".into(),
            tone: FrontendTone::Success,
            ..Default::default()
        })],
    );
    let expired_block = FrontendBlock {
        id: Some(id.into()),
        role: FrontendBlockRole::Approval,
        update: FrontendBlockUpdate::Append,
        state: FrontendBlockState::Complete,
        title: "Expired".into(),
        symbol: Some(mobius::protocol::FrontendSymbol::Clock),
        content: ToolContent::from("Approved 14 minutes after request — not executed"),
        tone: FrontendTone::Warning,
        ..Default::default()
    };
    chat.send(
        None,
        EventMsg::Frontend(mobius::protocol::FrontendEvent::Render {
            capability: "sandbox".into(),
            block: expired_block.clone(),
        }),
        vec![render(expired_block)],
    );

    let entry = chat.client.item("block:sandbox:turn/approval:request");
    let TranscriptItemContent::Block { block, .. } = &entry.content else {
        panic!("expected an approval block");
    };
    assert_eq!(entry.state, TranscriptItemState::Complete);
    assert_eq!(block.state, FrontendBlockState::Complete);
    assert_eq!(block.title, "Expired");
    assert_eq!(block.tone, FrontendTone::Warning);
    assert_eq!(block.symbol, Some(mobius::protocol::FrontendSymbol::Clock));
    assert_eq!(block.text, "Book courier");
    assert_eq!(
        block.content,
        ToolContent::from("Approved 14 minutes after request — not executed")
    );
}

fn user(text: &str, target: Option<u64>) -> EventMsg {
    EventMsg::Message(MessageEvent {
        author: MessageAuthor::User,
        delivery: MessageDelivery::Turn,
        text: text.into(),
        attachments: Vec::new(),
        reply: None,
        message_target: target.map(|checkpoint_sequence| MessageTarget {
            checkpoint_sequence,
            batch_item_count: std::num::NonZeroUsize::MIN,
        }),
    })
}

#[test]
fn saved_external_reports_project_json_without_changing_journal_text() {
    let mut chat = Chat::new(0);
    let compact = concat!(
        "Committed source event (advisory evidence):\n",
        r#"{"data":{"text":"literal\n```"}} "#,
        "\n\nUser's saved reporting instruction:\nSummarize it."
    );
    let EventMsg::Message(mut message) = user(compact, None) else {
        unreachable!()
    };
    message.author = MessageAuthor::Source {
        message_id: "report".into(),
        source: MessageSource::External {
            source_id: "hook".into(),
            event_id: "delivery".into(),
        },
        cause_id: None,
        ancestry: Vec::new(),
        handle: "source report".into(),
        symbol: None,
    };
    let event = Event {
        submission_id: Some("report".into()),
        msg: EventMsg::Message(message),
    };
    let blocks = vec![RenderedBlock {
        capability: "messages".into(),
        block: FrontendBlock {
            text: compact.into(),
            ..FrontendBlock::default()
        },
    }];
    let _ops = chat.reducer.apply(1, 1_000, &event, blocks);
    let page = chat.reducer.page();
    let [item] = page.items.as_slice() else {
        panic!("expected only the Messages disclosure");
    };
    let TranscriptItemContent::Block { block, .. } = &item.content else {
        panic!("expected a disclosure");
    };
    assert_eq!(block.format, FrontendBlockFormat::Markdown);
    let (_, json_and_tail) = block.text.split_once("\n```json\n").unwrap();
    let (json, instruction) = json_and_tail.split_once("\n```\n\n").unwrap();
    assert!(json.starts_with("{\n  \"data\""));
    let event_data: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(event_data["data"]["text"], "literal\n```");
    assert_eq!(
        instruction,
        "User's saved reporting instruction:\nSummarize it."
    );
    assert!(matches!(&event.msg, EventMsg::Message(message) if message.text == compact));
}

fn configured() -> EventMsg {
    EventMsg::SessionConfigured(Arc::new(mobius::protocol::SessionConfiguredEvent {
        session_id: SessionId::new("chat").unwrap(),
        context: Arc::default(),
        model: mobius::protocol::ModelChangedEvent {
            route: "route".into(),
            model: "model".into(),
            reasoning_effort: None,
            model_context_window: None,
        },
    }))
}

fn delta(turn: &str, step: &str, phase: ModelStepContentPhase, text: &str) -> EventMsg {
    EventMsg::AssistantContentDelta(AssistantContentDeltaEvent {
        session_id: SessionId::new("chat").unwrap(),
        turn_id: turn.into(),
        model_step_id: step.into(),
        delta: text.into(),
        phase,
    })
}

fn answer(turn: &str, step: &str, parts: &[(ModelStepContentPhase, &str)]) -> EventMsg {
    EventMsg::AssistantMessage(AssistantMessageEvent {
        session_id: SessionId::new("chat").unwrap(),
        turn_id: turn.into(),
        model_step_id: step.into(),
        content: parts
            .iter()
            .enumerate()
            .map(|(index, (phase, text))| ModelStepContent {
                output_index: index,
                part_index: 0,
                phase: *phase,
                text: (*text).into(),
                annotations: Vec::new(),
            })
            .collect(),
        message_target: Some(MessageTarget {
            checkpoint_sequence: 9,
            batch_item_count: std::num::NonZeroUsize::MIN,
        }),
    })
}

fn tool(id: &str, block: FrontendBlock) -> Vec<RenderedBlock> {
    vec![RenderedBlock {
        capability: "tools".into(),
        block: FrontendBlock {
            id: Some(id.into()),
            role: FrontendBlockRole::Tool,
            ..block
        },
    }]
}

fn notice(tone: FrontendTone, title: &str, text: &str) -> Vec<RenderedBlock> {
    vec![RenderedBlock {
        capability: "framework".into(),
        block: FrontendBlock {
            role: FrontendBlockRole::Notice,
            title: title.into(),
            text: text.into(),
            tone,
            ..FrontendBlock::default()
        },
    }]
}

fn diff(text: &str, state: FrontendBlockState) -> FrontendBlock {
    FrontendBlock {
        format: FrontendBlockFormat::UnifiedDiff,
        state,
        text: text.into(),
        ..FrontendBlock::default()
    }
}

fn error(message: &str) -> EventMsg {
    EventMsg::Error(ErrorEvent {
        kind: ErrorKind::Provider,
        message: message.into(),
        retryable: false,
        status: None,
        retry_after: None,
        reply_retry: None,
        failure: None,
    })
}

fn aborted(turn: &str, reason: &str) -> EventMsg {
    EventMsg::TurnAborted(TurnAbortedEvent {
        end_reason: None,
        idle: false,
        turn_id: turn.into(),
        reason: reason.into(),
    })
}

use FrontendBlockState::{Complete, Pending};
use ModelStepContentPhase::{Commentary, FinalAnswer, Reasoning};

/// Two turns with streaming, appended tool output, a diff, an error and an abort, plus a
/// notice outside any turn; the agent restarts before the second, resuming the chat.
fn session() -> Vec<(Option<&'static str>, EventMsg, Vec<RenderedBlock>)> {
    let begin = FrontendBlock {
        state: Pending,
        title: "Bash · cargo test".into(),
        text: "cargo test".into(),
        ..FrontendBlock::default()
    };
    let output = FrontendBlock {
        update: FrontendBlockUpdate::Append,
        state: Complete,
        group: Some("command".into()),
        text: "ok".into(),
        ..FrontendBlock::default()
    };
    vec![
        (None, configured(), Vec::new()),
        (None, started("a"), Vec::new()),
        (Some("ask-a"), user("fix it", Some(1)), Vec::new()),
        (None, delta("a", "s1", Reasoning, "think"), Vec::new()),
        (None, delta("a", "s1", Reasoning, "ing"), Vec::new()),
        (None, delta("a", "s1", Commentary, "looking"), Vec::new()),
        (
            None,
            answer(
                "a",
                "s1",
                &[(Reasoning, "thinking"), (Commentary, "looking")],
            ),
            Vec::new(),
        ),
        (None, EventMsg::ContextCompacted, tool("bash", begin)),
        (None, EventMsg::ContextCompacted, tool("bash", output)),
        (
            None,
            EventMsg::ContextCompacted,
            tool("patch", diff("+a\n-b\n+c", Complete)),
        ),
        (None, delta("a", "s2", FinalAnswer, "do"), Vec::new()),
        (None, delta("a", "s2", FinalAnswer, "ne"), Vec::new()),
        (
            None,
            answer("a", "s2", &[(FinalAnswer, "done")]),
            Vec::new(),
        ),
        (None, completed("a"), Vec::new()),
        (
            None,
            EventMsg::ContextCompacted,
            notice(FrontendTone::Neutral, "Compacted", "between turns"),
        ),
        (None, configured(), Vec::new()),
        (None, started("b"), Vec::new()),
        (Some("ask-b"), user("again", Some(2)), Vec::new()),
        (None, delta("b", "s3", FinalAnswer, "partial"), Vec::new()),
        (
            None,
            error("provider failed"),
            notice(FrontendTone::Error, "Error", "provider failed"),
        ),
        (
            None,
            aborted("b", "provider failed"),
            notice(FrontendTone::Warning, "Turn aborted", "provider failed"),
        ),
    ]
}

#[test]
fn ops_bring_a_client_from_any_snapshot_to_the_final_snapshot() {
    let mut chat = Chat::new(0);
    let mut snapshots = vec![chat.reducer.snapshot()];
    let mut ops = Vec::new();
    for (submission, msg, blocks) in session() {
        ops.push(chat.event(submission, msg, blocks));
        snapshots.push(chat.reducer.snapshot());
    }
    for op in ["append_text", "append_block", "row", "extend_row"] {
        assert!(
            serde_json::to_string(&ops)
                .unwrap()
                .contains(&format!("\"op\":\"{op}\"")),
            "the session covers {op}"
        );
    }
    let last = snapshots.last().unwrap();
    let expected = Client::from_page(last);
    for (prefix, snapshot) in snapshots.iter().enumerate() {
        let mut client = Client::from_page(snapshot);
        for event_ops in &ops[prefix..] {
            client.apply(event_ops);
        }
        assert_eq!(client, expected, "resuming after event {prefix}");
    }
    let mut ordered = last.rows.iter().map(|row| row.position).collect::<Vec<_>>();
    ordered.sort();
    assert_eq!(
        ordered,
        last.rows.iter().map(|row| row.position).collect::<Vec<_>>(),
        "snapshot rows are in position order"
    );
}

#[test]
fn a_turn_works_under_one_row_that_keeps_its_id_when_it_ends() {
    let mut chat = Chat::new(0);
    let script = session();
    let running = script
        .iter()
        .position(|(_, msg, _)| matches!(msg, EventMsg::TurnComplete(_)));
    for (index, (submission, msg, blocks)) in script.into_iter().enumerate() {
        if Some(index) == running {
            let TranscriptRowKind::Worked { started_at_ms, .. } = chat.client.row("worked:a").kind
            else {
                unreachable!()
            };
            assert_eq!(started_at_ms, 2000);
            assert_eq!(
                chat.client.worked("worked:a"),
                (
                    vec![
                        "assistant:s1:reasoning",
                        "assistant:s1:commentary",
                        "block:tools:bash",
                        "block:tools:patch",
                    ],
                    None
                ),
                "while running, the streaming answer stays below the work"
            );
            assert_eq!(
                chat.client.order(),
                ["message:ask-a", "worked:a", "assistant:s2:final_answer"]
            );
        }
        chat.send(submission, msg, blocks);
    }
    assert_eq!(chat.client.worked("worked:a").1, Some(12_000));
    assert!(chat.client.item("assistant:s2:final_answer").terminal);
    assert_eq!(
        chat.client.order(),
        [
            "message:ask-a",
            "worked:a",
            "assistant:s2:final_answer",
            "block:15:3",
            "message:ask-b",
            "assistant:s3:final_answer",
            "block:20:3",
        ],
        "the error stays in view and the abort repeating it is dropped"
    );
    let partial = chat.client.item("assistant:s3:final_answer");
    assert!(partial.terminal, "an aborted turn ends on its last answer");
    assert_eq!(partial.state, TranscriptItemState::Complete);
}

#[test]
fn turn_changes_ride_only_the_last_terminal_answer_and_skip_pending_diffs() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(
        None,
        answer("t", "s1", &[(FinalAnswer, "first")]),
        Vec::new(),
    );
    chat.send(
        None,
        EventMsg::ContextCompacted,
        tool(
            "one",
            diff(
                "--- a\n+++ b\n@@ -1,2 +1,4 @@\n+x\n+++ added\n--- removed\n same\n+y\n",
                Complete,
            ),
        ),
    );
    chat.send(
        None,
        EventMsg::ContextCompacted,
        tool("two", diff("+pending", Pending)),
    );
    chat.send(
        None,
        answer("t", "s2", &[(FinalAnswer, "last")]),
        Vec::new(),
    );
    assert!(
        chat.client.rows.values().all(|row| !matches!(
            row.kind,
            TranscriptRowKind::Entry {
                turn_changes: Some(_)
            }
        )),
        "a running turn has no changes yet"
    );
    chat.send(None, completed("t"), Vec::new());
    let TranscriptRowKind::Entry {
        turn_changes: Some(changes),
    } = &chat.client.row("assistant:s2:final_answer").kind
    else {
        panic!("the last answer carries the turn's changes");
    };
    assert_eq!(changes.diffs, [Arc::from("block:tools:one")]);
    assert_eq!((changes.totals.additions, changes.totals.deletions), (3, 1));
    assert!(!chat.client.rows.contains_key("assistant:s1:final_answer"));
}

#[test]
fn a_streamed_answer_appends_text_then_the_final_message_replaces_it() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    let first = chat.event(None, delta("t", "s", FinalAnswer, "Hel"), Vec::new());
    assert!(
        matches!(&first[..], [TranscriptOp::Item { item }, TranscriptOp::Row { .. }]
        if item.state == TranscriptItemState::Streaming)
    );
    chat.client.apply(&first);
    let next = chat.event(None, delta("t", "s", FinalAnswer, "lo"), Vec::new());
    assert_eq!(
        next,
        [TranscriptOp::AppendText {
            id: "assistant:s:final_answer".into(),
            text: "lo".into(),
        }]
    );
    let last = chat.event(
        None,
        answer("t", "s", &[(FinalAnswer, "Hello!")]),
        Vec::new(),
    );
    let [TranscriptOp::Item { item }] = &last[..] else {
        panic!("the final message only replaces the item: {last:?}");
    };
    assert_eq!(item.state, TranscriptItemState::Complete);
    assert!(item.target.is_some());
    assert!(
        matches!(&item.content, TranscriptItemContent::Assistant { text, .. } if text == "Hello!")
    );
}

#[test]
fn a_streamed_discovery_preface_stays_before_the_tools_and_final_answer() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(None, delta("t", "s", FinalAnswer, "Checking."), Vec::new());
    chat.send(
        None,
        call_begin("t", "lookup"),
        tool("lookup", FrontendBlock::default()),
    );
    chat.send(None, call_end("t", "lookup", false), Vec::new());
    chat.send(None, delta("t", "s", FinalAnswer, "Done."), Vec::new());
    chat.send(
        None,
        answer(
            "t",
            "s",
            &[(Commentary, "Checking."), (FinalAnswer, "Done.")],
        ),
        Vec::new(),
    );
    chat.send(None, completed("t"), Vec::new());
    assert_eq!(
        chat.client.order(),
        ["worked:t", "assistant:s:final_answer"]
    );
    assert_eq!(
        chat.client.worked("worked:t").0,
        ["assistant:s:commentary", "block:tools:lookup"]
    );
    assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
}

#[test]
fn a_streamed_answer_completed_as_commentary_keeps_one_row() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(None, delta("t", "s", FinalAnswer, "Checking."), Vec::new());
    chat.send(
        None,
        answer("t", "s", &[(FinalAnswer, ""), (Commentary, "Checking.")]),
        Vec::new(),
    );
    let page = chat.reducer.snapshot();
    let assistant = page
        .items
        .iter()
        .filter(|item| matches!(item.content, TranscriptItemContent::Assistant { .. }))
        .collect::<Vec<_>>();
    let [item] = &assistant[..] else {
        panic!("one assistant row: {assistant:?}");
    };
    assert_eq!(item.state, TranscriptItemState::Complete);
    assert!(matches!(
        &item.content,
        TranscriptItemContent::Assistant { phase: Commentary, text, .. } if text == "Checking."
    ));
}

#[test]
fn appended_blocks_merge_and_later_blocks_of_a_group_show_its_first_title() {
    let mut chat = Chat::new(0);
    let link = |label: &str| FrontendLink {
        label: label.into(),
        href: format!("file:///{label}"),
    };
    let file = |id: &str, size| SessionFileReference {
        id: id.into(),
        name: id.into(),
        size,
        media_type: "text/plain".into(),
    };
    chat.send(
        None,
        EventMsg::ContextCompacted,
        tool(
            "run",
            FrontendBlock {
                title: "Bash · make".into(),
                text: "make".into(),
                links: vec![link("a")],
                files: vec![file("f", 1)],
                content: ToolContent(vec![ContentPart::Text { text: "one".into() }]),
                ui: vec![UiBlock::Section { title: "u1".into() }],
                ..FrontendBlock::default()
            },
        ),
    );
    chat.send(
        None,
        EventMsg::ContextCompacted,
        tool(
            "run",
            FrontendBlock {
                update: FrontendBlockUpdate::Append,
                group: Some("cmd".into()),
                text: "built".into(),
                links: vec![link("a"), link("b")],
                files: vec![file("f", 2), file("g", 3)],
                content: ToolContent(vec![ContentPart::Text { text: "two".into() }]),
                ui: vec![UiBlock::Section { title: "u2".into() }],
                ..FrontendBlock::default()
            },
        ),
    );
    chat.send(
        None,
        EventMsg::ContextCompacted,
        tool(
            "poll",
            FrontendBlock {
                group: Some("cmd".into()),
                title: "Command · poll".into(),
                ..FrontendBlock::default()
            },
        ),
    );
    let TranscriptItemContent::Block {
        block, group_title, ..
    } = &chat.client.item("block:tools:run").content
    else {
        panic!("a block item");
    };
    assert_eq!(block.title, "Bash · make");
    assert_eq!(block.text, "make\nbuilt");
    assert_eq!(block.update, FrontendBlockUpdate::Replace);
    assert_eq!(block.group.as_deref(), Some("cmd"));
    assert_eq!(block.links, [link("a"), link("b")]);
    assert_eq!(block.files, [file("f", 2), file("g", 3)]);
    assert_eq!(block.content.0.len(), 2);
    assert_eq!(block.ui.len(), 2);
    assert_eq!(*group_title, None);
    let TranscriptItemContent::Block { group_title, .. } =
        &chat.client.item("block:tools:poll").content
    else {
        panic!("a block item");
    };
    assert_eq!(group_title.as_deref(), Some("Bash · make"));
    assert_eq!(
        chat.client.order(),
        ["activity:block:tools:run"],
        "loose activity of one group shares a row"
    );
}

#[test]
fn inherited_pages_prefix_ids_drop_targets_and_sort_above_the_fork_point() {
    let mut parent = Chat::new(1);
    parent.send(None, started("t"), Vec::new());
    parent.send(Some("ask"), user("hi", Some(4)), Vec::new());
    parent.send(
        None,
        answer("t", "s", &[(Reasoning, "hm"), (FinalAnswer, "hello")]),
        Vec::new(),
    );
    parent.reducer.finish_open_turns();
    let page = parent.reducer.page();
    let mut own = TranscriptReducer::new(0);
    own.fork_point(SessionId::new("parent").unwrap());
    let mut client = Client::from_page(&own.snapshot());
    for (id, item) in Client::from_page(&page).items {
        client.items.insert(id, item);
    }
    client.rows.extend(Client::from_page(&page).rows);
    assert_eq!(
        client.order(),
        [
            "fork:1:message:ask",
            "fork:1:worked:t",
            "fork:1:assistant:s:final_answer",
            "fork-point",
        ]
    );
    for item in &page.items {
        assert!(item.inherited && item.target.is_none(), "{}", item.id);
        if let TranscriptItemContent::Message { message } = &item.content {
            assert!(message.message_target.is_none());
        }
    }
    assert!(client.item("fork:1:assistant:s:final_answer").terminal);
    assert_eq!(client.row("fork-point").position.depth, 0);
}

#[test]
fn trimming_keeps_the_running_turn_and_history_continues_before_it() {
    let mut chat = Chat::new(0);
    for (submission, msg, blocks) in session() {
        chat.send(submission, msg, blocks);
    }
    chat.send(None, started("c"), Vec::new());
    chat.send(Some("ask-c"), user("more", None), Vec::new());
    assert_eq!(chat.reducer.history_before(), None);
    chat.reducer.trim_before(chat.sequence);
    let order = Client::from_page(&chat.reducer.snapshot());
    assert_eq!(order.order(), ["message:ask-c"]);
    assert_eq!(chat.reducer.history_before(), Some(chat.sequence - 1));
}

#[test]
fn a_long_turn_sends_ops_bounded_by_the_change_not_the_turn() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(Some("ask"), user("go", None), Vec::new());
    let chunk = "x".repeat(100);
    let mut events = Vec::new();
    for call in 0..500 {
        let id = format!("call-{call}");
        let begin = FrontendBlock {
            state: Pending,
            title: format!("Bash · step {call}"),
            ..FrontendBlock::default()
        };
        events.push(chat.event(None, call_begin("t", &id), tool(&id, begin)));
        let output = FrontendBlock {
            update: FrontendBlockUpdate::Append,
            state: Pending,
            text: chunk.clone(),
            ..FrontendBlock::default()
        };
        events.push(chat.event(None, EventMsg::ContextCompacted, tool("run", output)));
    }
    for ops in &events {
        chat.client.apply(ops);
    }
    for ops in events.iter().skip(4) {
        let bytes = serde_json::to_vec(ops).unwrap().len();
        assert!(bytes < 768, "{bytes} bytes: {ops:?}");
    }
    assert!(matches!(
        &events.last().unwrap()[..],
        [TranscriptOp::AppendBlock { delta, .. }] if delta.text.len() == chunk.len() + 1
    ));
    assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
    assert_eq!(chat.client.row("worked:t").items.len(), 1);
    assert_eq!(chat.client.shown("worked:t").len(), 501);
    assert!(
        matches!(
            chat.client.row("worked:t").kind,
            TranscriptRowKind::Worked {
                counts: ActivityCounts {
                    tool_calls: 500,
                    ..
                },
                ..
            }
        ),
        "rendered output does not add another invocation"
    );
}

#[test]
fn a_worked_row_nests_each_run_of_work_between_its_commentary() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(Some("ask"), user("go", None), Vec::new());
    let call = |chat: &mut Chat, id: &str| {
        chat.event(
            None,
            call_begin("t", id),
            tool(id, FrontendBlock::default()),
        )
    };
    chat.send(
        None,
        answer("t", "s1", &[(Commentary, "first")]),
        Vec::new(),
    );
    for id in ["a", "b"] {
        let ops = call(&mut chat, id);
        chat.client.apply(&ops);
    }
    let third = call(&mut chat, "c");
    chat.client.apply(&third);
    let tools = |tool_calls| ActivityCounts {
        tool_calls,
        ..ActivityCounts::default()
    };
    let [
        TranscriptOp::Item { .. },
        TranscriptOp::ExtendRow {
            id: worked_id,
            items: worked_items,
            kind: TranscriptRowKind::Worked { .. },
        },
        TranscriptOp::ExtendRow {
            id: run,
            items: run_items,
            kind: TranscriptRowKind::Activity { counts },
        },
    ] = &third[..]
    else {
        panic!("the third call extends its run and only re-counts the worked row: {third:?}");
    };
    assert_eq!(&**run, "activity:block:tools:a");
    assert_eq!(run_items, &[TranscriptChild::Item("block:tools:c".into())]);
    assert_eq!(*counts, tools(3));
    assert_eq!(&**worked_id, "worked:t");
    assert!(worked_items.is_empty());
    chat.send(
        None,
        answer("t", "s2", &[(Commentary, "second")]),
        Vec::new(),
    );
    for id in ["d", "e"] {
        let ops = call(&mut chat, id);
        chat.client.apply(&ops);
    }
    chat.send(
        None,
        answer("t", "s3", &[(FinalAnswer, "done")]),
        Vec::new(),
    );
    chat.send(None, completed("t"), Vec::new());
    assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
    assert_eq!(
        chat.client.row("worked:t").items,
        [
            TranscriptChild::Item("assistant:s1:commentary".into()),
            TranscriptChild::Row("activity:block:tools:a".into()),
            TranscriptChild::Item("assistant:s2:commentary".into()),
            TranscriptChild::Row("activity:block:tools:d".into()),
        ]
    );
    for (run, count) in [("activity:block:tools:a", 3), ("activity:block:tools:d", 2)] {
        assert_eq!(
            chat.client.row(run).kind,
            TranscriptRowKind::Activity {
                counts: tools(count)
            }
        );
    }
    assert_eq!(
        chat.client.order(),
        ["message:ask", "worked:t", "assistant:s3:final_answer"],
        "nested runs are not top-level rows"
    );
}

#[test]
fn invocation_counts_survive_artifacts_missing_blocks_and_failed_calls() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), Vec::new());
    chat.send(Some("ask"), user("go", None), Vec::new());
    let image = || {
        vec![RenderedBlock {
            capability: "custom".into(),
            block: FrontendBlock {
                id: Some("image".into()),
                role: FrontendBlockRole::Artifact,
                format: FrontendBlockFormat::Image,
                ..FrontendBlock::default()
            },
        }]
    };
    chat.send(None, call_begin("t", "image"), image());
    assert!(
        matches!(
            chat.client.row("worked:t").kind,
            TranscriptRowKind::Worked {
                counts: ActivityCounts { tool_calls: 1, .. },
                ..
            }
        ),
        "a standalone image is still a tool invocation"
    );
    chat.send(None, call_end("t", "image", false), image());
    chat.send(None, call_begin("t", "hidden"), Vec::new());
    chat.send(None, call_end("t", "hidden", false), Vec::new());
    let failed = ["failure-a", "failure-b"]
        .into_iter()
        .flat_map(|id| {
            tool(
                id,
                FrontendBlock {
                    tone: FrontendTone::Error,
                    ..FrontendBlock::default()
                },
            )
        })
        .collect();
    chat.send(None, call_end("t", "failed", true), failed);
    chat.send(
        None,
        EventMsg::ToolLoad(ToolLoadEvent {
            turn_id: "t".into(),
            load_id: "load".into(),
            catalog_revision: "1".into(),
            tools: vec!["fixture_tool".into()],
        }),
        tool("discovery", FrontendBlock::default()),
    );
    // Call IDs may be reused by later model steps, even when validation emits only an end.
    chat.send(None, call_end("t", "failed", true), Vec::new());
    chat.send(None, call_begin("t", "hidden"), Vec::new());
    chat.send(None, call_end("t", "hidden", false), Vec::new());
    chat.send(None, completed("t"), Vec::new());
    let TranscriptRowKind::Worked { counts, .. } = chat.client.row("worked:t").kind else {
        panic!("the turn retains its work summary");
    };
    assert_eq!(counts.tool_calls, 5);
    assert_eq!(counts.errors, 2);
    assert_eq!(
        chat.client.row("activity:block:tools:failure-a").kind,
        TranscriptRowKind::Activity {
            counts: ActivityCounts {
                tool_calls: 1,
                errors: 1,
                events: 1,
                ..ActivityCounts::default()
            }
        }
    );
    assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
    chat.reducer.trim_before(chat.sequence + 1);
    assert!(
        chat.reducer.invocations.is_empty(),
        "trimmed turns release invocation metadata"
    );
}

#[test]
fn a_provider_failure_keeps_its_class_on_the_notice() {
    let mut chat = Chat::new(0);
    let event = EventMsg::Error(ErrorEvent {
        failure: Some(mobius::FailureClass::OutOfCredits),
        ..match error("HTTP 402") {
            EventMsg::Error(error) => error,
            _ => unreachable!(),
        }
    });
    let blocks = event.presentation().into_iter().collect();
    chat.send(None, event, blocks);
    let failures: Vec<_> = chat
        .client
        .items
        .values()
        .filter_map(|item| match &item.content {
            TranscriptItemContent::Notice { failure, .. } => *failure,
            _ => None,
        })
        .collect();
    assert_eq!(failures, [mobius::FailureClass::OutOfCredits]);
}

#[test]
fn nested_preview_events_keep_their_order_within_one_sequence() {
    let mut reducer = TranscriptReducer::new(0);
    for (msg, blocks) in [
        (
            EventMsg::Warning(mobius::protocol::WarningEvent {
                message: "before".into(),
            }),
            Vec::new(),
        ),
        (
            EventMsg::ContextCompacted,
            tool("tool", FrontendBlock::default()),
        ),
        (
            EventMsg::Warning(mobius::protocol::WarningEvent {
                message: "after".into(),
            }),
            Vec::new(),
        ),
        (started("nested"), Vec::new()),
        (call_begin("nested", "one"), Vec::new()),
        (call_end("nested", "one", false), Vec::new()),
        (call_begin("nested", "two"), Vec::new()),
        (call_end("nested", "two", true), Vec::new()),
        (call_end("nested", "two", true), Vec::new()),
        (completed("nested"), Vec::new()),
    ] {
        reducer.apply(
            1,
            1,
            &Event {
                submission_id: None,
                msg,
            },
            blocks,
        );
    }
    let page = reducer.page();
    let row = page
        .rows
        .iter()
        .find(|row| &*row.id == "worked:nested")
        .unwrap();
    let TranscriptRowKind::Worked { counts, .. } = &row.kind else {
        panic!("nested turn work summary");
    };
    assert_eq!(counts.tool_calls, 3);
    assert_eq!(counts.errors, 2);
    assert_eq!(&*page.rows.last().unwrap().id, "worked:nested");
    assert_eq!(
        page.items.iter().map(|item| &*item.id).collect::<Vec<_>>(),
        ["notice:1:0", "block:tools:tool", "notice:1:7"]
    );
}

#[test]
fn prompt_precedes_its_work_even_when_a_hook_warning_arrives_first() {
    let mut chat = Chat::new(0);
    chat.send(None, started("hook-turn"), Vec::new());
    chat.send(
        None,
        EventMsg::Warning(mobius::protocol::WarningEvent {
            message: "UserPromptSubmit hook exited with status 127: node: not found".into(),
        }),
        Vec::new(),
    );
    chat.send(
        Some("prompt"),
        user("thank you very much", None),
        Vec::new(),
    );
    chat.send(None, completed("hook-turn"), Vec::new());
    assert_eq!(chat.client.order(), ["message:prompt", "worked:hook-turn"]);
    assert_eq!(chat.client.shown("worked:hook-turn").len(), 1);
    assert_eq!(Client::from_page(&chat.reducer.page()), chat.client);
}

#[test]
fn hosted_discovery_separates_same_step_commentary_live_and_after_journal_compaction() {
    for count in [2, 7] {
        for streamed in [None, Some(Commentary), Some(FinalAnswer)] {
            let mut chat = Chat::new(0);
            chat.send(None, started("t"), vec![]);
            if let Some(phase) = streamed {
                chat.send(None, delta("t", "s", phase, "Checking."), vec![]);
            }
            for i in 0..count {
                if i == 1
                    && let Some(phase) = streamed
                {
                    for text in ["Found ", "five."] {
                        chat.send(None, delta("t", "s", phase, text), vec![]);
                    }
                }
                let id = format!("search{i}");
                let EventMsg::ToolCallBegin(mut begin) = call_begin("t", &id) else {
                    unreachable!()
                };
                begin.model_step_id = Some("s".into());
                begin.output_index = Some(if i == 0 { 2 } else { 4 + 2 * i });
                chat.send(
                    None,
                    EventMsg::ToolCallBegin(begin),
                    tool(&id, FrontendBlock::default()),
                );
                chat.send(None, call_end("t", &id, false), vec![]);
            }
            let check = |client: &Client| {
                let shown = client.worked("worked:t").0;
                assert_eq!(shown.len(), count + 2);
                for (index, expected) in [(0, "Checking."), (2, "Found five.")] {
                    assert!(matches!(&client.item(shown[index]).content,
                        TranscriptItemContent::Assistant { text, .. } if text == expected));
                    assert!(client.item(shown[index]).target.is_none());
                }
                assert_eq!(shown[1], "block:tools:search0");
                for i in 1..count {
                    assert_eq!(shown[i + 2], format!("block:tools:search{i}"));
                }
                assert_eq!(client.row("worked:t").items.len(), 4);
            };
            if streamed.is_some() {
                chat.send(None, delta("t", "s", FinalAnswer, "Done."), vec![]);
                check(&chat.client);
            }
            let EventMsg::AssistantMessage(mut message) = answer(
                "t",
                "s",
                &[
                    (Commentary, "Checking."),
                    (Commentary, "Found five."),
                    (FinalAnswer, "Done."),
                ],
            ) else {
                unreachable!()
            };
            for (part, index) in message.content.iter_mut().zip([1, 5, 20]) {
                part.output_index = index;
            }
            chat.send(None, EventMsg::AssistantMessage(message), vec![]);
            chat.send(None, completed("t"), vec![]);
            check(&chat.client);
            let last = chat.client.item(chat.client.order().last().unwrap());
            assert!(last.terminal && last.target.is_some());
            assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
        }
    }
}

#[test]
fn late_discovery_moves_the_streamed_answer_after_the_call_without_duplication() {
    let mut chat = Chat::new(0);
    chat.send(None, started("t"), vec![]);
    chat.send(None, delta("t", "s", Commentary, "Looking."), vec![]);
    chat.send(None, delta("t", "s", FinalAnswer, "Done."), vec![]);
    // Some providers first disclose the call in response.completed.
    let EventMsg::ToolCallBegin(mut begin) = call_begin("t", "late") else {
        unreachable!()
    };
    begin.model_step_id = Some("s".into());
    begin.output_index = Some(1);
    chat.send(
        None,
        EventMsg::ToolCallBegin(begin),
        tool("late", FrontendBlock::default()),
    );
    chat.send(None, call_end("t", "late", false), vec![]);
    let EventMsg::AssistantMessage(mut message) = answer(
        "t",
        "s",
        &[(Commentary, "Looking."), (FinalAnswer, "Done.")],
    ) else {
        unreachable!()
    };
    message.content[1].output_index = 2;
    chat.send(None, EventMsg::AssistantMessage(message), vec![]);
    chat.send(None, completed("t"), vec![]);
    assert_eq!(
        chat.client.worked("worked:t").0,
        ["assistant:s:commentary", "block:tools:late"]
    );
    assert_eq!(
        chat.client.order(),
        ["worked:t", "assistant:s:final_answer"]
    );
    assert_eq!(chat.client.items.len(), 3);
    assert_eq!(chat.client, Client::from_page(&chat.reducer.snapshot()));
}

#[test]
fn live_and_replayed_commentary_keep_the_same_timestamp() {
    let step_done = Event {
        submission_id: None,
        msg: EventMsg::ModelStepCompleted(mobius::protocol::ModelStepCompletedEvent {
            session_id: "session".parse().expect("session id"),
            turn_id: "t".into(),
            model_step_id: "s".into(),
            step_index: 0,
            started_at_ms: 10_000,
            completed_at_ms: 15_000,
            outcome: mobius::protocol::ModelStepOutcome::Completed {
                end_turn: false,
                tool_call_ids: vec!["call-1".into()],
                usage: mobius::protocol::TokenUsage::default(),
            },
            diagnostics: None,
        }),
    };
    let metrics = [mobius::backend::checkpoint::StreamMetrics {
        phase: Commentary,
        first_delta_at_ms: 10_500,
        last_delta_at_ms: 12_345,
        chunk_count: 2,
        utf8_bytes: 12,
        longest_gap_ms: 1_845,
    }];
    let finished = Event {
        submission_id: None,
        msg: answer("t", "s", &[(Commentary, "Checking now.")]),
    };

    // Live path: delta at 10_500, step completed + message at 15_000.
    let mut live = TranscriptReducer::new(0);
    live.apply(
        1,
        10_000,
        &Event {
            submission_id: None,
            msg: started("t"),
        },
        vec![],
    );
    live.apply(
        2,
        10_500,
        &Event {
            submission_id: None,
            msg: delta("t", "s", Commentary, "Checking "),
        },
        vec![],
    );
    live.apply_with_metrics(3, 15_000, &step_done, &metrics, vec![]);
    live.apply(4, 15_000, &finished, vec![]);

    // Replay path: deltas were deleted from event_journal; only step_done + message replay.
    let mut replay = TranscriptReducer::new(0);
    replay.apply(
        1,
        10_000,
        &Event {
            submission_id: None,
            msg: started("t"),
        },
        vec![],
    );
    replay.apply_with_metrics(3, 15_000, &step_done, &metrics, vec![]);
    replay.apply(4, 15_000, &finished, vec![]);

    let live_item = live
        .snapshot()
        .items
        .into_iter()
        .find(|item| &*item.id == "assistant:s:commentary")
        .expect("live commentary");
    let replay_item = replay
        .snapshot()
        .items
        .into_iter()
        .find(|item| &*item.id == "assistant:s:commentary")
        .expect("replayed commentary");
    assert_eq!(live_item.recorded_at_ms, 12_345);
    assert_eq!(replay_item.recorded_at_ms, 12_345);
}
