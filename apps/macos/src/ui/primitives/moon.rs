//! The thinking mark (ThinkingMoon, MobiusLogo.swift): thinkingsand's pixel half-moon running
//! through its phases behind a bowed terminator, new moon to full and back, while the bot thinks. Every phase is drawn
//! once into one strip, and the renderer slides the strip behind the mark's clip. Reduce
//! Motion and inactive windows show the resting half-moon.

use super::{THINKING, icon, motion, palette};
use crate::numeric::ToFloat;
use gpui::{
    App, Bounds, ContentMask, IntoElement, Motion, MotionFrame, Pixels, RenderImage, RenderOnce,
    Styled as _, Window, canvas, point, px, size,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// The mark's grid, and the last lit column of each of its rows.
const GRID: u32 = 16;
const ENDS: [u32; 16] = [
    10, 12, 13, 14, 14, 15, 15, 15, 15, 15, 15, 14, 14, 13, 12, 10,
];
/// One loop: the terminator crosses the disc and comes back.
const FRAMES: u32 = 34;
const FRAMES_PER_SECOND: f64 = 8.;
/// The mark's colour for the active appearance, as the atlas's straight BGRA.
const fn moon_bgra(dark: bool) -> [u8; 4] {
    let [_, r, g, b] = super::thinking_rgb(dark).to_be_bytes();
    [b, g, r, 0xff]
}

thread_local! {
    /// The phase strip by its side in device pixels and appearance; one small texture per scale.
    static STRIPS: RefCell<HashMap<(u32, bool), Arc<RenderImage>>> = RefCell::default();
}

/// Whether cell (`column`, `row`) is lit in `frame`. The edge of the light carries the mark's
/// own checker dither, so frame 8 is exactly the logo and the new moon keeps a few specks.
fn lit(column: u32, row: u32, end: u32, frame: u32) -> bool {
    // One past the terminator's column on the middle rows: 0 is the full moon, 17 the new one.
    let middle = frame.min(FRAMES - frame);
    // A moon's terminator bows towards its limb, so a short row's edge moves less. The bow is
    // 60% of a true ellipse, in eightieths of a cell, and is flat only at the half-moon.
    let reach = 6 * (end - 7) + 32;
    let edge = (680 + middle * reach - 8 * reach) / 80;
    column <= end
        && column + end >= GRID - 1
        && (column + 1 > edge
            || ((column + 1 == edge || column + 2 == edge) && (row + column).is_multiple_of(2)))
}

/// Every phase side by side, `side` device pixels square each.
fn strip(side: u32, dark: bool) -> Option<Arc<RenderImage>> {
    if let Some(cached) = STRIPS.with(|strips| strips.borrow().get(&(side, dark)).map(Arc::clone)) {
        return Some(cached);
    }
    let width = side.checked_mul(FRAMES)?;
    let ink = moon_bgra(dark);
    let pixels = image::RgbaImage::from_fn(width, side, |x, y| {
        let row = y * GRID / side;
        let on = ENDS
            .iter()
            .zip(0..)
            .any(|(&end, at)| at == row && lit(x % side * GRID / side, row, end, x / side));
        image::Rgba(if on { ink } else { [0; 4] })
    });
    let image = Arc::new(RenderImage::new([image::Frame::new(pixels)]));
    STRIPS.with(|strips| strips.borrow_mut().insert((side, dark), Arc::clone(&image)));
    Some(image)
}

/// The mark at `size`, cycling its phases.
#[derive(IntoElement)]
pub(crate) struct ThinkingMark(pub Pixels);

impl RenderOnce for ThinkingMark {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let extent = self.0;
        let side = u32::try_from(
            size(extent, extent)
                .to_device_pixels(window.scale_factor())
                .width
                .0,
        );
        let p = palette(cx);
        let dark = p.is_dark();
        let image = side
            .ok()
            .filter(|side| *side > 0 && motion::is_animating(window, cx))
            .and_then(|side| strip(side, dark));
        let Some(image) = image else {
            return icon(THINKING, &p).size(extent).into_any_element();
        };
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                if !motion::in_view(bounds, window) {
                    return;
                }
                let strip = Bounds::new(bounds.origin, size(extent * FRAMES.to_f32(), extent));
                let phases = Motion::new(move |at| {
                    let frame = (motion::seconds(at) * FRAMES_PER_SECOND)
                        .floor()
                        .rem_euclid(f64::from(FRAMES));
                    MotionFrame {
                        offset: point(-extent * frame.to_f32(), px(0.)),
                        ..MotionFrame::default()
                    }
                })
                .max_fps(FRAMES_PER_SECOND.to_f32());
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    window.with_motion(phases, bounds.origin, |window| {
                        if let Err(error) =
                            window.paint_image(strip, strip, Default::default(), image, 0, false)
                        {
                            tracing::debug!(%error, "thinking mark could not be painted");
                        }
                    });
                });
            },
        )
        .size(extent)
        .flex_shrink_0()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_half_moon_frame_is_the_logo_and_the_ends_are_new_and_full() {
        for (&end, row) in ENDS.iter().zip(0..) {
            for column in 0..GRID {
                let logo = column <= end
                    && if row % 2 == 0 {
                        column == 6 || column >= 8
                    } else {
                        column >= 7
                    };
                assert_eq!(lit(column, row, end, 8), logo, "cell {column},{row}");
                assert_eq!(lit(column, row, end, FRAMES - 8), logo);
                assert!(
                    !lit(column, row, end, 17) || column == end,
                    "the new moon keeps only the dither on its limb"
                );
                assert_eq!(
                    lit(column, row, end, 0),
                    column <= end && column + end >= GRID - 1,
                    "full moon is the whole disc"
                );
            }
        }
    }

    #[test]
    fn moon_color_matches_heather_dusk_and_paper_in_bgra() {
        assert_eq!(moon_bgra(true), [0xfc, 0xfc, 0xfc, 0xff]);
        assert_eq!(moon_bgra(false), [0x66, 0x40, 0x50, 0xff]);
    }
}
