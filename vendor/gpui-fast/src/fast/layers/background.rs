// Modified by Longbridge for gpui-fast.
//! Baking the solid background under a layer's viewport into its tiles (M3).
//!
//! Subpixel text blends with what it is drawn over, so a tile cannot be
//! transparent: it is cleared with the colour the frame has under the
//! viewport, which it can only know when that is one opaque, solid color
//! covering the whole viewport (spec §5.2).

use crate::{
    Bounds, Hsla, Quad, Rgba, ScaledPixels, Scene,
    color::BackgroundTag,
    fast::layers::scene::visible_bounds,
    scene::{DrawOrder, PaintOperation, Primitive},
};

/// The colour of what `scene`, as painted so far, shows under `viewport`,
/// if a tile can be cleared with it: the topmost primitive visible in the
/// viewport is a solid, opaque quad (possibly split into strips) that covers
/// it without any visible border or rounded corner, and the window is opaque.
pub(crate) fn bake(
    scene: &Scene,
    viewport: Bounds<ScaledPixels>,
    window_opaque: bool,
) -> Option<Rgba> {
    if !window_opaque {
        return None;
    }
    bake_operations(&scene.paint_operations, viewport)
}

/// [`bake`] over `operations`, the ones painted under the viewport.
pub(crate) fn bake_operations(
    operations: &[PaintOperation],
    viewport: Bounds<ScaledPixels>,
) -> Option<Rgba> {
    // A bordered or rounded quad can be split into a center and four strips.
    // Keep at most that many candidates at the highest visible draw order.
    let mut top_order = None;
    let mut pieces = smallvec::SmallVec::<[&Quad; 5]>::new();
    let mut eligible = true;
    for operation in operations {
        let PaintOperation::Primitive(primitive) = operation else {
            continue;
        };
        if !visible_bounds(primitive).intersects(&viewport) {
            continue;
        }
        let order = draw_order(primitive);
        if top_order.is_some_and(|top| order < top) {
            continue;
        }
        if top_order != Some(order) {
            top_order = Some(order);
            pieces.clear();
            eligible = true;
        }
        match primitive {
            Primitive::Quad(quad) if pieces.len() < 5 && quad.fast_motion == 0 => pieces.push(quad),
            _ => eligible = false,
        }
    }
    let first = *pieces.first()?;
    if !eligible {
        return None;
    }
    if pieces.len() == 1 {
        return covers(first, viewport).then(|| first.background.solid.into());
    }

    let mut regions = smallvec::SmallVec::<[_; 5]>::new();
    for piece in pieces {
        let region = piece.content_mask.bounds.intersect(&viewport);
        if piece.bounds != first.bounds
            || piece.background.solid != first.background.solid
            || !covers(piece, region)
        {
            return None;
        }
        regions.push(region);
    }
    covers_viewport(&regions, viewport).then(|| first.background.solid.into())
}

/// Sweep the viewport a horizontal band at a time. Each band must have continuous
/// coverage from left to right, even where a strip meets the center of a split quad.
fn covers_viewport(regions: &[Bounds<ScaledPixels>], viewport: Bounds<ScaledPixels>) -> bool {
    let mut y = viewport.top();
    while y < viewport.bottom() {
        let mut x = viewport.left();
        let mut next_y = viewport.bottom();
        while x < viewport.right() {
            let Some(region) = regions
                .iter()
                .find(|r| r.top() <= y && y < r.bottom() && r.left() <= x && x < r.right())
            else {
                return false;
            };
            x = region.right();
            next_y = next_y.min(region.bottom());
        }
        y = next_y;
    }
    true
}

fn covers(quad: &Quad, viewport: Bounds<ScaledPixels>) -> bool {
    let background = &quad.background;
    if background.tag != BackgroundTag::Solid || background.solid.a < 1. {
        return false;
    }
    let visible = quad.bounds.intersect(&quad.content_mask.bounds);
    if !contains(&visible, &viewport) {
        return false;
    }
    if visible_border(quad) {
        let widths = &quad.border_widths;
        let inner = Bounds::from_corners(
            quad.bounds.origin + crate::point(widths.left, widths.top),
            quad.bounds.bottom_right() - crate::point(widths.right, widths.bottom),
        );
        if !contains(&inner, &viewport) {
            return false;
        }
    }
    let radii = &quad.corner_radii;
    let (min, max) = (quad.bounds.origin, quad.bounds.bottom_right());
    let corners = [
        (radii.top_left, min.x, min.y),
        (radii.top_right, max.x - radii.top_right, min.y),
        (
            radii.bottom_right,
            max.x - radii.bottom_right,
            max.y - radii.bottom_right,
        ),
        (radii.bottom_left, min.x, max.y - radii.bottom_left),
    ];
    corners.into_iter().all(|(radius, x, y)| {
        radius.0 <= 0.
            || !Bounds {
                origin: crate::point(x, y),
                size: crate::size(radius, radius),
            }
            .intersects(&viewport)
    })
}

fn visible_border(quad: &Quad) -> bool {
    let widths = &quad.border_widths;
    let color: Hsla = quad.border_color;
    color.a > 0.
        && (widths.top.0 > 0. || widths.right.0 > 0. || widths.bottom.0 > 0. || widths.left.0 > 0.)
}

fn contains(outer: &Bounds<ScaledPixels>, inner: &Bounds<ScaledPixels>) -> bool {
    let (outer_max, inner_max) = (outer.bottom_right(), inner.bottom_right());
    outer.origin.x <= inner.origin.x
        && outer.origin.y <= inner.origin.y
        && outer_max.x >= inner_max.x
        && outer_max.y >= inner_max.y
}

pub(crate) fn draw_order(primitive: &Primitive) -> DrawOrder {
    match primitive {
        Primitive::Shadow(shadow) => shadow.order,
        Primitive::Quad(quad) => quad.order,
        Primitive::Path(path) => path.order(),
        Primitive::Underline(underline) => underline.order,
        Primitive::MonochromeSprite(sprite) => sprite.order,
        Primitive::SubpixelSprite(sprite) => sprite.order,
        Primitive::PolychromeSprite(sprite) => sprite.order,
        Primitive::Surface(surface) => surface.order,
        Primitive::NativeView(native_view) => native_view.order,
    }
}
