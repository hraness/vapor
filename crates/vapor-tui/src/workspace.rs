//! Native renderers for the shared session presentation and Forum page.
use crate::app::TuiState;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use vapor_app_core::{InputMode, WorkspaceTab};
use vapor_proto::{ViewNode, ViewportClass};

const PANEL: Color = Color::Rgb(20, 20, 20);
const INK: Color = Color::Rgb(242, 242, 240);
const ACCENT: Color = Color::Rgb(232, 93, 42);

fn block(title: &str) -> Block<'_> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .style(Style::default().fg(INK).bg(PANEL))
}

pub fn draw(frame: &mut Frame, area: Rect, state: &TuiState) {
    match state.workspace {
        WorkspaceTab::Sessions => sessions(frame, area, state),
        WorkspaceTab::Forum => forum(frame, area, state),
        WorkspaceTab::Plugins => {
            let mut names: Vec<_> = state
                .plugins
                .iter()
                .map(|p| {
                    Line::from(format!(
                        "{}   {}",
                        p.name,
                        if p.enabled { "Enabled" } else { "Disabled" }
                    ))
                })
                .collect();
            if names.is_empty() {
                names.push(Line::from("No plugins reported by daemon"));
            }
            frame.render_widget(Paragraph::new(names).block(block("Plugins")), area);
        }
        WorkspaceTab::Pool => {}
    }
    match state.editor {
        InputMode::Normal => {}
        mode => {
            let width = area.width.saturating_sub(4).min(72);
            let height = area.height.min(5);
            let rect = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            let (title, text) = match mode {
                InputMode::Search => ("Search sessions", state.draft.as_str()),
                InputMode::Composer => (
                    "Dispatch prompt · F2 dictate · Enter send",
                    state.draft.as_str(),
                ),
                InputMode::Rename => ("Rename session · Enter to save", state.draft.as_str()),
                InputMode::ContextMenu => ("Session actions", "Enter  Rename session"),
                InputMode::Normal => unreachable!(),
            };
            frame.render_widget(Clear, rect);
            frame.render_widget(
                Paragraph::new(text)
                    .wrap(Wrap { trim: false })
                    .block(block(title)),
                rect,
            );
        }
    }
}

pub(crate) fn session_list_area(area: Rect, detail_open: bool) -> Option<Rect> {
    if ViewportClass::from_terminal_cols(area.width) == ViewportClass::Regular {
        Some(
            Layout::horizontal([Constraint::Percentage(38), Constraint::Fill(1)]).areas::<2>(area)
                [0],
        )
    } else {
        (!detail_open).then_some(area)
    }
}

fn row_visual<'a>(
    state: &'a TuiState,
    row: &'a vapor_app_core::PresentedSessionRow,
) -> (&'a str, Option<&'a str>) {
    fn leading(node: &ViewNode) -> Option<(&str, Option<&str>)> {
        match node {
            ViewNode::IconTile {
                fallback_glyph,
                icon_sha256,
                ..
            } => Some((fallback_glyph, icon_sha256.as_deref())),
            ViewNode::BadgePill { label, .. } => Some((label, None)),
            ViewNode::Stack { children, .. } => children.iter().find_map(leading),
            _ => None,
        }
    }
    state
        .visuals
        .get(&row.task.id)
        .and_then(leading)
        .unwrap_or_else(|| {
            (
                if row.task.facets.contains_key("session-art") {
                    &row.fallback_glyph
                } else {
                    "◆"
                },
                row.icon_sha256.as_deref(),
            )
        })
}

fn session_lines(state: &TuiState) -> (Vec<ListItem<'_>>, Option<usize>) {
    let mut lines = Vec::new();
    let mut selected = None;
    for section in &state.sessions.sections {
        lines.push(
            ListItem::new(section.title.as_str())
                .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        );
        for row in &section.rows {
            if row.selected {
                selected = Some(lines.len());
            }
            lines.push(ListItem::new(format!(
                "{}  {}",
                row_visual(state, row).0,
                row.task.title
            )));
        }
    }
    (lines, selected)
}

