//! The first-run welcome: four steps, each with a line-drawn scene that acts it out on a
//! six-second loop (`docs/DESIGN.md`, Welcome). It is shown once, over the empty app.

use super::*;
use crate::numeric::ToFloat;
use gpui::PathBuilder;
use mobius_gateway::wire::BotShape;

/// A scene's frame in the dialog: its 320 by 200 artboard at `SCALE`.
const SCENE_WIDTH: Pixels = px(400.);
const SCENE_HEIGHT: Pixels = px(250.);
const SCALE: f32 = 1.25;
/// Rail and pane side by side; a one-off wider than `width::DIALOG_FORM`.
const DIALOG_WIDTH: Pixels = px(680.);
const RAIL_WIDTH: Pixels = px(184.);
/// Seconds one loop of a scene takes.
const LOOP: f64 = 6.;
/// The finished frame, shown whenever the loop is not running.
const REST: f32 = 0.85;
const STROKE: f32 = 1.75;
const HOT_STROKE: f32 = 2.5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scene {
    Gateway,
    Provider,
    Bot,
    Chat,
}

struct Step {
    /// The rail's row.
    label: &'static str,
    /// The row's glyph, and the filled twin shown while the step is current.
    glyph: &'static str,
    current_glyph: &'static str,
    title: &'static str,
    body: &'static str,
    scene: Scene,
}

const STEPS: [Step; 4] = [
    Step {
        label: "Start on this Mac",
        glyph: "hi.hardDrives",
        current_glyph: "hi.hardDrives",
        title: "Start on this Mac.",
        body: "Your Mac runs a gateway that keeps your Bots and chats together. Have a gateway on another computer? You can pair it here.",
        scene: Scene::Gateway,
    },
    Step {
        label: "Connect a provider",
        glyph: "hi.plugsConnected",
        current_glyph: "hi.plugsConnected.fill",
        title: "Connect a provider.",
        body: "A provider gives your Bot access to a model. In Providers, choose Add provider and follow the instructions for the service you use.",
        scene: Scene::Provider,
    },
    Step {
        label: "Give your Bot a job",
        glyph: "bot.face.line",
        current_glyph: "bot.face",
        title: "Give your Bot a job.",
        body: "In Bots, choose New Bot. Give it a name and describe what you want it to do. In its settings, check the model and choose which tools it can use.",
        scene: Scene::Bot,
    },
    Step {
        label: "Start your first chat",
        glyph: "hi.note01",
        current_glyph: "hi.note01.fill",
        title: "Start your first chat.",
        body: "Open New chat, choose your Bot and pick a folder. Try asking, “What’s in this folder, and where should I start?”",
        scene: Scene::Chat,
    },
];

/// Rises from 0 to 1 between `start` and `end`, holds, then resets as the loop closes.
fn hold(t: f32, start: f32, end: f32) -> f32 {
    motion::eased(start, end, t) * (1. - motion::eased(0.92, 1., t))
}

/// The part of the polyline `points` between the fractions `from` and `to` of its length.
fn trimmed(points: &[[f32; 2]], from: f32, to: f32) -> Vec<[f32; 2]> {
    let length = |[ax, ay]: [f32; 2], [bx, by]: [f32; 2]| (bx - ax).hypot(by - ay);
    let segments = || points.iter().zip(points.iter().skip(1));
    let total: f32 = segments().map(|(&a, &b)| length(a, b)).sum();
    let (from, to) = (from.clamp(0., 1.) * total, to.clamp(0., 1.) * total);
    let mut out = Vec::new();
    let mut walked = 0.;
    for (&a, &b) in segments() {
        let step = length(a, b);
        let (start, end) = (from.max(walked), to.min(walked + step));
        if step > 0. && start < end {
            let ([ax, ay], [bx, by]) = (a, b);
            let at = |distance: f32| {
                let x = (distance - walked) / step;
                [ax + (bx - ax) * x, ay + (by - ay) * x]
            };
            if out.is_empty() {
                out.push(at(start));
            }
            out.push(at(end));
        }
        walked += step;
    }
    out
}

/// A cubic Bézier through four control points as a polyline, so a pulse can travel along
/// part of it.
fn bezier([[x0, y0], [x1, y1], [x2, y2], [x3, y3]]: [[f32; 2]; 4]) -> Vec<[f32; 2]> {
    const SEGMENTS: u8 = 24;
    (0..=SEGMENTS)
        .map(|n| {
            let t = f32::from(n) / f32::from(SEGMENTS);
            let u = 1. - t;
            let mix = |a: f32, b: f32, c: f32, d: f32| {
                u * u * u * a + 3. * u * u * t * b + 3. * u * t * t * c + t * t * t * d
            };
            [mix(x0, x1, x2, x3), mix(y0, y1, y2, y3)]
        })
        .collect()
}

