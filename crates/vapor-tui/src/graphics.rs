//! Hybrid terminal graphics: `tiny-skia` 2D vector rendering, Kitty Graphics
//! Protocol PNG chunking, DEC 2026 synchronized output, and OSC 8 hyperlinks.

use base64::Engine;
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

/// DEC Mode 2026: begin synchronized output (prevents tearing/flicker).
pub const SYNC_BEGIN: &str = "\x1b[?2026h";

/// DEC Mode 2026: end synchronized output.
pub const SYNC_END: &str = "\x1b[?2026l";

/// Maximum base64 payload bytes per Kitty Graphics Protocol chunk.
const KITTY_CHUNK_SIZE: usize = 4096;

/// Active rendering backend mode for graphical widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsMode {
    /// Emit `tiny-skia` PNG overlays via the Kitty Graphics Protocol (Rex / Ghostty / Kitty / WezTerm).
    KittyGraphics,
    /// Pure Unicode + 24-bit truecolor fallback for standard terminals.
    UnicodeTruecolor,
}

impl GraphicsMode {
    /// Short badge label for the TUI header.
    pub fn badge(self) -> &'static str {
        match self {
            Self::KittyGraphics => "KITTY-GFX",
            Self::UnicodeTruecolor => "UNICODE",
        }
    }
}

/// Detects whether Kitty Graphics Protocol should be enabled using process environment variables.
pub fn detect_graphics_mode(override_graphics: Option<bool>) -> GraphicsMode {
    detect_graphics_mode_from(override_graphics, |key| std::env::var(key).ok())
}

/// Detects [`GraphicsMode`] using a custom environment lookup function (useful for testing).
pub fn detect_graphics_mode_from<F>(override_graphics: Option<bool>, get_env: F) -> GraphicsMode
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(enabled) = override_graphics {
        return if enabled {
            GraphicsMode::KittyGraphics
        } else {
            GraphicsMode::UnicodeTruecolor
        };
    }

    let is_non_empty = |key: &str| get_env(key).is_some_and(|v| !v.trim().is_empty());

    if is_non_empty("REX_SESSION")
        || is_non_empty("REX_SERVER")
        || is_non_empty("REX_BLOCK")
        || is_non_empty("KITTY_WINDOW_ID")
    {
        return GraphicsMode::KittyGraphics;
    }

    if let Some(term_program) = get_env("TERM_PROGRAM")
        && (term_program.eq_ignore_ascii_case("ghostty")
            || term_program.eq_ignore_ascii_case("wezterm"))
    {
        return GraphicsMode::KittyGraphics;
    }

    GraphicsMode::UnicodeTruecolor
}

/// Smoothly interpolates an RGB color for a usage percentage in basis points (`0..=10_000`):
/// emerald (`#9ece6a`) -> amber (`#e0af68`) -> coral (`#f7768e`).
pub fn usage_gradient_rgb(used_bps: u16) -> [u8; 3] {
    const EMERALD: [f32; 3] = [158.0, 206.0, 106.0];
    const AMBER: [f32; 3] = [224.0, 175.0, 104.0];
    const CORAL: [f32; 3] = [247.0, 118.0, 142.0];

    let clamped = f32::from(used_bps.min(10_000)) / 10_000.0;
    let (a, b, t) = if clamped <= 0.65 {
        (EMERALD, AMBER, clamped / 0.65)
    } else {
        (AMBER, CORAL, (clamped - 0.65) / 0.35)
    };

    let lerp = |x: f32, y: f32| (x + (y - x) * t).round().clamp(0.0, 255.0) as u8;
    [lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2])]
}

/// Builds an anti-aliased rounded rectangle path.
fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    // Cubic Bezier approximation constant for a 90-degree circular arc.
    let k = r * 0.552_284_8;

    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    if r > 0.0 {
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    }
    pb.line_to(x + w, y + h - r);
    if r > 0.0 {
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    }
    pb.line_to(x + r, y + h);
    if r > 0.0 {
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    }
    pb.line_to(x, y + r);
    if r > 0.0 {
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    }
    pb.close();
    pb.finish()
}

