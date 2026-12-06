//! Native renderers for the shared session presentation and Forum page.
use crate::{app::TuiState, pointer::WidgetId, ui::color};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use vapor_app_core::{InputMode, WorkspaceTab};
use vapor_proto::surface;
use vapor_proto::{UiSlotId as S, ViewNode, ViewportClass};

const PANEL: Color = color(surface::PANEL);
const INK: Color = color(surface::PAPER);
const ACCENT: Color = color(surface::ACCENT);

fn block(title: &str) -> Block<'_> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .style(Style::default().fg(INK).bg(PANEL))
}

fn slot<'a>(state: &'a TuiState, id: &str, name: &str) -> Option<&'a ViewNode> {
    state.slots.get(id)?.get(name)
}

/// Readable terminal equivalents for the same declarative nodes used by Apple clients.
fn caption(node: &ViewNode, default: &str) -> String {
    match node {
        ViewNode::DefaultSlot => default.into(),
        ViewNode::BadgePill { label, .. } | ViewNode::ActionButton { label, .. } => label.clone(),
        ViewNode::StatusBanner { message, .. } => message.clone(),
        ViewNode::IconTile {
            fallback_glyph,
            child,
            ..
        } => [
            fallback_glyph.clone(),
            child
                .as_deref()
                .map(|n| caption(n, default))
                .unwrap_or_default(),
        ]
        .join(" ")
        .trim()
        .to_owned(),
        ViewNode::KeyValueCard { title, rows } => std::iter::once(title.clone())
            .chain(rows.iter().map(|(k, v)| format!("{k} {v}")))
            .collect::<Vec<_>>()
            .join(" · "),
        ViewNode::Stack { axis, children, .. } => children
            .iter()
            .map(|n| caption(n, default))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(if *axis == vapor_proto::StackAxis::Horizontal {
                "  "
            } else {
                "
"
            }),
        ViewNode::ThreadView { title, posts, .. } => std::iter::once(title.clone())
            .chain(posts.iter().map(|p| format!("{}  {}", p.author, p.body)))
            .collect::<Vec<_>>()
            .join(
                "
",
            ),
        ViewNode::SectionList { sections } => sections
            .iter()
            .flat_map(|s| {
                std::iter::once(s.title.as_str()).chain(s.items.iter().map(|r| r.title.as_str()))
            })
            .collect::<Vec<_>>()
            .join(" · "),
        ViewNode::IsolatedWebSurface { title, .. } => {
            format!("{title} · Open this page in Vapor on Mac or iOS")
        }
        ViewNode::Canvas2D { width, height, .. } => format!("▧ {width}×{height}"),
    }
}
fn projected(state: &TuiState, id: &str, name: &str, default: &str) -> String {
    slot(state, id, name).map_or_else(|| default.to_owned(), |n| caption(n, default))
}

/// A lens may offer one of these draft-only edits. Its JavaScript never receives the draft.
pub(crate) const DRAFT_ACTIONS: [(u8, &str); 3] = [
    (3, "composer.trim"),
    (4, "composer.quote"),
    (5, "composer.bullets"),
];

pub(crate) fn draft_action_label<'a>(state: &'a TuiState, action: &str) -> Option<&'a str> {
    fn find<'a>(node: &'a ViewNode, action: &str) -> Option<&'a str> {
        match node {
            ViewNode::ActionButton { id, label, .. } if id == action => Some(label),
            ViewNode::Stack { children, .. } => {
                children.iter().find_map(|child| find(child, action))
            }
            _ => None,
        }
    }
    find(slot(state, "", S::COMPOSER_TEXT_TRANSFORMS)?, action)
}

