//! Shared semantic matching, twin disambiguation, and outline diffing for desktop trees.
#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "Linux desktop semantics helpers are invoked by linux.rs on Linux targets"
    )
)]

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use sha2::{Digest as _, Sha256};

use crate::computer_runtime::config;

/// Normalized bounding rectangle in screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Bounds {
    pub(crate) fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    fn gap_distance(self, other: Self) -> f64 {
        let dx = (self.x - (other.x + other.width))
            .max(other.x - (self.x + self.width))
            .max(0.0);
        let dy = (self.y - (other.y + other.height))
            .max(other.y - (self.y + self.height))
            .max(0.0);
        dx.hypot(dy) + (self.center().1 - other.center().1).abs() / 2.0
    }

    fn overlaps_column(self, other: Self) -> bool {
        self.x < other.x + other.width && other.x < self.x + self.width
    }
}

/// One actionable or readable node in a desktop accessibility tree.
#[derive(Debug)]
pub(crate) struct UiNode {
    pub(crate) id: String,
    pub(crate) role: String,
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) toggle: Option<bool>,
    pub(crate) depth: usize,
    pub(crate) bounds: Option<Bounds>,
    pub(crate) actions: Vec<String>,
    pub(crate) bus_name: String,
    pub(crate) object_path: String,
}

impl UiNode {
    pub(crate) fn outline_text(&self) -> String {
        let mut line = self.role.to_ascii_lowercase();
        if !self.label.is_empty() {
            line.push_str(" \"");
            line.push_str(&truncate_chars(&self.label, 120));
            line.push('"');
        }
        if let Some(value) = &self.value
            && value != &self.label
        {
            line.push_str(" = \"");
            line.push_str(&truncate_chars(value, 200));
            line.push('"');
        }
        if let Some(on) = self.toggle {
            line.push_str(if on { " [on]" } else { " [off]" });
        }
        if !self.enabled {
            line.push_str(" disabled");
        }
        if !self.actions.is_empty() {
            line.push_str(" (");
            line.push_str(&self.actions.join(", "));
            line.push(')');
        }
        line
    }

    pub(crate) fn is_text_input(&self) -> bool {
        matches!(
            self.role.as_str(),
            "text" | "entry" | "password text" | "search" | "combo box" | "spin button"
        )
    }

    pub(crate) fn is_toggle(&self) -> bool {
        self.toggle.is_some()
            || matches!(
                self.role.as_str(),
                "check box" | "toggle button" | "switch" | "radio button" | "check menu item"
            )
    }
}

/// Result of disambiguating identical sibling controls using nearby row context.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TwinResolution {
    Unique(usize),
    Ambiguous(usize),
}

static SYNONYM_INDEX: LazyLock<HashMap<&'static str, Vec<usize>>> = LazyLock::new(|| {
    let mut index: HashMap<&'static str, Vec<usize>> = HashMap::new();
    for (group_id, group) in config::desktop_runtime().synonyms.groups.iter().enumerate() {
        for word in group {
            index.entry(word.as_str()).or_default().push(group_id);
        }
    }
    index
});

const STOP_WORDS: &[&str] = &[
    "the", "a", "an", "my", "to", "of", "in", "on", "for", "and", "it", "this", "that", "with",
    "is", "at", "button", "link", "field", "tab", "click", "press", "tap",
];

pub(crate) fn words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn content_words(text: &str) -> HashSet<String> {
    words(text)
        .into_iter()
        .filter(|word| !STOP_WORDS.contains(&word.as_str()))
        .collect()
}

fn shares_synonym(left: &str, right: &str) -> bool {
    let (Some(left_groups), Some(right_groups)) =
        (SYNONYM_INDEX.get(left), SYNONYM_INDEX.get(right))
    else {
        return false;
    };
    left_groups.iter().any(|group| right_groups.contains(group))
}

fn shares_stem(left: &str, right: &str) -> bool {
    left.len() >= 4 && right.len() >= 4 && (left.starts_with(right) || right.starts_with(left))
}

