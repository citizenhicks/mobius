//! The app's one tile: the card grid a page of sections opens onto, and the zoom between a
//! card and its page (`docs/DESIGN.md`, Cards).

use super::controls::{palette, toggle};
use super::motion::{SMOOTH_FPS, now, sampled, spring};
use super::tokens::{alpha, glyph, height, inset, radius, space};
use super::{Handler, Shape, Spinner, Type, Typography, breathing, heading, icon, text_tooltip};
use crate::ui::theme::Palette;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClickEvent, Div, Hsla, Motion, MotionExt as _,
    MotionFrame, Pixels, Role, SharedString, Stateful, Window, canvas, div, px, quad, size,
};
use gpui_component::Disableable as _;
use gpui_component::switch::Switch;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Cards across the page column.
const COLUMNS: usize = 3;
/// The spring rests within half a unit, so a flight's progress is solved over a thousand.
const TRAVEL: f32 = 1000.;

/// Where each card was last painted, by card id, so its page can zoom out of it.
pub type CardRects = Rc<RefCell<HashMap<SharedString, Bounds<Pixels>>>>;

/// What a card's bottom-left corner shows: a dot or a glyph, never text.
pub enum CardMark {
    /// A state in a tone, as a breathing status dot.
    Dot(Hsla),
    /// The last check passed.
    Passed,
    /// The section needs attention.
    Warning,
    /// The last check failed.
    Failed,
    /// Something is running there now.
    Running,
}

/// A card's mark, and the words a tooltip and a screen reader give it.
struct CardStatus {
    mark: CardMark,
    label: SharedString,
}

impl CardStatus {
    /// The mark under its tooltip; `card` is the card's id.
    fn render(self, card: &str, p: &Palette) -> Stateful<Div> {
        let glyph = |name, tone: Hsla| {
            icon(name, p)
                .size(glyph::INLINE)
                .text_color(tone)
                .into_any_element()
        };
        let mark = match self.mark {
            CardMark::Dot(tone) => {
                breathing(div().size(glyph::DOT).pill_corners().bg(tone)).into_any_element()
            }
            CardMark::Passed => glyph("hi.checkCircle", p.signal),
            CardMark::Warning => glyph("hi.warning", p.warning),
            CardMark::Failed => glyph("hi.warning", p.danger),
            CardMark::Running => Spinner::new(glyph::INLINE).into_any_element(),
        };
        div()
            .id(SharedString::from(format!("{card}:status")))
            .tooltip(text_tooltip(self.label))
            .child(mark)
    }
}

/// A card's own on/off setting.
struct CardSwitch {
    on: bool,
    /// Shown but inert: a setting the card reports and cannot change.
    locked: bool,
    on_change: Handler<bool>,
}

impl CardSwitch {
    /// The app's switch, named by the card's `title`; `card` is the card's id.
    fn render(self, card: &str, title: &SharedString, disabled: bool, cx: &App) -> Switch {
        let on_change = self.on_change;
        toggle(
            SharedString::from(format!("{card}:switch")),
            SharedString::clone(title),
            self.on,
            cx,
        )
        .disabled(disabled || self.locked)
        .on_click(move |on, window, cx| {
            // The card beneath opens on a click; this one was the switch's.
            cx.stop_propagation();
            on_change(on, window, cx);
        })
    }
}

/// A card's bottom row: its mark under the glyph, beside its subtext at the trailing edge.
fn footer(status: Option<Stateful<Div>>, subtext: Option<SharedString>, p: &Palette) -> Div {
    div()
        .flex()
        .items_end()
        .gap(space::S)
        // As wide as the glyph above and as tall as the subtext's last line, so the mark
        // centres under the one and on the other.
        .child(
            div()
                .w(glyph::HERO)
                .h(Type::Caption.line_height())
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .children(status),
        )
        // Room for two lines; one line sits on the bottom.
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(Type::Caption.line_height() * 2.)
                .flex()
                .flex_col()
                .justify_end()
                .text_right()
                .typography(Type::Caption)
                .text_color(p.muted)
                .children(
                    subtext.map(|text| div().w_full().text_ellipsis().line_clamp(2).child(text)),
                ),
        )
}

/// One section of a page: its glyph in the accent beside its title, a row for its switch,
/// then its status mark under the glyph beside its optional subtext at the trailing edge.
/// Title and subtext take up to two lines each; a subtext is one short fact that fits.
#[derive(IntoElement)]
#[must_use]
pub struct Card {
    id: SharedString,
    title: SharedString,
    glyph: SharedString,
    subtext: Option<SharedString>,
    status: Option<CardStatus>,
    switch: Option<CardSwitch>,
    disabled: bool,
    rects: Option<CardRects>,
    on_click: Option<Handler<ClickEvent>>,
}