fn draft_action_hints(state: &TuiState) -> String {
    DRAFT_ACTIONS
        .iter()
        .filter_map(|(key, action)| {
            draft_action_label(state, action).map(|label| format!("F{key} {label}"))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(crate) fn menu_items(state: &TuiState) -> Vec<(String, String)> {
    fn actions(node: &ViewNode, out: &mut Vec<(String, String)>) {
        match node {
            ViewNode::DefaultSlot => out.push(("session.rename".into(), "Rename session".into())),
            ViewNode::ActionButton { id, label, .. }
                if matches!(
                    id.as_str(),
                    "session.open" | "session.rename" | "composer.open"
                ) =>
            {
                out.push((id.clone(), label.clone()))
            }
            ViewNode::Stack { children, .. } => {
                for child in children {
                    actions(child, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    let id = state.selected_task().map_or("", |t| t.id.as_str());
    actions(
        slot(state, id, S::SESSION_ROW_CONTEXT_MENU).unwrap_or(&ViewNode::DefaultSlot),
        &mut out,
    );
    if out.is_empty() {
        actions(&ViewNode::DefaultSlot, &mut out);
    }
    out
}

fn back_title(frame: &mut Frame, state: &TuiState, area: Rect, title: &str, label: &str) {
    let target = Rect::new(
        area.x.saturating_add(1),
        area.y,
        (label.chars().count() as u16).min(area.width.saturating_sub(2)),
        1,
    )
    .intersection(area);
    state.record(target, WidgetId::Back);
    let style = if state.hovered(&WidgetId::Back) {
        Style::default()
            .fg(ACCENT)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default().fg(ACCENT)
    };
    frame.render_widget(Paragraph::new(label).style(style), target);
    let name = Rect::new(
        target.right().saturating_add(1),
        area.y,
        area.right()
            .saturating_sub(target.right().saturating_add(2)),
        1,
    )
    .intersection(area);
    frame.render_widget(Paragraph::new(title), name);
}

fn plugins(frame: &mut Frame, area: Rect, state: &TuiState) {
    if let Some((page, node)) = &state.workspace_page {
        let title: String = page.title.chars().filter(|c| !c.is_control()).collect();
        let panel = block(&title);
        let body = panel.inner(area);
        frame.render_widget(panel, area);
        state.record(body, WidgetId::PageBody);
        back_title(frame, state, area, &title, "‹ Pages");
        let text: String = caption(node, "")
            .chars()
            .filter(|ch| *ch == '\n' || !ch.is_control())
            .collect();
        let viewport = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length((body.height / 3).min(7)),
        ])
        .split(body);
        let rendered = crate::canvas::draw(frame, state, viewport[1], node);
        let rect = if rendered { viewport[0] } else { body };
        let lines = text
            .lines()
            .map(|l| {
                l.chars()
                    .count()
                    .div_ceil(usize::from(rect.width.max(1)))
                    .max(1)
            })
            .sum::<usize>();
        let max_scroll = lines
            .saturating_sub(usize::from(rect.height))
            .min(usize::from(u16::MAX)) as u16;
        state
            .page_scroll
            .set(state.page_scroll.get().min(max_scroll));
        frame.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((state.page_scroll.get(), 0)),
            rect,
        );
        return;
    }
    let lifecycle = if state.plugins.is_empty() {
        0
    } else {
        (state
            .plugins
            .len()
            .saturating_add(2)
            .min(usize::from(area.height / 3))) as u16
    };
    let sections =
        Layout::vertical([Constraint::Min(1), Constraint::Length(lifecycle)]).split(area);
    let catalog = block("Workspace pages").inner(sections[0]);
    state.record(catalog, WidgetId::Pages);
    let entries: Vec<_> = state
        .workspace_pages
        .iter()
        .map(|page| {
            ListItem::new(
                format!("{}   {}", page.title, page.plugin_id)
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .collect::<String>(),
            )
            .style(
                if state.hovered(&WidgetId::Page(page.id.clone(), page.plugin_id.clone())) {
                    Style::default().add_modifier(Modifier::UNDERLINED)
                } else {
                    Style::default()
                },
            )
        })
        .collect();
    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new("No workspace pages available").block(block("Workspace pages")),
            sections[0],
        );
    } else {
        let mut cursor =
            ListState::default().with_selected(Some(state.page_selection.min(entries.len() - 1)));
        frame.render_stateful_widget(
            List::new(entries)
                .block(block("Workspace pages"))
                .highlight_symbol("› ")
                .highlight_style(Style::default().fg(ACCENT)),
            sections[0],
            &mut cursor,
        );
        for (index, page) in state
            .workspace_pages
            .iter()
            .skip(cursor.offset())
            .take(usize::from(catalog.height))
            .enumerate()
        {
            state.record(
                Rect::new(catalog.x, catalog.y + index as u16, catalog.width, 1),
                WidgetId::Page(page.id.clone(), page.plugin_id.clone()),
            );
        }
    }
    if lifecycle > 0 {
        let hooks: Vec<_> = state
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
        frame.render_widget(
            Paragraph::new(hooks).block(block("Lifecycle plugins")),
            sections[1],
        );
    }
}

pub fn draw(frame: &mut Frame, area: Rect, state: &TuiState) {
    match state.workspace {
        WorkspaceTab::Sessions => sessions(frame, area, state),
        WorkspaceTab::Forum => forum(frame, area, state),
        WorkspaceTab::Plugins => plugins(frame, area, state),
        WorkspaceTab::Pool => {}
    }
    match state.editor {
        InputMode::Normal => {}
        mode => {
            let width = area.width.saturating_sub(4).min(72);
            let text = match mode {
                InputMode::ContextMenu => menu_items(state)
                    .iter()
                    .enumerate()
                    .map(|(i, (_, label))| {
                        format!(
                            "{} {label}",
                            if i == state.menu_selection {
                                "›"
                            } else {
                                " "
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    ),
                InputMode::Composer => [
                    projected(state, "", S::COMPOSER_CHIPS, ""),
                    state.draft.clone(),
                    draft_action_hints(state),
                    projected(state, "", S::COMPOSER_TOOLS, ""),
                ]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(
                    "
",
                ),
                _ => state.draft.clone(),
            };
            let height = area
                .height
                .min((text.lines().count().min(10) as u16 + 2).max(5));
            let rect = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            let title = match mode {
                InputMode::Search => "Search sessions",
                InputMode::Composer => "Dispatch prompt · F2 dictate · Enter send",
                InputMode::Rename => "Rename session · Enter to save",
                InputMode::ContextMenu => "Session actions",
                InputMode::Normal => unreachable!(),
            };
            state.record(rect, WidgetId::Overlay);
            frame.render_widget(Clear, rect);
            if mode == InputMode::ContextMenu {
                let items = menu_items(state);
                let rows: Vec<_> = items
                    .iter()
                    .enumerate()
                    .map(|(i, (_, label))| {
                        let text: String = label
                            .chars()
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect();
                        ListItem::new(text).style(if state.hovered(&WidgetId::MenuItem(i)) {
                            Style::default().add_modifier(Modifier::UNDERLINED)
                        } else {
                            Style::default()
                        })
                    })
                    .collect();
                let mut cursor = ListState::default().with_selected(Some(state.menu_selection));
                frame.render_stateful_widget(
                    List::new(rows)
                        .block(block(title))
                        .highlight_symbol("› ")
                        .highlight_style(Style::default().fg(ACCENT)),
                    rect,
                    &mut cursor,
                );
                let body = block(title).inner(rect);
                for (i, index) in (cursor.offset()..items.len())
                    .take(usize::from(body.height))
                    .enumerate()
                {
                    state.record(
                        Rect::new(body.x, body.y + i as u16, body.width, 1),
                        WidgetId::MenuItem(index),
                    );
                }
                return;
            }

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
    slot(state, &row.task.id, S::SESSION_ROW_LEADING_VISUAL)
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
            let id = &row.task.id;
            let parts = [
                row_visual(state, row).0.to_owned(),
                projected(state, id, S::SESSION_ROW_TITLE, &row.task.title),
                projected(state, id, S::SESSION_ROW_BADGES, ""),
                projected(state, id, S::SESSION_ROW_META, ""),
                projected(state, id, S::SESSION_ROW_TRAILING_ACTIONS, ""),
            ];
            let hovered = state.hovered(&WidgetId::Session(row.task.id.clone()));
            lines.push(
                ListItem::new(
                    parts
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("  ")
                        .replace(['\n', '\r'], " "),
                )
                .style(if hovered {
                    Style::default().add_modifier(Modifier::UNDERLINED)
                } else {
                    Style::default()
                }),
            );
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
            .highlight_style(Style::default().bg(color(surface::SELECTION)).fg(INK));
        let mut cursor = ListState::default()
            .with_selected(selected)
            .with_offset(offset(selected, rect.height));
        frame.render_stateful_widget(list, rect, &mut cursor);
        let inner = block("").inner(rect);
        state.record(inner, WidgetId::Sessions);
        let visible = state
            .sessions
            .sections
            .iter()
            .flat_map(|s| std::iter::once(None).chain(s.rows.iter().map(Some)))
            .skip(cursor.offset())
            .take(usize::from(inner.height));
        for (i, row) in visible.enumerate() {
            if let Some(row) = row {
                state.record(
                    Rect::new(inner.x, inner.y + i as u16, inner.width, 1),
                    WidgetId::Session(row.task.id.clone()),
                );
            }
        }
    }
    let detail_area = match list_area {
        Some(rect) if rect.width == area.width => return,
        Some(rect) => Rect::new(rect.right(), area.y, area.width - rect.width, area.height),
        None => area,
    };
    let Some(t) = state.selected_task() else {
        return;
    };
    let mut body = format!(
        "{}
{} · {}

{}

{}",
        projected(state, &t.id, S::SESSION_DETAIL_HEADER_VISUAL, &t.title),
        t.project,
        t.provider.as_str(),
        projected(state, &t.id, S::SESSION_DETAIL_ATTENTION_CARD, &t.headline),
        projected(state, &t.id, S::SESSION_DETAIL_BODY_CARDS, &t.prompt)
    );
    let canvas = slot(state, &t.id, S::SESSION_DETAIL_BODY_CARDS).and_then(crate::canvas::find);
    let graphic_height = if canvas.is_some() {
        detail_area.height.saturating_sub(6).min(7)
    } else {
        0
    };
    let footer = projected(state, &t.id, S::SESSION_DETAIL_FOOTER, "");
    if !footer.is_empty() {
        body.push('\n');
        body.push_str(&footer);
    }
    let border = block("Session detail");
    let inner = border.inner(detail_area);
    frame.render_widget(border, detail_area);
    let text = Rect {
        height: inner.height.saturating_sub(graphic_height),
        ..inner
    };
    frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), text);
    if state.editor == InputMode::Normal
        && let Some(node) = canvas
    {
        crate::canvas::draw(
            frame,
            state,
            Rect::new(inner.x, text.bottom(), inner.width, graphic_height),
            node,
        );
    }
    if list_area.is_none() {
        back_title(frame, state, detail_area, "Session detail", "‹ Sessions");
    }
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
