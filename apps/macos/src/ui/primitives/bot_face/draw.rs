//! Building a face's elements at a pose, with the GPU motions that carry each part along
//! its course: the body's turn, the head, the ground shadow and z's.

use super::mood::{BotMood, Eye};
use super::pose::{Course, Pose};
use crate::ui::primitives::motion;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Div, Hsla, IntoElement, MotionFrame, ParentElement, Pixels, RenderOnce,
    SharedString, Styled, Window, black, div, point, px, svg,
};
use gpui_component::menu::PopupMenuItem;
use mobius_gateway::wire::BotShape;
use std::time::Instant;

/// Faces this large drift z's, stand on a ground shadow and turn by hand.
pub(super) const DETAIL: Pixels = px(40.);
/// Radians the body turns for a gaze of one face width.
const GAZE_TURN: f32 = 2.2;

/// A pose's turn as the body's shader takes it, yaw then pitch: a pose looks right and
/// down for positive values, the shader left and up.
fn turn(pose: Pose) -> [f32; 2] {
    [
        -(pose.gaze.x * GAZE_TURN + pose.spin.x),
        -(pose.gaze.y * GAZE_TURN + pose.spin.y),
    ]
}

/// Seconds since `since` at `at`.
pub(super) fn clock(since: Instant, at: Instant) -> f32 {
    motion::sampled(at)
        .saturating_duration_since(since)
        .as_secs_f32()
}

/// How far a pose lifts the head off its ground shadow.
pub(super) fn lift(pose: Pose) -> f32 {
    (-pose.head.y).max(0.) * 6.
}

/// The ground shadow's width at `pose`, as a fraction of the face.
pub(super) fn shadow_width(pose: Pose) -> f32 {
    0.72 * (1. - lift(pose) * 0.5)
}

/// The face laid out at its course's pose now; while it glides, every part moves with it.
/// The body is one quad whose fill the renderer lights as a solid, eyes included.
pub(super) fn face(
    tint: Hsla,
    shape: BotShape,
    size: Pixels,
    eyes: [Eye; 2],
    course: &Course,
) -> Div {
    let (solid, eye_height) = solid(shape);
    let detail = size >= DETAIL;
    let pose = course.pose();
    let blink = if eyes.contains(&Eye::Shut) { 0.1 } else { 1. };
    // The ground shadow stays on the floor: it follows the head sideways only, and
    // narrows and fades as the head lifts.
    let shadow = course.moving(
        svg()
            .path("icons/face.shadow.svg")
            .absolute()
            .left(size * (0.5 - shadow_width(pose) / 2.))
            .top(size * (0.995 - pose.head.y))
            .w(size * shadow_width(pose))
            .h(size * 0.13)
            .text_color(black().opacity(1. - lift(pose) * 0.6)),
        move |now, to| MotionFrame {
            offset: point(px(0.), size * -(now.head.y - to.head.y)),
            scale: gpui::size(shadow_width(now) / shadow_width(to), 1.),
            opacity: (1. - lift(now) * 0.6) / (1. - lift(to) * 0.6),
            ..MotionFrame::default()
        },
    );
    let body = course.moving(
        div().absolute().top_0().left_0().size(size).bg(gpui::blob(
            tint,
            solid,
            turn(pose),
            blink,
            eyes.map(Eye::drawing),
            eye_height,
        )),
        |now, to| {
            let (now, to) = (turn(now), turn(to));
            MotionFrame {
                custom: [now[0] - to[0], now[1] - to[1]],
                ..MotionFrame::default()
            }
        },
    );
    div()
        .size(size)
        .flex_shrink_0()
        .relative()
        .left(size * pose.head.x)
        .top(size * pose.head.y)
        .when(detail, |face| face.child(shadow))
        .child(body)
}

/// `face` with its head following its course, which carries every other part.
pub(super) fn moving_face(
    face: impl IntoElement + 'static,
    size: Pixels,
    course: &Course,
) -> AnyElement {
    course.moving(face, move |now, to| MotionFrame {
        offset: point(
            size * (now.head.x - to.head.x),
            size * (now.head.y - to.head.y),
        ),
        ..MotionFrame::default()
    })
}

/// The shape's number in the renderer's solids, and how far above the centre its eyes
/// sit (BotFace.metal's table).
fn solid(shape: BotShape) -> (u32, f32) {
    match shape {
        BotShape::Circle => (0, 0.04),
        BotShape::Squircle => (1, 0.04),
        BotShape::Triangle => (2, -0.08),
        BotShape::Diamond => (3, 0.04),
        BotShape::Hexagon => (4, 0.04),
        BotShape::Star => (5, -0.02),
        BotShape::Flower => (6, 0.04),
        // The eyes of the X sit in its upper lobes.
        BotShape::Cross => (7, 0.16),
        BotShape::Pill => (8, 0.04),
        // The animals' eyes sit in their heads, below the ears.
        BotShape::Mouse => (9, -0.13),
        BotShape::Rabbit => (10, -0.25),
        BotShape::Bear => (11, -0.02),
    }
}

/// The shape name shown by the native identity picker.
pub(crate) fn shape_label(shape: BotShape) -> &'static str {
    match shape {
        BotShape::Circle => "Circle",
        BotShape::Squircle => "Squircle",
        BotShape::Triangle => "Triangle",
        BotShape::Diamond => "Diamond",
        BotShape::Hexagon => "Hexagon",
        BotShape::Star => "Star",
        BotShape::Flower => "Flower",
        BotShape::Cross => "X",
        BotShape::Pill => "Pill",
        BotShape::Mouse => "Mouse",
        BotShape::Rabbit => "Rabbit",
        BotShape::Bear => "Bear",
    }
}

/// The static face used in lists, rows and pills.
#[derive(IntoElement)]
pub(crate) struct BotFace {
    tint: Hsla,
    shape: BotShape,
    size: Pixels,
}

impl BotFace {
    pub fn new(tint: Hsla, shape: BotShape, size: Pixels) -> Self {
        Self { tint, shape, size }
    }

    pub fn menu_item(self, label: impl Into<SharedString>) -> PopupMenuItem {
        crate::ui::primitives::controls::leading_item(label, move |_| {
            Self::new(self.tint, self.shape, self.size).into_any_element()
        })
    }
}

impl RenderOnce for BotFace {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        face(
            self.tint,
            self.shape,
            self.size,
            BotMood::Idle.eyes(),
            &Course::Still(Pose::resting(BotMood::Idle)),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::assets::Assets;
    use gpui::{AssetSource, SvgRenderer};
    use std::sync::Arc;

    #[test]
    fn the_ground_shadow_is_embedded_and_renders() {
        let path = "icons/face.shadow.svg";
        let bytes = Assets
            .load(path)
            .unwrap()
            .unwrap_or_else(|| panic!("{path} is missing"));
        SvgRenderer::new(Arc::new(Assets))
            .render_single_frame(&bytes, 1.)
            .unwrap_or_else(|error| panic!("{path} cannot render: {error}"));
    }
}
