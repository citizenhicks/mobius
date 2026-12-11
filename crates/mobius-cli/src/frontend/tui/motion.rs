//! The shared animation clock, running spinner, and `ThinkingSand` moon.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_MARKERS: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
const SPINNER_FRAMES: u128 = 10;
const SPINNER_FRAME_MILLIS: u128 = 80;
const MOON_FRAME_MILLIS: u128 = 125;
const MOON_CYCLE_FRAMES: u128 = 34;

const _: () = {
    assert!(SPINNER.len() == SPINNER_MARKERS.len());
    assert!(SPINNER.len() as u128 == SPINNER_FRAMES);
};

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
    let frame = elapsed.as_millis() / SPINNER_FRAME_MILLIS % SPINNER_FRAMES;
    usize::try_from(frame).unwrap_or(0)
}

fn spinner_at(elapsed: Duration) -> &'static str {
    SPINNER.get(spinner_index(elapsed)).copied().unwrap_or("•")
}

/// The resting half-moon with its trailing gutter space, matching the logo mark.
pub(super) const HALF_MOON: &str = "⢸ ";

/// One braille cell and its gutter. Still rows and reduced motion show the logo's half-moon.
pub(super) fn thinking_marker(active: bool) -> &'static str {
    if active && enabled() {
        thinking_marker_at(elapsed_since_start())
    } else {
        HALF_MOON
    }
}

const fn thinking_marker_at(elapsed: Duration) -> &'static str {
    // MobiusLogo.swift and apps/macos/src/ui/primitives/moon.rs: 34 frames at 8 fps.
    let frame = elapsed.as_millis() / MOON_FRAME_MILLIS % MOON_CYCLE_FRAMES;
    let mirror = MOON_CYCLE_FRAMES - frame;
    let phase = if frame < mirror { frame } else { mirror };
    // Each braille dot covers an 8×4 block of the 16×16 native mask. Light it at these
    // Bayer coverage counts, row by row: (11,19), (27,3), (15,23), (31,7). This keeps
    // the last speck at new moon. Equal consecutive glyphs share a range on both passes.
    match phase {
        0..=2 => "⢿ ",
        3..=5 => "⢽ ",
        6 => "⢹ ",
        7..=9 => HALF_MOON,
        10..=11 => "⢰ ",
        12..=13 => "⢐ ",
        _ => "⠐ ",
    }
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

const fn reduced(value: &str) -> bool {
    value.eq_ignore_ascii_case("1")
        || value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("yes")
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

    #[test]
    fn moon_wanes_to_a_speck_and_retraces_its_phases() {
        let at = |ms| thinking_marker_at(Duration::from_millis(ms));
        assert_eq!(at(0), "⢿ ");
        assert_eq!(at(374), at(0));
        assert_eq!(at(375), "⢽ ");
        assert_eq!(at(1_000), "⢸ ");
        assert_eq!(at(2_125), "⠐ ");
        for frame in 0..=17 {
            assert_eq!(at(frame * 125), at((34 - frame) * 125));
        }
    }

    #[test]
    fn still_moon_is_the_half_phase_and_every_marker_keeps_its_gutter() {
        assert_eq!(
            thinking_marker(false),
            thinking_marker_at(Duration::from_secs(1))
        );
        for frame in 0..34 {
            let marker = thinking_marker_at(Duration::from_millis(frame * 125));
            let mut chars = marker.chars();
            assert!(matches!(chars.next(), Some('\u{2801}'..='\u{28ff}')));
            assert_eq!(chars.as_str(), " ");
        }
    }
}
