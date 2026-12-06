//! Measure a proposed composition before copying the host view into any placeholders.
use std::io::{self, Write};
use vapor_proto::{SlotAdviceMode, ViewNode};

const MAX_NODES: usize = 256;
const MAX_DEPTH: usize = 24;
const MAX_COMMANDS: usize = 2048;
const MAX_BYTES: usize = 128 * 1024;

#[derive(Default)]
struct Shape {
    nodes: usize,
    depth: usize,
    commands: usize,
    bytes: usize,
    holes: usize,
    hole_depth: usize,
}

impl Shape {
    fn valid(&self) -> bool {
        self.nodes <= MAX_NODES
            && self.depth <= MAX_DEPTH
            && self.commands <= MAX_COMMANDS
            && self.bytes <= MAX_BYTES
    }

    fn walk(&mut self, node: &ViewNode, depth: usize) -> bool {
        self.nodes += 1;
        self.depth = self.depth.max(depth);
        if self.nodes > MAX_NODES || depth > MAX_DEPTH {
            return false;
        }
        match node {
            ViewNode::DefaultSlot => {
                self.holes += 1;
                self.hole_depth = self.hole_depth.max(depth);
            }
            ViewNode::Stack { children, .. } => {
                return children.iter().all(|child| self.walk(child, depth + 1));
            }
            ViewNode::IconTile {
                child: Some(child), ..
            } => return self.walk(child, depth + 1),
            ViewNode::Canvas2D { commands, .. } => self.commands += commands.len(),
            _ => {}
        }
        self.commands <= MAX_COMMANDS
    }

    fn of(node: &ViewNode) -> Option<Self> {
        let mut result = Self::default();
        if !result.walk(node, 1) || serde_json::to_writer(&mut result, node).is_err() {
            return None;
        }
        Some(result)
    }
}

// Count the exact wire representation without allocating a copy for measurement.
impl Write for Shape {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        if self.bytes > MAX_BYTES {
            return Err(io::Error::other("presentation exceeds wire size limit"));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn fits(node: &ViewNode) -> bool {
    Shape::of(node).is_some()
}

pub(super) fn composition_fits(mode: SlotAdviceMode, lens: &ViewNode, host: &ViewNode) -> bool {
    let Some(lens) = Shape::of(lens) else {
        return false;
    };
    if mode == SlotAdviceMode::Replace {
        return true;
    }
    let Some(host) = Shape::of(host) else {
        return false;
    };
    let result = if mode == SlotAdviceMode::Around && lens.holes != 0 {
        const EMPTY: usize = r#"{"kind":"default_slot"}"#.len();
        Shape {
            nodes: lens.nodes - lens.holes + host.nodes * lens.holes,
            depth: lens.depth.max(lens.hole_depth - 1 + host.depth),
            commands: lens.commands + host.commands * lens.holes,
            bytes: lens.bytes - EMPTY * lens.holes + host.bytes * lens.holes,
            ..Default::default()
        }
    } else {
        // The serialized stack header adds fewer than 64 bytes (axis horizontal, gap 6).
        Shape {
            nodes: 1 + lens.nodes + host.nodes,
            depth: 1 + lens.depth.max(host.depth),
            commands: lens.commands + host.commands,
            bytes: 64 + lens.bytes + host.bytes,
            ..Default::default()
        }
    };
    result.valid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::{DrawCmd, StackAxis};
    fn stack(children: Vec<ViewNode>) -> ViewNode {
        ViewNode::Stack {
            axis: StackAxis::Vertical,
            gap_pt: 0,
            children,
        }
    }
    #[test]
    fn composition_accounts_for_all_copies_and_preserves_the_host_on_overflow() {
        let host = stack(vec![ViewNode::DefaultSlot; 48]);
        let lens = stack(vec![ViewNode::DefaultSlot; 6]);
        assert!(!composition_fits(SlotAdviceMode::Around, &lens, &host));
        assert_eq!(
            crate::compose_slot_advice(SlotAdviceMode::Around, lens, host.clone()),
            host
        );
        let chart = ViewNode::Canvas2D {
            width: 16,
            height: 16,
            commands: vec![
                DrawCmd::Clear {
                    color_hex: "#111111".into()
                };
                1050
            ],
        };
        assert!(fits(&chart));
        assert!(!composition_fits(SlotAdviceMode::After, &chart, &chart));
        let text = ViewNode::StatusBanner {
            tone: "ok".into(),
            message: "x".repeat(70 * 1024),
        };
        assert!(!composition_fits(SlotAdviceMode::After, &text, &text));
    }
}
