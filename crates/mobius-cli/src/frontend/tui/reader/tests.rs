use super::super::TuiState;
use super::*;
use ratatui::{Terminal, backend::TestBackend};

fn paint(
    reader: &mut Reader,
    state: &TuiState,
    viewport: &mut Viewport,
    width: u16,
    height: u16,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            reader.render(
                frame,
                frame.area(),
                &state.transcript,
                viewport,
                Vec::new(),
                false,
            );
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

#[test]
fn copy_across_soft_wraps_is_source_text_and_pins_streaming_revision() {
    let mut state = TuiState::default();
    state.push(
        "alpha beta gamma delta 界 e\u{301}",
        TranscriptTone::Assistant,
    );
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 12, 20);
    let cell = Arc::clone(&reader.cells[0]);
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: cell.id,
            offset: 6,
        },
        end: Anchor {
            entry: cell.id,
            offset: 22,
        },
        dragging: false,
    });
    assert_eq!(reader.copy().as_deref(), Some("beta gamma delta"));
    state.transcript[0].text.push_str(" NEW OUTPUT");
    state.push("later", TranscriptTone::Assistant);
    paint(&mut reader, &state, &mut viewport, 8, 20);
    assert_eq!(reader.copy().as_deref(), Some("beta gamma delta"));
    assert!(!reader.cells[0].text.contains("NEW OUTPUT"));
    reader.clear_selection();
    paint(&mut reader, &state, &mut viewport, 8, 20);
    assert!(reader.cells[0].text.contains("NEW OUTPUT"));
}

#[test]
fn grapheme_hit_testing_and_reverse_drag_keep_unicode_intact() {
    let mut state = TuiState::default();
    state.push("a 界 e\u{301} 👨‍👩‍👧‍👦 z", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 40, 10);
    let start = reader.at(4, 0, false).unwrap();
    let end = reader.at(7, 0, true).unwrap();
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: end,
        end: start,
        dragging: false,
    });
    assert_eq!(reader.copy().as_deref(), Some("界 e\u{301}"));
}

#[test]
fn user_markdown_is_literal_for_display_and_partial_copy() {
    let source = "**bold** `code`\n```rust\n    call();\n```";
    let mut state = TuiState::default();
    state.push(format!("› {source}"), TranscriptTone::User);
    let mut reader = Reader::default();
    paint(&mut reader, &state, &mut Viewport::default(), 60, 20);
    let cell = &reader.cells[0];
    assert_eq!(cell.text, source);
    assert_eq!(reader.copy().as_deref(), None);
    assert_eq!(cell.payload(), source);
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: cell.id,
            offset: 0,
        },
        end: Anchor {
            entry: cell.id,
            offset: 8,
        },
        dragging: false,
    });
    assert_eq!(reader.copy().as_deref(), Some("**bold**"));
}

