//! The shared animation clock and the spinner every running row turns with.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_MARKERS: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
const SPINNER_FRAME_MILLIS: u128 = 80;
/// The spinner glyph for now, on the shared clock so every spinner turns together.
pub(super) fn spinner() -> &'static str {
    if enabled() {
        spinner_at(elapsed_since_start())
    } else {
        "◌"
    }
}

/// The spinner glyph with its trailing gutter space, avoiding per-frame formatting.
pub(super) fn spinner_marker() -> &'static str {
    if enabled() {
        SPINNER_MARKERS
            .get(spinner_index(elapsed_since_start()))
            .copied()
            .unwrap_or("• ")
    } else {
        "◌ "
    }
}

fn spinner_index(elapsed: Duration) -> usize {
    let frame = elapsed.as_millis() / SPINNER_FRAME_MILLIS % SPINNER.len() as u128;
    usize::try_from(frame).unwrap_or(0)
}

fn spinner_at(elapsed: Duration) -> &'static str {
    SPINNER.get(spinner_index(elapsed)).copied().unwrap_or("•")
}

/// A single motion policy applies to tool marks, activity, and reconnect indicators.
/// Labels never scramble: text remains readable and stable during selection.
pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !reduced(
            std::env::var("MOBIUS_REDUCED_MOTION")
                .as_deref()
                .unwrap_or(""),
        )
    })
}

fn reduced(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// Time on the shared animation clock, so every animated mark moves together.
pub(super) fn elapsed() -> Duration {
    if enabled() {
        elapsed_since_start()
    } else {
        Duration::ZERO
    }
}

fn elapsed_since_start() -> Duration {
    PROCESS_START.get_or_init(Instant::now).elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_reduced_motion_values() {
        for value in ["1", "TRUE", "yes"] {
            assert!(reduced(value));
        }
        for value in ["", "0", "false"] {
            assert!(!reduced(value));
        }
        assert_eq!(spinner_at(Duration::ZERO), "⠋");
    }
}
