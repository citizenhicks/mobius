//! The first-run welcome: four steps, each with a line-drawn scene that acts it out on a
//! six-second loop (`docs/DESIGN.md`, Welcome). It is shown once, over the empty app.

use super::*;
use crate::numeric::ToFloat;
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
        body: "Your Mac runs a gateway that keeps your bots and chats together. Have a gateway on another computer? You can pair it here.",
        scene: Scene::Gateway,
    },
    Step {
        label: "Connect a provider",
        glyph: "hi.plugsConnected",
        current_glyph: "hi.plugsConnected.fill",
        title: "Connect a provider.",
        body: "A provider gives your bot access to a model. In Providers, choose Add provider and follow the instructions for the service you use.",
        scene: Scene::Provider,
    },
    Step {
        label: "Give your bot a job",
        glyph: "bot.face.line",
        current_glyph: "bot.face",
        title: "Give your bot a job.",
        body: "In Bots, choose New bot. Give it a name and describe what you want it to do. In its settings, check the model and choose which tools it can use.",
        scene: Scene::Bot,
    },
    Step {
        label: "Start your first chat",
        glyph: "hi.note01",
        current_glyph: "hi.note01.fill",
        title: "Start your first chat.",
        body: "Open New chat, choose your bot and pick a folder. Try asking, “What’s in this folder, and where should I start?”",
        scene: Scene::Chat,
    },
];

/// Rises from 0 to 1 between `start` and `end`, holds, then resets as the loop closes.
fn hold(t: f32, start: f32, end: f32) -> f32 {
    motion::eased(start, end, t) * (1. - motion::eased(0.92, 1., t))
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

    /// Full-colour SVG layers share a 320 × 200 artboard. Only the loose part moves.
    fn scene(scene: Scene, t: f32, window: &mut Window, cx: &mut App) -> Div {
        let p = palette(cx);
        let layer = |name: &str, y: f32| {
            let variant = if p.is_dark() { ".dark" } else { "" };
            gpui::img(format!("icons/setup.{name}{variant}.svg"))
                .absolute()
                .left_0()
                .top(px(y * SCALE))
                .w(SCENE_WIDTH)
                .h(SCENE_HEIGHT)
        };
        let frame = div()
            .relative()
            .w(SCENE_WIDTH)
            .h(SCENE_HEIGHT)
            .flex_shrink_0();
        let lift = 1. - hold(t, 0.05, 0.21);
        match scene {
            Scene::Gateway => frame
                .child(layer("gateway", 0.))
                .child(layer("lid", -5. * lift)),
            Scene::Provider => frame
                .child(layer("provider", 0.))
                .child(layer("cartridge", -8.77 * lift)),
            Scene::Bot | Scene::Chat => {
                let mut console = frame.child(layer("console", 0.));
                let mut top = 32.55;
                if scene == Scene::Bot {
                    top -= 20.97 * lift;
                } else {
                    // Stop the paper at the deck. The SVG lip masks the diagonal edge of the slot.
                    let drop = 83.88 * (1. - hold(t, 0.05, 0.37));
                    let paper = div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w(SCENE_WIDTH)
                        .h(px(128. * SCALE))
                        .overflow_hidden()
                        .child(layer("receipt", drop));
                    console = console
                        .child(paper)
                        .when(drop > 0., |view| view.child(layer("lip", 0.)));
                }
                let size = px(64.2 * SCALE);
                let tint = if p.is_dark() {
                    p.accent
                } else {
                    theme::mix(p.accent, gpui::white(), 0.54)
                };
                console.child(
                    div()
                        .absolute()
                        .left(px(87.04 * SCALE))
                        .top(px(top * SCALE))
                        .size(size)
                        .child(lively_face(
                            "welcome-bot",
                            tint,
                            BotShape::Circle,
                            BotMood::Idle,
                            size,
                            window,
                            cx,
                        )),
                )
            }
        }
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
    fn welcome_layers_are_bundled_and_renderable_in_both_appearances() {
        use gpui::AssetSource;
        for name in [
            "gateway",
            "lid",
            "provider",
            "cartridge",
            "console",
            "receipt",
            "lip",
        ] {
            for suffix in ["", ".dark"] {
                let path = format!("icons/setup.{name}{suffix}.svg");
                let bytes = crate::assets::Assets
                    .load(&path)
                    .unwrap()
                    .expect("missing welcome layer");
                let tree =
                    resvg::usvg::Tree::from_data(&bytes, &resvg::usvg::Options::default()).unwrap();
                assert_eq!(tree.size().width(), 400.);
                assert_eq!(tree.size().height(), 250.);
                assert!(!tree.root().children().is_empty(), "{path}");
            }
        }
    }
}