#[test]
fn prompt_shade_fills_its_wrapped_rows_and_tools_stay_flush_and_secondary() {
    let mut state = TuiState::default();
    state.push("› 0123456789AB\n\nend", TranscriptTone::User);
    state.push("reply", TranscriptTone::Assistant);
    state.push_titled("Read file", "contents", TranscriptTone::Neutral);
    state.transcript.back_mut().unwrap().role = Some(FrontendBlockRole::Tool);
    let mut reader = Reader::default();
    let mut terminal = Terminal::new(TestBackend::new(14, 10)).unwrap();
    terminal
        .draw(|frame| {
            reader.render(
                frame,
                frame.area(),
                &state.transcript,
                &mut Viewport::default(),
                Vec::new(),
                false,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let shade = current().style(Role::UserMessage).bg.unwrap();
    for (y, expected) in [
        "              ",
        " › 0123456789 ",
        "   AB         ",
        "              ",
        "   end        ",
        "              ",
    ]
    .into_iter()
    .enumerate()
    {
        let y = u16::try_from(y).unwrap();
        let line: String = (0..14).map(|x| buffer[(x, y)].symbol()).collect();
        assert_eq!(line, expected);
        for x in 0..14 {
            assert_eq!(buffer[(x, y)].bg, shade);
        }
    }
    assert_eq!(buffer[(1, 1)].fg, current().color(Role::Accent));
    assert_eq!(buffer[(0, 7)].symbol(), "•");
    assert_eq!(buffer[(0, 7)].fg, current().color(Role::Accent));
    assert_ne!(buffer[(0, 7)].bg, shade);
    assert_eq!(buffer[(0, 8)].symbol(), "▸");
    assert_eq!(buffer[(0, 8)].fg, current().color(Role::AccentStrong));
    assert_eq!(buffer[(2, 8)].fg, current().color(Role::Info));
    assert_ne!(buffer[(2, 8)].fg, buffer[(2, 7)].fg);
}

#[test]
fn mouse_drag_across_padded_wraps_reflows_the_pinned_prompt_on_resize() {
    let mut state = TuiState::default();
    state.push("› alpha 界 e\u{301}nd", TranscriptTone::User);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let screen = paint(&mut reader, &state, &mut viewport, 13, 6);
    assert!(screen.contains(" › alpha 界"));
    let event = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // Press on the second column of 界. The source changes before the drag ends.
    reader.mouse(
        event(MouseEventKind::Down(MouseButton::Left), 10, 1),
        &mut viewport,
    );
    state.transcript[0].text = "› replaced".into();
    let screen = paint(&mut reader, &state, &mut viewport, 9, 6);
    assert!(screen.contains("   界        e\u{301}nd   "));
    reader.mouse(
        event(MouseEventKind::Drag(MouseButton::Left), 3, 3),
        &mut viewport,
    );
    let copied = reader.mouse(
        event(MouseEventKind::Up(MouseButton::Left), 3, 3),
        &mut viewport,
    );
    assert!(matches!(copied, Some(UiAction::CopyTranscript(s)) if s == "界 e\u{301}"));
    assert_eq!(reader.at(0, 0, false).unwrap().offset, 0);
    assert_eq!(
        reader.at(8, 3, false).unwrap().offset,
        "alpha 界 e\u{301}nd".len()
    );
    assert_eq!(reader.at(8, 4, true), reader.at(8, 3, false));
}

#[test]
fn tiny_prompt_prioritizes_text_over_marker_and_padding() {
    let mut state = TuiState::default();
    state.push("› 界", TranscriptTone::User);
    let mut reader = Reader::default();
    let screen = paint(&mut reader, &state, &mut Viewport::default(), 2, 1);
    assert_eq!(screen, "界 ");
    assert_eq!(reader.rows.len(), 1);
    assert_eq!(reader.at(1, 0, true).unwrap().offset, "界".len());
}

#[test]
fn assistant_payload_preserves_leading_prompt_chevron() {
    let mut state = TuiState::default();
    state.push("› quoted arrow", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    paint(&mut reader, &state, &mut Viewport::default(), 40, 6);
    assert_eq!(reader.cells[0].payload(), "› quoted arrow");
    assert_eq!(reader.copy().as_deref(), Some("› quoted arrow"));
}

#[test]
fn group_heading_reports_warning_counts_and_nord_roles() {
    let mut state = TuiState::default();
    state.push_titled("Read · a.rs", "warn 1", TranscriptTone::Warning);
    state.transcript[0].role = Some(FrontendBlockRole::Tool);
    state.push_titled("Bash · check", "ok", TranscriptTone::Neutral);
    state.transcript[1].role = Some(FrontendBlockRole::Tool);
    let mut reader = Reader::default();
    let single_warning = paint(&mut reader, &state, &mut Viewport::default(), 70, 6);
    assert!(single_warning.starts_with("▸ 2 tool calls · 1 warning · Bash · check"));

    state.push_titled("Read · b.rs", "warn 2", TranscriptTone::Warning);
    state.transcript[2].role = Some(FrontendBlockRole::Tool);
    let plural_warnings = paint(&mut reader, &state, &mut Viewport::default(), 70, 6);
    assert!(plural_warnings.starts_with("▸ 3 tool calls · 2 warnings · Read · b.rs"));
}

#[test]
fn completed_reasoning_starts_collapsed_and_expands_with_resting_sand_moon() {
    let mut state = TuiState::default();
    state.push("Checking the area", TranscriptTone::Reasoning);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let collapsed = paint(&mut reader, &state, &mut viewport, 40, 4);
    assert!(collapsed.starts_with("▸ 1 thought · Checking the area"));
    assert_eq!(reader.rows.len(), 1);
    assert!(reader.cells[0].rows.is_empty());
    assert_eq!(reader.cells[0].payload(), "Checking the area");

    reader.toggle_latest();
    let expanded = paint(&mut reader, &state, &mut viewport, 40, 4);
    let cell = &reader.cells[0];
    let resting = motion::thinking_marker(false);
    assert!(expanded.starts_with(resting));
    assert!(expanded.contains("Checking the area"));
    assert!(expanded.contains("▾ Hide details"));
    let marker = cell.marker(true);
    assert_eq!(marker.content, resting);
    assert_eq!(marker.style.fg, Some(current().color(Role::ThinkingSand)));
    assert_eq!(cell.payload(), "Checking the area");
}

#[test]
fn mouse_drag_includes_both_graphemes_in_either_direction() {
    let mut state = TuiState::default();
    state.push("abcdef", TranscriptTone::Assistant);
    for (from, to) in [(7, 3), (3, 7)] {
        let mut reader = Reader::default();
        let mut viewport = Viewport::default();
        paint(&mut reader, &state, &mut viewport, 40, 10);
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), from),
            (MouseEventKind::Drag(MouseButton::Left), to),
            (MouseEventKind::Up(MouseButton::Left), to),
        ] {
            reader.mouse(
                MouseEvent {
                    kind,
                    column,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                },
                &mut viewport,
            );
        }
        assert_eq!(reader.copy().as_deref(), Some("bcdef"));
        assert!(!reader.selection.as_ref().unwrap().dragging);
    }
}

#[test]
fn shift_vertical_selection_skips_paragraph_and_entry_separators() {
    let mut state = TuiState::default();
    state.push("alpha\n\nbeta", TranscriptTone::Assistant);
    state.push("gamma", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 40, 10);
    for (key, entry, offset) in [
        (KeyCode::Down, reader.cells[0].id, 7),
        (KeyCode::Down, reader.cells[1].id, 0),
        (KeyCode::Up, reader.cells[0].id, 7),
        (KeyCode::Up, reader.cells[0].id, 0),
    ] {
        assert!(reader.selection_key(KeyEvent::new(key, KeyModifiers::SHIFT), &mut viewport));
        assert_eq!(
            reader.selection.as_ref().unwrap().end,
            Anchor { entry, offset }
        );
    }
}

#[test]
fn shift_vertical_selection_skips_tool_disclosure() {
    let mut state = TuiState::default();
    state.push(
        "line 0\nline 1\nline 2\nline 3\nline 4\nline 5",
        TranscriptTone::Neutral,
    );
    state.transcript.back_mut().unwrap().role = Some(FrontendBlockRole::Tool);
    state.push("assistant reply", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 40, 10);
    reader.toggle_latest();
    paint(&mut reader, &state, &mut viewport, 40, 10);
    assert!(
        reader
            .rows
            .iter()
            .any(|row| matches!(row.kind, RowKind::Disclosure(_)))
    );
    for _ in 0..6 {
        assert!(reader.selection_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
            &mut viewport
        ));
    }
    assert_eq!(
        reader.selection.as_ref().unwrap().end,
        Anchor {
            entry: reader.cells[1].id,
            offset: 0
        }
    );
    assert!(reader.selection_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT),
        &mut viewport
    ));
    assert_eq!(
        reader.selection.as_ref().unwrap().end,
        Anchor {
            entry: reader.cells[0].id,
            offset: 35
        }
    );
}