/// Scores how closely `label` matches `query` using exact words, synonyms, and stems.
pub(crate) fn label_score(label: &str, query: &str) -> u32 {
    let query_words = content_words(query);
    if query_words.is_empty() {
        return 0;
    }
    let label_lower = label.trim().to_lowercase();
    let query_lower = query.trim().to_lowercase();
    if !query_lower.is_empty() && label_lower == query_lower {
        return 100;
    }
    let mut score = 0_u32;
    for word in content_words(label) {
        if query_words.contains(&word) {
            score = score.saturating_add(10);
        } else if query_words
            .iter()
            .any(|target| shares_synonym(&word, target))
        {
            score = score.saturating_add(6);
        } else if query_words.iter().any(|target| shares_stem(&word, target)) {
            score = score.saturating_add(3);
        }
    }
    score
}

/// Ranks matching nodes by semantic score, optional role filter, and tree order.
pub(crate) fn rank_nodes(nodes: &[UiNode], query: &str, role: Option<&str>) -> Vec<(usize, u32)> {
    let needle = query.trim().to_lowercase();
    let role_filter = role.map(str::to_lowercase);
    let mut ranked = nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| {
            if !node.enabled {
                return None;
            }
            if let Some(expected) = &role_filter
                && !node.role.to_lowercase().contains(expected.as_str())
            {
                return None;
            }
            let mut score = label_score(&node.label, query);
            if score == 0 && !needle.is_empty() {
                let text = node.outline_text().to_lowercase();
                if text.contains(&needle) {
                    score = 2;
                }
            }
            (score > 0).then_some((index, score))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    ranked
}

/// Disambiguates multiple controls sharing role+label using spatial proximity to `near` text.
pub(crate) fn settle_twin(nodes: &[UiNode], picked: usize, near: Option<&str>) -> TwinResolution {
    let Some(target) = nodes.get(picked) else {
        return TwinResolution::Ambiguous(0);
    };
    let twins = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.enabled && node.role == target.role && node.label == target.label)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if twins.len() <= 1 {
        return TwinResolution::Unique(picked);
    }
    let Some(context) = near.filter(|value| !value.trim().is_empty()) else {
        return TwinResolution::Ambiguous(twins.len());
    };
    let anchor = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.label != target.label && node.bounds.is_some())
        .map(|(index, node)| (index, label_score(&node.label, context)))
        .filter(|(_, score)| *score > 0)
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)));
    let Some((anchor_index, _)) = anchor else {
        return TwinResolution::Ambiguous(twins.len());
    };
    let Some(anchor_bounds) = nodes.get(anchor_index).and_then(|node| node.bounds) else {
        return TwinResolution::Ambiguous(twins.len());
    };
    let mut scored = twins
        .iter()
        .filter_map(|&index| {
            let bounds = nodes.get(index)?.bounds?;
            Some((index, bounds.gap_distance(anchor_bounds), bounds))
        })
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| left.1.total_cmp(&right.1));
    let Some(&(best_index, best_dist, best_bounds)) = scored.first() else {
        return TwinResolution::Unique(picked);
    };
    if let Some(&(_, second_dist, second_bounds)) = scored.get(1) {
        let margin = config::desktop_runtime().twin_margin_px;
        let only_column = best_bounds.overlaps_column(anchor_bounds)
            && !second_bounds.overlaps_column(anchor_bounds);
        if second_dist - best_dist < margin && !only_column {
            return TwinResolution::Ambiguous(twins.len());
        }
    }
    TwinResolution::Unique(best_index)
}

/// Picks the best enabled text input matching `field`, falling back to the first text input.
pub(crate) fn select_field(nodes: &[UiNode], field: &str) -> Option<usize> {
    let ranked = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.enabled && node.is_text_input())
        .map(|(index, node)| (index, label_score(&node.label, field)))
        .collect::<Vec<_>>();
    ranked
        .iter()
        .filter(|(_, score)| *score > 0)
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)))
        .or_else(|| ranked.first())
        .map(|&(index, _)| index)
}

/// Formats an indented accessibility outline, filtered by optional semantic/substring `query`.
pub(crate) fn format_outline(nodes: &[UiNode], query: Option<&str>) -> String {
    let filter = query.map(str::trim).filter(|value| !value.is_empty());
    let mut lines = Vec::new();
    for node in nodes {
        let text = node.outline_text();
        if let Some(needle) = filter
            && label_score(&node.label, needle) == 0
            && !text.to_lowercase().contains(&needle.to_lowercase())
        {
            continue;
        }
        let indent = "  ".repeat(node.depth.min(8));
        lines.push(format!("{indent}[{}] {text}", node.id));
    }
    lines.join("\n")
}

