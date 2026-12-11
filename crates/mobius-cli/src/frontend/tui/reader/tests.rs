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
    assert!(
        cell.rows[0]
            .line
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(cell.rows[0].line.style.bg, current().style(Role::Text).bg);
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
    assert!(reader.rows.iter().any(|row| !row.toggle.is_empty()));
    for _ in 0..4 {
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
            offset: 21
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
    assert!(compact.contains("more rows"));
    assert!(reader.rows.len() <= 5);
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
    assert!(screen.contains("2 calls"));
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
        assert!(row.range.contains(&anchor.offset));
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