#[test]
fn mouse_release_without_anchor_ends_drag_and_preserves_selection() {
    let mut state = TuiState::default();
    state.push("abcdef", TranscriptTone::Assistant);
    state.push("second entry", TranscriptTone::Assistant);
    for release_row in [1, 20] {
        let mut reader = Reader::default();
        let mut viewport = Viewport::default();
        paint(&mut reader, &state, &mut viewport, 40, 10);
        for (kind, column, row) in [
            (MouseEventKind::Down(MouseButton::Left), 3, 0),
            (MouseEventKind::Drag(MouseButton::Left), 5, 0),
            (MouseEventKind::Up(MouseButton::Left), 5, release_row),
        ] {
            reader.mouse(
                MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &mut viewport,
            );
        }
        assert_eq!(reader.copy().as_deref(), Some("bcd"));
        assert!(!reader.selection.as_ref().unwrap().dragging);
        assert!(
            reader
                .mouse(
                    MouseEvent {
                        kind: MouseEventKind::Drag(MouseButton::Left),
                        column: 5,
                        row: 20,
                        modifiers: KeyModifiers::NONE,
                    },
                    &mut viewport
                )
                .is_none()
        );
        assert_eq!(reader.copy().as_deref(), Some("bcd"));
    }
}

#[test]
fn reading_anchor_survives_prepend_resize_and_live_append() {
    let mut state = TuiState::default();
    for i in 0..20 {
        state.push(
            format!("message {i}: alpha beta gamma delta"),
            TranscriptTone::Assistant,
        );
    }
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 24, 8);
    viewport.scroll_up(15);
    paint(&mut reader, &state, &mut viewport, 24, 8);
    let row = &reader.rows[reader.scroll];
    let anchor = Anchor {
        entry: row.entry,
        offset: row.range.start,
    };
    state.push("newest", TranscriptTone::Assistant);
    let newest = state.transcript.pop_back().unwrap();
    state.transcript.push_front(newest);
    paint(&mut reader, &state, &mut viewport, 16, 8);
    let row = &reader.rows[reader.scroll];
    assert_eq!(row.entry, anchor.entry);
    assert!(row.range.contains(&anchor.offset) || row.range.end == anchor.offset);
}

#[test]
fn generic_tool_arguments_and_results_are_bounded_but_expand_and_copy_in_full() {
    let mut state = TuiState::default();
    state.push_titled(
        "write_handoff",
        &"result\n".repeat(100),
        TranscriptTone::Neutral,
    );
    let entry = &mut state.transcript[0];
    entry.role = Some(FrontendBlockRole::Tool);
    entry.detail = Some("notes: ".to_owned() + &"large handoff ".repeat(500));
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let compact = paint(&mut reader, &state, &mut viewport, 60, 20);
    assert!(compact.starts_with("▸ 1 tool call · write_handoff"));
    assert_eq!(reader.rows.len(), 1);
    let copy = reader.cells[0].payload();
    assert!(copy.contains(&"large handoff ".repeat(500)));
    reader.toggle_latest();
    paint(&mut reader, &state, &mut viewport, 60, 20);
    assert!(reader.rows.len() > 100);
    assert_eq!(reader.cells[0].payload(), copy);
}

#[test]
fn whole_table_copy_is_markdown_at_grid_and_stacked_widths() {
    let table = "| Status | Explanation |\n|---|---|\n| OK | a long explanation of what happened |";
    let mut state = TuiState::default();
    state.push(table, TranscriptTone::Assistant);
    for width in [12, 40, 100] {
        let mut reader = Reader::default();
        paint(&mut reader, &state, &mut Viewport::default(), width, 20);
        assert_eq!(reader.copy().as_deref(), Some(table));
    }
}