impl Card {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        glyph: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            glyph: glyph.into(),
            subtext: None,
            status: None,
            switch: None,
            disabled: false,
            rects: None,
            on_click: None,
        }
    }

    /// One short fact about the section, at the bottom's trailing edge.
    pub fn subtext(mut self, subtext: impl Into<SharedString>) -> Self {
        self.subtext = Some(subtext.into());
        self
    }

    /// The bottom-left mark; `label` says what it means.
    pub fn status(mut self, mark: CardMark, label: impl Into<SharedString>) -> Self {
        self.status = Some(CardStatus {
            mark,
            label: label.into(),
        });
        self
    }

    /// The switch at the middle row's trailing edge. Toggling it reports here and never
    /// opens the card.
    pub fn switch(
        mut self,
        on: bool,
        on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.switch = Some(CardSwitch {
            on,
            locked: false,
            on_change: Rc::new(on_change),
        });
        self
    }

    /// Shows the switch but keeps it inert, while the card still opens.
    pub fn switch_locked(mut self, locked: bool) -> Self {
        if let Some(switch) = &mut self.switch {
            switch.locked = locked;
        }
        self
    }

    /// Stepped back and inert, its switch too: a section this page does not have.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Records where the card paints, for the zoom into its page.
    pub fn rects(mut self, rects: &CardRects) -> Self {
        self.rects = Some(Rc::clone(rects));
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Card {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = palette(cx);
        let mut label = self.title.to_string();
        if let Some(subtext) = &self.subtext {
            label = format!("{label} · {subtext}");
        }
        let status = self.status.map(|status| {
            label = format!("{label} · {}", status.label);
            status.render(&self.id, &p)
        });
        let switch = self
            .switch
            .map(|switch| switch.render(&self.id, &self.title, self.disabled, cx));
        let id = SharedString::clone(&self.id);
        let card = crate::ui::backdrop::surface(div().id(self.id).relative(), p.card, cx)
            .size_full()
            .flex()
            .flex_col()
            .gap(space::S)
            .p(inset::CARD)
            .border_1()
            .border_color(p.separator)
            .child(
                // Room for a two-line title, so every card is the same height.
                div()
                    .h(Type::Headline.line_height() * 2.)
                    .flex()
                    .items_center()
                    .gap(space::S)
                    .child(
                        icon(&self.glyph, &p)
                            .size(glyph::HERO)
                            .flex_shrink_0()
                            .text_color(p.accent),
                    )
                    .child(
                        heading(self.title)
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .text_ellipsis()
                            .line_clamp(2),
                    ),
            )
            // Kept when empty, so every card in a grid is the same height.
            .child(
                div()
                    .h(height::MINI)
                    .flex()
                    .items_center()
                    .justify_end()
                    .children(switch),
            )
            .child(footer(status, self.subtext, &p))
            .when_some(self.rects, |card, rects| {
                let id = SharedString::clone(&id);
                card.child(
                    canvas(
                        move |bounds, _, _| {
                            rects.borrow_mut().insert(id, bounds);
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
            });
        #[cfg(feature = "snapshot")]
        let card = card.child(crate::ui::snapshot::probe(format!("card:{id}")));
        if self.disabled {
            return card.opacity(alpha::DIM);
        }
        card.when_some(self.on_click, |card, handler| {
            card.role(Role::Button)
                .aria_label(label)
                .focusable()
                .tab_stop(true)
                .hover(|style| style.bg(p.hover))
                .focus_visible(|style| style.bg(p.accent_soft).border_color(p.accent))
                .on_click(move |event, window, cx| handler(event, window, cx))
        })
    }
}

/// Cards in rows of three, every card the same size.
#[derive(IntoElement, Default)]
pub struct CardGrid {
    cards: Vec<Card>,
}

impl CardGrid {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn card(mut self, card: Card) -> Self {
        self.cards.push(card);
        self
    }
}

impl RenderOnce for CardGrid {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let mut grid = div().flex().flex_col().gap(space::S);
        let mut cards = self.cards.into_iter();
        while cards.len() > 0 {
            let mut row = div().flex().gap(space::S);
            for _ in 0..COLUMNS {
                row = row.child(div().flex_1().min_w_0().children(cards.next()));
            }
            grid = grid.child(row);
        }
        grid
    }
}

/// A page growing out of its card, or shrinking back into it. The card's surface travels
/// between the card's rect and the pane's while it dissolves, the page fades in at rest
/// and the grid fades out beneath them, all on the one spring. The page itself is not
/// scaled: clipping stays where layout put it, so scaled content would be cut.
pub struct CardZoom {
    /// The card's id in the grid.
    pub card: SharedString,
    pub opening: bool,
    pub since: Instant,
}

impl CardZoom {
    pub fn duration() -> Duration {
        spring::settling_time(0., 0., TRAVEL)
    }

    pub fn landed(&self) -> bool {
        now() >= self.since + Self::duration()
    }

    /// How much of the page shows at `at`: 0 at the card, 1 at the page.
    fn shown(opening: bool, since: Instant, at: Instant) -> f32 {
        let elapsed = sampled(at).saturating_duration_since(since);
        let (value, _) = spring::at(0., 0., TRAVEL, elapsed);
        let shown = value / TRAVEL;
        if opening { shown } else { 1. - shown }
    }

    /// The page's opacity in flight, or the grid's beneath it.
    fn opacity(&self, page: bool) -> Motion {
        let (opening, since) = (self.opening, self.since);
        Motion::opacity(move |at| {
            let shown = Self::shown(opening, since, at);
            if page { shown } else { 1. - shown }
        })
        .until(since + Self::duration())
        .max_fps(SMOOTH_FPS)
    }

    /// `grid` beneath `page` while the card's surface travels between them. Neither takes
    /// clicks in flight; both are laid out as they will rest.
    pub fn layers(&self, grid: AnyElement, page: AnyElement, rects: &CardRects, cx: &App) -> Div {
        let p = palette(cx);
        let (opening, since) = (self.opening, self.since);
        let end = since + Self::duration();
        let (card, rects) = (SharedString::clone(&self.card), Rc::clone(rects));
        // Painted after the grid, so the card's rect is this frame's.
        let surface = canvas(
            |_, _, _| {},
            move |pane, (), window, _| {
                let Some(card) = rects.borrow().get(&card).copied() else {
                    return;
                };
                if card.size.width <= px(0.) || card.size.height <= px(0.) {
                    return;
                }
                let grow = size(
                    pane.size.width / card.size.width - 1.,
                    pane.size.height / card.size.height - 1.,
                );
                let travel = pane.origin - card.origin;
                let motion = Motion::new(move |at| {
                    let shown = Self::shown(opening, since, at);
                    MotionFrame {
                        offset: travel * shown,
                        scale: size(1. + grow.width * shown, 1. + grow.height * shown),
                        opacity: 1. - shown,
                        ..MotionFrame::default()
                    }
                })
                .until(end)
                .max_fps(SMOOTH_FPS);
                window.with_motion(motion, card.origin, |window| {
                    window.paint_quad(quad(
                        card,
                        radius::TILE,
                        p.card,
                        inset::HAIRLINE,
                        p.separator,
                        BorderStyle::Solid,
                    ));
                });
            },
        );
        let layer = || div().absolute().inset_0().flex().flex_col();
        div()
            .relative()
            .size_full()
            .min_h_0()
            .child(layer().child(grid).with_motion(self.opacity(false)))
            .child(surface.absolute().inset_0())
            .child(layer().child(page).with_motion(self.opacity(true)))
            .child(div().absolute().inset_0().occlude())
    }
}

#[cfg(test)]
mod tests {
    use super::Card;
    use crate::ui::theme::{Accent, Colors, Palette};
    use gpui::prelude::*;
    use gpui::{Context, Modifiers, TestAppContext, Window, div, point, px};
    use std::cell::Cell;
    use std::rc::Rc;

    struct OneCard {
        on: Rc<Cell<bool>>,
        opened: Rc<Cell<usize>>,
    }

    impl Render for OneCard {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (on, opened) = (Rc::clone(&self.on), Rc::clone(&self.opened));
            div().w(px(300.)).child(
                Card::new("card", "Title", "hi.gear")
                    .switch(self.on.get(), move |next, _, _| on.set(*next))
                    .on_click(move |_, _, _| opened.set(opened.get() + 1)),
            )
        }
    }

    #[gpui::test]
    fn a_cards_switch_toggles_without_opening_the_card(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            Palette::new(true, Accent::default(), Colors::default()).install(cx);
        });
        let (on, opened) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
        let (_, cx) = cx.add_window_view(|_, _| OneCard {
            on: Rc::clone(&on),
            opened: Rc::clone(&opened),
        });
        // The switch: 36 by 20 in the middle row, inside the card's inset and hairline.
        cx.simulate_click(point(px(265.), px(75.)), Modifiers::default());
        assert!(on.get(), "the click landed on the switch");
        assert_eq!(opened.get(), 0);
        cx.simulate_click(point(px(150.), px(30.)), Modifiers::default());
        assert_eq!(opened.get(), 1);
    }
}
