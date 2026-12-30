use super::support::*;
use super::*;

#[test]
fn gateway_history_prepends_earlier_messages() {
    let mut state = state();
    state.push("newest", TranscriptTone::Assistant);

    events::handle_gateway_history(&mut state, message_page(&["oldest"]), Evict::Oldest);

    assert_eq!(
        state
            .transcript
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>(),
        ["› oldest", "newest"]
    );
}

#[test]
fn historical_background_notice_is_labeled_and_fully_visible() {
    let mut state = state();
    state.push(
        "command finished\n**literal notice**",
        TranscriptTone::BackgroundCommand,
    );
    let lines = view::transcript_lines(state.transcript.iter_mut(), 80);
    assert_eq!(
        lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "Background command",
            "command finished",
            "**literal notice**"
        ]
    );
}

#[test]
fn transcript_text_strips_terminal_control_characters() {
    let mut state = state();
    state.push("unsafe \u{1b}[31mred\u{1b}[0m", TranscriptTone::Warning);

    assert_eq!(
        state.transcript.back().expect("entry").text,
        "unsafe [31mred[0m"
    );
}

#[test]
fn widget_updates_share_bounded_text_and_follow_overlay_slots() {
    use FrontendSlot::{Attention, Navigation};
    use mobius::protocol::FrontendEvent;
    let mut state = state();
    let initial = Arc::new(FrontendWidget::new("view", Navigation, "initial"));
    state.capability_overlay = Some(CapabilityOverlay::from_widgets(
        String::new(),
        vec![("cap".into(), initial)],
    ));
    let update = |state: &mut TuiState, slot, text: String| {
        let event = FrontendEvent::Widget {
            capability: "cap".into(),
            item: Arc::new(FrontendWidget::new("view", slot, text)),
        };
        state.handle_agent_event(EventMsg::Frontend(event), vec![]);
    };
    let long = format!("\x1b{}", "x".repeat(MAX_ENTRY_BYTES + 1));
    update(&mut state, Navigation, long);
    let widget = state
        .capability_overlay
        .as_ref()
        .and_then(CapabilityOverlay::open_widget)
        .unwrap();
    assert!(std::ptr::eq(widget, state.widgets[0].1.as_ref()));
    assert_eq!(
        widget.text,
        format!("{}\n[display truncated]", "x".repeat(MAX_ENTRY_BYTES))
    );
    update(&mut state, Attention, "moved".into());
    assert!(
        state
            .capability_overlay
            .as_ref()
            .unwrap()
            .open_widget()
            .is_none()
    );
    assert_eq!(state.widgets[0].1.slot, Attention);
    let remove = FrontendEvent::RemoveWidget {
        capability: "cap".into(),
        id: "view".into(),
    };
    state.handle_agent_event(EventMsg::Frontend(remove), vec![]);
    assert!(state.widgets.is_empty());
}