#[test]
fn unchanged_cells_reuse_layout_and_adjacent_tools_group_without_reordering() {
    let mut state = TuiState::default();
    for title in ["first", "second"] {
        state.push_titled(title, "output", TranscriptTone::Neutral);
        state.transcript.back_mut().unwrap().role = Some(FrontendBlockRole::Tool);
    }
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let screen = paint(&mut reader, &state, &mut viewport, 70, 20);
    assert!(screen.starts_with("▸ 2 tool calls · second"));
    assert!(!screen.contains("output"));
    let cell = Arc::clone(&reader.cells[0]);
    paint(&mut reader, &state, &mut viewport, 70, 20);
    assert!(Arc::ptr_eq(&cell, &reader.cells[0]));
    assert_eq!(reader.cells[0].title.as_deref(), Some("first"));
    state.transcript[0].text = "update".into();
    paint(&mut reader, &state, &mut viewport, 70, 20);
    assert!(!Arc::ptr_eq(&cell, &reader.cells[0]));
    assert!(reader.cells[0].payload().contains("update"));
}

#[test]
fn folded_runs_report_status_and_open_one_call_without_reordering_the_chat() {
    let mut state = TuiState::default();
    state.push_titled("Read file", "read failed", TranscriptTone::Error);
    state.transcript[0].role = Some(FrontendBlockRole::Tool);
    state.push_titled("Search", "search details", TranscriptTone::Neutral);
    state.transcript[1].role = Some(FrontendBlockRole::WebSearch);
    state.transcript[1].pending = true;
    state.push("reply", TranscriptTone::Assistant);
    state.push_titled("Next call", "last output", TranscriptTone::Neutral);
    state.transcript[3].role = Some(FrontendBlockRole::Tool);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let click = |reader: &mut Reader, viewport: &mut Viewport, row| {
        reader.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row,
                modifiers: KeyModifiers::NONE,
            },
            viewport,
        );
    };
    let closed = paint(&mut reader, &state, &mut viewport, 70, 12);
    assert!(closed.starts_with("▸ 2 tool calls · 1 failed · 1 running · Search"));
    assert!(closed.contains("▸ 1 tool call · Next call"));
    click(&mut reader, &mut viewport, 0);
    let open = paint(&mut reader, &state, &mut viewport, 70, 12);
    assert!(open.find("▸ failed · Read file").unwrap() < open.find("▸ running · Search").unwrap());
    assert!(!open.contains("read failed"));
    click(&mut reader, &mut viewport, 1);
    let details = paint(&mut reader, &state, &mut viewport, 70, 12);
    assert!(details.contains("read failed"));
    assert!(!details.contains("search details"));
    assert_eq!(reader.copy().as_deref(), Some("Read file\nread failed"));
    click(&mut reader, &mut viewport, 0);
    assert_eq!(paint(&mut reader, &state, &mut viewport, 70, 12), closed);
}

#[test]
fn selection_across_folded_tools_copies_only_visible_entries() {
    let mut state = TuiState::default();
    state.push("before", TranscriptTone::Assistant);
    state.push_titled("Read", "folded output", TranscriptTone::Neutral);
    state.transcript[1].role = Some(FrontendBlockRole::Tool);
    state.push("after", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    paint(&mut reader, &state, &mut Viewport::default(), 40, 10);
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: reader.cells[0].id,
            offset: 0,
        },
        end: Anchor {
            entry: reader.cells[2].id,
            offset: 5,
        },
        dragging: false,
    });
    assert_eq!(reader.copy().as_deref(), Some("before\n\nafter"));
}

#[test]
fn opening_a_call_survives_adjacent_calls_arriving_above_or_below() {
    let mut state = TuiState::default();
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let add = |state: &mut TuiState, title| {
        state.push_titled(title, "payload", TranscriptTone::Neutral);
        state.transcript.back_mut().unwrap().role = Some(FrontendBlockRole::Tool);
    };
    add(&mut state, "first");
    paint(&mut reader, &state, &mut viewport, 60, 20);
    reader.toggle_latest();
    add(&mut state, "last");
    assert!(paint(&mut reader, &state, &mut viewport, 60, 20).contains("payload"));
    reader.toggle_disclosure(Disclosure::Group(reader.cells[0].id));
    reader.toggle_disclosure(Disclosure::Group(reader.cells[0].id));
    add(&mut state, "older");
    state.transcript.rotate_right(1);
    let screen = paint(&mut reader, &state, &mut viewport, 60, 20);
    assert!(screen.starts_with("▾ 3 tool calls"));
    assert!(screen.contains("▸ older"));
}

#[test]
fn scrolling_to_the_disclosure_footer_does_not_jump_to_the_start_of_the_call() {
    let mut state = TuiState::default();
    state.push_titled("Read", "one\ntwo\nthree", TranscriptTone::Neutral);
    state.transcript[0].role = Some(FrontendBlockRole::Tool);
    state.push("next reply", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 50, 2);
    reader.toggle_latest();
    paint(&mut reader, &state, &mut viewport, 50, 2);
    viewport.scroll = reader
        .rows
        .iter()
        .position(|r| r.line.to_string().contains("Hide details"))
        .unwrap();
    assert!(paint(&mut reader, &state, &mut viewport, 50, 2).starts_with("▾ Hide details"));
}

