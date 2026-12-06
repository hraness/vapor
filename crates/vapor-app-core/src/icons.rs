//! Deterministic `128×128` Bonsai-inspired Swiss-grid procedural session icons and `Canvas2D`
//! `tiny-skia` rasterizer shared across `Vapor.app`, `VaporIOS`, `vapor-tui`, and `vapord`.

use sha2::{Digest, Sha256};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};
use vapor_proto::{DrawCmd, ThemeTokens};
use vapor_store::hex_encode;

/// `OpenMonoNerd` / Nerd Font geometric fallback glyphs paired with procedural session icons.
pub const SESSION_FALLBACK_GLYPHS: &[&str] = &[
    "\u{f06a9}", // Bonsai / sprout glyph
    "\u{f01a8}", // Diamond / prism
    "\u{f04c5}", // Hexagon node
    "\u{f029a}", // Terminal spark
    "\u{f0318}", // Layers
    "\u{f048b}", // Orbit
];

/// Generated procedural PNG icon + metadata for `facets["session-art"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProceduralIcon {
    pub sha256: String,
    pub png_bytes: Vec<u8>,
    pub accent_hex: String,
    pub fallback_glyph: String,
}

/// Parses `#RRGGBB` or `#RRGGBBAA` hex color into `[r, g, b, a]`.
#[must_use]
pub fn parse_hex_rgba(hex: &str) -> [u8; 4] {
    let raw = hex.trim().trim_start_matches('#');
    let byte_at = |off: usize| -> u8 {
        raw.get(off..off + 2)
            .and_then(|s| u8::from_str_radix(s, 16).ok())
            .unwrap_or(0xe8)
    };
    match raw.len() {
        6 => [byte_at(0), byte_at(2), byte_at(4), 255],
        8 => [byte_at(0), byte_at(2), byte_at(4), byte_at(6)],
        _ => [0xe8, 0x5d, 0x2a, 255],
    }
}

/// Generates a deterministic, crisp Swiss-grid / Bonsai geometric `size_px × size_px` (default `128×128`)
/// PNG icon seeded from `seed_text`.
pub fn generate_procedural_icon_png(
    seed_text: &str,
    accent_override: Option<&str>,
    size_px: u32,
) -> Result<ProceduralIcon, String> {
    let dim = size_px.clamp(16, 512);
    let seed = Sha256::digest(seed_text.as_bytes());
    let theme = ThemeTokens::obsidian_swiss_grid();
    let palette_idx = (seed[0] as usize) % theme.provider_hexes.len();
    let accent_hex = accent_override
        .filter(|s| s.starts_with('#') && (s.len() == 7 || s.len() == 9))
        .map(str::to_string)
        .unwrap_or_else(|| theme.provider_hexes[palette_idx].clone());
    let fallback_glyph =
        SESSION_FALLBACK_GLYPHS[(seed[1] as usize) % SESSION_FALLBACK_GLYPHS.len()].to_string();

    let [ar, ag, ab, _] = parse_hex_rgba(&accent_hex);
    let mut pixmap = Pixmap::new(dim, dim).ok_or_else(|| "invalid icon dimensions".to_string())?;
    let s = dim as f32;
    let radius = (s * 0.22).max(3.0);

    // 1. Matte Obsidian rounded tile base (`#141414` -> `#1c1c1c`).
    if let Some(bg) = rounded_rect_path(0.5, 0.5, s - 1.0, s - 1.0, radius) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        if let Some(shader) = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(s, s),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(0x1c, 0x1c, 0x1c, 255)),
                GradientStop::new(1.0, Color::from_rgba8(0x10, 0x10, 0x10, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = shader;
        } else {
            paint.set_color_rgba8(0x14, 0x14, 0x14, 255);
        }
        pixmap.fill_path(&bg, &paint, FillRule::Winding, Transform::identity(), None);

        // Subtle Swiss-grid accent rim.
        let mut rim = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        rim.set_color_rgba8(ar, ag, ab, 110);
        let stroke = Stroke {
            width: (s * 0.02).max(1.0),
            ..Stroke::default()
        };
        pixmap.stroke_path(&bg, &rim, &stroke, Transform::identity(), None);
    }

    // 2. Deterministic 3×3 symmetric Swiss-Bonsai motif inside inner grid.
    let margin = s * 0.20;
    let grid = s - margin * 2.0;
    let cell = grid / 3.0;
    let gap = cell * 0.14;
    let bits = u16::from_le_bytes([seed[2], seed[3]]);

    for row in 0..3usize {
        for col in 0..3usize {
            // Mirror horizontally (col 2 mirrors col 0) so every icon forms an iconic symmetric mark.
            let sym_col = if col == 2 { 0 } else { col };
            let bit_idx = row * 2 + sym_col;
            let active = ((bits >> bit_idx) & 1) == 1 || (row == 1 && col == 1);
            if !active {
                continue;
            }
            let x = margin + (col as f32) * cell + gap * 0.5;
            let y = margin + (row as f32) * cell + gap * 0.5;
            let w = (cell - gap).max(2.0);
            let is_center = row == 1 && col == 1;
            let mut fill = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            if is_center {
                fill.set_color_rgba8(0xf2, 0xf2, 0xf0, 245);
            } else {
                let alpha = 175 + (seed[4 + bit_idx] % 75);
                fill.set_color_rgba8(ar, ag, ab, alpha);
            }

            if ((seed[8 + bit_idx] & 1) == 0) && !is_center {
                if let Some(p) = rounded_rect_path(x, y, w, w, w * 0.28) {
                    pixmap.fill_path(&p, &fill, FillRule::Winding, Transform::identity(), None);
                }
            } else if let Some(p) = circle_path(x + w * 0.5, y + w * 0.5, w * 0.46) {
                pixmap.fill_path(&p, &fill, FillRule::Winding, Transform::identity(), None);
            }
        }
    }

    let png_bytes = pixmap
        .encode_png()
        .map_err(|e| format!("failed encoding procedural icon PNG: {e}"))?;
    let sha256 = hex_encode(&Sha256::digest(&png_bytes));
    Ok(ProceduralIcon {
        sha256,
        png_bytes,
        accent_hex,
        fallback_glyph,
    })
}

