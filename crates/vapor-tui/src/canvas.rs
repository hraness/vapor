//! Terminal rendering of approved vector surfaces. Keep one bounded raster between frames.
use crate::{GraphicsMode, TuiState, graphics::encode_kitty_png};
use ratatui::{Frame, layout::Rect, style::Color};
use std::sync::Arc;
use tiny_skia::Pixmap;
use vapor_proto::ViewNode;

pub(crate) fn find(node: &ViewNode) -> Option<&ViewNode> {
    match node {
        ViewNode::Canvas2D { .. } => Some(node),
        ViewNode::Stack { children, .. } => children.iter().find_map(find),
        ViewNode::IconTile {
            child: Some(child), ..
        } => find(child),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct Raster {
    node: ViewNode,
    columns: u16,
    rows: u16,
    pixels: Arc<Pixmap>,
    kitty: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CanvasCache {
    raster: Option<Raster>,
    placement: Option<Rect>,
}

impl CanvasCache {
    pub(crate) fn clear_placement(&mut self) {
        self.placement = None;
    }

    pub(crate) fn overlay(&self) -> Option<String> {
        let region = self.placement?;
        let image = self.raster.as_ref()?.kitty.as_ref()?;
        Some(format!(
            "\x1b[s\x1b[{};{}H{image}\x1b[u",
            region.y + 1,
            region.x + 1
        ))
    }
}

pub(crate) fn draw(frame: &mut Frame, state: &TuiState, area: Rect, node: &ViewNode) -> bool {
    let Some(
        node @ ViewNode::Canvas2D {
            width,
            height,
            commands,
        },
    ) = find(node)
    else {
        return false;
    };
    if area.is_empty()
        || !(1..=1024).contains(width)
        || !(1..=1024).contains(height)
        || commands.len() > 2048
    {
        return false;
    }
    // Fit the logical aspect ratio in cells twice as tall as they are wide.
    let available_columns = u32::from(area.width.min(48));
    let available_rows = u32::from(area.height.min(12));
    let columns = available_columns.min((available_rows * 2 * width / height).max(1)) as u16;
    let rows = (u32::from(columns) * height)
        .div_ceil(2 * width)
        .clamp(1, available_rows) as u16;
    let mut cache = state.canvas.borrow_mut();
    if cache
        .raster
        .as_ref()
        .is_none_or(|r| r.node != *node || r.columns != columns || r.rows != rows)
    {
        let Some(pixels) = vapor_app_core::icons::render_canvas_preview(
            *width,
            *height,
            u32::from(columns) * 6,
            u32::from(rows) * 12,
            commands,
        ) else {
            return false;
        };
        cache.raster = Some(Raster {
            node: node.clone(),
            columns,
            rows,
            pixels: Arc::new(pixels),
            kitty: None,
        });
    }
    let Some(raster) = cache.raster.as_mut() else {
        return false;
    };
    if state.graphics_mode == GraphicsMode::KittyGraphics && raster.kitty.is_none() {
        raster.kitty = encode_kitty_png(2, &raster.pixels, columns, rows).ok();
    }
    // Half-block cells also serve as the snapshot and as a fallback if Kitty is unavailable.
    let rgb = |x, y| {
        let pixel = raster
            .pixels
            .pixel(x, y)
            .expect("point inside raster")
            .demultiply();
        let alpha = u16::from(pixel.alpha());
        let blend = |v| ((u16::from(v) * alpha + 20 * (255 - alpha)) / 255) as u8;
        Color::Rgb(
            blend(pixel.red()),
            blend(pixel.green()),
            blend(pixel.blue()),
        )
    };
    for y in 0..rows {
        for x in 0..columns {
            let px = u32::from(x) * 6 + 3;
            let py = u32::from(y) * 12 + 3;
            frame.buffer_mut()[(area.x + x, area.y + y)]
                .set_symbol("▀")
                .set_fg(rgb(px, py))
                .set_bg(rgb(px, py + 6));
        }
    }
    cache.placement = Some(Rect::new(area.x, area.y, columns, rows));
    true
}