#[test]
fn keyboard_selection_includes_final_unicode_grapheme() {
    let mut state = TuiState::default();
    state.push("a界e\u{301}", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 30, 8);
    for _ in 0..3 {
        assert!(reader.selection_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut viewport
        ));
    }
    assert_eq!(reader.copy().as_deref(), Some("a界e\u{301}"));
    assert!(!reader.selection_key(
        KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
        &mut viewport
    ));
}

#[test]
fn focused_assistant_falls_back_to_latest_tool_for_toggle() {
    let mut state = TuiState::default();
    for title in ["first tool", "latest tool"] {
        state.push_titled(title, "output", TranscriptTone::Neutral);
        state.transcript.back_mut().unwrap().role = Some(FrontendBlockRole::Tool);
    }
    state.push("assistant reply", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    paint(&mut reader, &state, &mut Viewport::default(), 60, 20);
    reader.focused = Some(reader.cells[2].id);
    reader.toggle_latest();
    assert_eq!(reader.expanded, BTreeSet::from([reader.cells[1].id]));
    reader.toggle_latest();
    assert!(reader.expanded.is_empty());
    reader.focused = Some(reader.cells[0].id);
    reader.toggle_latest();
    assert_eq!(reader.expanded, BTreeSet::from([reader.cells[0].id]));
}

#[test]
fn role_only_change_invalidates_cached_tool_classification() {
    let mut state = TuiState::default();
    state.push("unchanged output", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 40, 10);
    let cell = Arc::clone(&reader.cells[0]);
    assert!(!cell.tool);
    state.transcript[0].role = Some(FrontendBlockRole::Tool);
    paint(&mut reader, &state, &mut viewport, 40, 10);
    assert!(!Arc::ptr_eq(&cell, &reader.cells[0]));
    assert!(reader.cells[0].tool);
}

#[test]
fn repeated_resize_preserves_original_logical_anchor() {
    let mut state = TuiState::default();
    state.push("alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 18, 3);
    viewport.scroll_up(3);
    paint(&mut reader, &state, &mut viewport, 18, 3);
    let anchor = reader.anchor.unwrap();
    for width in [27, 14, 32, 18, 24, 18] {
        paint(&mut reader, &state, &mut viewport, width, 3);
        let row = &reader.rows[reader.scroll];
        assert_eq!(reader.anchor, Some(anchor));
        assert!(anchor.matches(row));
    }
}

#[test]
fn partial_code_copy_preserves_indentation_and_hard_newlines() {
    let mut state = TuiState::default();
    state.push(
        "```rust\n    first();\n\n    second();\n```",
        TranscriptTone::Assistant,
    );
    let mut reader = Reader::default();
    paint(&mut reader, &state, &mut Viewport::default(), 60, 20);
    let cell = &reader.cells[0];
    let start = cell.text.find("    first();").unwrap();
    let end = cell.text.find("    second();").unwrap() + "    second();".len();
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: cell.id,
            offset: start,
        },
        end: Anchor {
            entry: cell.id,
            offset: end,
        },
        dragging: false,
    });
    assert_eq!(
        reader.copy().as_deref(),
        Some("    first();\n\n    second();")
    );
}

#[test]
fn latest_badge_aligns_by_display_width() {
    let mut state = TuiState::default();
    for index in 0..10 {
        state.push(format!("message {index}"), TranscriptTone::Assistant);
    }
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 30, 4);
    viewport.scroll_up(5);

    let mut terminal = Terminal::new(TestBackend::new(30, 4)).unwrap();
    terminal
        .draw(|frame| {
            reader.render(
                frame,
                frame.area(),
                &state.transcript,
                &mut viewport,
                Vec::new(),
                false,
            );
        })
        .unwrap();
    let badge = " ↓ latest · Ctrl+End ";
    let expected_x = 30 - Span::raw(badge).width();
    let row_text: String = (0..30)
        .map(|x| terminal.backend().buffer()[(x, 3)].symbol())
        .collect();
    assert!(row_text.ends_with(badge), "unexpected row: {row_text:?}");
    assert_eq!(
        terminal.backend().buffer()[(u16::try_from(expected_x + 1).unwrap(), 3)].symbol(),
        "↓"
    );

    // Tight terminal widths clamp cleanly without panicking or overflowing the row.
    let narrow = paint(&mut reader, &state, &mut viewport, 10, 4);
    assert!(narrow.contains("↓ latest"));
}