/// Diffs added (`+ [id] ...`) and removed (`- ...`) outline rows against a previous snapshot.
pub(crate) fn diff_outline(previous: &[String], current: &[UiNode]) -> String {
    let mut remaining: HashMap<&str, usize> = HashMap::new();
    for row in previous {
        *remaining.entry(row.as_str()).or_insert(0) += 1;
    }
    let mut added = Vec::new();
    for node in current {
        let row = node.outline_text();
        if let Some(count) = remaining.get_mut(row.as_str())
            && *count > 0
        {
            *count -= 1;
        } else {
            added.push(format!("+ [{}] {row}", node.id));
        }
    }
    let mut removed = Vec::new();
    for (row, count) in remaining {
        for _ in 0..count {
            removed.push(format!("- {row}"));
        }
    }
    removed.sort_unstable();
    added.extend(removed);
    if added.is_empty() {
        "No change since the previous inspect.".into()
    } else {
        added.join("\n")
    }
}

/// Canonicalizes a key name through the data-driven alias table in `defaults.toml`.
pub(crate) fn canonical_key(key: &str) -> String {
    let lower = key.trim().to_ascii_lowercase();
    config::desktop_runtime()
        .key_aliases
        .get(&lower)
        .map_or(lower, String::from)
}

/// Computes a deterministic SHA-256 frame digest for unchanged-capture gating.
pub(crate) fn frame_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, label: &str, bounds: Option<Bounds>) -> UiNode {
        UiNode {
            id: id.into(),
            role: role.into(),
            label: label.into(),
            value: None,
            enabled: true,
            toggle: None,
            depth: 0,
            bounds,
            actions: vec!["press".into()],
            bus_name: String::new(),
            object_path: String::new(),
        }
    }

    #[test]
    fn semantic_ranking_matches_synonyms_and_stems() {
        let nodes = vec![
            node("s1:1", "push button", "Cancel", None),
            node("s1:2", "push button", "Preferences", None),
            node("s1:3", "push button", "Downloads", None),
        ];
        let settings = rank_nodes(&nodes, "settings", None);
        assert_eq!(settings.first().map(|&(index, _)| index), Some(1));
        let download = rank_nodes(&nodes, "download", None);
        assert_eq!(download.first().map(|&(index, _)| index), Some(2));
    }

    #[test]
    fn twin_disambiguation_uses_nearby_row_bounds() {
        let nodes = vec![
            node(
                "s1:1",
                "label",
                "Invoice 2026",
                Some(Bounds {
                    x: 10.0,
                    y: 20.0,
                    width: 120.0,
                    height: 24.0,
                }),
            ),
            node(
                "s1:2",
                "push button",
                "Open",
                Some(Bounds {
                    x: 200.0,
                    y: 20.0,
                    width: 60.0,
                    height: 24.0,
                }),
            ),
            node(
                "s1:3",
                "label",
                "Receipt 2025",
                Some(Bounds {
                    x: 10.0,
                    y: 120.0,
                    width: 120.0,
                    height: 24.0,
                }),
            ),
            node(
                "s1:4",
                "push button",
                "Open",
                Some(Bounds {
                    x: 200.0,
                    y: 120.0,
                    width: 60.0,
                    height: 24.0,
                }),
            ),
        ];
        assert_eq!(settle_twin(&nodes, 1, None), TwinResolution::Ambiguous(2));
        assert_eq!(
            settle_twin(&nodes, 1, Some("Receipt 2025")),
            TwinResolution::Unique(3)
        );
        assert_eq!(
            settle_twin(&nodes, 3, Some("Invoice 2026")),
            TwinResolution::Unique(1)
        );
    }

    #[test]
    fn key_aliases_and_outline_diff_work_deterministically() {
        assert_eq!(canonical_key("Enter"), "return");
        assert_eq!(canonical_key("Backspace"), "delete");
        assert_eq!(canonical_key("ESC"), "escape");
        assert_eq!(canonical_key("a"), "a");
        let previous = vec!["push button \"Old\" (press)".into()];
        let current = vec![node("s2:1", "push button", "New", None)];
        assert_eq!(
            diff_outline(&previous, &current),
            "+ [s2:1] push button \"New\" (press)\n- push button \"Old\" (press)"
        );
    }
}
