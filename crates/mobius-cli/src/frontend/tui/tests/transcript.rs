use super::support::*;
use super::*;

fn source_notice(source_id: &str) -> (MessageEvent, RenderedBlock) {
    use mobius::middleware::{Middleware, messages::Messages};

    let message = MessageEvent {
        author: MessageAuthor::Source {
            source: mobius::protocol::MessageSource::External {
                source_id: source_id.into(),
                event_id: "command-1".into(),
            },
            message_id: "notice-1".into(),
            handle: "background-command".into(),
            cause_id: None,
            ancestry: Vec::new(),
            symbol: None,
        },
        delivery: MessageDelivery::Steer,
        text: "Background command `make`\nexited 7.\x07".into(),
        attachments: Vec::new(),
        reply: None,
        message_target: None,
    };
    let messages = Messages::default();
    let block = messages
        .render(&EventMsg::Message(message.clone()), "session")
        .expect("external message block");
    (
        message,
        RenderedBlock {
            capability: messages.name().into(),
            block,
        },
    )
}

fn block_item(mut item: TranscriptItem, rendered: RenderedBlock) -> Arc<TranscriptItem> {
    let id = rendered.block.id.as_deref().expect("stable block ID");
    item.id = format!("block:{}:{id}", rendered.capability).into();
    item.content = TranscriptItemContent::Block {
        capability: rendered.capability.into(),
        block: rendered.block,
        group_title: None,
    };
    Arc::new(item)
}

#[test]
fn background_command_notices_are_snapshot_only_on_replay_and_live_arrival() {
    let (message, rendered) = source_notice("background-command");
    let mut page = message_page(&[""]);
    let item = Arc::make_mut(&mut page.items[0]);
    item.content = TranscriptItemContent::Message {
        message: message.clone(),
    };
    let live = block_item(item.clone(), rendered);
    page.items.push(Arc::clone(&live));
    let mut state = state();
    events::handle_gateway_history(&mut state, page.clone(), Evict::Oldest);
    events::handle_gateway_event(
        &mut state,
        recorded(EventMsg::Message(message), None),
        vec![mobius_gateway::wire::TranscriptOp::Item { item: live }],
        true,
    );
    assert!(state.transcript.is_empty());
    assert!(state.block_items.is_empty());

    let mut record = preview_record("saved", "p1", FrontendPreviewUpdate::Replace, &[], None);
    record.preview = Some(page);
    state.preview_request_id = Some("preview-request".into());
    gateway_event(&mut state, record, true);
    let entries = &snapshot(&state).transcript;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tone, TranscriptTone::BackgroundCommand);
    assert_eq!(entries[0].text, "Background command `make`\nexited 7.");
}

#[test]
fn background_command_label_is_not_inferred_from_text_handle_or_foreign_block_id() {
    let mut state = state();
    let (message, ordinary) = source_notice("background-command:external");
    let (_, mut foreign) = source_notice("background-command");
    foreign.capability = "other".into();
    let mut page = message_page(&[""]);
    let template = Arc::unwrap_or_clone(page.items.pop().unwrap());
    events::handle_gateway_event(
        &mut state,
        recorded(EventMsg::Message(message), None),
        [ordinary, foreign]
            .into_iter()
            .map(|block| mobius_gateway::wire::TranscriptOp::Item {
                item: block_item(template.clone(), block),
            })
            .collect(),
        true,
    );

    assert_eq!(state.transcript.len(), 2);
    for entry in &state.transcript {
        assert_eq!(entry.tone, TranscriptTone::Neutral);
        assert_eq!(
            entry.title.as_deref(),
            Some("Message received from @background-command")
        );
    }
}

#[test]
fn transcript_keeps_a_bounded_recent_window() {
    let mut state = state();
    state.transcript.clear();
    for index in 0..=MAX_TRANSCRIPT_ENTRIES {
        state.push_entry(format!("message {index}"), TranscriptTone::Neutral);
    }

    assert_eq!(state.transcript.len(), MAX_TRANSCRIPT_ENTRIES);
    assert_eq!(
        state.transcript.front().map(|entry| entry.text.as_str()),
        Some("message 1")
    );
}