#[test]
fn reader_matches_cold_layout_and_snapshot_matches_full_paragraph() {
    use ratatui::layout::Rect;
    use ratatui::text::Text;
    use ratatui::widgets::{Block, Paragraph, Wrap};

    fn assert_cells(
        actual: &Terminal<TestBackend>,
        reference: &Terminal<TestBackend>,
        area: Rect,
        label: &str,
    ) {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                assert_eq!(
                    actual.backend().buffer()[(x, y)],
                    reference.backend().buffer()[(x, y)],
                    "cell mismatch at ({x}, {y}), {label}"
                );
            }
        }
    }

    fn compare_chat(
        actual: &mut TuiState,
        reference: &mut TuiState,
        catalog: &UiCatalog,
        width: u16,
        height: u16,
        scroll: usize,
        label: &str,
    ) {
        actual.transcript_viewport.scroll = scroll;
        reference.transcript_viewport.scroll = scroll;
        let mut actual_terminal =
            Terminal::new(TestBackend::new(width, height)).expect("actual terminal");
        actual_terminal
            .draw(|frame| view::render(frame, actual, catalog))
            .expect("actual draw");

        let area = Rect::new(
            0,
            0,
            width,
            actual.transcript_viewport.page_height().try_into().unwrap(),
        );
        // Rebuild every cached entry without discarding the logical reading position.
        reference.reader.invalidate_layouts();
        let mut reference_terminal =
            Terminal::new(TestBackend::new(width, height)).expect("reference terminal");
        reference_terminal
            .draw(|frame| {
                view::render(frame, reference, catalog);
            })
            .expect("reference draw");

        assert_cells(&actual_terminal, &reference_terminal, area, label);
        assert_eq!(
            actual.transcript_viewport.content_height, reference.transcript_viewport.content_height,
            "chat content height mismatch, {label}"
        );
        assert_eq!(
            actual.transcript_viewport.effective_scroll(),
            reference.transcript_viewport.effective_scroll(),
            "chat scroll mismatch, {label}"
        );
    }

    fn compare_snapshot(
        actual: &mut TuiState,
        reference: &mut TuiState,
        width: u16,
        height: u16,
        scroll: usize,
        label: &str,
    ) {
        let actual_preview = actual.preview.as_mut().expect("actual preview");
        let preview = reference.preview.as_mut().expect("reference preview");
        actual_preview.viewport.scroll = scroll;
        preview.viewport.scroll = scroll;
        let mut actual_terminal =
            Terminal::new(TestBackend::new(width, height)).expect("actual preview terminal");
        actual_terminal
            .draw(|frame| view::render_overlay(frame, actual, frame.area()))
            .expect("actual preview draw");

        let area = crate::frontend::popup::centered_area(Rect::new(0, 0, width, height), 92, 88);
        let inner = Block::bordered().inner(area);
        let PreviewContent::Snapshot(snapshot) = &mut preview.content else {
            panic!("expected historical snapshot");
        };
        let mut lines = view::transcript_lines(snapshot.transcript.iter_mut(), inner.width);
        if lines.is_empty() {
            lines.push(Line::styled(
                "No transcript events.",
                current().style(Role::Muted),
            ));
        }
        let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
        let rendered_lines = paragraph.line_count(inner.width);
        preview
            .viewport
            .update(rendered_lines, usize::from(inner.height));
        let paragraph_scroll = preview.viewport.effective_scroll();
        let paragraph_scroll = u16::try_from(paragraph_scroll).unwrap_or(u16::MAX);
        let mut reference_terminal =
            Terminal::new(TestBackend::new(width, height)).expect("reference preview terminal");
        reference_terminal
            .draw(|frame| {
                frame.render_widget(
                    paragraph
                        .style(current().style(Role::Canvas))
                        .scroll((paragraph_scroll, 0)),
                    inner,
                );
            })
            .expect("reference preview draw");

        assert_cells(&actual_terminal, &reference_terminal, inner, label);
        let actual_preview = actual.preview.as_ref().expect("actual preview");
        assert_eq!(
            actual_preview.viewport.content_height, preview.viewport.content_height,
            "preview content height mismatch, {label}"
        );
        assert_eq!(
            actual_preview.viewport.effective_scroll(),
            preview.viewport.effective_scroll(),
            "preview scroll mismatch, {label}"
        );
    }

    fn populated_state() -> TuiState {
        let mut state = state();
        state.transcript.clear();
        for index in 0..12 {
            state.apply_block(rendered(FrontendBlock {
                id: Some(format!("entry-{index}")),
                group: Some(format!("group-{}", index / 2)),
                role: FrontendBlockRole::Notice,
                title: format!("Entry {index}"),
                text: format!("λ界 e\u{301} 👩‍💻 entry {index} {}", "wide ".repeat(12)),
                ..Default::default()
            }));
        }
        state.push("› user e\u{301} 👩‍💻", TranscriptTone::User);
        state.push("- **A long item with enough words to wrap onto the next line**\n\n> a quote with enough words to wrap in a narrow terminal\n\n| Name | Count |\n|---|---:|\n| long table value | 12345 |\n\n```rust\nfn main() {\n\n    println!(\"hello\");\n}\n```", TranscriptTone::Assistant);
        state.widgets.push((
            "test".into(),
            Arc::new(FrontendWidget {
                id: "tail".into(),
                count: None,
                priority: mobius::protocol::FrontendPriority::Primary,
                slot: FrontendSlot::TranscriptTail,
                text: "tail λ界".into(),
                tone: FrontendTone::Warning,
                symbol: Some(FrontendSymbol::Custom("tail".into())),
                icon_only: false,
                progress: None,
                content: None,
                action: None,
            }),
        ));
        state
    }

    let catalog = default_catalog();
    for (width, height, scroll) in [(40, 15, 0), (40, 15, 7), (67, 21, usize::MAX)] {
        compare_chat(
            &mut populated_state(),
            &mut populated_state(),
            &catalog,
            width,
            height,
            scroll,
            "initial chat",
        );
    }

    let mut actual = populated_state();
    let mut reference = populated_state();
    compare_chat(
        &mut actual,
        &mut reference,
        &catalog,
        40,
        15,
        usize::MAX,
        "before resize",
    );
    for state in [&mut actual, &mut reference] {
        state.apply_block(rendered(FrontendBlock {
            id: Some("entry-3".into()),
            group: Some("group-1".into()),
            role: FrontendBlockRole::Notice,
            title: "Entry 3 updated".into(),
            text: "updated e\u{301} 👩‍💻 content ".repeat(10),
            tone: FrontendTone::Success,
            ..Default::default()
        }));
    }
    for width in [40, 67] {
        compare_chat(
            &mut actual,
            &mut reference,
            &catalog,
            width,
            21,
            5,
            "same-state update then resize",
        );
    }

    for (width, height, scroll) in [(40, 20, 0), (67, 24, 3), (67, 24, usize::MAX)] {
        let mut snapshot_actual = state();
        let mut snapshot_reference = state();
        for snapshot in [&mut snapshot_actual, &mut snapshot_reference] {
            snapshot.preview_request_id = Some("preview-request".into());
            gateway_event(
                snapshot,
                preview_record(
                    "snapshot",
                    "latest",
                    FrontendPreviewUpdate::Replace,
                    &["e\u{301} 👩‍💻 snapshot content ".repeat(8).as_str()],
                    None,
                ),
                true,
            );
        }
        compare_snapshot(
            &mut snapshot_actual,
            &mut snapshot_reference,
            width,
            height,
            scroll,
            "snapshot preview",
        );
    }
}