#[test]
fn partial_selection_highlights_exact_cells_inside_merged_unicode_spans() {
    let mut state = TuiState::default();
    state.push("a界e\u{301}z", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 20, 4);
    let cell = Arc::clone(&reader.cells[0]);
    let start = "a".len();
    let end = "a界e\u{301}".len();
    reader.selection = Some(Selection {
        cells: vec![cell],
        start: Anchor {
            entry: reader.cells[0].id,
            offset: start,
        },
        end: Anchor {
            entry: reader.cells[0].id,
            offset: end,
        },
        dragging: false,
    });
    let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
    terminal
        .draw(|frame| {
            reader.render(
                frame,
                frame.area(),
                &state.transcript,
                &mut viewport,
                Vec::new(),
                false,
            );
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    // Gutter (0..2) and 'a' (2) are un-reversed; '界' (3) and 'é' (5) are reversed; 'z' (6) is not.
    for x in [0, 1, 2, 6] {
        assert!(
            !buf[(x, 0)].modifier.contains(Modifier::REVERSED),
            "column {x} should not be reversed"
        );
    }
    assert_eq!(buf[(3, 0)].symbol(), "界");
    assert_eq!(buf[(5, 0)].symbol(), "e\u{301}");
    for x in [3, 5] {
        assert!(
            buf[(x, 0)].modifier.contains(Modifier::REVERSED),
            "column {x} should be reversed"
        );
    }
}

#[test]
fn streaming_markdown_reuses_incremental_cache_and_resets_on_non_append() {
    let source = "Intro **bold**.\n\n```rust\nlet x = 1;\n```\n\nClosing line.";
    let mut state = TuiState::default();
    state.push("I", TranscriptTone::Assistant);
    let mut incremental = Reader::default();
    let mut viewport = Viewport::default();
    for end in 1..=source.len() {
        if let Some(prefix) = source.get(..end) {
            state.transcript[0].text = prefix.to_owned();
            let rendered = paint(&mut incremental, &state, &mut viewport, 28, 12);
            let mut cold = Reader::default();
            let expected = paint(&mut cold, &state, &mut Viewport::default(), 28, 12);
            assert_eq!(rendered, expected, "mismatch at prefix {prefix:?}");
        }
    }
    assert!(
        incremental
            .streams
            .contains_key(&state.transcript[0].serial)
    );

    state.transcript[0].text = "Replaced **completely**".to_owned();
    let rendered = paint(&mut incremental, &state, &mut viewport, 28, 12);
    let mut cold = Reader::default();
    let expected = paint(&mut cold, &state, &mut Viewport::default(), 28, 12);
    assert_eq!(rendered, expected);
}

#[test]
fn horizontal_selection_crosses_wrapped_rows_and_reset_clears_state() {
    let mut state = TuiState::default();
    state.push("abcdef ghijkl", TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 9, 6);
    assert!(reader.rows.len() >= 2);
    for _ in 0..10 {
        assert!(reader.selection_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut viewport,
        ));
    }
    assert_eq!(reader.copy().as_deref(), Some("abcdef ghi"));
    assert!(reader.selection_key(
        KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
        &mut viewport,
    ));
    assert_eq!(reader.copy().as_deref(), Some("abcdef gh"));

    reader.status("Copied".into());
    assert!(reader.clear_selection());
    assert!(reader.status.is_none());
    reader.status("Copied".into());
    reader.reset();
    assert!(reader.cells.is_empty());
    assert!(reader.cache.is_empty());
    assert!(reader.streams.is_empty());
    assert!(reader.status.is_none());
}

#[test]
fn single_and_parallel_tool_calls_stay_collapsed_in_same_group_format() {
    let mut state = TuiState::default();
    state.push_titled("Read · a.rs", "body a", TranscriptTone::Neutral);
    state.transcript[0].role = Some(FrontendBlockRole::Tool);
    state.transcript[0].pending = true;

    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let one_running = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(one_running.starts_with("▸ 1 tool call · 1 running · Read · a.rs"));
    assert_eq!(reader.rows.len(), 1);

    // Clicking a collapsed 1-call row opens its details directly in one click.
    reader.mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        &mut viewport,
    );
    let expanded = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(expanded.contains("body a"));
    assert!(expanded.contains("Hide details"));
    reader.toggle_latest();
    assert!(
        paint(&mut reader, &state, &mut viewport, 72, 10)
            .starts_with("▸ 1 tool call · 1 running · Read · a.rs")
    );

    // A second concurrent tool call increments the collapsed group in place.
    state.push_titled("Read · b.rs", "body b", TranscriptTone::Neutral);
    state.transcript[1].role = Some(FrontendBlockRole::Tool);
    state.transcript[1].pending = true;
    let two_running = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(two_running.starts_with("▸ 2 tool calls · 2 running · Read · b.rs"));
    assert_eq!(reader.rows.len(), 1);

    // When the newer call finishes first, the group names the call that is still running.
    state.transcript[1].pending = false;
    let one_left = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(one_left.starts_with("▸ 2 tool calls · 1 running · Read · a.rs"));
    assert_eq!(reader.rows.len(), 1);

    state.transcript[0].pending = false;
    let all_done = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(all_done.starts_with("▸ 2 tool calls · Read · b.rs"));
    assert_eq!(reader.rows.len(), 1);
}

