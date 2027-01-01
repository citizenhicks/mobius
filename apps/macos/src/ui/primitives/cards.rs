//! The app's one tile: the card grid a page of sections opens onto, and the zoom between a
//! card and its page (`docs/DESIGN.md`, Cards).

use super::controls::{palette, toggle};
use super::motion::{SMOOTH_FPS, now, sampled};
use super::tokens::{alpha, glyph, height, inset, space};
use super::{
    Handler, Leading, Shape, SidebarRow, Skeleton, Spinner, Type, Typography, breathing, heading,
    icon, text_tooltip,
};
use crate::ui::theme::Palette;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Div, Hsla, Motion, MotionExt as _, MotionFrame, Pixels, Role,
    SharedString, Stateful, Window, div, ease_in_out, px, relative, size,
};
use gpui_component::Disableable as _;
use gpui_component::switch::Switch;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Cards across the page column.
const COLUMNS: usize = 3;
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

/// A card's own on/off setting. Toggling it reports to `on_change` and never opens the card.
pub struct CardSwitch {
    on: bool,
    locked: bool,
    on_change: Handler<bool>,
}

impl CardSwitch {
    pub fn new(on: bool, on_change: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        Self {
            on,
            locked: false,
            on_change: Rc::new(on_change),
        }
    }

    /// Shown but inert, while the card still opens: a setting the card reports and cannot
    /// change.
    #[must_use]
    pub fn locked(mut self, locked: bool) -> Self {
        self.locked = locked;
        self
    }

    /// The app's switch, named by the card's `title`; `card` is the card's id.
    fn render(self, card: &str, title: SharedString, disabled: bool, cx: &App) -> Switch {
        let on_change = self.on_change;
        toggle(
            SharedString::from(format!("{card}:switch")),
            title,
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

/// The one thing a card's bottom-right corner holds.
pub enum CardDetail {
    /// One short fact about the section, worded to fit.
    Subtext(SharedString),
    /// The card's own on/off setting.
    Switch(CardSwitch),
}

impl CardDetail {
    fn render(self, id: &str, label: &str, disabled: bool, p: &Palette, cx: &App) -> AnyElement {
        match self {
            Self::Subtext(text) => div()
                .w_full()
                .text_right()
                .typography(Type::Caption)
                .text_color(p.muted)
                .text_ellipsis()
                .line_clamp(2)
                .child(text)
                .into_any_element(),
            Self::Switch(switch) => switch
                .render(id, label.into(), disabled, cx)
                .into_any_element(),
        }
    }
}

/// A card's bottom row, tall enough for either detail so every card is the same height:
/// its mark under the glyph, and its subtext or switch at the trailing edge.
fn footer(status: Option<Stateful<Div>>, detail: Option<AnyElement>, switch: bool) -> Div {
    let row = (Type::Caption.line_height() * 2.).max(height::MINI);
    // The mark centres on the switch, or on the subtext's last line.
    let beside = if switch {
        height::MINI
    } else {
        Type::Caption.line_height()
    };
    div()
        .h(row)
        .flex()
        .items_end()
        .gap(space::S)
        // As wide as the glyph above, so the mark centres under it.
        .child(
            div()
                .w(height::LARGE)
                .h(beside)
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .children(status),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .items_end()
                .children(detail),
        )
}

/// One section of a page, in its four corners: its glyph in the accent, its title, its
/// status mark under the glyph, and one detail at the bottom's trailing edge, a subtext
/// or a switch. Title and subtext take up to two lines each.
#[derive(IntoElement)]
#[must_use]
pub struct Card {
    id: SharedString,
    title: SharedString,
    glyph: SharedString,
    glyph_color: Option<gpui::Hsla>,
    icon_url: Option<gpui::SharedUri>,
    status: Option<CardStatus>,
    detail: Option<CardDetail>,
    disabled: bool,
    accent: bool,
    motion: Option<Motion>,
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
            glyph_color: None,
            icon_url: None,
            status: None,
            detail: None,
            disabled: false,
            accent: false,
            motion: None,
            on_click: None,
        }
    }

    /// Optional explicit colour for the card's glyph (for example a provider tint).
    pub fn glyph_color(mut self, color: gpui::Hsla) -> Self {
        self.glyph_color = Some(color);
        self
    }

    /// Optional remote icon URL (PNG/WebP) rendered in place of the fallback glyph.
    pub fn icon_url(mut self, url: Option<gpui::SharedUri>) -> Self {
        self.icon_url = url;
        self
    }

    /// Choose the accessory for the bottom-right corner.
    pub fn detail(mut self, detail: CardDetail) -> Self {
        self.detail = Some(detail);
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

    /// Stepped back and inert, its switch too: a section this page does not have.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Filled and bordered in the accent, for the one card that starts something new.
    /// Its title and glyph take the accent's label colour; a mark or subtext keeps its own.
    #[cfg_attr(
        not(feature = "snapshot"),
        expect(
            dead_code,
            reason = "a variant kept for pages; only the card-variants scenario shows it now"
        )
    )]
    pub fn accent(mut self) -> Self {
        self.accent = true;
        self
    }

