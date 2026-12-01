//! The shared loading indicator uses the bundled ring and GPUI's synced SVG clock.

use super::controls::palette;
use super::motion;
use gpui::prelude::*;
use gpui::{App, Hsla, Pixels, TimedTransformation, Transformation, Window, svg};

/// The shared loading indicator; `color` defaults to the accent.
#[derive(IntoElement)]
pub(crate) struct Spinner {
    size: Pixels,
    color: Option<Hsla>,
}

impl Spinner {
    pub(crate) fn new(size: Pixels) -> Self {
        Self { size, color: None }
    }

    pub(crate) fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for Spinner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        svg()
            .path("icons/mobius.spinner.svg")
            .size(self.size)
            .flex_shrink_0()
            .text_color(self.color.unwrap_or_else(|| palette(cx).accent))
            .when(motion::is_animating(window, cx), |svg| {
                svg.with_timed_transformation(
                    TimedTransformation::rotation(
                        motion::SPINNER_PERIOD,
                        Transformation::default(),
                    )
                    .with_max_fps(motion::SMOOTH_FPS),
                )
            })
    }
}
