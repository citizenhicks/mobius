//! The shared animation clock, running spinner, and `ThinkingSand` moon.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::frontend::theme::LOGO_LINE;

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_MARKERS: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
const SPINNER_FRAMES: u128 = 10;
const SPINNER_FRAME_MILLIS: u128 = 80;
const MOON_FRAME_MILLIS: u128 = 125;
const MOON_CYCLE_FRAMES: u128 = 34;
const MOON_GRID: u32 = 16;
const MOON_RESTING_FRAME: u32 = 8;
/// Last lit column on each row of the 16×16 thinkingsand moon disc, matching the native apps.
const MOON_ENDS: [u32; 16] = [
    10, 12, 13, 14, 14, 15, 15, 15, 15, 15, 15, 14, 14, 13, 12, 10,
];
/// Braille dot bits by dot row (0..4) then dot column (0..2).
const BRAILLE_DOTS: [[u32; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
/// Width of the 16×16 moon mark in terminal columns (2 dots per column).
pub(super) const MOON_LOGO_COLS: usize = 8;
/// Height of the 16×16 moon mark in terminal rows (4 dots per row).
pub(super) const MOON_LOGO_ROWS: usize = 4;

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

/// Two-cell braille moon mark for terminal tab titles, matching [`LOGO_LINE`] (`⢕⡷`) when still
/// or under reduced motion and cycling the 34-frame macOS `ThinkingMark` phase loop when active.
pub(crate) fn tab_moon(active: bool) -> &'static str {
    if active && enabled() {
        tab_moon_at(elapsed_since_start())
    } else {
        LOGO_LINE
    }
}

/// The 16×16 pixel-exact thinkingsand moon mark rendered into 4 rows × 8 braille cells.
/// Reduced motion shows the resting half-moon (frame 8); when animated it starts at the
/// half-moon and cycles through the 34-frame phase loop at 8 fps, matching macOS and iOS.
pub(super) fn moon_logo(animated: bool) -> [String; 4] {
    let frame = if animated && enabled() {
        let step = elapsed_since_start().as_millis() / MOON_FRAME_MILLIS % MOON_CYCLE_FRAMES;
        let offset = u32::try_from(step).unwrap_or(0);
        (MOON_RESTING_FRAME + offset) % 34
    } else {
        MOON_RESTING_FRAME
    };
    moon_logo_at(frame)
}

/// Whether cell (`column`, `row`) of the 16×16 moon is lit at `frame`, carrying the same
/// bowed terminator and checker dither as `apps/macos/src/ui/primitives/moon.rs` and `MobiusLogo.swift`.
const fn moon_lit(column: u32, row: u32, end: u32, frame: u32) -> bool {
    let step = frame % 34;
    let mirror = 34 - step;
    let middle = if step < mirror { step } else { mirror };
    let reach = 6 * (end - 7) + 32;
    let edge = (680 + middle * reach - 8 * reach) / 80;
    column <= end
        && column + end >= MOON_GRID - 1
        && (column + 1 > edge
            || ((column + 1 == edge || column + 2 == edge) && (row + column).is_multiple_of(2)))
}

fn moon_logo_at(frame: u32) -> [String; 4] {
    std::array::from_fn(|band| {
        let mut row_text = String::with_capacity(MOON_LOGO_COLS * 3);
        let base_row = u32::try_from(band * 4).unwrap_or(0);
        for col in 0_u32..8 {
            let mut code = 0_u32;
            for (dy, bits) in (0_u32..4).zip(BRAILLE_DOTS.iter()) {
                let row = base_row + dy;
                let Some(&end) = MOON_ENDS.get(usize::try_from(row).unwrap_or(usize::MAX)) else {
                    continue;
                };
                for (dx, &bit) in (0_u32..2).zip(bits.iter()) {
                    if moon_lit(col * 2 + dx, row, end, frame) {
                        code |= bit;
                    }
                }
            }
            let glyph = char::from_u32(0x2800 + code)
                .filter(|_| code != 0)
                .unwrap_or(' ');
            row_text.push(glyph);
        }
        row_text
    })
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

const fn tab_moon_at(elapsed: Duration) -> &'static str {
    let step = elapsed.as_millis() / MOON_FRAME_MILLIS % MOON_CYCLE_FRAMES;
    let frame = (MOON_RESTING_FRAME as u128 + step) % MOON_CYCLE_FRAMES;
    let mirror = MOON_CYCLE_FRAMES - frame;
    let phase = if frame < mirror { frame } else { mirror };
    match phase {
        0..=2 => "⢾⡷",
        3..=5 => "⢼⡷",
        6..=8 => LOGO_LINE,
        9..=11 => "⠀⡷",
        12..=13 => "⠀⠵",
        14..=15 => "⠀⠰",
        _ => "⠀⠐",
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

    #[test]
    fn moon_logo_matches_native_phases_and_is_symmetric() {
        assert_eq!(
            moon_logo_at(MOON_RESTING_FRAME),
            ["   ⢕⣿⣷⣦⡀", "   ⢕⣿⣿⣿⣷", "   ⢕⣿⣿⣿⡿", "   ⢕⣿⡿⠟⠁"]
        );
        assert_eq!(
            moon_logo_at(0),
            ["⢀⣴⣾⣿⣿⣷⣦⡀", "⣾⣿⣿⣿⣿⣿⣿⣷", "⢿⣿⣿⣿⣿⣿⣿⡿", "⠈⠻⢿⣿⣿⡿⠟⠁"]
        );
        for frame in 1..17 {
            assert_eq!(moon_logo_at(frame), moon_logo_at(34 - frame));
        }
        let new_moon = moon_logo_at(17);
        assert!(new_moon.iter().any(|row| row.trim() != ""));
        assert!(
            new_moon
                .iter()
                .all(|row| row.chars().count() == MOON_LOGO_COLS)
        );
    }

    #[test]
    fn tab_moon_starts_at_logo_line_keeps_fixed_two_cell_width_and_is_symmetric() {
        assert_eq!(tab_moon(false), LOGO_LINE);
        assert_eq!(tab_moon_at(Duration::ZERO), LOGO_LINE);
        let mut seen = std::collections::BTreeSet::new();
        for step in 0..34 {
            let glyph = tab_moon_at(Duration::from_millis(step * 125));
            assert_eq!(glyph.chars().count(), 2);
            seen.insert(glyph);
        }
        assert!(seen.contains("⢾⡷"));
        assert!(seen.contains(LOGO_LINE));
        assert!(seen.contains("⠀⠐"));
    }
}