    /// The fill, and the colour of the glyph on it.
    fn colors(&self, p: &Palette) -> (gpui::Hsla, gpui::Hsla) {
        if self.accent {
            (p.accent_fill, p.on_accent)
        } else {
            (p.card, self.glyph_color.unwrap_or(p.accent))
        }
    }

    /// Give the selected tile a little depth as its grid opens or returns.
    pub fn zoom(mut self, flight: &CardZoom) -> Self {
        self.motion = Some(flight.tile_motion());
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
        let (fill, ink) = self.colors(&p);
        let mut label = self.title.to_string();
        if let Some(CardDetail::Subtext(subtext)) = &self.detail {
            label = format!("{label} · {subtext}");
        }
        let status = self.status.map(|status| {
            if !matches!(&self.detail, Some(CardDetail::Subtext(text)) if *text == status.label) {
                label = format!("{label} · {}", status.label);
            }
            status.render(&self.id, &p)
        });
        let switch = matches!(self.detail, Some(CardDetail::Switch(_)));
        let detail = self
            .detail
            .map(|detail| detail.render(&self.id, &label, self.disabled, &p, cx));
        #[cfg(feature = "snapshot")]
        let id = SharedString::clone(&self.id);
        let img_id = SharedString::from(format!("{}:img", self.id));
        let card = crate::ui::backdrop::surface(div().id(self.id).relative(), fill, cx)
            .size_full()
            .flex()
            .flex_col()
            .gap(space::S)
            .p(inset::CARD)
            .border_1()
            .border_color(if self.accent { p.accent } else { p.separator })
            .when(!self.accent, |card| {
                card.child(super::chrome_edge(super::radius::TILE, &p))
            })
            .child(
                // Room for a two-line title, so every card is the same height.
                div()
                    .h(Type::Headline.line_height() * 2.)
                    .flex()
                    .items_center()
                    .gap(space::S)
                    .child(if let Some(url) = self.icon_url {
                        let loading_glyph = SharedString::clone(&self.glyph);
                        let fallback_glyph = self.glyph;
                        gpui::img(url)
                            .id(img_id)
                            .size(height::LARGE)
                            .control_corners()
                            .flex_shrink_0()
                            .with_loading(move || {
                                icon(&loading_glyph, &p)
                                    .size(height::LARGE)
                                    .flex_shrink_0()
                                    .text_color(ink)
                                    .into_any_element()
                            })
                            .with_fallback(move || {
                                icon(&fallback_glyph, &p)
                                    .size(height::LARGE)
                                    .flex_shrink_0()
                                    .text_color(ink)
                                    .into_any_element()
                            })
                            .into_any_element()
                    } else {
                        icon(&self.glyph, &p)
                            .size(height::LARGE)
                            .flex_shrink_0()
                            .text_color(ink)
                            .into_any_element()
                    })
                    .child(
                        heading(self.title)
                            .when(self.accent, |title| title.text_color(p.on_accent))
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .text_ellipsis()
                            .line_clamp(2),
                    ),
            )
            .child(footer(status, detail, switch));
        #[cfg(feature = "snapshot")]
        let card = card.child(crate::ui::snapshot::probe(format!("card:{id}")));
        if self.disabled {
            return card
                .role(Role::Group)
                .aria_label(label)
                .opacity(alpha::DIM)
                .into_any_element();
        }
        let card = card.when_some(self.on_click, |card, handler| {
            card.role(Role::Button)
                .aria_label(label)
                .focusable()
                .tab_stop(true)
                .hover(|style| style.bg(p.hover))
                .focus_visible(|style| style.bg(p.accent_soft).border_color(p.accent))
                .on_click(move |event, window, cx| handler(event, window, cx))
        });
        match self.motion {
            Some(motion) => card.with_motion(motion).into_any_element(),
            None => card.into_any_element(),
        }
    }
}

/// Cards in rows of three, every card the same size.
#[derive(IntoElement)]
pub struct CardGrid {
    columns: usize,
    cards: Vec<Card>,
    loading: usize,
}

impl CardGrid {
    pub fn new() -> Self {
        Self {
            columns: COLUMNS,
            cards: Vec::new(),
            loading: 0,
        }
    }

    /// A chat side pane has room for two columns.
    pub fn paired(cards: impl IntoIterator<Item = Card>) -> Self {
        Self {
            columns: 2,
            cards: cards.into_iter().collect(),
            loading: 0,
        }
    }

    /// While its cards load, `count` breathing placeholders of a card's size stand in for
    /// them, so nothing moves when they arrive.
    pub fn loading(mut self, count: usize) -> Self {
        self.loading = count;
        self
    }