/// Rasterizes a declarative `ViewNode::Canvas2D` command list onto a `tiny_skia::Pixmap`.
pub fn render_canvas2d_pixmap(width: u32, height: u32, commands: &[DrawCmd]) -> Option<Pixmap> {
    let w = width.clamp(1, 1024);
    let h = height.clamp(1, 1024);
    render_canvas_preview(w, h, w, h, commands)
}

/// Rasterize in logical canvas coordinates directly into a bounded target.
pub fn render_canvas_preview(
    width: u32,
    height: u32,
    w: u32,
    h: u32,
    commands: &[DrawCmd],
) -> Option<Pixmap> {
    if !(1..=1024).contains(&width)
        || !(1..=1024).contains(&height)
        || !(1..=1024).contains(&w)
        || !(1..=1024).contains(&h)
        || commands.len() > 2048
    {
        return None;
    }
    let transform = Transform::from_scale(w as f32 / width as f32, h as f32 / height as f32);
    let mut pixmap = Pixmap::new(w, h)?;

    for cmd in commands {
        match cmd {
            DrawCmd::Clear { color_hex } => {
                let [r, g, b, a] = parse_hex_rgba(color_hex);
                pixmap.fill(Color::from_rgba8(r, g, b, a));
            }
            DrawCmd::FillRect {
                x,
                y,
                w,
                h,
                radius,
                color_hex,
            } => {
                if let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius) {
                    let [r, g, b, a] = parse_hex_rgba(color_hex);
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    paint.set_color_rgba8(r, g, b, a);
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                }
            }
            DrawCmd::StrokeRect {
                x,
                y,
                w,
                h,
                radius,
                width,
                color_hex,
            } => {
                if let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius) {
                    let [r, g, b, a] = parse_hex_rgba(color_hex);
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    paint.set_color_rgba8(r, g, b, a);
                    let stroke = Stroke {
                        width: width.max(0.5),
                        ..Stroke::default()
                    };
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            DrawCmd::Circle {
                cx,
                cy,
                r,
                color_hex,
            } => {
                if let Some(path) = circle_path(*cx, *cy, *r) {
                    let [cr, cg, cb, ca] = parse_hex_rgba(color_hex);
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    paint.set_color_rgba8(cr, cg, cb, ca);
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                }
            }
            DrawCmd::Line {
                x1,
                y1,
                x2,
                y2,
                width,
                color_hex,
            } => {
                let mut pb = PathBuilder::new();
                pb.move_to(*x1, *y1);
                pb.line_to(*x2, *y2);
                if let Some(path) = pb.finish() {
                    let [r, g, b, a] = parse_hex_rgba(color_hex);
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    paint.set_color_rgba8(r, g, b, a);
                    let stroke = Stroke {
                        width: width.max(0.5),
                        ..Stroke::default()
                    };
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
        }
    }

    Some(pixmap)
}

fn circle_path(cx: f32, cy: f32, r: f32) -> Option<Path> {
    if r <= 0.0 {
        return None;
    }
    rounded_rect_path(cx - r, cy - r, r * 2.0, r * 2.0, r)
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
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