/// The same list offset is used for Unicode rows and their Kitty placements.
fn offset(selected: Option<usize>, height: u16) -> usize {
    selected
        .unwrap_or(0)
        .saturating_add(1)
        .saturating_sub(height.saturating_sub(2) as usize)
}

pub(crate) fn visible_rows(
    state: &TuiState,
    screen: Rect,
) -> Vec<(u16, u16, &vapor_app_core::PresentedSessionRow)> {
    if state.editor != InputMode::Normal || state.workspace != WorkspaceTab::Sessions {
        return vec![];
    }
    let [_, main, _] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(6),
        Constraint::Length(2),
    ])
    .areas(screen);
    let Some(rect) = session_list_area(main, state.detail_open) else {
        return vec![];
    };
    if rect.width < 4 || rect.height < 3 {
        return vec![];
    }
    let mut cells = Vec::new();
    let mut focused = None;
    for section in &state.sessions.sections {
        cells.push(None);
        for row in &section.rows {
            if row.selected {
                focused = Some(cells.len());
            }
            cells.push(Some(row));
        }
    }
    cells
        .into_iter()
        .skip(offset(focused, rect.height))
        .take(usize::from(rect.height - 2))
        .enumerate()
        .filter_map(|(i, sha)| Some((rect.x + 2, rect.y + 2 + i as u16, sha?)))
        .collect()
}

pub(crate) fn visible_icons(state: &TuiState, screen: Rect) -> Vec<(u16, u16, &str)> {
    visible_rows(state, screen)
        .into_iter()
        .filter_map(|(x, y, row)| Some((x, y, row_visual(state, row).1?)))
        .collect()
}

fn sessions(frame: &mut Frame, area: Rect, state: &TuiState) {
    let list_area = session_list_area(area, state.detail_open);
    if let Some(rect) = list_area {
        let (mut lines, selected) = session_lines(state);
        if lines.is_empty() {
            lines.push(ListItem::new(if state.sessions.query.is_empty() {
                "No tracked sessions"
            } else {
                "No matching sessions"
            }));
        }
        let title = if state.sessions.query.is_empty() {
            "Sessions".into()
        } else {
            format!("Sessions / {}", state.sessions.query)
        };
        let list = List::new(lines)
            .block(block(&title))
            .highlight_style(Style::default().bg(Color::Rgb(48, 48, 48)).fg(INK));
        let mut cursor = ListState::default()
            .with_selected(selected)
            .with_offset(offset(selected, rect.height));
        frame.render_stateful_widget(list, rect, &mut cursor);
    }
    let detail_area = match list_area {
        Some(rect) if rect.width == area.width => return,
        Some(rect) => Rect::new(rect.right(), area.y, area.width - rect.width, area.height),
        None => area,
    };
    let Some(t) = state.selected_task() else {
        return;
    };
    let body = format!(
        "{}\n{} · {}\n\n{}\n\n{}",
        t.title,
        t.project,
        t.provider.as_str(),
        t.headline,
        t.prompt
    );
    frame.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .block(block("Session detail")),
        detail_area,
    );
}

fn forum(frame: &mut Frame, area: Rect, state: &TuiState) {
    let mut lines = Vec::new();
    let mut selected = None;
    match &state.forum {
        Some(ViewNode::ThreadView { title, posts, .. }) => {
            lines.push(ListItem::new(title.as_str()).style(Style::default().fg(ACCENT)));
            for post in posts {
                lines.push(ListItem::new(format!("{}  {}", post.author, post.body)));
            }
        }
        Some(ViewNode::SectionList { sections }) => {
            for section in sections {
                lines
                    .push(ListItem::new(section.title.as_str()).style(Style::default().fg(ACCENT)));
                for (i, item) in section.items.iter().enumerate() {
                    if section.id == "threads" && i == state.forum_selection {
                        selected = Some(lines.len());
                    }
                    lines.push(ListItem::new(item.title.as_str()));
                }
            }
        }
        _ => lines.push(ListItem::new("Forum is unavailable")),
    }
    let mut selection = ListState::default().with_selected(selected);
    frame.render_stateful_widget(
        List::new(lines)
            .block(block("Forum"))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        area,
        &mut selection,
    );
}
