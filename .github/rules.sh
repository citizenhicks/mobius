#!/bin/sh
# Repository checks outside Clippy. Prints each violation as file:line and
# exits non-zero when any remain. Test code (`#[cfg(test)]` items, `tests.rs`,
# `tests/`) is exempt from production source rules. A line may opt out with a trailing
# `// rules-allow: <reason>` comment that says why the rule does not apply there.
set -eu
cd "$(dirname "$0")/.."

# Production Rust sources, without test files.
sources() {
    find crates -name '*.rs' \
        ! -name 'tests.rs' ! -path '*/tests/*' \
        ! -path '*/target/*'
}

# Prints file:line:text for production lines matching an extended regex, skipping each
# `#[cfg(test)]` item by following its braces. Patterns use bracket classes, which awk
# keeps literal, rather than backslash escapes.
production_matches() {
    pattern=$1
    shift
    sources | grep -v -E "${1:-^$}" | while read -r file; do
        awk -v pattern="$pattern" -v file="$file" '
            skip == 1 {
                opened += gsub(/\{/, "{"); closed += gsub(/\}/, "}")
                if (opened > 0 && opened == closed) { skip = 0 }
                else if (opened == 0 && $0 ~ /;[[:space:]]*$/) { skip = 0 }
                next
            }
            /^[[:space:]]*#\[cfg\(test\)\]/ { skip = 1; opened = 0; closed = 0; next }
            {
                # Arc::clone, Rc::clone and Weak::clone share a handle, the one sanctioned way to share.
                line = $0
                gsub(/(Arc|Rc|Weak)::clone[(]/, "", line)
            }
            line ~ pattern && $0 !~ /^[[:space:]]*\/\// && $0 !~ /rules-allow: / {
                print file ":" NR ":" $0
            }
        ' "$file"
    done
}

# Prints file:line:text across all Rust files (including tests) for structural rules.
all_matches() {
    pattern=$1
    find crates -name '*.rs' ! -path '*/target/*' | while read -r file; do
        awk -v pattern="$pattern" -v file="$file" '
            $0 ~ pattern && $0 !~ /^[[:space:]]*\/\// && $0 !~ /rules-allow: / {
                print file ":" NR ":" $0
            }
        ' "$file"
    done
}

failures=0
report() {
    rule=$1
    found=$2
    if [ -n "$found" ]; then
        printf '%s\n%s\n\n' "$rule" "$found"
        failures=$((failures + 1))
    fi
}

report "No clones in production code (.clone(), .cloned(), Type::clone): borrow, move or take; share handles with Arc::clone(&x)." \
    "$(production_matches '[.]clone[(][)]|[.]cloned[(][)]|::clone[(]')"

script_hosted_matches=$(find crates -path '*/scripts/*' -type f ! -path '*/target/*' -exec grep -HnE '[Mm](ö|o)bius [Cc]loud|[Cc]loud [Pp]lus|thinkingsand' {} + 2>/dev/null || true)
report "No hosted-service specifics: Cloud, Cloud Plus, billing or service domains." \
    "$(printf '%s\n%s' "$(production_matches '[Mm](ö|o)bius [Cc]loud|[Cc]loud [Pp]lus|[Bb]illing([^_]|$)|thinkingsand[.]dev|dev[.]thinkingsand')" "$script_hosted_matches" | sed '/^$/d')"

report "No compatibility code: no serde aliases." \
    "$(production_matches 'serde[(][^)]*alias')"

report "Use native Rust test modules (<module>/tests.rs or <module>/tests/*.rs), not *_tests.rs or *_tests/." \
    "$(find crates \( -name '*_tests.rs' -o -name '*_tests' \) ! -path '*/target/*')"

report "Use Rust's native module hierarchy instead of #[path = ...]." \
    "$(all_matches '^[[:space:]]*#[[]path[[:space:]]*=')"

report "Provider IDs are matched only in provider code." \
    "$(production_matches '"(anthropic|claude|kimi|deepseek|mistral|openai|openai_codex|openrouter|chat_gpt|open_router)"' \
        '^crates/mobius/src/backend/model/|^crates/mobius-gateway/src/harness/mobius/assembly[.]rs$')"

middleware='"(artifacts|attachments|compaction|computer_control|extensions|image_generation|instructions|intelligent_ui|memory|questions|subagents|tasks)"'
report "The terminal frontend renders the catalog and never branches on middleware names." \
    "$(production_matches "$middleware" \
        '^(crates/mobius|crates/mobius-gateway)/|^crates/mobius-cli/src/[^f]|/frontend/catalog[.]rs$')"

dependencies=$(cargo tree -p mobius -e normal --prefix none --locked)
report "The mobius crate never depends on terminal UI crates." \
    "$(printf '%s\n' "$dependencies" | grep -E '^(ratatui|crossterm) ' || true)"

for crate in mobius mobius-gateway mobius-cli; do
    contents=$(cargo package --list --locked --allow-dirty -p "$crate")
    for notice in LICENSE NOTICE; do
        if ! printf '%s\n' "$contents" | grep -Fx "$notice" >/dev/null; then
            report "Missing $notice from the published $crate package." "crates/$crate/Cargo.toml"
        fi
    done
done

if [ "$failures" -gt 0 ]; then
    echo "$failures rule(s) failed"
    exit 1
fi
echo "All rules pass"
