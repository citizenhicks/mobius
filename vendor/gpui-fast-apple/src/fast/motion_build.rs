pub fn export() -> String {
    "MotionTransform".into()
}

pub fn shader(input: &std::path::Path) -> String {
    const PATCH: &str = "src/fast/motion.patch";
    let upstream = std::fs::read(input).expect("read the upstream Metal shader");
    let hash = upstream
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    assert_eq!(
        hash, 0x281b122f2d8b77a3,
        "upstream shader changed; reconcile {PATCH}"
    );
    let source = std::str::from_utf8(&upstream).expect("the upstream Metal shader is UTF-8");
    let patch = std::fs::read_to_string(PATCH).expect("read motion.patch");
    apply_unified_patch(source, &patch, PATCH)
}

fn apply_unified_patch(source: &str, patch: &str, patch_name: &str) -> String {
    let source_lines: Vec<&str> = source.split_inclusive('\n').collect();
    let patch_lines: Vec<&str> = patch.split_inclusive('\n').collect();
    let mut output = String::with_capacity(source.len() + patch.len());
    let mut cursor: usize = 0;
    let mut index: usize = 0;

    while index < patch_lines.len() {
        let line = patch_lines[index];
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            index += 1;
            continue;
        }
        assert!(
            line.starts_with("@@ "),
            "{patch_name}: unexpected line at {}: {line:?}",
            index + 1
        );
        let (old_start, old_count, new_count) = parse_hunk_header(line, patch_name);
        let hunk_start = if old_count == 0 {
            old_start
        } else {
            old_start
                .checked_sub(1)
                .unwrap_or_else(|| panic!("{patch_name}: invalid hunk start {old_start}"))
        };
        assert!(
            hunk_start >= cursor && hunk_start <= source_lines.len(),
            "{patch_name}: hunk start {hunk_start} out of bounds (cursor={cursor}, total={})",
            source_lines.len()
        );
        for unchanged in &source_lines[cursor..hunk_start] {
            output.push_str(unchanged);
        }
        cursor = hunk_start;
        index += 1;

        let mut seen_old = 0usize;
        let mut seen_new = 0usize;
        while index < patch_lines.len() && !patch_lines[index].starts_with("@@ ") {
            let entry = patch_lines[index];
            let Some((prefix, body)) = entry.split_at_checked(1) else {
                panic!("{patch_name}: empty hunk line at {}", index + 1);
            };
            match prefix {
                " " => {
                    assert_eq!(
                        source_lines.get(cursor).copied(),
                        Some(body),
                        "{patch_name}: context mismatch at source line {}",
                        cursor + 1
                    );
                    output.push_str(body);
                    cursor += 1;
                    seen_old += 1;
                    seen_new += 1;
                }
                "-" => {
                    assert_eq!(
                        source_lines.get(cursor).copied(),
                        Some(body),
                        "{patch_name}: deletion mismatch at source line {}",
                        cursor + 1
                    );
                    cursor += 1;
                    seen_old += 1;
                }
                "+" => {
                    output.push_str(body);
                    seen_new += 1;
                }
                other => panic!("{patch_name}: unsupported hunk prefix {other:?}"),
            }
            index += 1;
        }
        assert_eq!(
            (seen_old, seen_new),
            (old_count, new_count),
            "{patch_name}: hunk line count mismatch"
        );
    }

    for trailing in &source_lines[cursor..] {
        output.push_str(trailing);
    }
    output
}

fn parse_hunk_header(line: &str, patch_name: &str) -> (usize, usize, usize) {
    let header = line
        .strip_prefix("@@ ")
        .and_then(|rest| rest.split(" @@").next())
        .unwrap_or_else(|| panic!("{patch_name}: malformed hunk header {line:?}"));
    let mut parts = header.split_whitespace();
    let old_range = parts
        .next()
        .and_then(|part| part.strip_prefix('-'))
        .unwrap_or_else(|| panic!("{patch_name}: missing old range in {line:?}"));
    let new_range = parts
        .next()
        .and_then(|part| part.strip_prefix('+'))
        .unwrap_or_else(|| panic!("{patch_name}: missing new range in {line:?}"));
    let (old_start, old_count) = parse_range(old_range, patch_name);
    let (_, new_count) = parse_range(new_range, patch_name);
    (old_start, old_count, new_count)
}

fn parse_range(range: &str, patch_name: &str) -> (usize, usize) {
    match range.split_once(',') {
        Some((start, count)) => (
            start
                .parse()
                .unwrap_or_else(|_| panic!("{patch_name}: invalid range start {range:?}")),
            count
                .parse()
                .unwrap_or_else(|_| panic!("{patch_name}: invalid range count {range:?}")),
        ),
        None => (
            range
                .parse()
                .unwrap_or_else(|_| panic!("{patch_name}: invalid range {range:?}")),
            1,
        ),
    }
}