#[test]
fn transient_live_tool_tail_waits_for_reveal_delay_while_queued_tail_shows_immediately() {
    use mobius::protocol::{FrontendEvent, FrontendSlot, FrontendWidget};

    let mut state = state();
    state.transcript.clear();
    let catalog = default_catalog();
    let draw = |state: &mut TuiState| -> String {
        let mut terminal = Terminal::new(TestBackend::new(72, 16)).expect("terminal");
        terminal
            .draw(|frame| view::render(frame, state, &catalog))
            .expect("draw");
        terminal.backend().to_string()
    };

    // A transient live-output tail widget (no action) is held back initially so fast commands
    // never flash or jump the transcript.
    let live_tail = Arc::new(FrontendWidget::new(
        "cmd-1",
        FrontendSlot::TranscriptTail,
        "fast stdout line",
    ));
    state.handle_agent_event(
        EventMsg::Frontend(FrontendEvent::Widget {
            capability: "live".into(),
            item: live_tail,
        }),
        Vec::new(),
    );
    let now = std::time::Instant::now();
    assert!(!state.is_transcript_tail_visible("live", "cmd-1", now));
    assert!(state.next_tail_reveal(now).is_some());
    assert!(!draw(&mut state).contains("fast stdout line"));

    // Once the reveal delay has elapsed, the live tail becomes visible.
    let later = now + LIVE_TAIL_REVEAL_DELAY + std::time::Duration::from_millis(1);
    assert!(state.is_transcript_tail_visible("live", "cmd-1", later));
    assert!(state.next_tail_reveal(later).is_none());

    // Interactive TranscriptTail widgets (e.g. queued messages) appear immediately.
    let mut queued = FrontendWidget::new("queued-1", FrontendSlot::TranscriptTail, "queued note");
    queued.action = Some(mobius::protocol::Op::Interrupt {
        turn_id: "t1".into(),
    });
    state.handle_agent_event(
        EventMsg::Frontend(FrontendEvent::Widget {
            capability: "queue".into(),
            item: Arc::new(queued),
        }),
        Vec::new(),
    );
    assert!(state.is_transcript_tail_visible("queue", "queued-1", std::time::Instant::now()));
    let rendered = draw(&mut state);
    assert!(rendered.contains("queued note"));
    assert!(!rendered.contains("fast stdout line"));

    // Removing the transient tail clears its reveal timer cleanly.
    state.handle_agent_event(
        EventMsg::Frontend(FrontendEvent::RemoveWidget {
            capability: "live".into(),
            id: "cmd-1".into(),
        }),
        Vec::new(),
    );
    assert!(state.next_tail_reveal(std::time::Instant::now()).is_none());
}

