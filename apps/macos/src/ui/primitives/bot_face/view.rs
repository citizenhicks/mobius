//! The lively face: an entity that beats, blinks and winks, turning its glide without
//! rendering and rendering only when its eyes or mood change.

use super::draw::{DETAIL, clock, face, moving_face};
use super::mood::{BotMood, Eye};
use super::pose::{Course, Glide, Live, MOOD_SPRING, POSE_SPRING, Pose, Spring, between};
use crate::numeric::ToFloat;
use crate::ui::primitives::controls::palette;
use crate::ui::primitives::{FontSet, motion};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, Empty, Entity, EntityId, FontWeight,
    Hsla, InteractiveElement, IntoElement, Motion, MotionExt as _, MotionFrame, MouseButton,
    MouseUpEvent, ParentElement, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Task, Window, div, point,
};
use mobius_gateway::wire::BotShape;
use std::time::{Duration, Instant};

/// Seconds a z drifts, and between one z and the next.
const Z_LIFE: f32 = 2.4;
const Z_GAP: f32 = 0.8;

/// A drag that turns the face it started on.
struct Spin(EntityId);

/// A face that moves like SwiftUI's; see the module note on cost.
pub(crate) struct BotFaceView {
    tint: Hsla,
    shape: BotShape,
    size: Pixels,
    mood: BotMood,
    /// The pose shown, gliding between beats on the GPU; beats turn it without rendering.
    live: Live,
    blinking: bool,
    winking: bool,
    /// Where a drag began and the spin it began from, while the face is turned by hand.
    drag: Option<(Point<Pixels>, Point<f32>)>,
    beat: Option<Task<()>>,
    /// The z's drift counting from here.
    since: Instant,
    _activation: Subscription,
}

/// Returns the lively face for `key`, updating its tint, shape and mood.
pub(crate) fn lively_face(
    key: impl Into<SharedString>,
    tint: Hsla,
    shape: BotShape,
    mood: BotMood,
    size: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Entity<BotFaceView> {
    let face = window.use_keyed_state(key.into(), cx, |window, cx| BotFaceView {
        tint,
        shape,
        size,
        mood,
        live: Live::new(Glide::still(Pose::resting(mood))),
        blinking: false,
        winking: false,
        drag: None,
        beat: None,
        since: Instant::now(),
        _activation: cx.observe_window_activation(window, |_, _, cx| cx.notify()),
    });
    face.update(cx, |face, cx| face.set(tint, shape, mood, size, cx));
    face
}

impl BotFaceView {
    fn set(
        &mut self,
        tint: Hsla,
        shape: BotShape,
        mood: BotMood,
        size: Pixels,
        cx: &mut Context<Self>,
    ) {
        if (self.tint, self.shape, self.mood, self.size) != (tint, shape, mood, size) {
            let changed_mood = self.mood != mood;
            (self.tint, self.shape, self.mood, self.size) = (tint, shape, mood, size);
            if changed_mood {
                self.beat = None;
                self.glide(Pose::resting(mood), MOOD_SPRING, cx);
            }
            cx.notify();
        }
    }

    fn shown_mood(&self) -> BotMood {
        if self.winking {
            BotMood::Wink
        } else {
            self.mood
        }
    }

    /// Springs the pose toward `to` from wherever it shows now. The GPU draws the glide
    /// through the motions already painted, so this renders nothing; callers present it
    /// with `Window::refresh_motions` or render for their own reasons.
    fn glide(&self, to: Pose, spring: Spring, cx: &App) {
        let now = Instant::now();
        self.live.set(if cx.reduce_motion() {
            Glide::still(to)
        } else {
            Glide {
                from: self.live.glide.get().at(now),
                to,
                start: now,
                spring,
            }
        });
    }

    /// One beat task per mood, as BotFace.swift's loop: spring to a new pose, hold for
    /// the mood's beat, and now and then blink before the next pose.
    fn ensure_beat(&mut self, window: &Window, cx: &Context<Self>) {
        if self.beat.is_some() || self.drag.is_some() || !motion::is_animating(window, cx) {
            return;
        }
        let mood = self.shown_mood();
        self.beat = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let moved = this.update_in(cx, |face, window, cx| {
                    face.glide(Pose::random(mood), POSE_SPRING, cx);
                    window.refresh_motions();
                });
                if moved.is_err() {
                    return;
                }
                let beat = mood.beat();
                cx.background_executor()
                    .timer(Duration::from_secs_f32(between(beat)))
                    .await;
                if mood.blinks() && between(0.0..4.0) < 1. {
                    if let Err(error) = this.update(cx, |face, cx| {
                        face.blinking = true;
                        cx.notify();
                    }) {
                        tracing::debug!(%error, "bot face released before its blink");
                        return;
                    }
                    cx.background_executor().timer(motion::BLINK).await;
                    if let Err(error) = this.update(cx, |face, cx| {
                        face.blinking = false;
                        cx.notify();
                    }) {
                        tracing::debug!(%error, "bot face released during its blink");
                        return;
                    }
                }
            }
        }));
    }

    /// Three z's rising from the crown, each growing and fading over its life. Each is
    /// laid out at the start of its life and drifts on the GPU from `since`.
    fn drifting_zs(&self, cx: &App) -> impl Iterator<Item = AnyElement> + use<> {
        let (size, ink, since) = (self.size, palette(cx).muted, self.since);
        (0..3).map(move |index| {
            let offset = index.to_f32() * Z_GAP;
            div()
                .absolute()
                .left(size * 0.78)
                .top(size * 0.18)
                .font_family(FontSet::current().lettering())
                .font_weight(FontWeight::BLACK)
                .text_size(size * 0.2 * 0.6)
                .text_color(ink)
                .child("z")
                .with_motion(
                    Motion::new(move |at| {
                        let life = (clock(since, at) + offset) % Z_LIFE / Z_LIFE;
                        let grow = (0.6 + 0.5 * life) / 0.6;
                        MotionFrame {
                            offset: point(size * 0.22 * life, size * -0.4 * life),
                            scale: gpui::size(grow, grow),
                            opacity: (life * std::f32::consts::PI).sin(),
                            ..MotionFrame::default()
                        }
                    })
                    .anchor(0., 0.)
                    .max_fps(motion::AMBIENT_FPS),
                )
                .into_any_element()
        })
    }
}

