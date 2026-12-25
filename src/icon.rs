use std::f32::consts::{FRAC_PI_2, PI, TAU};

use tiny_skia::{Color, LineCap, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

pub const TRAY_ICON_SIZE: u32 = 64;

const TRACK_RGBA: (u8, u8, u8, u8) = (128, 134, 145, 76);
const NO_DATA_RING_RGBA: (u8, u8, u8, u8) = (128, 134, 145, 96);
const STALE_ALPHA: u8 = 125;
const GRAY_TARGET: f32 = 136.0;

/// Returns the RGB color corresponding to a remaining quota percentage.
///
/// - `> 50%`: Green (`#22C55E`)
/// - `20%..=50%`: Amber (`#F59E0B`)
/// - `< 20%`: Red (`#EF4444`)
pub fn quota_color(remaining_pct: f32) -> (u8, u8, u8) {
    if remaining_pct > 50.0 {
        (34, 197, 94)
    } else if remaining_pct >= 20.0 {
        (245, 158, 11)
    } else {
        (239, 68, 68)
    }
}

/// Returns the display RGBA color for a quota ring or progress bar, applying
/// desaturation and alpha dimming when data is stale.
pub fn quota_display_rgba(remaining_pct: f32, stale: bool) -> (u8, u8, u8, u8) {
    let (r, g, b) = quota_color(remaining_pct);
    if !stale {
        return (r, g, b, 255);
    }

    let blend = |channel: u8| -> u8 {
        ((channel as f32) * 0.55 + GRAY_TARGET * 0.45)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (blend(r), blend(g), blend(b), STALE_ALPHA)
}

/// Renders the concentric quota rings into a square premultiplied RGBA `Pixmap`.
///
/// - Outer ring: Weekly remaining quota
/// - Inner ring: 5-hour remaining quota
pub fn render_rings_pixmap(
    size: u32,
    weekly_pct: Option<f32>,
    five_hour_pct: Option<f32>,
    stale: bool,
) -> Pixmap {
    let mut pixmap = Pixmap::new(size.max(1), size.max(1)).expect("valid icon dimensions");
    let s = size as f32 / 64.0;
    let cx = 32.0 * s;
    let cy = 32.0 * s;

    let outer_radius = 25.0 * s;
    let inner_radius = 11.0 * s;
    let stroke_width = 9.0 * s;

    let no_data = weekly_pct.is_none() && five_hour_pct.is_none();

    draw_ring(
        &mut pixmap,
        cx,
        cy,
        outer_radius,
        stroke_width,
        weekly_pct,
        stale,
        no_data,
    );
    draw_ring(
        &mut pixmap,
        cx,
        cy,
        inner_radius,
        stroke_width,
        five_hour_pct,
        stale,
        no_data,
    );

    pixmap
}

/// Renders the `64x64` tray icon as straight (un-premultiplied) RGBA bytes,
/// suitable for `tray_icon::Icon::from_rgba`.
pub fn render_tray_icon_rgba(
    weekly_pct: Option<f32>,
    five_hour_pct: Option<f32>,
    stale: bool,
) -> Vec<u8> {
    let pixmap = render_rings_pixmap(TRAY_ICON_SIZE, weekly_pct, five_hour_pct, stale);
    unpremultiply_rgba(pixmap.data())
}

#[allow(clippy::too_many_arguments)]
fn draw_ring(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    stroke_width: f32,
    pct: Option<f32>,
    stale: bool,
    no_data: bool,
) {
    let stroke = Stroke {
        width: stroke_width,
        line_cap: LineCap::Round,
        ..Stroke::default()
    };

    // Draw background track arc (full circle).
    let (tr, tg, tb, ta) = if no_data {
        NO_DATA_RING_RGBA
    } else {
        TRACK_RGBA
    };
    if let Some(track_path) = build_circle_path(cx, cy, radius) {
        let mut track_paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        track_paint.set_color(Color::from_rgba8(tr, tg, tb, ta));
        pixmap.stroke_path(&track_path, &track_paint, &stroke, Transform::identity(), None);
    }

    let Some(raw_pct) = pct else {
        return;
    };
    let fraction = (raw_pct / 100.0).clamp(0.0, 1.0);
    if fraction <= 0.005 {
        return;
    }

    let arc_path = if fraction >= 0.995 {
        build_circle_path(cx, cy, radius)
    } else {
        build_clockwise_arc_path(cx, cy, radius, -FRAC_PI_2, fraction * TAU)
    };

    if let Some(path) = arc_path {
        let (r, g, b, a) = quota_display_rgba(raw_pct, stale);
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(r, g, b, a));
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn build_circle_path(cx: f32, cy: f32, radius: f32) -> Option<Path> {
    PathBuilder::from_circle(cx, cy, radius)
}

/// Builds a clockwise circular arc starting at `start_angle` (radians, screen coords)
/// sweeping `sweep` radians using cubic Bézier segments of at most 90 degrees each.
fn build_clockwise_arc_path(
    cx: f32,
    cy: f32,
    radius: f32,
    start_angle: f32,
    sweep: f32,
) -> Option<Path> {
    let clamped_sweep = sweep.clamp(0.0, TAU);
    if clamped_sweep <= 0.0 {
        return None;
    }

    let segments = ((clamped_sweep / FRAC_PI_2).ceil() as usize).max(1);
    let step = clamped_sweep / segments as f32;
    let k = (4.0 / 3.0) * (step / 4.0).tan();

    let mut pb = PathBuilder::new();
    let start_x = cx + radius * start_angle.cos();
    let start_y = cy + radius * start_angle.sin();
    pb.move_to(start_x, start_y);

    for i in 0..segments {
        let a0 = start_angle + step * i as f32;
        let a1 = a0 + step;
        let (sin0, cos0) = a0.sin_cos();
        let (sin1, cos1) = a1.sin_cos();

        let p0x = cx + radius * cos0;
        let p0y = cy + radius * sin0;
        let p1x = cx + radius * cos1;
        let p1y = cy + radius * sin1;

        // Tangent for clockwise screen-space angle increment is (-sin, cos).
        let c1x = p0x - k * radius * sin0;
        let c1y = p0y + k * radius * cos0;
        let c2x = p1x + k * radius * sin1;
        let c2y = p1y - k * radius * cos1;

        pb.cubic_to(c1x, c1y, c2x, c2y, p1x, p1y);
    }

    // Keep sanity check against degenerate angle math.
    debug_assert!(clamped_sweep <= PI * 2.0 + 1e-4);
    pb.finish()
}

/// Converts premultiplied RGBA bytes from `tiny-skia` into straight RGBA bytes
/// expected by Windows HICON / `tray_icon::Icon::from_rgba`.
fn unpremultiply_rgba(premul: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(premul.len());
    for px in premul.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            out.extend_from_slice(px);
        } else {
            let af = a as f32 / 255.0;
            let unmul = |c: u8| -> u8 { ((c as f32) / af).round().clamp(0.0, 255.0) as u8 };
            out.extend_from_slice(&[unmul(px[0]), unmul(px[1]), unmul(px[2]), a]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_thresholds_match_spec() {
        assert_eq!(quota_color(100.0), (34, 197, 94));
        assert_eq!(quota_color(50.1), (34, 197, 94));
        assert_eq!(quota_color(50.0), (245, 158, 11));
        assert_eq!(quota_color(20.0), (245, 158, 11));
        assert_eq!(quota_color(19.9), (239, 68, 68));
        assert_eq!(quota_color(0.0), (239, 68, 68));
    }

    #[test]
    fn stale_color_is_dimmed_and_desaturated() {
        let fresh = quota_display_rgba(80.0, false);
        let stale = quota_display_rgba(80.0, true);
        assert_eq!(fresh.3, 255);
        assert!(stale.3 < fresh.3);
        assert_eq!(stale.3, STALE_ALPHA);
        assert!(stale.0 > fresh.0); // blended toward neutral gray
    }

    #[test]
    fn renders_valid_tray_icon_for_all_states() {
        let cases = [
            (Some(100.0), Some(100.0), false),
            (Some(40.0), Some(72.0), false),
            (Some(10.0), Some(15.0), false),
            (Some(0.0), Some(0.0), false),
            (None, None, false),
            (Some(40.0), Some(72.0), true),
        ];

        for (weekly, five_hour, stale) in cases {
            let rgba = render_tray_icon_rgba(weekly, five_hour, stale);
            assert_eq!(rgba.len(), (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize);
            let icon = tray_icon::Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE);
            assert!(
                icon.is_ok(),
                "Icon::from_rgba failed for ({weekly:?}, {five_hour:?}, stale={stale})"
            );
        }
    }

    #[test]
    fn unpremultiply_restores_expected_alpha_and_channels() {
        // 50% opaque green stored premultiplied as (17, 99, 47, 128)
        let out = unpremultiply_rgba(&[0, 0, 0, 0, 17, 99, 47, 128, 34, 197, 94, 255]);
        assert_eq!(&out[0..4], &[0, 0, 0, 0]);
        assert_eq!(out[7], 128);
        assert!((out[5] as i16 - 197).abs() <= 2);
        assert_eq!(&out[8..12], &[34, 197, 94, 255]);
    }
}
