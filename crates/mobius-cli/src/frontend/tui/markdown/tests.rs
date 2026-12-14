use super::*;

fn plain_text(lines: &[Line<'_>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn wraps_lists_quotes_and_unicode_without_losing_styles() {
    let lines = render("> - **alpha beta gamma delta**", Style::default(), 16);
    assert_eq!(plain_text(&lines), "> - alpha beta\n>   gamma delta");
    assert!(
        lines[1]
            .spans
            .iter()
            .any(|span| span.content.contains("gamma")
                && span.style.add_modifier.contains(Modifier::BOLD))
    );
    let lines = render("- 界界界界界界", Style::default(), 8);
    assert_eq!(plain_text(&lines), "- 界界界\n  界界界");
    for width in [1, 2, 3, 4, 5, 8, 16, 80] {
        let lines = render("- **hello** e\u{301} 👨‍👩‍👧‍👦 world", Style::default(), width);
        assert!(plain_text(&lines).contains("e\u{301}"));
        assert!(plain_text(&lines).contains("👨‍👩‍👧‍👦"));
        assert!(lines.iter().all(|line| line.width() <= width.max(2)));
    }
}

#[test]
fn table_allocation_keeps_status_compact_and_prefers_prose_over_long_paths() {
    let path = "crates/mobius-cli/src/frontend/tui/very_long_module_name.rs";
    let prose = "A detailed explanation that should wrap across several readable lines without losing words";
    let source =
        format!("| Status | Path | Explanation |\n|---|---|---|\n| OK | {path} | {prose} |");
    let lines = render(&source, Style::default(), 60);
    assert!(lines.iter().all(|line| line.width() <= 60));
    let text = plain_text(&lines);
    let header: Vec<_> = text.lines().next().unwrap().split(" │ ").collect();
    assert_eq!(header[0].len(), "Status".len());
    assert_eq!(header[1].len(), 10);
    assert!(header[2].len() > header[1].len());
    let rows: Vec<_> = text
        .lines()
        .skip(2)
        .map(|line| line.split(" │ ").collect::<Vec<_>>())
        .collect();
    assert!(rows.len() > 1);
    assert_eq!(
        rows.iter().map(|row| row[1].trim()).collect::<String>(),
        path
    );
    assert_eq!(
        rows.iter()
            .flat_map(|row| row[2].split_whitespace())
            .collect::<Vec<_>>()
            .join(" "),
        prose
    );

    let narrow = render(&source, Style::default(), 20);
    assert!(narrow.iter().all(|line| line.width() <= 20));
    let text = plain_text(&narrow);
    assert!(text.contains("Status: OK"));
    assert!(text.contains("Path:"));
    assert!(text.contains("Explanation:"));
    assert!(!text.contains(" │ "));
}

#[test]
fn streaming_cache_matches_full_render_through_containers_references_and_resizing() {
    for source in [
        "First **paragraph**.\n\nSecond paragraph.\n\n# Heading\n\nTail",
        "Before\n\n```rust\nfn main() {\n\n}\n```\n\nAfter\n\nTail",
        "Before\n\n- first\n\n  continuation\n- second\n\nAfter\n\nTail",
        "Before\n\n> quote\n>\n> continued\n\nAfter\n\nTail",
        "Before\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nAfter\n\nTail",
        "Before\n\nHeading\n---\n\nAfter\n\nTail",
        "Before\n\n---\n\nAfter\n\nTail",
        "界 **λ**\r\n\r\n    indented code\r\n\r\nAfter\r\n\r\nTail",
        "Before\n\n<div>\n\nraw HTML\n</div>\n\nAfter\n\nTail",
        "[text][id]\n\nLater\n\n[id]: https://example.com\n",
        "[id]\n\nLater\n\n[id]:\nhttps://example.com\n",
        "See [docs](https://example.com).\n\n[x]: listening on :8080\n\n```text\n[x]: https://example.com\n```\n\nTail",
    ] {
        let mut cache = StreamCache::default();
        let mut lines = Vec::new();
        for end in 1..=source.len() {
            if let Some(prefix) = source.get(..end) {
                cache.render_into(prefix, Style::default(), 32, None, &mut lines);
                assert_eq!(lines, render(prefix, Style::default(), 32), "{prefix:?}");
            }
        }
        cache.render_into(source, Style::default(), 12, None, &mut lines);
        assert_eq!(lines, render(source, Style::default(), 12));
        let style = Style::default().fg(ratatui::style::Color::Blue);
        cache.render_into(source, style, 12, None, &mut lines);
        assert_eq!(lines, render(source, style, 12));
    }
}

#[test]
fn streaming_cache_keeps_prefix_across_links_generics_and_fenced_code_blocks() {
    let source = "See [docs](https://example.com) and `Vec<u8>`.\n\n```rust\n// [x]: https://example.com\nfn demo(xs: &[u8]) -> Vec<usize> {\n    xs.iter().map(|&b| usize::from(b)).collect()\n}\n```\n\n[x]: listening on :8080\n\nClosing paragraph.";
    let mut cache = StreamCache::default();
    let mut lines = Vec::new();
    let mut peak_prefix = 0;
    for end in 1..=source.len() {
        if let Some(prefix) = source.get(..end) {
            cache.render_into(prefix, Style::default(), 40, None, &mut lines);
            assert_eq!(lines, render(prefix, Style::default(), 40), "{prefix:?}");
            assert!(
                cache.prefix_bytes() >= peak_prefix,
                "prefix cache unexpectedly reset at {prefix:?}"
            );
            peak_prefix = cache.prefix_bytes();
        }
    }
    assert!(
        cache.prefix_bytes() > source.find("[x]: listening").unwrap_or_default(),
        "expected closed code blocks and `[x]:` lines to stay incrementally cached"
    );
}

#[test]
fn streaming_cache_logical_mode_matches_full_logical_render() {
    for source in [
        "First **paragraph**.\n\nSecond paragraph.\n\n# Heading\n\nTail",
        "Before\n\n```rust\nfn main() {\n\n}\n```\n\nAfter\n\nTail",
        "Before\n\n- first\n\n  continuation\n- second\n\nAfter\n\nTail",
        "Before\n\n> quote\n>\n> continued\n\nAfter\n\nTail",
        "Before\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nAfter\n\nTail",
        "界 **λ**\r\n\r\n    indented code\r\n\r\nAfter\r\n\r\nTail",
        "[text][id]\n\nLater\n\n[id]: https://example.com\n",
    ] {
        let mut cache = StreamCache::default();
        let mut lines = Vec::new();
        for end in 1..=source.len() {
            if let Some(prefix) = source.get(..end) {
                cache.render_logical_into(prefix, Style::default(), 32, &mut lines);
                assert_eq!(lines, logical(prefix, Style::default(), 32), "{prefix:?}");
            }
        }
        cache.render_logical_into(source, Style::default(), 14, &mut lines);
        assert_eq!(lines, logical(source, Style::default(), 14));
        let style = Style::default().fg(ratatui::style::Color::Green);
        cache.render_logical_into(source, style, 14, &mut lines);
        assert_eq!(lines, logical(source, style, 14));
    }
}

#[test]
fn links_render_clean_labels_record_spans_in_prose_and_tables_and_stream_identically() {
    let source = "Read [the full report](docs/completion.md#L12) and [`reader.rs`](src/reader.rs).\n\n\
        Ignore [local anchor](#section) and [unsafe](javascript:alert(1)).\n\n\
        | Item | File |\n|---|---|\n| Report | [completion](docs/completion.md) |\n\n\
        Reference [later][ref].\n\n[ref]: https://example.com/guide\n";

    let rendered = logical_with_links(source, Style::default(), 64);
    let rendered_text: String = rendered
        .iter()
        .map(|entry| {
            entry
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered_text.contains("Read the full report and reader.rs."));
    assert!(!rendered_text.contains("(docs/completion.md#L12)"));
    assert!(!rendered_text.contains("(src/reader.rs)"));
    assert!(!rendered_text.contains("(https://example.com/guide)"));

    let collected_links: Vec<(String, String)> = rendered
        .iter()
        .flat_map(|entry| {
            let full: String = entry
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            entry
                .links
                .iter()
                .map(move |link| {
                    let label = full.get(link.range.clone()).unwrap_or_default().to_owned();
                    (label, link.href.as_ref().to_owned())
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        collected_links,
        vec![
            ("the full report".into(), "docs/completion.md#L12".into()),
            ("reader.rs".into(), "src/reader.rs".into()),
            ("completion".into(), "docs/completion.md".into()),
            ("later".into(), "https://example.com/guide".into()),
        ]
    );

    let mut cache = StreamCache::default();
    let mut streamed = Vec::new();
    for end in 1..=source.len() {
        if let Some(prefix) = source.get(..end) {
            cache.render_logical_links_into(prefix, Style::default(), 64, &mut streamed);
            assert_eq!(
                streamed,
                logical_with_links(prefix, Style::default(), 64),
                "{prefix:?}"
            );
        }
    }
}

#[test]
fn growing_containers_reuse_unchanged_lines_and_keep_multiline_syntax() {
    for (start, end) in [
        ("~~~rust\n/* first\nsecond\npar", "t */ let n = 4;\n"),
        ("- first\n- second\n- thi", "rd\n"),
        ("> first\n>\n> second\n>\n> thi", "rd\n"),
        ("| wide | header |\n|---|---|\n| a | b |\n", "| c | d |\n"),
    ] {
        let mut cache = StreamCache::default();
        let mut lines = Vec::new();
        cache.render_logical_links_into(start, Style::default(), 64, &mut lines);
        let source = format!("{start}{end}");
        let keep = cache.render_logical_links_into(&source, Style::default(), 64, &mut lines);
        assert!(keep > 0, "{source}");
        assert_eq!(lines, logical_with_links(&source, Style::default(), 64));
    }
}

#[test]
fn incremental_code_fence_matches_full_render_across_reopens_wrapping_prefixes_and_interleaving() {
    let prefix = Some(LinePrefix {
        first: "• ",
        rest: "  ",
        style: Style::default(),
    });
    for source in [
        "```rust\nfn demo() {\n    let x = \"long line that wraps cleanly at narrow width\";\n```\n",
        "```rust\nfn demo() {\n```not_closing\n    let y = 2;\n```\n",
        "- ```rust\n  let a = 1;\n  let b = 2;\n  ```\n",
        "> ```rust\n> /* multi\n> line */\n> let ok = true;\n> ```\n>\n> ```rust\n> let second = 2;\n> ```\n",
    ] {
        let mut soft_cache = StreamCache::default();
        let mut soft_lines = Vec::new();
        let mut logical_cache = StreamCache::default();
        let mut logical_lines = Vec::new();
        for end in 1..=source.len() {
            if let Some(chunk) = source.get(..end) {
                soft_cache.render_into(chunk, Style::default(), 24, prefix, &mut soft_lines);
                let mut expected_soft = Vec::new();
                append_prefixed(
                    &mut expected_soft,
                    render_with_mode(chunk, Style::default(), 24, true, None).0,
                    prefix,
                );
                assert_eq!(soft_lines, expected_soft, "soft: {chunk:?}");

                logical_cache.render_logical_links_into(
                    chunk,
                    Style::default(),
                    40,
                    &mut logical_lines,
                );
                assert_eq!(
                    logical_lines,
                    logical_with_links(chunk, Style::default(), 40),
                    "logical: {chunk:?}"
                );
            }
        }
    }

    // Two caches sharing the same leading lines must never splice across each other.
    let mut first = StreamCache::default();
    let mut first_lines = Vec::new();
    let mut second = StreamCache::default();
    let mut second_lines = Vec::new();
    first.render_logical_links_into(
        "```rust\nfn main() {\n    let a = 1;\n",
        Style::default(),
        64,
        &mut first_lines,
    );
    second.render_logical_links_into(
        "```rust\nfn main() {\n    let b = 2;\n",
        Style::default(),
        64,
        &mut second_lines,
    );
    assert_eq!(
        second_lines,
        logical_with_links(
            "```rust\nfn main() {\n    let b = 2;\n",
            Style::default(),
            64
        )
    );
    let updated_first = "```rust\nfn main() {\n    let a = 1;\n    let c = 3;\n";
    first.render_logical_links_into(updated_first, Style::default(), 64, &mut first_lines);
    assert_eq!(
        first_lines,
        logical_with_links(updated_first, Style::default(), 64)
    );

    // A line exceeding the highlight limit mid-stream falls back cleanly to plain code.
    let mut overflow = StreamCache::default();
    let mut overflow_lines = Vec::new();
    let start = "```rust\nlet ok = 1;\n";
    overflow.render_logical_links_into(start, Style::default(), 64, &mut overflow_lines);
    let huge = format!("{start}{}\n", "x".repeat(5000));
    overflow.render_logical_links_into(&huge, Style::default(), 64, &mut overflow_lines);
    assert_eq!(
        overflow_lines,
        logical_with_links(&huge, Style::default(), 64)
    );
}
