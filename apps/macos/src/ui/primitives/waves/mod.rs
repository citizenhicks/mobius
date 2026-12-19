//! Concentric halftone Möbius waves (`MobiusWaveBackdrop` + `SetupArtwork.metal`) and the
//! machined Cloud Dial (`SetupArtwork.swift`), shared by Welcome, Background and Account.

mod geometry;

use crate::numeric::{Saturating, ToFloat};
use crate::ui::theme::{self, CloudTier, Palette};
use gpui::{
    AnyElement, Hsla, IntoElement, ParentElement, PathBuilder, Pixels, Styled, canvas, div, img,
    linear_color_stop, linear_gradient, point, px,
};
use image::RgbaImage;
use resvg::tiny_skia;

const INV_SQRT3: f32 = 0.577_350_26;
const BEZIER_KAPPA: f32 = 0.552_284_8;
const RING_COUNT: u32 = 44;
/// X-offset in 320 × 106 dial artboard space that centres the plate on 160 (`SetupArtwork.swift`).
const DIAL_OFFSET_X: f32 = 8.49;

/// Origin of the concentric wave rings inside a `wave_field` canvas.
#[derive(Clone, Copy)]
pub(crate) enum WaveOrigin {
    /// Fixed pixel offset `(x, y)` from the canvas's top-left corner.
    Fixed(f32, f32),
    /// Horizontally centred in the canvas at fixed pixel `y`.
    CenteredX(f32),
}

/// Parameters for an animated concentric halftone Möbius wave field.
#[derive(Clone, Copy)]
pub(crate) struct WaveField {
    /// Wave origin inside the element's own bounds.
    pub center: WaveOrigin,
    /// Scale from the 320-wide artboard into element pixels.
    pub scale: f32,
    pub color: Hsla,
    /// Normalized animation phase `[0, 1)`; `None` draws the calm static wave field.
    pub time: Option<f32>,
    /// Fades out the innermost rings under the Cloud Dial plinth.
    pub moat: bool,
    /// Soft isometric radial glow radius in artboard units.
    pub glow_radius: Option<f32>,
    /// Gently tapers outer rings before the artboard edges.
    pub fade_edges: bool,
}

