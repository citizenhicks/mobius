//! Corner rounding (`docs/DESIGN.md`, Corners): a view says what a shape is and the radius
//! comes from `radius::`, so no call site picks or computes a corner by hand.

use super::tokens::radius;
use crate::ui::theme::Palette;
use gpui::{
    AnyElement, Bounds, Corners, Hsla, IntoElement, PaintQuad, ParentElement, PathBuilder, Pixels,
    Point, Styled, canvas, div, fill, linear_color_stop, linear_gradient, point, px,
};

pub(crate) trait Shape: Styled + Sized {
    /// A container: groups, cards, banners, popovers, dialogs, the composer, bubbles and
    /// the sidebar.
    fn tile_corners(self) -> Self {
        self.rounded(radius::TILE)
    }

    /// An accent tile behind a hero glyph.
    fn hero_corners(self) -> Self {
        self.rounded(radius::HERO)
    }

    /// A control: buttons, fields, rows, tabs and rail items.
    fn control_corners(self) -> Self {
        self.rounded(radius::CONTROL)
    }

    /// A pill, dot, swatch or skeleton bar.
    fn pill_corners(self) -> Self {
        self.rounded(radius::FULL)
    }

    /// A usage matrix cell.
    fn cell_corners(self) -> Self {
        self.rounded(radius::CELL)
    }

    /// A fill or clipped picture `inset` inside a frame with `parent` corners.
    fn inner_corners(self, parent: Pixels, inset: Pixels) -> Self {
        self.rounded(radius::inner(parent, inset))
    }

    /// A ring drawn `gap` outside a shape with `child` corners.
    fn outer_corners(self, child: Pixels, gap: Pixels) -> Self {
        self.rounded(radius::outer(child, gap))
    }

    /// Only the top corners, where the shape meets a square edge below it.
    fn top_corners(self, radius: Pixels) -> Self {
        self.rounded_t(radius)
    }

    /// Only the top-left corner, where the shape meets square edges on its other sides.
    fn top_left_corner(self, radius: Pixels) -> Self {
        self.rounded_tl(radius)
    }
}

impl<E: Styled> Shape for E {}

/// A painted pill or dot: a quad rounded as far as its size allows. `paint_quad` does not
/// clamp radii itself.
pub(crate) fn pill_quad(bounds: Bounds<Pixels>, color: Hsla) -> PaintQuad {
    let corners = Corners::all(radius::FULL).clamp_radii_for_quad_size(bounds.size);
    fill(bounds, color).corner_radii(corners)
}

/// Subtle directional chrome rim matching iOS `MobiusPalette.chromeEdge(in:)`, painted over
/// the card's base border so it works on solid dark, light and frosted surfaces alike.
pub(crate) fn chrome_edge(corner_radius: Pixels, p: &Palette) -> AnyElement {
    let (top_alpha, bottom_alpha) = if p.is_dark() {
        (0.28, 0.14)
    } else {
        (0.62, 0.30)
    };
    let white = gpui::white();
    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let inset = px(0.5);
                    let w = f32::from(bounds.size.width) - 1.;
                    let h = f32::from(bounds.size.height) - 1.;
                    if w <= 2. || h <= 2. {
                        return;
                    }
                    let r = f32::from(corner_radius).min(w * 0.5).min(h * 0.5);
                    let x0 = f32::from(bounds.origin.x + inset);
                    let y0 = f32::from(bounds.origin.y + inset);
                    let x1 = x0 + w;
                    let y1 = y0 + h;
                    let paint = |angle: f32, alpha: f32, stop: f32, window: &mut gpui::Window| {
                        let path = rounded_rect_stroke(x0, y0, x1, y1, r, px(1.));
                        if let Ok(path) = path {
                            window.paint_path(
                                path,
                                linear_gradient(
                                    angle,
                                    linear_color_stop(white.opacity(alpha), 0.),
                                    linear_color_stop(white.opacity(0.), stop),
                                ),
                            );
                        }
                    };
                    paint(135., top_alpha, 0.42, window);
                    paint(315., bottom_alpha, 0.34, window);
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Builds a closed rounded-rectangle stroke path using circular cubic Bézier corners.
fn rounded_rect_stroke(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: f32,
    width: Pixels,
) -> Result<gpui::Path, anyhow::Error> {
    const KAPPA: f32 = 0.552_284_8;
    let k = r * KAPPA;
    let pt = |x: f32, y: f32| -> Point<Pixels> { point(px(x), px(y)) };
    let mut builder = PathBuilder::stroke(width);
    builder.move_to(pt(x0 + r, y0));
    builder.line_to(pt(x1 - r, y0));
    builder.cubic_bezier_to(pt(x1, y0 + r), pt(x1 - r + k, y0), pt(x1, y0 + r - k));
    builder.line_to(pt(x1, y1 - r));
    builder.cubic_bezier_to(pt(x1 - r, y1), pt(x1, y1 - r + k), pt(x1 - r + k, y1));
    builder.line_to(pt(x0 + r, y1));
    builder.cubic_bezier_to(pt(x0, y1 - r), pt(x0 + r - k, y1), pt(x0, y1 - r + k));
    builder.line_to(pt(x0, y0 + r));
    builder.cubic_bezier_to(pt(x0 + r, y0), pt(x0, y0 + r - k), pt(x0 + r - k, y0));
    builder.close();
    builder.build()
}
