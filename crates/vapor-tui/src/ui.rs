//! Ratatui layout and Kitty Graphics Protocol overlay renderer for Vapor.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, TableState},
};
use vapor_core::rank_accounts;
use vapor_proto::{AccountReadiness, AccountRecord, BasisPoints, ModelTier, ProviderKind};

use crate::{
    app::{ActivePane, TuiState},
    graphics::{GraphicsMode, encode_kitty_png, render_capacity_gauge_pixmap, usage_gradient_rgb},
};

use vapor_proto::surface;

pub(crate) const fn color(token: surface::Swatch) -> Color {
    let [r, g, b] = token.rgb;
    Color::Rgb(r, g, b)
}

const BG_SURFACE: Color = color(surface::FOOTER);
const BG_PANEL: Color = color(surface::PANEL);
const BG_SELECTED: Color = color(surface::SELECTION);
const BORDER_DIM: Color = color(surface::HAIRLINE);
const ACCENT: Color = color(surface::ACCENT);
const READY: Color = color(surface::OK);
const WARN: Color = color(surface::WARN);
const LIMITED: Color = color(surface::ERROR);
const TEXT_PRIMARY: Color = color(surface::PAPER);
const TEXT_MUTED: Color = color(surface::MUTED);
const PILL_CLAUDE: Color = color(surface::CLAUDE);
const PILL_CODEX: Color = color(surface::CODEX);
const PILL_AGY: Color = color(surface::ANTIGRAVITY);

const KITTY_HEADER_GAUGE_ID: u32 = 1;
const KITTY_GAUGE_COLS: u16 = 20;

const PAGE_LINK_LABEL: &str = "Open in Vapor";

fn workspace_web_surface(node: &vapor_proto::ViewNode) -> bool {
    use vapor_proto::ViewNode;
    match node {
        ViewNode::IsolatedWebSurface { .. } => true,
        ViewNode::Stack { children, .. } => children.iter().any(workspace_web_surface),
        ViewNode::IconTile {
            child: Some(child), ..
        } => workspace_web_surface(child),
        _ => false,
    }
}

/// Coordinates refer to exactly the visible label painted by the footer.
pub(crate) fn page_hyperlink(state: &TuiState, area: Rect) -> Option<(u16, u16, &str)> {
    if state.workspace != vapor_app_core::WorkspaceTab::Plugins
        || !state.terminal_links
        || state.status_message.is_some()
        || state.editor != vapor_app_core::InputMode::Normal
        || area.width < PAGE_LINK_LABEL.len() as u16
        || area.height < 11
    {
        return None;
    }
    let (_, node) = state.workspace_page.as_ref()?;
    if !workspace_web_surface(node) {
        return None;
    }
    let uri = state.page_link.as_deref()?;
    Some((area.x, area.bottom() - 2, uri))
}

pub(crate) fn page_link_label() -> &'static str {
    PAGE_LINK_LABEL
}

/// Renders a complete Ratatui frame for the current [`TuiState`].
pub fn draw_frame(frame: &mut Frame, state: &TuiState) {
    state.canvas.borrow_mut().clear_placement();
    state.frame.borrow_mut().clear();
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(BG_SURFACE)),
        area,
    );

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(frame, root[0], state);
    if state.workspace == vapor_app_core::WorkspaceTab::Pool {
        draw_main_split(frame, root[1], state);
    } else {
        crate::workspace::draw(frame, root[1], state);
    }
    draw_footer(frame, root[2], state);
}