#[test]
fn gateway_block_appends_extend_the_drawn_entry() {
    use mobius_gateway::wire::{BlockDelta, TranscriptOp};
    let mut state = state();
    let file = |size| SessionFileReference {
        id: "f".into(),
        name: "f".into(),
        size,
        media_type: "text/plain".into(),
    };
    let item = TranscriptItem {
        id: "block:tools:run".into(),
        turn_id: None,
        recorded_at_ms: 0,
        state: TranscriptItemState::Pending,
        terminal: false,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Block {
            capability: "tools".into(),
            block: FrontendBlock {
                id: Some("run".into()),
                state: mobius::protocol::FrontendBlockState::Pending,
                role: FrontendBlockRole::Tool,
                title: "Bash · make".into(),
                text: "make".into(),
                files: vec![file(1)],
                ..FrontendBlock::default()
            },
            group_title: None,
        },
    };
    let event = || recorded(EventMsg::ContextCompacted, None);
    events::handle_gateway_event(
        &mut state,
        event(),
        vec![TranscriptOp::Item {
            item: Arc::new(item),
        }],
        true,
    );
    events::handle_gateway_event(
        &mut state,
        event(),
        vec![TranscriptOp::AppendBlock {
            id: "block:tools:run".into(),
            delta: BlockDelta {
                text: "\nbuilt".into(),
                files: vec![file(2)],
                state: Some(mobius::protocol::FrontendBlockState::Complete),
                ..BlockDelta::default()
            },
        }],
        true,
    );
    let entry = state.transcript.back().expect("the block entry");
    assert_eq!(
        (entry.text.as_str(), entry.detail.as_deref(), entry.pending),
        ("make\nbuilt\n[file] f · text/plain · 2 bytes", None, false),
        "the file is replaced by id, as reopening the chat shows it"
    );
}

#[test]
fn older_history_at_the_cap_stays_shown_and_evicted_blocks_are_forgotten() {
    let block = |id: &str| {
        Arc::new(TranscriptItem {
            id: format!("block:tools:{id}").into(),
            turn_id: None,
            recorded_at_ms: 0,
            state: TranscriptItemState::Complete,
            terminal: false,
            starts_turn: false,
            resumed: false,
            inherited: false,
            target: None,
            content: TranscriptItemContent::Block {
                capability: "tools".into(),
                block: FrontendBlock {
                    id: Some(id.into()),
                    role: FrontendBlockRole::Tool,
                    text: id.into(),
                    ..FrontendBlock::default()
                },
                group_title: None,
            },
        })
    };
    let mut state = state();
    state.transcript.clear();
    for index in 1..MAX_TRANSCRIPT_ENTRIES {
        state.push_entry(format!("message {index}"), TranscriptTone::Neutral);
    }
    events::handle_gateway_event(
        &mut state,
        recorded(EventMsg::ContextCompacted, None),
        vec![mobius_gateway::wire::TranscriptOp::Item {
            item: block("newest"),
        }],
        true,
    );
    assert_eq!(state.transcript.len(), MAX_TRANSCRIPT_ENTRIES);

    let mut page = message_page(&["older"]);
    page.items.push(block("older"));
    events::handle_gateway_history(&mut state, page, Evict::Newest);

    assert_eq!(state.transcript.len(), MAX_TRANSCRIPT_ENTRIES);
    assert_eq!(
        state.transcript.front().map(|entry| entry.text.as_str()),
        Some("› older")
    );
    let remembered: Vec<&str> = state.block_items.keys().map(|id| &**id).collect();
    assert_eq!(
        remembered,
        ["block:tools:older"],
        "only shown blocks take appends"
    );
}