/// Draws one frame of a scene in artboard points; copies carry an offset or a fade.
#[derive(Clone, Copy)]
struct Pen {
    origin: Point<Pixels>,
    offset: [f32; 2],
    fade: f32,
    p: Palette,
}

impl Pen {
    fn moved(self, x: f32, y: f32) -> Self {
        let [dx, dy] = self.offset;
        Self {
            offset: [dx + x, dy + y],
            ..self
        }
    }

    fn faded(self, fade: f32) -> Self {
        Self {
            fade: self.fade * fade,
            ..self
        }
    }

    fn at(self, [x, y]: [f32; 2]) -> Point<Pixels> {
        let [dx, dy] = self.offset;
        point(
            self.origin.x + px((x + dx) * SCALE),
            self.origin.y + px((y + dy) * SCALE),
        )
    }

    fn bounds(self, x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(self.at([x, y]), size(px(w * SCALE), px(h * SCALE)))
    }

    fn stroke(self, points: &[[f32; 2]], color: Hsla, width: f32, window: &mut Window) {
        let Some((&first, rest)) = points.split_first() else {
            return;
        };
        let mut path = PathBuilder::stroke(px(width * SCALE));
        path.move_to(self.at(first));
        for &next in rest {
            path.line_to(self.at(next));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, color.opacity(self.fade));
        }
    }

    fn line(self, points: &[[f32; 2]], window: &mut Window) {
        self.stroke(points, self.p.icon_ink(), STROKE, window);
    }

    /// Separate strokes: each pair is one segment's ends.
    fn lines(self, segments: &[[[f32; 2]; 2]], window: &mut Window) {
        for segment in segments {
            self.line(segment, window);
        }
    }

    fn fill(self, [x, y, w, h]: [f32; 4], radius: f32, color: Hsla, window: &mut Window) {
        window.paint_quad(
            fill(self.bounds(x, y, w, h), color.opacity(self.fade))
                .corner_radii(px(radius * SCALE)),
        );
    }

    /// An outlined surface: the scene's boxes.
    fn surface(self, x: f32, y: f32, w: f32, h: f32, radius: f32, window: &mut Window) {
        window.paint_quad(
            fill(self.bounds(x, y, w, h), self.p.raised.opacity(self.fade))
                .corner_radii(px(radius * SCALE))
                .border_widths(px(STROKE * SCALE))
                .border_color(self.p.icon_ink().opacity(self.fade)),
        );
    }

    fn polygon(self, points: &[[f32; 2]], window: &mut Window) {
        let corners: Vec<_> = points.iter().map(|&corner| self.at(corner)).collect();
        let mut path = PathBuilder::fill();
        path.add_polygon(&corners, true);
        if let Ok(path) = path.build() {
            window.paint_path(path, self.p.raised.opacity(self.fade));
        }
        let mut outline = points.to_vec();
        outline.extend(points.first());
        self.line(&outline, window);
    }

    fn dot(self, x: f32, y: f32, radius: f32, color: Hsla, window: &mut Window) {
        window.paint_quad(pill_quad(
            self.bounds(x - radius, y - radius, radius * 2., radius * 2.),
            color.opacity(self.fade),
        ));
    }

    /// A short bright dash at `position` along `path`; past either end it draws nothing.
    fn pulse(self, path: &[[f32; 2]], position: f32, window: &mut Window) {
        if position > 0. && position < 1.1 {
            let dash = trimmed(path, position - 0.1, position);
            self.stroke(&dash, self.p.accent, HOT_STROKE, window);
        }
    }

    /// A status light that comes on at `on` with one expanding ring.
    fn light(self, x: f32, y: f32, t: f32, on: f32, window: &mut Window) {
        self.dot(x, y, 3.5, self.p.muted, window);
        self.faded(hold(t, on, on + 0.06))
            .dot(x, y, 3.5, self.p.signal, window);
        let spread = (t - on) / 0.18;
        if spread > 0. && spread < 1. {
            let radius = 4. + 9. * spread;
            window.paint_quad(
                fill(
                    self.bounds(x - radius, y - radius, radius * 2., radius * 2.),
                    transparent_black(),
                )
                .corner_radii(px(radius * SCALE))
                .border_widths(px(1.5 * SCALE))
                .border_color(self.p.signal.opacity(0.8 * (1. - spread) * self.fade)),
            );
        }
    }

    fn gateway(self, t: f32, window: &mut Window) {
        let cable = bezier([[271., 132.], [271., 170.], [232., 170.], [216., 154.]]);
        self.stroke(&cable, self.p.line, STROKE, window);
        self.pulse(&cable, 1.1 * motion::eased(0.14, 0.52, t), window);
        self.surface(44., 38., 152., 98., 9., window);
        self.faded(0.12 * hold(t, 0.48, 0.6)).fill(
            [50., 44., 140., 86.],
            5.,
            self.p.accent,
            window,
        );
        self.polygon(
            &[[30., 142.], [210., 142.], [218., 155.], [22., 155.]],
            window,
        );
        self.surface(242., 92., 58., 40., 9., window);
        self.lines(
            &[[[252., 106.], [268., 106.]], [[252., 117.], [262., 117.]]],
            window,
        );
        self.light(286., 112., t, 0.06, window);
    }

    fn provider(self, t: f32, window: &mut Window) {
        let plug = self.moved(-22. * (1. - hold(t, 0.08, 0.22)), 0.);
        plug.line(
            &bezier([[-30., 128.], [10., 128.], [28., 100.], [62., 100.]]),
            window,
        );
        plug.lines(
            &[[[108., 94.], [122., 94.]], [[108., 106.], [122., 106.]]],
            window,
        );
        plug.surface(62., 86., 46., 28., 7., window);
        self.surface(110., 78., 24., 44., 6., window);

        let trace = [[134., 100.], [168., 100.], [168., 66.], [206., 66.]];
        self.stroke(&trace, self.p.line, STROKE, window);
        let lit = trimmed(&trace, 0., hold(t, 0.22, 0.52));
        self.stroke(&lit, self.p.accent, HOT_STROKE, window);

        for offset in [18., 36., 54.] {
            self.lines(
                &[
                    [[206. + offset, 40.], [206. + offset, 32.]],
                    [[206. + offset, 112.], [206. + offset, 120.]],
                    [[278., 40. + offset], [286., 40. + offset]],
                ],
                window,
            );
        }
        self.surface(206., 40., 72., 72., 12., window);
        self.fill([226., 60., 32., 32.], 8., self.p.line, window);
        self.faded(hold(t, 0.5, 0.58))
            .fill([226., 60., 32., 32.], 8., self.p.accent, window);

        self.surface(214., 136., 56., 20., 10., window);
        self.line(&[[238., 146.], [260., 146.]], window);
        self.light(226., 146., t, 0.58, window);
    }

    fn bot(self, t: f32, window: &mut Window) {
        self.surface(180., 52., 96., 100., 14., window);
        // Row, settled length, where the knob starts from, and when it moves.
        for [y, length, from, start] in [
            [78., 44., -24., 0.18],
            [102., 26., 28., 0.3],
            [126., 50., -30., 0.42],
        ] {
            let x = 194. + length + from * (1. - hold(t, start, start + 0.12));
            self.fill([194., y - 1.5, 68., 3.], 1.5, self.p.line, window);
            self.fill([194., y - 1.5, x - 194., 3.], 1.5, self.p.accent, window);
            self.dot(x, y, 6., self.p.text, window);
        }
    }

    fn chat(self, t: f32, window: &mut Window) {
        self.polygon(
            &[
                [40., 78.],
                [72., 78.],
                [80., 86.],
                [132., 86.],
                [132., 160.],
                [40., 160.],
            ],
            window,
        );
        let document = self.moved(0., 34. * (1. - hold(t, 0.06, 0.22)));
        document.surface(62., 50., 48., 62., 6., window);
        document.lines(
            &[
                [[72., 66.], [100., 66.]],
                [[72., 78.], [100., 78.]],
                [[72., 90.], [90., 90.]],
            ],
            window,
        );
        self.surface(40., 98., 92., 62., 6., window);

        let asked = hold(t, 0.26, 0.34);
        let question = self.faded(asked).moved(0., 6. * (1. - asked));
        question.fill([176., 48., 112., 38.], 13., self.p.accent_fill, window);
        for line in [[[190., 62.], [260., 62.]], [[190., 73.], [234., 73.]]] {
            question.stroke(&line, self.p.on_accent, STROKE, window);
        }

        let reply = self.faded(hold(t, 0.4, 0.46));
        reply.surface(204., 110., 84., 40., 13., window);
        let dots = reply.faded(motion::eased(0.4, 0.46, t) * (1. - motion::eased(0.6, 0.66, t)));
        for (index, x) in [232., 246., 260.].into_iter().enumerate() {
            let phase = t * 6. - index.to_f32() * 0.15;
            let lift = 3. * (std::f32::consts::TAU * phase).sin().max(0.);
            dots.dot(x, 130. - lift, 3., self.p.icon_ink(), window);
        }
        reply.faded(hold(t, 0.62, 0.7)).lines(
            &[[[218., 124.], [274., 124.]], [[218., 136.], [254., 136.]]],
            window,
        );
    }
}