#[test]
fn clicking_wrapped_or_table_links_opens_href_while_dragging_selects_and_copy_keeps_markdown() {
    let source = "Read [the full research report and experiment results](docs/completion.md#L9)\n\n\
        | File | Note |\n|---|---|\n| [plan.md](docs/plan.md) | ready |";
    let mut state = TuiState::default();
    state.push(source, TranscriptTone::Assistant);
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let screen = paint(&mut reader, &state, &mut viewport, 32, 16);
    assert!(screen.contains("the full research report"));
    assert!(!screen.contains("docs/completion.md"));

    // Whole-entry copy keeps raw Markdown with paths intact.
    assert_eq!(reader.copy().as_deref(), Some(source));

    // Clicking on the wrapped second line of the link opens its target.
    let wrapped_row = reader
        .rows
        .iter()
        .position(|row| row.line.to_string().contains("experiment"))
        .expect("wrapped link row");
    let wrapped_row = u16::try_from(wrapped_row).unwrap();
    let click = |reader: &mut Reader, viewport: &mut Viewport, col, row| {
        reader.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            viewport,
        );
        reader.mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            viewport,
        )
    };
    assert_eq!(
        click(&mut reader, &mut viewport, 4, wrapped_row),
        Some(UiAction::OpenLink("docs/completion.md#L9".into()))
    );

    // Clicking trailing empty whitespace past the link does not open it.
    assert_eq!(
        click(&mut reader, &mut viewport, 31, wrapped_row),
        Some(UiAction::None)
    );

    // Dragging across link text selects and copies prose rather than opening the link.
    reader.mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 7,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        &mut viewport,
    );
    reader.mouse(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 14,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        &mut viewport,
    );
    let dragged = reader.mouse(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 14,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        &mut viewport,
    );
    assert!(matches!(dragged, Some(UiAction::CopyTranscript(text)) if text.contains("the full")));

    // Clicking a link inside a Markdown table opens its target too.
    let table_row = reader
        .rows
        .iter()
        .position(|row| row.line.to_string().contains("plan.md"))
        .expect("table link row");
    let table_line = reader.rows[table_row].line.to_string();
    let col = u16::try_from(table_line.find("plan.md").unwrap() + 2).unwrap();
    assert_eq!(
        click(
            &mut reader,
            &mut viewport,
            col,
            u16::try_from(table_row).unwrap()
        ),
        Some(UiAction::OpenLink("docs/plan.md".into()))
    );
}

#[test]
fn closed_tool_diffs_skip_body_layout_until_expanded() {
    let mut state = TuiState::default();
    state.push_titled(
        "Edit",
        "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new",
        TranscriptTone::Neutral,
    );
    let entry = &mut state.transcript[0];
    entry.role = Some(FrontendBlockRole::Tool);
    entry.format = FrontendBlockFormat::UnifiedDiff;
    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    paint(&mut reader, &state, &mut viewport, 60, 20);
    assert!(reader.cells[0].rows.is_empty());
    assert!(reader.cells[0].payload().contains("+new"));
    reader.toggle_latest();
    assert!(paint(&mut reader, &state, &mut viewport, 60, 20).contains("new"));
    reader.toggle_latest();
    assert!(!paint(&mut reader, &state, &mut viewport, 45, 20).contains("new"));
    assert!(reader.cells[0].rows.is_empty());
}

#[test]
fn inline_commentary_timestamp_renders_without_polluting_copy() {
    let mut state = TuiState::default();
    state.push(
        "Step 6,000 strengthens the case.",
        TranscriptTone::Assistant,
    );
    let now_ms = chrono::Local::now().timestamp_millis();
    let expected_ts = crate::frontend::terminal::compact_timestamp(now_ms).unwrap();
    let entry = &mut state.transcript[0];
    entry.recorded_at_ms = Some(now_ms);
    entry.inline_timestamp = true;
    entry.pending = true;

    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    // Streamed paint first (no timestamp while pending), then finish in place so incremental
    // prefix reuse exercises uniquely-owned tail mutation for the inline timestamp.
    let streaming_screen = paint(&mut reader, &state, &mut viewport, 80, 10);
    assert!(!streaming_screen.contains(&expected_ts));
    state.transcript[0].pending = false;

    let screen = paint(&mut reader, &state, &mut viewport, 80, 10);
    assert!(
        screen.contains(&format!("Step 6,000 strengthens the case.  {expected_ts}")),
        "expected timestamp inline on same row, screen: {screen}"
    );

    let cell = Arc::clone(&reader.cells[0]);
    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: cell.id,
            offset: 0,
        },
        end: Anchor {
            entry: cell.id,
            offset: cell.text.len(),
        },
        dragging: false,
    });
    assert_eq!(
        reader.copy().as_deref(),
        Some("Step 6,000 strengthens the case.")
    );
}

#[test]
fn clock_tool_entry_renders_clock_marker_and_reason() {
    let mut state = TuiState::default();
    state.push_titled(
        "Waiting for three-quarter checkpoint.",
        "10m",
        TranscriptTone::Neutral,
    );
    let entry = &mut state.transcript[0];
    entry.role = Some(FrontendBlockRole::Tool);
    entry.symbol = Some(mobius::protocol::FrontendSymbol::Clock);
    entry.pending = true;

    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let screen = paint(&mut reader, &state, &mut viewport, 80, 10);
    assert!(screen.contains("◷ "), "screen: {screen}");
    assert!(
        screen.contains("Waiting for three-quarter checkpoint."),
        "screen: {screen}"
    );
}