#[test]
fn a_snapshot_answer_continues_under_the_same_item_id() {
    use mobius::protocol::{AssistantContentDeltaEvent, AssistantMessageEvent};
    use mobius_gateway::wire::TranscriptOp;

    let mut state = state();
    let mut item = TranscriptItem {
        id: "assistant:step:final_answer".into(),
        turn_id: Some("turn".into()),
        recorded_at_ms: 0,
        state: TranscriptItemState::Streaming,
        terminal: false,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Assistant {
            phase: ModelStepContentPhase::FinalAnswer,
            text: "Hel".into(),
            annotations: Vec::new(),
        },
    };
    events::handle_gateway_history(
        &mut state,
        TranscriptPage {
            items: vec![Arc::new(item.clone())],
            rows: Vec::new(),
        },
        Evict::Oldest,
    );
    assert!(state.transcript.front().unwrap().pending);
    events::handle_gateway_event(
        &mut state,
        recorded(
            EventMsg::AssistantContentDelta(AssistantContentDeltaEvent {
                session_id: mobius::SessionId::new("session").unwrap(),
                turn_id: "turn".into(),
                model_step_id: "step".into(),
                phase: ModelStepContentPhase::FinalAnswer,
                delta: "lo".into(),
            }),
            None,
        ),
        vec![TranscriptOp::AppendText {
            id: Arc::clone(&item.id),
            text: "lo".into(),
        }],
        true,
    );
    assert_eq!(state.transcript.len(), 1);
    assert_eq!(state.transcript.front().unwrap().text, "Hello");
    item.state = TranscriptItemState::Complete;
    item.content = TranscriptItemContent::Assistant {
        phase: ModelStepContentPhase::FinalAnswer,
        text: "Hello!".into(),
        annotations: Vec::new(),
    };
    events::handle_gateway_event(
        &mut state,
        recorded(
            EventMsg::AssistantMessage(AssistantMessageEvent {
                session_id: mobius::SessionId::new("session").unwrap(),
                turn_id: "turn".into(),
                model_step_id: "step".into(),
                content: vec![ModelStepContent {
                    output_index: 0,
                    part_index: 0,
                    phase: ModelStepContentPhase::FinalAnswer,
                    text: "Hello!".into(),
                    annotations: Vec::new(),
                }],
                message_target: None,
            }),
            None,
        ),
        vec![TranscriptOp::Item {
            item: Arc::new(item),
        }],
        true,
    );
    assert_eq!(state.transcript.len(), 1);
    assert_eq!(state.transcript.front().unwrap().text, "Hello!");
    assert!(!state.transcript.front().unwrap().pending);
}

#[test]
fn an_authentication_failure_shows_once_with_the_login_hint() {
    use mobius::protocol::{ErrorEvent, ErrorKind, TurnAbortedEvent};
    let mut state = state();
    state.transcript.clear();
    let message = "authentication error: the selected provider is not configured";
    let error = EventMsg::Error(ErrorEvent {
        kind: ErrorKind::Authentication,
        message: message.into(),
        retryable: false,
        status: None,
        retry_after: None,
        reply_retry: None,
        failure: None,
    });
    let aborted = EventMsg::TurnAborted(TurnAbortedEvent {
        end_reason: None,
        idle: false,
        turn_id: "turn".into(),
        reason: message.into(),
    });
    for event in [error, aborted] {
        let blocks = event.presentation().into_iter().collect();
        state.handle_agent_event(event, blocks);
    }

    let texts: Vec<&str> = state
        .transcript
        .iter()
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(
        texts,
        [message, "set up or switch the provider with /login"]
    );
}

#[test]
fn control_only_assistant_item_does_not_overwrite_previous_entry() {
    use mobius::protocol::ModelStepContentPhase;
    use mobius_gateway::wire::{TranscriptItem, TranscriptItemContent, TranscriptItemState};

    let mut state = state();
    state.transcript.clear();
    state.push("existing reply", TranscriptTone::Assistant);
    let original_id = BlockKey {
        capability: "assistant".into(),
        value: "keep-id".into(),
    };
    state.transcript[0].id = Some(original_id.clone());

    let control_only = TranscriptItem {
        id: "empty-after-strip".into(),
        turn_id: Some("turn".into()),
        recorded_at_ms: 0,
        state: TranscriptItemState::Streaming,
        terminal: false,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Assistant {
            phase: ModelStepContentPhase::Reasoning,
            text: "\x1b\x00\x07".into(),
            annotations: Vec::new(),
        },
    };
    events::handle_gateway_event(
        &mut state,
        recorded(
            EventMsg::AssistantContentDelta(mobius::protocol::AssistantContentDeltaEvent {
                session_id: mobius::SessionId::new("session").unwrap(),
                turn_id: "turn".into(),
                model_step_id: "step".into(),
                phase: ModelStepContentPhase::Reasoning,
                delta: "\x1b\x00\x07".into(),
            }),
            None,
        ),
        vec![mobius_gateway::wire::TranscriptOp::Item {
            item: Arc::new(control_only),
        }],
        true,
    );
    assert_eq!(state.transcript.len(), 1);
    assert_eq!(state.transcript[0].text, "existing reply");
    assert_eq!(state.transcript[0].id.as_ref(), Some(&original_id));
    assert!(!state.transcript[0].pending);
}