/// The welcome dialog's content: the step shown, and the workspace its actions reach.
pub(super) struct Welcome {
    step: usize,
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
}

impl Welcome {
    fn go(&mut self, step: usize, cx: &mut Context<Self>) {
        self.step = step.min(STEPS.len() - 1);
        cx.notify();
    }

    /// Closes the welcome, then lets the workspace act.
    fn leave(
        &self,
        act: fn(&mut Workspace, &mut Window, &mut Context<Workspace>),
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let workspace = WeakEntity::clone(&self.workspace);
        move |_, window, cx| {
            window.close_dialog(cx);
            if let Err(error) = workspace.update(cx, |this, cx| act(this, window, cx)) {
                tracing::debug!(%error, "the workspace closed before the welcome did");
            }
        }
    }

    /// The scene at loop position `t`, with the marks that are views laid over the canvas.
    fn scene(scene: Scene, t: f32, window: &mut Window, cx: &mut App) -> Div {
        let p = palette(cx);
        let placed = |x: f32, y: f32, side: f32| {
            div()
                .absolute()
                .left(px((x - side / 2.) * SCALE))
                .top(px((y - side / 2.) * SCALE))
                .size(px(side * SCALE))
        };
        let overlay = match scene {
            Scene::Gateway => {
                let layer = |name: &str, tint: Hsla| {
                    div()
                        .absolute()
                        .inset_0()
                        .child(icon(name, &p).text_color(tint).size_full())
                };
                Some(
                    placed(120., 87., 44.)
                        .opacity(0.18 + 0.82 * hold(t, 0.48, 0.6))
                        .child(layer("MobiusLogoRibbon", p.accent))
                        .child(layer("MobiusLogoFold", p.ink)),
                )
            }
            Scene::Bot => Some(placed(96., 102., 96.).child(lively_face(
                "welcome-bot",
                p.accent,
                BotShape::Circle,
                BotMood::Idle,
                px(96. * SCALE),
                window,
                cx,
            ))),
            Scene::Chat => Some(
                placed(186., 130., 22.)
                    .opacity(hold(t, 0.4, 0.46))
                    .child(BotFace::new(p.accent, BotShape::Circle, px(22. * SCALE))),
            ),
            Scene::Provider => None,
        };
        div()
            .relative()
            .w(SCENE_WIDTH)
            .h(SCENE_HEIGHT)
            .flex_shrink_0()
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        let pen = Pen {
                            origin: bounds.origin,
                            offset: [0., 0.],
                            fade: 1.,
                            p,
                        };
                        // Nothing leaves the artboard: the plug's cable starts outside it.
                        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                            match scene {
                                Scene::Gateway => pen.gateway(t, window),
                                Scene::Provider => pen.provider(t, window),
                                Scene::Bot => pen.bot(t, window),
                                Scene::Chat => pen.chat(t, window),
                            }
                        });
                    },
                )
                .size_full(),
            )
            .children(overlay)
    }

    fn rail(&self, p: &Palette, cx: &Context<Self>) -> Div {
        let rows = STEPS.iter().enumerate().map(|(index, step)| {
            let current = index == self.step;
            let mark = if index < self.step {
                icon("hi.check", p).text_color(p.signal)
            } else if current {
                icon(step.current_glyph, p)
            } else {
                icon(step.glyph, p)
            };
            div()
                .id(("welcome-step", index))
                .flex()
                .items_center()
                .gap(space::S)
                .h(height::REGULAR)
                .px(space::S)
                .control_corners()
                .cursor_pointer()
                .typography(Type::Body)
                .text_color(if current { p.text } else { p.muted })
                .when(current, |row| row.bg(p.control))
                .hover(|row| row.bg(p.hover))
                .child(mark.size(glyph::INLINE).flex_shrink_0())
                .child(step.label)
                .on_click(cx.listener(move |this, _, _, cx| this.go(index, cx)))
        });
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(RAIL_WIDTH)
            .gap(space::XXS)
            .child(heading("Welcome to möbius").px(space::S).pb(space::S))
            .children(rows)
            .child(div().flex_1())
            .child(
                div().flex().child(
                    button("welcome-skip", "Skip")
                        .ghost()
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

impl Render for Welcome {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let Some(step) = STEPS.get(self.step) else {
            return div().into_any_element();
        };
        let last = self.step == STEPS.len() - 1;
        // ponytail: the loop renders this small view each frame while the welcome is open; move
        // it to GPU motion only if a profile of the first launch ever shows it.
        let t = if motion::is_animating(window, cx) {
            window.request_animation_frame();
            (motion::seconds(motion::now()).rem_euclid(LOOP) / LOOP).to_f32()
        } else {
            REST
        };
        let next = if last {
            button("welcome-next", "Open Providers")
                .primary()
                .on_click(self.leave(|this, window, cx| {
                    this.open_page(PageTab::Providers, window, cx);
                }))
        } else {
            let to = self.step + 1;
            button("welcome-next", "Continue")
                .primary()
                .on_click(cx.listener(move |this, _, _, cx| this.go(to, cx)))
        };
        let actions =
            button_row()
                .when(self.step == 0, |row| {
                    row.child(button("welcome-pair", "Pair a gateway…").ghost().on_click(
                        self.leave(|this, window, cx| {
                            this.pair_gateway_dialog(window, cx);
                        }),
                    ))
                })
                .child(div().flex_1())
                .when(self.step > 0, |row| {
                    let to = self.step - 1;
                    row.child(
                        button("welcome-back", "Back")
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| this.go(to, cx))),
                    )
                })
                .child(next);
        let pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(space::S)
            .child(
                div()
                    .flex()
                    .justify_center()
                    .child(Self::scene(step.scene, t, window, cx)),
            )
            .child(heading(step.title))
            .child(
                div()
                    .typography(Type::Body)
                    .text_color(p.muted)
                    // Three Body lines, so the actions keep their place from step to step.
                    .min_h(Type::Body.line_height() * 3.)
                    .child(step.body),
            )
            .child(actions);
        div()
            .id("welcome")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "right" | "down" => this.go(this.step + 1, cx),
                    "left" | "up" => this.go(this.step.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .flex()
            .gap(space::L)
            .child(self.rail(&p, cx))
            .child(pane)
            .into_any_element()
    }
}

impl Workspace {
    /// Shows the welcome on a first launch and records that it was shown.
    pub(super) fn welcome_once(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_preferences(
            "the welcome",
            |preferences| preferences.welcome_completed = true,
            cx,
        );
        Self::show_welcome(0, window, cx);
    }

    /// Opens the welcome at `step`; anything past the last step opens the last.
    pub(super) fn show_welcome(step: usize, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity().downgrade();
        let view = cx.new(|cx| Welcome {
            step: step.min(STEPS.len() - 1),
            workspace,
            focus: cx.focus_handle(),
        });
        let focus = FocusHandle::clone(&view.read(cx).focus);
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .close_button(false)
                .w(DIALOG_WIDTH)
                .child(Entity::clone(&view))
        });
        window.defer(cx, move |window, cx| focus.focus(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_holds_at_the_rest_frame_and_resets_as_the_loop_closes() {
        assert!(hold(0.1, 0.1, 0.2).abs() < f32::EPSILON);
        assert!((hold(0.15, 0.1, 0.2) - 0.5).abs() < 1e-6);
        assert!((hold(REST, 0.1, 0.2) - 1.).abs() < f32::EPSILON);
        assert!(hold(1., 0.1, 0.2).abs() < f32::EPSILON);
    }

    #[test]
    fn a_trimmed_path_keeps_only_the_asked_stretch_across_corners() {
        let path = [[0., 0.], [10., 0.], [10., 10.]];
        assert_eq!(trimmed(&path, 0.25, 0.75), [[5., 0.], [10., 0.], [10., 5.]]);
        assert_eq!(trimmed(&path, 0., 1.), path);
        assert!(trimmed(&path, 0.5, 0.5).is_empty());
        assert!(trimmed(&path, -0.1, 0.).is_empty());
    }
}