    pub fn extend(&mut self, other: Self) {
        self.cards.extend(other.cards);
    }

    /// Only destinations have a sidebar row. Its action and availability are the tile's.
    pub fn sidebar_rows(self, selected: &str, indent: Pixels) -> Vec<SidebarRow> {
        self.cards
            .into_iter()
            .filter_map(|card| {
                let action = card.on_click?;
                let current = card.id.as_str() == selected;
                Some(
                    SidebarRow::new(
                        SharedString::from(format!("sidebar:{}", card.id)),
                        card.title,
                    )
                    .leading(Leading::Glyph(card.glyph))
                    .indent(indent)
                    .selected(current)
                    .disabled(card.disabled)
                    .on_click(move |event, window, cx| action(event, window, cx)),
                )
            })
            .collect()
    }

    pub fn card(mut self, card: Card) -> Self {
        self.cards.push(card);
        self
    }
}

/// A card's outline with bars where its glyph and title will be.
fn placeholder(p: &Palette, cx: &App) -> AnyElement {
    crate::ui::backdrop::surface(div().relative(), p.card, cx)
        .size_full()
        .flex()
        .flex_col()
        .gap(space::S)
        .p(inset::CARD)
        .border_1()
        .border_color(p.separator)
        .child(
            div()
                .h(Type::Headline.line_height() * 2.)
                .flex()
                .items_center()
                .justify_between()
                .child(Skeleton::new().size(glyph::HERO).tile_corners())
                .child(Skeleton::new().h(px(12.)).w(relative(0.5)).pill_corners()),
        )
        .child(footer(None, None, false))
        .into_any_element()
}

impl RenderOnce for CardGrid {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut grid = div().flex().flex_col().gap(space::S);
        let cards: Vec<AnyElement> = if self.loading > 0 {
            let p = palette(cx);
            (0..self.loading).map(|_| placeholder(&p, cx)).collect()
        } else {
            self.cards
                .into_iter()
                .map(IntoElement::into_any_element)
                .collect()
        };
        let mut cards = cards.into_iter();
        while cards.len() > 0 {
            let mut row = div().flex().gap(space::S);
            for _ in 0..self.columns {
                row = row.child(div().flex_1().min_w_0().children(cards.next()));
            }
            grid = grid.child(row);
        }
        grid
    }
}

/// The selected tile lifts slightly while its grid dissolves into the page.
/// The page stays at its final layout so text remains sharp throughout.
#[derive(Clone, Copy)]
pub struct CardZoom {
    pub opening: bool,
    pub since: Instant,
}

impl CardZoom {
    pub const DURATION: Duration = Duration::from_millis(420);

    pub fn landed(&self) -> bool {
        now() >= self.since + Self::DURATION
    }

    /// One reversible timeline for depth and both layers' opacity.
    fn progress(&self) -> impl Fn(Instant) -> f32 + 'static {
        let (opening, since) = (self.opening, self.since);
        move |at| {
            let elapsed = sampled(at).saturating_duration_since(since);
            let t = (elapsed.as_secs_f32() / Self::DURATION.as_secs_f32()).min(1.);
            ease_in_out(if opening { t } else { 1. - t })
        }
    }

    fn tile_motion(&self) -> Motion {
        let progress = self.progress();
        Motion::new(move |at| {
            let scale = 1. + 0.08 * progress(at);
            MotionFrame {
                scale: size(scale, scale),
                ..MotionFrame::default()
            }
        })
        .until(self.since + Self::DURATION)
        .max_fps(SMOOTH_FPS)
    }

    pub fn layers(&self, grid: AnyElement, page: AnyElement) -> Div {
        let layer = |body, destination| {
            let progress = self.progress();
            let fade = Motion::opacity(move |at| {
                let t = progress(at);
                if destination { t } else { 1. - t }
            })
            .until(self.since + Self::DURATION)
            .max_fps(SMOOTH_FPS);
            div()
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .child(body)
                .with_motion(fade)
        };
        div()
            .relative()
            .size_full()
            .min_h_0()
            .child(layer(grid, false))
            .child(layer(page, true))
            .child(div().absolute().inset_0().occlude())
    }
}

#[cfg(test)]
mod tests {
    use super::{Card, CardDetail, CardSwitch};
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
                    .detail(CardDetail::Switch(CardSwitch::new(
                        self.on.get(),
                        move |next, _, _| on.set(*next),
                    )))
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
        // The switch: 36 by 20 in the bottom-right corner, inside the card's inset and hairline.
        cx.simulate_click(point(px(265.), px(87.)), Modifiers::default());
        assert!(on.get(), "the click landed on the switch");
        assert_eq!(opened.get(), 0);
        cx.simulate_click(point(px(150.), px(30.)), Modifiers::default());
        assert_eq!(opened.get(), 1);
    }
}