/// Renders an anti-aliased dark-glass rounded pill capacity gauge onto a `tiny_skia::Pixmap`.
///
/// The fill color smoothly interpolates from emerald -> amber -> coral based on `used_bps`
/// (`0..=10_000`), framed by a subtle `label_accent` border and top glass highlight.
pub fn render_capacity_gauge_pixmap(
    width: u32,
    height: u32,
    used_bps: u16,
    label_accent: [u8; 3],
) -> Option<Pixmap> {
    if width == 0 || height == 0 {
        return None;
    }

    let mut pixmap = Pixmap::new(width, height)?;
    let w = width as f32;
    let h = height as f32;
    let pad = 1.0_f32.min(h * 0.15);
    let track_w = (w - pad * 2.0).max(1.0);
    let track_h = (h - pad * 2.0).max(1.0);
    let radius = track_h * 0.5;

    // 1. Dark-glass pill track background.
    if let Some(track_path) = rounded_rect_path(pad, pad, track_w, track_h, radius) {
        let mut track_paint = Paint::default();
        track_paint.set_color_rgba8(22, 25, 37, 235);
        track_paint.anti_alias = true;
        pixmap.fill_path(
            &track_path,
            &track_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        // Subtle accent border around track.
        let mut border_paint = Paint::default();
        border_paint.set_color_rgba8(label_accent[0], label_accent[1], label_accent[2], 72);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &track_path,
            &border_paint,
            &stroke,
            Transform::identity(),
            None,
        );
    }

    // 2. Smooth color-interpolated fill bar.
    let clamped_bps = used_bps.min(10_000);
    if clamped_bps > 0 {
        let inner_pad = (pad + 1.5).min(h * 0.25);
        let inner_w = (w - inner_pad * 2.0).max(1.0);
        let inner_h = (h - inner_pad * 2.0).max(1.0);
        let fill_w = (inner_w * (f32::from(clamped_bps) / 10_000.0))
            .max(inner_h.min(inner_w))
            .min(inner_w);
        let fill_radius = inner_h * 0.5;

        let end_rgb = usage_gradient_rgb(clamped_bps);
        let start_rgb = usage_gradient_rgb(clamped_bps / 3);

        if let Some(fill_path) =
            rounded_rect_path(inner_pad, inner_pad, fill_w, inner_h, fill_radius)
        {
            let mut fill_paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(inner_pad, inner_pad),
                Point::from_xy(inner_pad + fill_w, inner_pad),
                vec![
                    GradientStop::new(
                        0.0,
                        Color::from_rgba8(start_rgb[0], start_rgb[1], start_rgb[2], 245),
                    ),
                    GradientStop::new(
                        1.0,
                        Color::from_rgba8(end_rgb[0], end_rgb[1], end_rgb[2], 255),
                    ),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                fill_paint.shader = shader;
            } else {
                fill_paint.set_color_rgba8(end_rgb[0], end_rgb[1], end_rgb[2], 255);
            }
            pixmap.fill_path(
                &fill_path,
                &fill_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );

            // 3. Subtle top glass specular highlight.
            let hi_h = (inner_h * 0.42).max(1.0);
            if let Some(hi_path) = rounded_rect_path(inner_pad, inner_pad, fill_w, hi_h, hi_h * 0.5)
            {
                let mut hi_paint = Paint::default();
                hi_paint.set_color_rgba8(255, 255, 255, 42);
                hi_paint.anti_alias = true;
                pixmap.fill_path(
                    &hi_path,
                    &hi_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    Some(pixmap)
}

/// Renders an anti-aliased multi-account capacity bar chart + sparkline onto a `tiny_skia::Pixmap`.
pub fn render_pool_sparkline_pixmap(
    width: u32,
    height: u32,
    samples_bps: &[u16],
) -> Option<Pixmap> {
    if width == 0 || height == 0 {
        return None;
    }

    let mut pixmap = Pixmap::new(width, height)?;
    let w = width as f32;
    let h = height as f32;

    // Dark-glass container.
    if let Some(bg_path) = rounded_rect_path(0.5, 0.5, (w - 1.0).max(1.0), (h - 1.0).max(1.0), 4.0)
    {
        let mut bg_paint = Paint::default();
        bg_paint.set_color_rgba8(18, 21, 31, 240);
        bg_paint.anti_alias = true;
        pixmap.fill_path(
            &bg_path,
            &bg_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let mut border_paint = Paint::default();
        border_paint.set_color_rgba8(42, 48, 69, 180);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &bg_path,
            &border_paint,
            &stroke,
            Transform::identity(),
            None,
        );
    }

    if samples_bps.is_empty() {
        return Some(pixmap);
    }

    let pad_x = 4.0_f32.min(w * 0.1);
    let pad_y = 3.0_f32.min(h * 0.15);
    let plot_w = (w - pad_x * 2.0).max(1.0);
    let plot_h = (h - pad_y * 2.0).max(1.0);

    // Subtle 80% warning guide line.
    let guide_y = pad_y + plot_h * 0.2;
    let mut guide_pb = PathBuilder::new();
    guide_pb.move_to(pad_x, guide_y);
    guide_pb.line_to(pad_x + plot_w, guide_y);
    if let Some(guide_path) = guide_pb.finish() {
        let mut guide_paint = Paint::default();
        guide_paint.set_color_rgba8(224, 175, 104, 48);
        guide_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &guide_path,
            &guide_paint,
            &stroke,
            Transform::identity(),
            None,
        );
    }

    let count = samples_bps.len() as f32;
    let gap = 2.0_f32.min(plot_w / (count * 3.0));
    let bar_w = ((plot_w - gap * (count - 1.0).max(0.0)) / count).max(1.0);

    let mut line_pb = PathBuilder::new();

    for (idx, &sample) in samples_bps.iter().enumerate() {
        let frac = f32::from(sample.min(10_000)) / 10_000.0;
        let bar_h = (plot_h * frac).max(2.0).min(plot_h);
        let x = pad_x + (idx as f32) * (bar_w + gap);
        let y = pad_y + (plot_h - bar_h);
        let rgb = usage_gradient_rgb(sample);

        if let Some(bar_path) = rounded_rect_path(x, y, bar_w, bar_h, (bar_w * 0.3).min(3.0)) {
            let mut bar_paint = Paint::default();
            bar_paint.set_color_rgba8(rgb[0], rgb[1], rgb[2], 220);
            bar_paint.anti_alias = true;
            pixmap.fill_path(
                &bar_path,
                &bar_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }

        let cx = x + bar_w * 0.5;
        if idx == 0 {
            line_pb.move_to(cx, y);
        } else {
            line_pb.line_to(cx, y);
        }
    }

    if samples_bps.len() >= 2
        && let Some(line_path) = line_pb.finish()
    {
        let mut line_paint = Paint::default();
        line_paint.set_color_rgba8(122, 162, 247, 210);
        line_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.4,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &line_path,
            &line_paint,
            &stroke,
            Transform::identity(),
            None,
        );
    }

    Some(pixmap)
}

/// Encodes a `tiny_skia::Pixmap` as a chunked Kitty Graphics Protocol PNG sequence.
///
/// Splits base64-encoded PNG data into `<= 4096`-byte chunks using
/// `\x1b_Ga=T,f=100,i={id},c={cols},r={rows},q=2,m={more};{chunk}\x1b\\`.
pub fn encode_kitty_png(
    image_id: u32,
    pixmap: &Pixmap,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    let png_bytes = pixmap
        .encode_png()
        .map_err(|err| format!("failed to encode pixmap to PNG: {err}"))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let chunks: Vec<&str> = b64
        .as_bytes()
        .chunks(KITTY_CHUNK_SIZE)
        .map(|chunk| std::str::from_utf8(chunk).expect("base64 is valid ASCII"))
        .collect();

    let mut out = String::with_capacity(b64.len() + chunks.len() * 48);
    let last_idx = chunks.len().saturating_sub(1);

    for (idx, chunk) in chunks.iter().enumerate() {
        let more = u8::from(idx < last_idx);
        if idx == 0 {
            out.push_str(&format!(
                "\x1b_Ga=T,f=100,i={image_id},c={cols},r={rows},q=2,m={more};{chunk}\x1b\\"
            ));
        } else {
            out.push_str(&format!("\x1b_Gm={more};{chunk}\x1b\\"));
        }
    }

    Ok(out)
}

/// Returns the Kitty Graphics Protocol command to delete all placed images quietly.
pub fn encode_kitty_delete_all() -> &'static str {
    "\x1b_Ga=d,d=A,q=2\x1b\\"
}

/// Strips C0/C1 control characters (including ESC, BEL, NUL, CR, LF, ST, OSC)
/// so untrusted URLs or labels cannot inject or terminate terminal escape sequences.
fn sanitize_osc8_field(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Encodes an OSC 8 clickable terminal hyperlink, stripping raw control characters
/// from `url` and `label` so they cannot inject or break out of the escape sequence.
pub fn encode_osc8_link(url: &str, label: &str) -> String {
    let safe_url = sanitize_osc8_field(url);
    let safe_label = sanitize_osc8_field(label);
    format!("\x1b]8;;{safe_url}\x1b\\{safe_label}\x1b]8;;\x1b\\")
}
