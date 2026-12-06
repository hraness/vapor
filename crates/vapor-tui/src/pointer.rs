//! Mouse targets are registered by the widgets that actually drew the current frame.
use crate::{TuiAction, TuiState};
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use vapor_app_core::InputMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WidgetId {
    Sessions,
    Session(String),
    Pages,
    Page(String, String),
    PageBody,
    Back,
    Overlay,
    MenuItem(usize),
    Tab(char),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FrameCtx {
    regions: Vec<(Rect, WidgetId)>,
}

impl FrameCtx {
    pub fn clear(&mut self) {
        self.regions.clear();
    }

    pub fn record(&mut self, area: Rect, id: WidgetId) {
        if !area.is_empty() {
            self.regions.push((area, id));
        }
    }

    fn target(&self, col: u16, row: u16) -> Option<&WidgetId> {
        self.regions
            .iter()
            .rev()
            .find(|(area, _)| area.contains(Position::new(col, row)))
            .map(|(_, id)| id)
    }
}

impl TuiState {
    pub(crate) fn record(&self, area: Rect, id: WidgetId) {
        self.frame.borrow_mut().record(area, id);
    }

    pub(crate) fn hovered(&self, target: &WidgetId) -> bool {
        self.hover.as_ref() == Some(target)
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> Option<TuiAction> {
        let target = self.frame.borrow().target(event.column, event.row).cloned();
        if matches!(event.kind, MouseEventKind::Moved) {
            self.hover = target;
            return None;
        }
        // Modified clicks are reserved for terminal selection and native hyperlinks.
        if !event.modifiers.is_empty() {
            return None;
        }
        let left = event.kind == MouseEventKind::Down(MouseButton::Left);
        if self.editor != InputMode::Normal {
            if self.editor == InputMode::ContextMenu {
                match (target, event.kind) {
                    (Some(WidgetId::MenuItem(i)), MouseEventKind::Down(MouseButton::Left)) => {
                        self.menu_selection = i;
                        return self.handle_key(KeyCode::Enter);
                    }
                    (
                        Some(WidgetId::MenuItem(_) | WidgetId::Overlay),
                        MouseEventKind::ScrollDown,
                    ) => return self.handle_key(KeyCode::Down),
                    (Some(WidgetId::MenuItem(_) | WidgetId::Overlay), MouseEventKind::ScrollUp) => {
                        return self.handle_key(KeyCode::Up);
                    }
                    (Some(WidgetId::Overlay), _) => {}
                    (_, MouseEventKind::Down(MouseButton::Left)) => {
                        return self.handle_key(KeyCode::Esc);
                    }
                    _ => {}
                }
            }
            return None;
        }
        let target = target?;
        match (&target, event.kind) {
            (
                WidgetId::Sessions
                | WidgetId::Session(_)
                | WidgetId::Pages
                | WidgetId::Page(..)
                | WidgetId::PageBody,
                MouseEventKind::ScrollUp,
            ) => self.handle_key(KeyCode::Up),
            (
                WidgetId::Sessions
                | WidgetId::Session(_)
                | WidgetId::Pages
                | WidgetId::Page(..)
                | WidgetId::PageBody,
                MouseEventKind::ScrollDown,
            ) => self.handle_key(KeyCode::Down),
            (
                WidgetId::Session(id),
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right),
            ) => {
                self.select_session(id);
                if left {
                    self.detail_open = true;
                    None
                } else {
                    self.handle_key(KeyCode::Char('.'))
                }
            }
            (WidgetId::Page(id, owner), _) if left => {
                self.page_selection = self
                    .workspace_pages
                    .iter()
                    .position(|p| p.id == *id && p.plugin_id == *owner)?;
                self.handle_key(KeyCode::Enter)
            }
            (WidgetId::Back, _) if left => self.handle_key(KeyCode::Esc),
            (WidgetId::Tab(key), _) if left => self.handle_key(KeyCode::Char(*key)),
            _ => None,
        }
    }
}