#[test]
fn sleep_and_inline_commentary_render_with_clock_marker_and_muted_timestamps() {
    use mobius::protocol::{
        FrontendBlock, FrontendBlockRole, FrontendBlockState, FrontendSymbol, FrontendTone,
        RenderedBlock,
    };
    use ratatui::{Terminal, backend::TestBackend};

    let today = chrono::Local::now().date_naive();
    let at = |h, m| {
        today
            .and_hms_opt(h, m, 0)
            .and_then(|dt| dt.and_local_timezone(chrono::Local).earliest())
            .map_or(0, |dt| dt.timestamp_millis())
    };
    let mut state = state();
    state.start_turn("sleep-turn".into());
    state.turn_started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(320));
    state.push(
        "› Monitor SO(64) pull training and compare against Arm 3.",
        TranscriptTone::User,
    );
    state.apply_block(RenderedBlock {
        capability: "tools".into(),
        block: FrontendBlock {
            id: Some("check-perf".into()),
            role: FrontendBlockRole::Tool,
            state: FrontendBlockState::Complete,
            title: "Checked SO(64) pull performance".into(),
            text: "step=5750 targets=22.20M/40M (55.5%)".into(),
            tone: FrontendTone::Neutral,
            ..Default::default()
        },
    });
    state.push(
        "**22.20M of 40M targets processed (55.5%).** The latest logged step is 5,750. At the recent rate, training has roughly 45–55 minutes left, then the final reasoning comparison. My recommendation is to keep Arm 3 unchanged. SO(64) would need a clear reasoning gain to justify adding it.",
        TranscriptTone::Assistant,
    );
    if let Some(entry) = state.transcript.back_mut() {
        entry.recorded_at_ms = Some(at(8, 21));
        entry.inline_timestamp = true;
    }
    state.apply_block(RenderedBlock {
        capability: "tools".into(),
        block: FrontendBlock {
            id: Some("check-6000".into()),
            role: FrontendBlockRole::Tool,
            state: FrontendBlockState::Complete,
            title: "Check step 6,000 metrics".into(),
            tone: FrontendTone::Neutral,
            ..Default::default()
        },
    });
    state.apply_block(RenderedBlock {
        capability: "tools".into(),
        block: FrontendBlock {
            id: Some("check-orth".into()),
            role: FrontendBlockRole::Tool,
            state: FrontendBlockState::Complete,
            title: "Verify rotation orthogonality".into(),
            tone: FrontendTone::Neutral,
            ..Default::default()
        },
    });
    state.push(
        "Step 6,000 strengthens the case for keeping pure pull. SO(64) trails on all four language splits, with a Tech3 gap of +0.0240 nats at pass 5 and +0.0264 at pass 16. The rotation matrices remain orthogonal. The issue is prediction quality.",
        TranscriptTone::Assistant,
    );
    if let Some(entry) = state.transcript.back_mut() {
        entry.recorded_at_ms = Some(at(8, 24));
        entry.inline_timestamp = true;
    }
    state.apply_block(RenderedBlock {
        capability: "clock".into(),
        block: FrontendBlock {
            id: Some("clock-sleep".into()),
            role: FrontendBlockRole::Tool,
            state: FrontendBlockState::Pending,
            symbol: Some(FrontendSymbol::Clock),
            title: "I'll check the three-quarter checkpoint for a change in the ranking.".into(),
            text: "10m".into(),
            tone: FrontendTone::Neutral,
            ..Default::default()
        },
    });
    let mut terminal = Terminal::new(TestBackend::new(96, 26)).expect("test backend");
    let catalog = default_catalog();
    terminal
        .draw(|frame| view::render(frame, &mut state, &catalog))
        .expect("render");
    let buffer = terminal.backend().buffer();
    let mut rows = Vec::with_capacity(usize::from(buffer.area.height));
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for x in 0..buffer.area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        rows.push(line);
    }
    let full = rows.join("\n");
    assert!(full.contains("08:21"), "missing 08:21:\n{full}");
    assert!(full.contains("08:24"), "missing 08:24:\n{full}");
    assert!(
        full.contains("◷ I'll check the three-quarter checkpoint"),
        "missing standalone clock sleep row:\n{full}"
    );
    assert!(
        full.contains("2 tool calls"),
        "adjacent non-clock tools should stay grouped:\n{full}"
    );

    if let Ok(path) = std::env::var("MOBIUS_CLI_CAPTURE_JSON") {
        use std::fmt::Write as _;

        let mut out = format!(
            "{{\"width\":{},\"height\":{},\"rows\":[",
            buffer.area.width, buffer.area.height
        );
        for y in 0..buffer.area.height {
            if y > 0 {
                out.push(',');
            }
            out.push('[');
            for x in 0..buffer.area.width {
                if x > 0 {
                    out.push(',');
                }
                let cell = &buffer[(x, y)];
                let fmt_rgb = |color: ratatui::style::Color| match color {
                    ratatui::style::Color::Rgb(r, g, b) => format!("[{r},{g},{b}]"),
                    _ => "null".into(),
                };
                let sym = cell.symbol().replace('\\', "\\\\").replace('"', "\\\"");
                let bold = cell.modifier.contains(ratatui::style::Modifier::BOLD);
                let dim = cell.modifier.contains(ratatui::style::Modifier::DIM);
                write!(
                    out,
                    "{{\"s\":\"{sym}\",\"fg\":{},\"bg\":{},\"b\":{bold},\"d\":{dim}}}",
                    fmt_rgb(cell.fg),
                    fmt_rgb(cell.bg)
                )
                .expect("format cell");
            }
            out.push(']');
        }
        out.push_str("]}");
        std::fs::write(path, out).expect("write cli capture");
    }
}