/// Emits a positioned Kitty Graphics Protocol overlay (an anti-aliased `tiny-skia` pooled
/// capacity gauge in the header) when `state.graphics_mode == GraphicsMode::KittyGraphics`.
pub fn render_kitty_overlay(state: &TuiState, area: Rect) -> Option<String> {
    if state.graphics_mode != GraphicsMode::KittyGraphics || area.width < 48 || area.height < 6 {
        return None;
    }

    if state.workspace != vapor_app_core::WorkspaceTab::Pool {
        let mut out = state.canvas.borrow().overlay().unwrap_or_default();
        for (col, row, sha) in crate::workspace::visible_icons(state, area) {
            if let Some(encoded) = state.icons.get(sha) {
                use std::fmt::Write;
                let _ = write!(out, "\x1b[s\x1b[{row};{col}H{encoded}\x1b[u");
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    let pooled_used_bps = compute_pooled_usage_bps(&state.snapshot.accounts);
    let pixmap = render_capacity_gauge_pixmap(220, 22, pooled_used_bps, [0xe8, 0x5d, 0x2a])?;
    let encoded = encode_kitty_png(KITTY_HEADER_GAUGE_ID, &pixmap, KITTY_GAUGE_COLS, 1).ok()?;

    // Place inside the right side of the 3-row header border (1-based ANSI cursor coordinates).
    let row = area.y.saturating_add(2);
    let col = area
        .x
        .saturating_add(area.width)
        .saturating_sub(KITTY_GAUGE_COLS + 1);

    Some(format!("\x1b[s\x1b[{row};{col}H{encoded}\x1b[u"))
}

fn draw_header(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.workspace != vapor_app_core::WorkspaceTab::Pool {
        let text = format!(
            " VAPOR   {}    {} session{}",
            state.workspace.label(),
            state.tasks.len(),
            if state.tasks.len() == 1 { "" } else { "s" }
        );
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(TEXT_PRIMARY).bg(BG_PANEL))
                .block(
                    Block::default()
                        .borders(Borders::BOTTOM)
                        .border_style(Style::default().fg(ACCENT)),
                ),
            area,
        );
        return;
    }
    let total_accounts = state.snapshot.accounts.len();
    let ready_accounts = state
        .snapshot
        .accounts
        .iter()
        .filter(|a| a.readiness == AccountReadiness::Ready)
        .count();
    let active_sessions = state.snapshot.leases.len();
    let pooled_bps = compute_pooled_usage_bps(&state.snapshot.accounts);

    let gfx_style = match state.graphics_mode {
        GraphicsMode::KittyGraphics => Style::default()
            .fg(BG_SURFACE)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD),
        GraphicsMode::UnicodeTruecolor => Style::default()
            .fg(TEXT_PRIMARY)
            .bg(BORDER_DIM)
            .add_modifier(Modifier::BOLD),
    };

    let mut spans = vec![
        Span::styled(
            " VAPOR ",
            Style::default()
                .fg(BG_SURFACE)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(&state.rex_summary, Style::default().fg(TEXT_PRIMARY)),
        Span::styled(" · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            format!(" {} ", state.daemon_label),
            Style::default().fg(READY).bg(BG_SELECTED),
        ),
        Span::raw(" "),
        Span::styled(format!(" {} ", state.graphics_mode.badge()), gfx_style),
        Span::styled(" · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            format!("{ready_accounts}/{total_accounts} ready"),
            Style::default().fg(if ready_accounts > 0 { READY } else { WARN }),
        ),
        Span::styled(" · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            format!("{active_sessions} sess"),
            Style::default().fg(ACCENT),
        ),
    ];

    // Show a crisp Unicode pooled capacity bar when in Unicode fallback mode.
    if state.graphics_mode == GraphicsMode::UnicodeTruecolor && area.width >= 64 {
        let pct = pooled_bps / 100;
        let color = bps_color(pooled_bps);
        spans.push(Span::styled(" · ", Style::default().fg(TEXT_MUTED)));
        spans.push(Span::styled(
            format!("pool {} {:>3}%", unicode_bar(pooled_bps, 8), pct),
            Style::default().fg(color),
        ));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(BG_PANEL));

    let header = Paragraph::new(Line::from(spans)).block(block);
    frame.render_widget(header, area);
}

fn draw_main_split(frame: &mut Frame, area: Rect, state: &TuiState) {
    let chunks = if area.width >= 155 {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
            .split(area)
    };

    draw_pool_table(frame, chunks[0], state);
    draw_sessions_table(frame, chunks[1], state);
}

fn draw_pool_table(frame: &mut Frame, area: Rect, state: &TuiState) {
    let is_active = state.active_pane == ActivePane::Pool;
    let border_color = if is_active { ACCENT } else { BORDER_DIM };

    let block = Block::default()
        .title(Span::styled(
            " Account Pool & Quota ",
            Style::default()
                .fg(if is_active { ACCENT } else { TEXT_PRIMARY })
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(BG_PANEL));

    let ranked = rank_accounts(&state.snapshot.accounts, state.snapshot.generated_at_secs);
    if ranked.is_empty() {
        let empty = Paragraph::new(Line::from(Span::styled(
            "No accounts enrolled in pool.",
            Style::default().fg(TEXT_MUTED),
        )))
        .alignment(Alignment::Center)
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let selected = ranked[state.selected_account.min(ranked.len() - 1)];
    let block = block.title_bottom(format!(" Trail · {} ", account_runway(selected)));

    let header_cells = [
        "#",
        "Provider",
        "Account",
        "Readiness",
        "5h Usage",
        "7d Usage",
        "Sess",
        "Reset",
    ]
    .into_iter()
    .map(|h| Cell::from(h).style(Style::default().fg(TEXT_MUTED).add_modifier(Modifier::BOLD)));
    let header = Row::new(header_cells).height(1);

    let rows: Vec<Row> = ranked
        .iter()
        .enumerate()
        .map(|(idx, acc)| build_account_row(idx + 1, acc))
        .collect();

    let widths = [
        Constraint::Length(3),
        Constraint::Length(9),
        Constraint::Min(12),
        Constraint::Length(10),
        Constraint::Length(14),
        Constraint::Length(14),
        Constraint::Length(6),
        Constraint::Length(6),
    ];

    let highlight_style = if is_active {
        Style::default()
            .bg(BG_SELECTED)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(BG_SELECTED)
    };

    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .row_highlight_style(highlight_style);

    let mut table_state = TableState::default();
    table_state.select(Some(state.selected_account.min(ranked.len() - 1)));
    frame.render_stateful_widget(table, area, &mut table_state);
}

/// A wall-clock estimate at the last observation, scoped to a single measured meter.
pub fn account_runway(account: &AccountRecord) -> String {
    let Some(row) = account.facets.get("vapor-trail-runway") else {
        return "runway unknown".into();
    };
    let bucket = match row["bucket"].as_str() {
        Some("primary") => "primary meter",
        Some("weekly") => "weekly meter",
        _ => return "runway unknown".into(),
    };
    if row["reset_first"] == true {
        return format!("{bucket} resets before projected exhaustion");
    }
    match (row["hours"][0].as_f64(), row["hours"][1].as_f64()) {
        (Some(low), Some(high)) => format!("{bucket} · {low:.1}–{high:.1}h at recent pace"),
        _ => "runway unknown".into(),
    }
}

fn build_account_row<'a>(rank: usize, acc: &'a AccountRecord) -> Row<'a> {
    let rank_cell = Cell::from(format!("{rank:>2}")).style(Style::default().fg(TEXT_MUTED));
    let provider_cell = provider_pill_cell(acc.provider);
    let label_cell = Cell::from(acc.label.as_str()).style(Style::default().fg(TEXT_PRIMARY));
    let readiness_cell = readiness_badge_cell(&acc.readiness);

    let five_h_cell = quota_cell(
        acc.usage
            .as_ref()
            .and_then(|u| u.five_hour.as_ref())
            .map(|w| w.used),
    );
    let weekly_cell = quota_cell(
        acc.usage
            .as_ref()
            .and_then(|u| u.weekly.as_ref())
            .map(|w| w.used),
    );

    let sess_str = if acc.active_frontier_sessions > 0 {
        format!("{}({}F)", acc.active_sessions, acc.active_frontier_sessions)
    } else {
        acc.active_sessions.to_string()
    };
    let sess_cell = Cell::from(sess_str).style(Style::default().fg(if acc.active_sessions > 0 {
        ACCENT
    } else {
        TEXT_MUTED
    }));

    let has_reset = acc.usage.as_ref().is_some_and(|u| u.earned_reset_available);
    let reset_cell = if has_reset {
        Cell::from("RESET").style(
            Style::default()
                .fg(BG_SURFACE)
                .bg(WARN)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Cell::from("—").style(Style::default().fg(TEXT_MUTED))
    };

    Row::new([
        rank_cell,
        provider_cell,
        label_cell,
        readiness_cell,
        five_h_cell,
        weekly_cell,
        sess_cell,
        reset_cell,
    ])
}

fn draw_sessions_table(frame: &mut Frame, area: Rect, state: &TuiState) {
    let is_active = state.active_pane == ActivePane::Sessions;
    let border_color = if is_active { ACCENT } else { BORDER_DIM };

    let block = Block::default()
        .title(Span::styled(
            " Active Sessions ",
            Style::default()
                .fg(if is_active { ACCENT } else { TEXT_PRIMARY })
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(BG_PANEL));

    if state.snapshot.leases.is_empty() {
        let empty = Paragraph::new(Line::from(Span::styled(
            "No active sessions.",
            Style::default().fg(TEXT_MUTED),
        )))
        .alignment(Alignment::Center)
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let header = Row::new(
        ["Session", "Host", "Provider", "Account", "Tier", "TTL"]
            .into_iter()
            .map(|h| {
                Cell::from(h).style(Style::default().fg(TEXT_MUTED).add_modifier(Modifier::BOLD))
            }),
    )
    .height(1);

    let now = state.snapshot.generated_at_secs;
    let rows: Vec<Row> = state
        .snapshot
        .leases
        .iter()
        .map(|lease| {
            let ttl_secs = lease.expires_at_secs.saturating_sub(now);
            let ttl_text = format_ttl(ttl_secs);
            let ttl_color = if ttl_secs == 0 {
                LIMITED
            } else if ttl_secs < 60 {
                WARN
            } else {
                READY
            };

            let tier_label = match lease.tier {
                ModelTier::Frontier => "Frontier",
                ModelTier::Standard => "Standard",
                ModelTier::Hydrogen => "Hydrogen",
            };

            Row::new([
                Cell::from(lease.session_id.0.as_str()).style(Style::default().fg(TEXT_PRIMARY)),
                Cell::from(lease.host_id.0.as_str()).style(Style::default().fg(TEXT_MUTED)),
                provider_pill_cell(lease.provider),
                Cell::from(lease.account_id.0.as_str()).style(Style::default().fg(TEXT_PRIMARY)),
                Cell::from(tier_label).style(Style::default().fg(ACCENT)),
                Cell::from(ttl_text).style(Style::default().fg(ttl_color)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(8),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Min(10),
        Constraint::Length(8),
        Constraint::Length(6),
    ];

    let highlight_style = if is_active {
        Style::default()
            .bg(BG_SELECTED)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(BG_SELECTED)
    };

    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .row_highlight_style(highlight_style);

    let mut table_state = TableState::default();
    table_state.select(Some(
        state.selected_session.min(state.snapshot.leases.len() - 1),
    ));
    frame.render_stateful_widget(table, area, &mut table_state);
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    if state.workspace != vapor_app_core::WorkspaceTab::Pool {
        let help = match state.workspace {
            vapor_app_core::WorkspaceTab::Sessions => {
                "/ search · n dispatch · r rename · Enter detail · Esc back"
            }
            vapor_app_core::WorkspaceTab::Forum => "j/k select thread · Enter open · Esc back",
            vapor_app_core::WorkspaceTab::Plugins if state.workspace_page.is_some() => {
                "j/k scroll · Esc pages"
            }
            vapor_app_core::WorkspaceTab::Plugins => "j/k select page · Enter open",
            _ => "1 Sessions · 2 Pool · 3 Forum · 4 Plugins",
        };
        frame.render_widget(
            Paragraph::new(if page_hyperlink(state, frame.area()).is_some() {
                PAGE_LINK_LABEL
            } else {
                state.status_message.as_deref().unwrap_or(help)
            }),
            rows[0],
        );
        for (label, x, key) in [
            ("1 Sessions", 0, '1'),
            ("2 Pool", 13, '2'),
            ("3 Forum", 22, '3'),
            ("4 Plugins", 32, '4'),
        ] {
            let tab = Rect::new(
                rows[1].x.saturating_add(x),
                rows[1].y,
                label.len() as u16,
                1,
            )
            .intersection(rows[1]);
            state.record(tab, crate::pointer::WidgetId::Tab(key));
        }
        frame.render_widget(
            Paragraph::new("1 Sessions   2 Pool   3 Forum   4 Plugins   q Quit")
                .style(Style::default().fg(ACCENT)),
            rows[1],
        );
        return;
    }
    let status_text = state
        .status_message
        .as_deref()
        .unwrap_or("1 Sessions   2 Pool   3 Forum   4 Plugins");
    let status_line = Paragraph::new(Line::from(vec![
        Span::styled(" ● ", Style::default().fg(READY)),
        Span::styled(status_text, Style::default().fg(TEXT_PRIMARY)),
    ]))
    .style(Style::default().bg(BG_SURFACE));
    frame.render_widget(status_line, rows[0]);

    let keys = Paragraph::new(Line::from(vec![
        Span::styled(
            " j/k",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" nav · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            "Tab",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" pane · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            "p",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" probe · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            "r",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" reset · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            "g",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" gfx · ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            "q",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" quit", Style::default().fg(TEXT_MUTED)),
    ]))
    .style(Style::default().bg(BG_SURFACE));
    frame.render_widget(keys, rows[1]);
}

fn provider_pill_cell(provider: ProviderKind) -> Cell<'static> {
    let (label, color) = match provider {
        ProviderKind::Claude => (" CLAUDE ", PILL_CLAUDE),
        ProviderKind::Codex => (" CODEX  ", PILL_CODEX),
        ProviderKind::Antigravity => ("  AGY   ", PILL_AGY),
    };
    Cell::from(label).style(
        Style::default()
            .fg(BG_SURFACE)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

fn readiness_badge_cell(readiness: &AccountReadiness) -> Cell<'static> {
    match readiness {
        AccountReadiness::Ready => {
            Cell::from("READY").style(Style::default().fg(READY).add_modifier(Modifier::BOLD))
        }
        AccountReadiness::Limited { .. } => {
            Cell::from("LIMITED").style(Style::default().fg(LIMITED).add_modifier(Modifier::BOLD))
        }
        AccountReadiness::Held { .. } => {
            Cell::from("HELD").style(Style::default().fg(WARN).add_modifier(Modifier::BOLD))
        }
        AccountReadiness::SignedOut => {
            Cell::from("SIGNED OUT").style(Style::default().fg(TEXT_MUTED))
        }
    }
}

fn quota_cell(used: Option<BasisPoints>) -> Cell<'static> {
    let Some(bps) = used else {
        return Cell::from("  n/a").style(Style::default().fg(TEXT_MUTED));
    };
    let val = bps.0.min(10_000);
    let pct = val / 100;
    let bar = unicode_bar(val, 8);
    Cell::from(format!("{bar} {pct:>3}%")).style(Style::default().fg(bps_color(val)))
}

fn unicode_bar(used_bps: u16, width: usize) -> String {
    let clamped = usize::from(used_bps.min(10_000));
    let filled = (clamped * width + 5_000) / 10_000;
    let filled = filled.min(width);
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in filled..width {
        s.push('░');
    }
    s
}

fn bps_color(used_bps: u16) -> Color {
    let [r, g, b] = usage_gradient_rgb(used_bps);
    Color::Rgb(r, g, b)
}

fn compute_pooled_usage_bps(accounts: &[AccountRecord]) -> u16 {
    let mut sum: u32 = 0;
    let mut count: u32 = 0;
    for acc in accounts {
        if let Some(window) = acc
            .usage
            .as_ref()
            .and_then(|u| u.five_hour.as_ref().or(u.weekly.as_ref()))
        {
            sum += u32::from(window.used.0.min(10_000));
            count += 1;
        }
    }
    sum.checked_div(count).unwrap_or(0) as u16
}

fn format_ttl(secs: u64) -> String {
    if secs == 0 {
        "exp".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod native_page_links {
    use super::*;
    use vapor_proto::{PoolSnapshot, ViewNode, WorkspacePage};

    #[test]
    fn only_confirmed_page_owns_the_terminal_link() {
        let mut state = TuiState::new(
            PoolSnapshot::default(),
            GraphicsMode::UnicodeTruecolor,
            "Rex",
            "Relay",
        );
        let page = WorkspacePage {
            id: "chart".into(),
            title: "Chart".into(),
            plugin_id: "example/data".into(),
        };
        let node = ViewNode::IsolatedWebSurface {
            plugin_id: "untrusted/label".into(),
            title: "View chart".into(),
            html: "<a href='https://untrusted.invalid'>x</a>".into(),
            height_pt: 64,
        };
        let area = Rect::new(0, 0, 64, 20);
        state.workspace = vapor_app_core::WorkspaceTab::Plugins;
        state.workspace_page = Some((page, node));
        state.terminal_links = true;
        assert!(page_hyperlink(&state, area).is_none());
        let url = "vapor://workspace/page?id=chart&plugin_id=example%2Fdata&host_id=host-1";
        state.page_link = Some(url.into());
        assert_eq!(page_hyperlink(&state, area), Some((0, 18, url)));
        state.status_message = Some("Disconnected".into());
        assert!(page_hyperlink(&state, area).is_none());
        state.status_message = None;
        state.terminal_links = false;
        assert!(page_hyperlink(&state, area).is_none());
    }
}