#[test]
fn reasoning_folds_with_tools_and_preserves_copy_selection_and_scrollback() {
    let mut state = TuiState::default();
    state.push("before", TranscriptTone::Assistant);
    state.push(
        "**Inspecting reader**\n\nLooking at build_rows.",
        TranscriptTone::Reasoning,
    );
    state.push_titled(
        "Read · reader.rs",
        "fn build_rows()",
        TranscriptTone::Neutral,
    );
    state.transcript[2].role = Some(FrontendBlockRole::Tool);
    state.push("after", TranscriptTone::Assistant);

    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    let click = |reader: &mut Reader, viewport: &mut Viewport, row| {
        reader.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row,
                modifiers: KeyModifiers::NONE,
            },
            viewport,
        );
    };

    let closed = paint(&mut reader, &state, &mut viewport, 72, 12);
    assert!(closed.contains("▸ 1 thought · 1 tool call · Read · reader.rs"));
    assert!(!closed.contains("Looking at build_rows."));
    assert!(reader.cells[1].rows.is_empty());
    assert_eq!(reader.entry_row_count(&state.transcript[1], 72), 1);

    let scrollback = render_entry_for_scrollback(&state.transcript[1], 24, true);
    assert_eq!(scrollback.len(), 1);
    assert!(scrollback[0].width() <= 24);
    assert!(scrollback[0].to_string().starts_with("▸ ⢸ Inspecting"));

    reader.selection = Some(Selection {
        cells: reader.cells.iter().map(Arc::clone).collect(),
        start: Anchor {
            entry: reader.cells[0].id,
            offset: 0,
        },
        end: Anchor {
            entry: reader.cells[3].id,
            offset: 5,
        },
        dragging: false,
    });
    assert_eq!(reader.copy().as_deref(), Some("before\n\nafter"));

    let heading_row = reader
        .rows
        .iter()
        .position(|r| r.line.to_string().starts_with("▸ 1 thought"))
        .unwrap();
    click(
        &mut reader,
        &mut viewport,
        u16::try_from(heading_row).unwrap(),
    );
    let open = paint(&mut reader, &state, &mut viewport, 72, 12);
    assert!(open.contains("▾ 1 thought · 1 tool call · Read · reader.rs"));
    assert!(
        open.find("▸ ⢸ Inspecting reader…").unwrap() < open.find("▸ Read · reader.rs").unwrap()
    );

    click(
        &mut reader,
        &mut viewport,
        u16::try_from(heading_row + 1).unwrap(),
    );
    let expanded = paint(&mut reader, &state, &mut viewport, 72, 12);
    assert!(expanded.contains("Looking at build_rows.") && expanded.contains("▾ Hide details"));
    assert!(!expanded.contains("fn build_rows()"));
    assert_eq!(
        reader.copy().as_deref(),
        Some("**Inspecting reader**\n\nLooking at build_rows.")
    );

    click(
        &mut reader,
        &mut viewport,
        u16::try_from(heading_row).unwrap(),
    );
    assert_eq!(paint(&mut reader, &state, &mut viewport, 72, 12), closed);
}

#[test]
fn streaming_reasoning_tracks_live_thinking_without_grouping_clocks() {
    let mut state = TuiState::default();
    state.push(
        "**Inspecting**\nChecking build_rows",
        TranscriptTone::Reasoning,
    );
    state.transcript[0].pending = true;

    let mut reader = Reader::default();
    let mut viewport = Viewport::default();
    assert!(
        paint(&mut reader, &state, &mut viewport, 72, 8)
            .starts_with("▸ 1 thought · thinking · Checking build_rows")
    );

    // Expanding while streaming updates incrementally.
    reader.toggle_latest();
    paint(&mut reader, &state, &mut viewport, 72, 8);
    state.transcript[0].text.push_str(" now");
    assert!(paint(&mut reader, &state, &mut viewport, 72, 8).contains("Checking build_rows now"));
    reader.toggle_latest();

    // A tool arriving after stale-pending reasoning owns the active status, and clocks stay split.
    state.push_titled("Read · a.rs", "body", TranscriptTone::Neutral);
    state.transcript[1].role = Some(FrontendBlockRole::Tool);
    state.transcript[1].pending = true;
    assert!(
        paint(&mut reader, &state, &mut viewport, 72, 8)
            .starts_with("▸ 1 thought · 1 tool call · 1 running · Read · a.rs")
    );
    state.transcript[1].pending = false;
    assert!(
        paint(&mut reader, &state, &mut viewport, 72, 8)
            .starts_with("▸ 1 thought · 1 tool call · Read · a.rs")
    );

    state.push_titled("Wait", "5m", TranscriptTone::Neutral);
    state.transcript[2].role = Some(FrontendBlockRole::Tool);
    state.transcript[2].symbol = Some(mobius::protocol::FrontendSymbol::Clock);
    state.push("**Next**\nTrailing line", TranscriptTone::Reasoning);
    state.transcript[3].pending = true;
    state.push("Done.", TranscriptTone::Assistant);
    let settled = paint(&mut reader, &state, &mut viewport, 72, 10);
    assert!(settled.contains("◷ Wait"));
    assert!(settled.contains("▸ 1 thought · Next…"));
    assert!(!settled.contains("thinking"));
}