/// Paints the live concentric halftone Möbius wave field into a GPUI canvas.
pub(crate) fn wave_field(options: WaveField) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let (cx, cy_off) = match options.center {
                        WaveOrigin::Fixed(x, y) => (x, y),
                        WaveOrigin::CenteredX(y) => (f32::from(bounds.size.width) * 0.5, y),
                    };
                    let ox = f32::from(bounds.origin.x) + cx;
                    let oy = f32::from(bounds.origin.y) + cy_off;
                    let s = options.scale.max(0.25);

                    if let Some(radius) = options.glow_radius {
                        paint_floor_glow(window, ox, oy, radius * s, options.color);
                    }

                    for index in 0..RING_COUNT {
                        let i = index.to_f32();
                        let ring_scale = 1.04 + i * 0.044;
                        let pulse = options.time.map_or(0., |t| {
                            let d = (i * 0.18 - t * 15. + 2.5) / 1.05;
                            (-d * d).exp()
                        });
                        let z_lift = -2.4 * (0.45 * i).sin() - 8.5 * pulse;
                        let moat_fade = if options.moat {
                            ((i - 0.3) / 2.2).clamp(0., 1.)
                        } else {
                            1.
                        };
                        let edge_fade = if options.fade_edges {
                            1. - super::motion::eased(22., 43., i)
                        } else {
                            1.
                        };
                        let alpha = (0.24 + 0.72 * pulse) * (1. - i / 44.) * moat_fade * edge_fade;
                        if alpha <= 0.004 {
                            continue;
                        }
                        let width = px((0.95 + 0.55 * pulse).min(1.6));
                        let total_scale = ring_scale * s;
                        let cy = oy + z_lift * s;
                        let mut builder = PathBuilder::stroke(width)
                            .dash_array(&[px(1.55 + 0.35 * pulse), px(1.95)]);
                        append_cubic_path(&mut builder, &geometry::WAVE_PROFILE, |x, y| {
                            (ox + x * total_scale, cy + y * total_scale)
                        });
                        if let Ok(path) = builder.build() {
                            window.paint_path(path, options.color.opacity(alpha));
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

fn paint_floor_glow(window: &mut gpui::Window, ox: f32, oy: f32, radius: f32, color: Hsla) {
    // Layered soft isometric ellipses approximate a radial floor glow without texture uploads.
    const LAYERS: [(f32, f32); 6] = [
        (1.0, 0.025),
        (0.82, 0.032),
        (0.65, 0.040),
        (0.48, 0.048),
        (0.32, 0.052),
        (0.18, 0.045),
    ];
    for (frac, alpha) in LAYERS {
        let rx = radius * frac;
        let ry = rx * INV_SQRT3;
        if let Ok(path) = build_ellipse_fill(ox, oy, rx, ry) {
            window.paint_path(path, color.opacity(alpha));
        }
    }
}

fn build_ellipse_fill(cx: f32, cy: f32, rx: f32, ry: f32) -> Result<gpui::Path, anyhow::Error> {
    let kx = rx * BEZIER_KAPPA;
    let ky = ry * BEZIER_KAPPA;
    let pt = |x: f32, y: f32| point(px(x), px(y));
    let mut b = PathBuilder::fill();
    b.move_to(pt(cx + rx, cy));
    b.cubic_bezier_to(pt(cx, cy + ry), pt(cx + rx, cy + ky), pt(cx + kx, cy + ry));
    b.cubic_bezier_to(pt(cx - rx, cy), pt(cx - kx, cy + ry), pt(cx - rx, cy + ky));
    b.cubic_bezier_to(pt(cx, cy - ry), pt(cx - rx, cy - ky), pt(cx - kx, cy - ry));
    b.cubic_bezier_to(pt(cx + rx, cy), pt(cx + kx, cy - ry), pt(cx + rx, cy - ky));
    b.close();
    b.build()
}

/// Scale factor fitting the 320 × 106 dial artboard inside `width × height`.
pub(crate) fn cloud_dial_scale(width: Pixels, height: Pixels) -> f32 {
    (f32::from(width) / 320.).min(f32::from(height) / 106.)
}

/// Renders the machined Cloud Dial (plate, extruded 3D tier sectors, central gateway pedestal
/// and glowing keycap lid) with transparent surround so a host card's wave field shows behind it.
pub(crate) fn cloud_dial(
    tier: CloudTier,
    p: &Palette,
    t: Option<f32>,
    width: Pixels,
    height: Pixels,
) -> AnyElement {
    let w = f32::from(width);
    let h = f32::from(height);
    let s = cloud_dial_scale(width, height);
    let dial_w = px(320. * s);
    let dial_h = px(106. * s);
    let ox = (w - 320. * s) * 0.5;
    let oy = (h - 106. * s) * 0.5;
    let tier_palette = p.tier(tier);
    let variant = if p.is_dark() { ".dark" } else { "" };
    let layer = |name: &str| {
        img(format!("icons/setup.{name}{variant}.svg"))
            .absolute()
            .left(px(ox + DIAL_OFFSET_X * s))
            .top(px(oy))
            .w(dial_w)
            .h(dial_h)
    };
    let well_canvas = paint_well_floor(tier_palette.accent, *p, ox, oy, s);
    let back_sectors = paint_dial_sectors(&[4, 0], tier_palette.accent, *p, t, ox, oy, s);
    let front_sectors = paint_dial_sectors(&[3, 1, 2], tier_palette.accent, *p, t, ox, oy, s);
    let lid = paint_dial_lid(tier_palette.accent, *p, ox, oy, s);

    div()
        .relative()
        .w(width)
        .h(height)
        .child(well_canvas)
        .child(layer("plate"))
        .child(back_sectors)
        .child(layer("dial"))
        .child(front_sectors)
        .child(lid)
        .into_any_element()
}

fn paint_well_floor(accent: Hsla, p: Palette, ox: f32, oy: f32, s: f32) -> AnyElement {
    let top_fill = theme::mix(p.canvas, accent, 0.16);
    let bot_fill = theme::mix(p.canvas, accent, 0.05);
    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let bx = f32::from(bounds.origin.x) + ox + DIAL_OFFSET_X * s;
                    let by = f32::from(bounds.origin.y) + oy;
                    let mut b = PathBuilder::fill();
                    append_cubic_path(&mut b, &geometry::DIAL_WELL_CLIP, |x, y| {
                        (bx + x * s, by + y * s)
                    });
                    if let Ok(path) = b.build() {
                        window.paint_path(
                            path,
                            linear_gradient(
                                135.,
                                linear_color_stop(top_fill, 0.),
                                linear_color_stop(bot_fill, 1.),
                            ),
                        );
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

fn dial_sheen(t: Option<f32>) -> Option<(f32, f32, f32)> {
    let pass = (t.unwrap_or(0.16) * 2.).rem_euclid(1.);
    let sweep = 0.5 - 0.85 * ((pass / 0.68).min(1.) * std::f32::consts::PI).cos();
    let bell = (1. - ((sweep - 0.5) / 0.65).powi(2)).clamp(0., 1.);
    let alpha = 0.28 * bell;
    if alpha <= 0.005 {
        return None;
    }
    let start = (sweep - 0.24).clamp(0., 0.96);
    let end = (sweep + 0.24).clamp(start + 0.04, 1.);
    Some((start, end, alpha))
}

fn paint_dial_sectors(
    indices: &'static [usize],
    accent: Hsla,
    p: Palette,
    t: Option<f32>,
    ox: f32,
    oy: f32,
    s: f32,
) -> AnyElement {
    let shadow = if p.is_dark() { gpui::black() } else { p.ink };
    let wall_fill = theme::mix(accent, shadow, 0.44);
    let top_hi = theme::mix(accent, gpui::white(), 0.22);
    let top_lo = theme::mix(accent, shadow, 0.14);
    let sheen_band = dial_sheen(t);
    let white = gpui::white();

    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let bx = f32::from(bounds.origin.x) + ox + DIAL_OFFSET_X * s;
                    let by = f32::from(bounds.origin.y) + oy;
                    for &index in indices {
                        let Some(sector) = geometry::DIAL_SECTORS.get(index) else {
                            continue;
                        };
                        let mut wall = PathBuilder::fill();
                        append_poly_path(&mut wall, &sector.wall, |x, y| (bx + x * s, by + y * s));
                        if let Ok(path) = wall.build() {
                            window.paint_path(path, wall_fill);
                        }

                        let mut top = PathBuilder::fill();
                        append_cubic_path(&mut top, &sector.top, |x, y| (bx + x * s, by + y * s));
                        if let Ok(path) = top.build() {
                            window.paint_path(
                                path,
                                linear_gradient(
                                    135.,
                                    linear_color_stop(top_hi, 0.),
                                    linear_color_stop(top_lo, 1.),
                                ),
                            );
                        }

                        // Travelling specular sheen across the lit sector faces.
                        if let Some((start, end, alpha)) = sheen_band {
                            let mut sheen = PathBuilder::fill();
                            append_cubic_path(&mut sheen, &sector.top, |x, y| {
                                (bx + x * s, by + y * s)
                            });
                            if let Ok(path) = sheen.build() {
                                window.paint_path(
                                    path,
                                    linear_gradient(
                                        125.,
                                        linear_color_stop(white.opacity(0.), start),
                                        linear_color_stop(white.opacity(alpha), end),
                                    ),
                                );
                            }
                        }

                        let mut edge = PathBuilder::stroke(px((0.35 * s).max(0.5)));
                        append_cubic_path(&mut edge, &sector.top, |x, y| (bx + x * s, by + y * s));
                        if let Ok(path) = edge.build() {
                            window.paint_path(path, white.opacity(0.28));
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

fn paint_dial_lid(accent: Hsla, p: Palette, ox: f32, oy: f32, s: f32) -> AnyElement {
    let shadow = if p.is_dark() { gpui::black() } else { p.ink };
    let lid_hi = theme::mix(accent, gpui::white(), 0.28);
    let lid_lo = theme::mix(accent, shadow, 0.16);
    let white = gpui::white();
    let mark_ribbon = theme::mix(accent, shadow, 0.62);
    let mark_fold = theme::mix(accent, shadow, 0.36);
    let cx = ox + (geometry::DIAL_LID_CENTER.0 + DIAL_OFFSET_X) * s;
    let cy = oy + geometry::DIAL_LID_CENTER.1 * s;
    let mark_px = px(geometry::DIAL_LID_SIZE * 0.56 * s);

    let mark_layer = |name: &str, tint: Hsla| {
        div()
            .absolute()
            .inset_0()
            .child(super::icon(name, &p).text_color(tint).size_full())
    };

    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let center_x = f32::from(bounds.origin.x) + cx;
                    let center_y = f32::from(bounds.origin.y) + cy;
                    if let Ok(path) = build_iso_lid(
                        PathBuilder::fill(),
                        center_x,
                        center_y,
                        geometry::DIAL_LID_SIZE * s,
                        geometry::DIAL_LID_CORNER_RADIUS * s,
                    ) {
                        window.paint_path(
                            path,
                            linear_gradient(
                                135.,
                                linear_color_stop(lid_hi, 0.),
                                linear_color_stop(lid_lo, 1.),
                            ),
                        );
                    }
                    if let Ok(path) = build_iso_lid(
                        PathBuilder::stroke(px((0.55 * s).max(0.75))),
                        center_x,
                        center_y,
                        geometry::DIAL_LID_SIZE * s,
                        geometry::DIAL_LID_CORNER_RADIUS * s,
                    ) {
                        window.paint_path(path, white.opacity(0.36));
                    }
                },
            )
            .size_full(),
        )
        .child(
            div()
                .absolute()
                .left(px(cx) - mark_px * 0.5)
                .top(px(cy) - mark_px * 0.5)
                .w(mark_px)
                .h(mark_px)
                .child(mark_layer("MobiusLogoRibbon", mark_ribbon))
                .child(mark_layer("MobiusLogoFold", mark_fold)),
        )
        .into_any_element()
}

/// Projects a rounded square rotated 45° and compressed vertically by `1/sqrt(3)`.
fn build_iso_lid(
    mut b: PathBuilder,
    cx: f32,
    cy: f32,
    size: f32,
    radius: f32,
) -> Result<gpui::Path, anyhow::Error> {
    const SQRT2_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let h = size * 0.5;
    let r = radius.min(h * 0.5);
    let k = r * BEZIER_KAPPA;
    let map = |lx: f32, ly: f32| {
        let rx = (lx - ly) * SQRT2_HALF;
        let ry = (lx + ly) * SQRT2_HALF * INV_SQRT3;
        point(px(cx + rx), px(cy + ry))
    };
    b.move_to(map(-h + r, -h));
    b.line_to(map(h - r, -h));
    b.cubic_bezier_to(map(h, -h + r), map(h - r + k, -h), map(h, -h + r - k));
    b.line_to(map(h, h - r));
    b.cubic_bezier_to(map(h - r, h), map(h, h - r + k), map(h - r + k, h));
    b.line_to(map(-h + r, h));
    b.cubic_bezier_to(map(-h, h - r), map(-h + r - k, h), map(-h, h - r + k));
    b.line_to(map(-h, -h + r));
    b.cubic_bezier_to(map(-h + r, -h), map(-h, -h + r - k), map(-h + r - k, -h));
    b.close();
    b.build()
}

fn append_cubic_path(
    b: &mut PathBuilder,
    src: &geometry::CubicPath,
    map: impl Fn(f32, f32) -> (f32, f32),
) {
    let (sx, sy) = map(src.start.0, src.start.1);
    b.move_to(point(px(sx), px(sy)));
    for &(c1, c2, to) in src.cubics {
        let (x1, y1) = map(c1.0, c1.1);
        let (x2, y2) = map(c2.0, c2.1);
        let (tx, ty) = map(to.0, to.1);
        b.cubic_bezier_to(
            point(px(tx), px(ty)),
            point(px(x1), px(y1)),
            point(px(x2), px(y2)),
        );
    }
    b.close();
}

fn append_poly_path(
    b: &mut PathBuilder,
    src: &geometry::PolyPath,
    map: impl Fn(f32, f32) -> (f32, f32),
) {
    let (sx, sy) = map(src.start.0, src.start.1);
    b.move_to(point(px(sx), px(sy)));
    for &(x, y) in src.lines {
        let (px_, py_) = map(x, y);
        b.line_to(point(px(px_), px(py_)));
    }
    b.close();
}

/// Renders a static Retina window backdrop of concentric Möbius waves passed through the
/// exact `SetupArtwork.metal` 30°-rotated hexagonal halftone screen (off-thread in `backdrop`).
pub(crate) fn render_waves_backdrop(
    width: u32,
    height: u32,
    is_dark: bool,
    accent: Hsla,
    paper: Hsla,
) -> RgbaImage {
    let width = width.max(1);
    let height = height.max(1);
    let Some(pixmap) = rasterize_wave_rings(width, height, accent) else {
        return RgbaImage::new(width, height);
    };
    apply_halftone_screen(&pixmap, width, height, is_dark, accent, paper)
}

fn rasterize_wave_rings(width: u32, height: u32, accent: Hsla) -> Option<tiny_skia::Pixmap> {
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let w = width.to_f32();
    let h = height.to_f32();
    let cx = w * 0.5;
    let cy = h * 0.5;
    let scale = (w / 208.).max(h / 172.);
    let stroke_width = (1.65 * (w / 1440.).max(1.)).max(1.2);
    let accent_rgb = accent.to_rgb();
    let mut paint = tiny_skia::Paint {
        anti_alias: true,
        ..Default::default()
    };
    let stroke = tiny_skia::Stroke {
        width: stroke_width,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };

    for index in 0..RING_COUNT {
        let i = index.to_f32();
        let ring_scale = 1.04 + i * 0.044;
        let d = (i * 0.18 - 0.24 * 15. + 2.5) / 1.05;
        let pulse = (-d * d).exp();
        let z_lift = -2.4 * (0.45 * i).sin() - 8.5 * pulse;
        let alpha = (0.28 + 0.72 * pulse) * (1. - i / 44.);
        if alpha <= 0.004 {
            continue;
        }
        let mut pb = tiny_skia::PathBuilder::new();
        let total = ring_scale * scale;
        let y_off = cy + z_lift * scale;
        pb.move_to(
            cx + geometry::WAVE_PROFILE.start.0 * total,
            y_off + geometry::WAVE_PROFILE.start.1 * total,
        );
        for &(c1, c2, to) in geometry::WAVE_PROFILE.cubics {
            pb.cubic_to(
                cx + c1.0 * total,
                y_off + c1.1 * total,
                cx + c2.0 * total,
                y_off + c2.1 * total,
                cx + to.0 * total,
                y_off + to.1 * total,
            );
        }
        pb.close();
        if let Some(path) = pb.finish() {
            paint.set_color_rgba8(
                (accent_rgb.r * 255.).saturating_u8(),
                (accent_rgb.g * 255.).saturating_u8(),
                (accent_rgb.b * 255.).saturating_u8(),
                (alpha * 255.).saturating_u8(),
            );
            pixmap.stroke_path(
                &path,
                &paint,
                &stroke,
                tiny_skia::Transform::identity(),
                None,
            );
        }
    }
    Some(pixmap)
}

struct HalftoneConfig {
    ink: [f32; 3],
    end: [f32; 3],
    r_contrast: f32,
    r_chroma: f32,
    inv_pitch: f32,
}

impl HalftoneConfig {
    fn new(width: f32, is_dark: bool, accent: [f32; 3], paper: [f32; 3]) -> Self {
        let [ar, ag, ab] = accent;
        let [pr, pg, pb] = paper;
        let end = if is_dark {
            [ar * 0.14 + 0.86, ag * 0.14 + 0.86, ab * 0.14 + 0.86]
        } else {
            [ar * 0.2, ag * 0.2, ab * 0.2]
        };
        let light = 0.25 * pr + 0.625 * pg + 0.125 * pb > 0.5;
        let (r_contrast, r_chroma) = if light { (1.18, 0.0) } else { (1.2, 0.13) };
        let pitch = 5.5_f32 * (width / 1440.).max(0.8);
        Self {
            ink: [ar * 0.86 + 0.14, ag * 0.86 + 0.14, ab * 0.86 + 0.14],
            end,
            r_contrast,
            r_chroma,
            inv_pitch: 1. / pitch,
        }
    }

    fn blend(&self, xf: f32, yf: f32, bg: [f32; 3], src: [f32; 4]) -> [f32; 3] {
        let [sr, sg, sb, wa] = src;
        if wa <= 0.003 {
            return bg;
        }
        let rgb = [
            sr + bg[0] * (1. - wa),
            sg + bg[1] * (1. - wa),
            sb + bg[2] * (1. - wa),
        ];
        let lum_rgb = 0.25 * rgb[0] + 0.625 * rgb[1] + 0.125 * rgb[2];
        let lum_bg = 0.25 * bg[0] + 0.625 * bg[1] + 0.125 * bg[2];
        let contrast = (lum_rgb - lum_bg).abs();
        let chroma = rgb[0].max(rgb[1]).max(rgb[2]) - rgb[0].min(rgb[1]).min(rgb[2]);
        let tone = (self.r_contrast * contrast + self.r_chroma * chroma).clamp(0., 1.);
        if tone < 0.004 {
            return rgb;
        }

        let gx = (0.866_025_4 * xf + 0.5 * yf) * self.inv_pitch;
        let gy = (0.866_025_4 * yf - 0.5 * xf) * self.inv_pitch;
        let cx_cell = gx - gx.round();
        let cy_cell = gy - gy.round();
        let d = cx_cell * cx_cell + cy_cell * cy_cell;
        let threshold = if d < 0.25 {
            std::f32::consts::PI * d
        } else {
            (std::f32::consts::FRAC_PI_4 + 1.72 * (d - 0.25)).min(1.)
        };

        let val = 2. * tone;
        let frac = val - val.floor().min(1.);
        let cov = (0.5 + 7. * (frac - threshold)).clamp(0., 1.);
        let (hr, hg, hb, ha) = if val < 1. {
            let [br, bg_g, bb] = [bg[0] * wa, bg[1] * wa, bg[2] * wa];
            (
                br + (self.ink[0] - br) * cov,
                bg_g + (self.ink[1] - bg_g) * cov,
                bb + (self.ink[2] - bb) * cov,
                wa + (1. - wa) * cov,
            )
        } else {
            (
                self.ink[0] + (self.end[0] - self.ink[0]) * cov,
                self.ink[1] + (self.end[1] - self.ink[1]) * cov,
                self.ink[2] + (self.end[2] - self.ink[2]) * cov,
                1.,
            )
        };
        let mut strength = 0.78 * (0.62 + 0.38 * wa);
        if chroma < 0.09 {
            strength *= 0.67;
        }
        if lum_rgb > 0.7 && chroma < 0.15 {
            strength *= 0.38;
        }
        let out_a = wa + (ha - wa) * strength;
        [
            sr + (hr - sr) * strength + bg[0] * (1. - out_a),
            sg + (hg - sg) * strength + bg[1] * (1. - out_a),
            sb + (hb - sb) * strength + bg[2] * (1. - out_a),
        ]
    }
}

fn apply_halftone_screen(
    pixmap: &tiny_skia::Pixmap,
    width: u32,
    height: u32,
    is_dark: bool,
    accent: Hsla,
    paper: Hsla,
) -> RgbaImage {
    let w = width.to_f32();
    let h = height.to_f32();
    let cx = w * 0.5;
    let cy = h * 0.5;
    let paper_rgb = paper.to_rgb();
    let accent_rgb = accent.to_rgb();
    let paper_arr = [paper_rgb.r, paper_rgb.g, paper_rgb.b];
    let accent_arr = [accent_rgb.r, accent_rgb.g, accent_rgb.b];
    let cfg = HalftoneConfig::new(w, is_dark, accent_arr, paper_arr);
    let inv_rx = 1. / (w * 0.62).max(1.);
    let inv_ry = 1. / (h * 0.72).max(1.);
    let center_boost = if is_dark { 0.12 } else { 0.06 };

    let mut out = RgbaImage::new(width, height);
    let src = pixmap.data();
    for (idx, pixel) in out.pixels_mut().enumerate() {
        let index = u32::try_from(idx).unwrap_or(0);
        let xf = (index % width).to_f32();
        let yf = (index / width).to_f32();
        let dx = (xf - cx) * inv_rx;
        let dy = (yf - cy) * inv_ry;
        let radial = (1. - (dx * dx + dy * dy).min(1.).sqrt()).powi(2);
        let wash = center_boost * radial;
        let bg = [
            paper_arr[0] + (accent_arr[0] - paper_arr[0]) * wash,
            paper_arr[1] + (accent_arr[1] - paper_arr[1]) * wash,
            paper_arr[2] + (accent_arr[2] - paper_arr[2]) * wash,
        ];
        let off = idx * 4;
        let sample = [
            f32::from(src.get(off).copied().unwrap_or(0)) / 255.,
            f32::from(src.get(off + 1).copied().unwrap_or(0)) / 255.,
            f32::from(src.get(off + 2).copied().unwrap_or(0)) / 255.,
            f32::from(src.get(off + 3).copied().unwrap_or(0)) / 255.,
        ];
        let [fr, fg, fb] = cfg.blend(xf, yf, bg, sample);
        pixel.0 = [
            (fr * 255.).clamp(0., 255.).saturating_u8(),
            (fg * 255.).clamp(0., 255.).saturating_u8(),
            (fb * 255.).clamp(0., 255.).saturating_u8(),
            255,
        ];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waves_backdrop_renders_non_flat_halftone_pixels() {
        let p = Palette::new(true, theme::Accent::Blue, theme::Colors::default());
        let img = render_waves_backdrop(160, 100, true, p.accent, p.canvas);
        assert_eq!(img.dimensions(), (160, 100));
        let first = img.get_pixel(0, 0).0;
        assert!(
            img.pixels().any(|px| px.0 != first),
            "halftone waves should modulate pixels across the backdrop"
        );
    }

    #[test]
    fn dial_sheen_stops_stay_ordered_across_the_full_cycle() {
        assert!(dial_sheen(None).is_some());
        for step in 0..=100 {
            let t = step.to_f32() / 100.;
            if let Some((start, end, alpha)) = dial_sheen(Some(t)) {
                assert!((0.0..=1.0).contains(&start));
                assert!((0.0..=1.0).contains(&end));
                assert!(start < end);
                assert!(alpha > 0.0 && alpha <= 0.28);
            }
        }
    }
}