impl Render for BotFaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let animating = motion::is_animating(window, cx);
        if animating {
            self.ensure_beat(window, cx);
        } else {
            self.beat = None;
            self.blinking = false;
            self.live
                .set(Glide::still(Pose::resting(self.shown_mood())));
        }
        let mood = self.shown_mood();
        let ambient = (animating && self.size >= DETAIL).then_some(self.since);
        let eyes = if self.blinking {
            [Eye::Shut; 2]
        } else {
            mood.eyes()
        };
        let zs = ambient
            .filter(|_| mood == BotMood::Sleepy)
            .map(|_| self.drifting_zs(cx));
        let course = if animating {
            Course::live(self.live.for_size(self.size))
        } else {
            Course::Still(self.live.glide.get().to)
        };
        let face = face(self.tint, self.shape, self.size, eyes, &course)
            .children(zs.into_iter().flatten())
            .id("bot-face")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|face, _, _, cx| {
                    // A click is one full turn: the pose starts a turn behind and the
                    // next beat springs it back to face front.
                    let mut pose = face.live.glide.get().at(Instant::now());
                    pose.spin.x -= std::f32::consts::TAU;
                    face.live.set(Glide::still(pose));
                    face.winking = true;
                    face.beat = None;
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(motion::WINK).await;
                        if let Err(error) = this.update(cx, |face, cx| {
                            face.winking = false;
                            face.beat = None;
                            cx.notify();
                        }) {
                            tracing::debug!(%error, "bot face released before its wink ended");
                        }
                    })
                    .detach();
                }),
            );
        let me = cx.entity_id();
        let face = face
            .when(self.size >= DETAIL, |face| {
                face.on_drag(Spin(me), |_, _, _, cx| cx.new(|_| Empty))
                    .on_drag_move(cx.listener(|face, moved: &DragMoveEvent<Spin>, _, cx| {
                        if moved.drag(cx).0 == cx.entity_id() {
                            face.turn_to(moved.event.position, cx);
                        }
                    }))
            })
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|face, _: &MouseUpEvent, _, cx| face.release(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|face, _: &MouseUpEvent, _, cx| face.release(cx)),
            );
        moving_face(face, self.size, &course)
    }
}

impl BotFaceView {
    /// Turns the body under the pointer: a face width is half a turn.
    fn turn_to(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let mut pose = self.live.glide.get().at(Instant::now());
        let (from, spin) = *self.drag.get_or_insert((at, pose.spin));
        let half_turn = std::f32::consts::PI;
        pose.spin = point(
            spin.x + (at.x - from.x) / self.size * half_turn,
            (spin.y + (at.y - from.y) / self.size * half_turn).clamp(-1.2, 1.2),
        );
        self.beat = None;
        self.live.set(Glide::still(pose));
        cx.notify();
    }

    /// Lets go of a turned body: the next beat swings it to face front the shorter way.
    fn release(&mut self, cx: &mut Context<Self>) {
        if self.drag.take().is_none() {
            return;
        }
        let mut pose = self.live.glide.get().at(Instant::now());
        let turn = std::f32::consts::TAU;
        pose.spin.x -= (pose.spin.x / turn).round() * turn;
        self.live.set(Glide::still(pose));
        self.beat = None;
        cx.notify();
    }
}
