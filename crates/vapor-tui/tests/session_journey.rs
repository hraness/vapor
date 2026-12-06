//! Replays keypresses against the production reducer and Ratatui renderer.
use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend, style::Color};
use vapor_proto::{PoolSnapshot, TaskRecord};
use vapor_tui::{GraphicsMode, TuiAction, TuiState, ui};

fn task(id: &str, title: &str, state: &str) -> TaskRecord {
    serde_json::from_value(serde_json::json!({
        "id": id, "title": title, "state": state, "provider":"codex", "project":"Terminal",
        "prompt":"Check the session browser on two screens.", "cwd":"/demo/terminal",
        "rex_session":"demo", "headline":"Read the search results", "created_at_secs":12, "updated_at_secs":20
    })).unwrap()
}

fn checkpoint(state: &TuiState, cols: u16, name: &str) -> String {
    use std::fmt::Write;
    let mut terminal = Terminal::new(TestBackend::new(cols, 22)).unwrap();
    terminal.draw(|f| ui::draw_frame(f, state)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="396"><rect width="100%" height="100%" fill="#101010"/><g font-family="monospace" font-size="14">"##,
        cols * 9
    );
    let rgb = |c: Color, default: &str| match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::DarkGray => "#606060".into(),
        _ => default.to_owned(),
    };
    for y in 0..22 {
        for x in 0..cols {
            let cell = &buffer[(x, y)];
            text.push_str(cell.symbol());
            let glyph = cell
                .symbol()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let _ = write!(
                svg,
                r#"<rect x="{}" y="{}" width="9" height="18" fill="{}"/><text x="{}" y="{}" fill="{}">{glyph}</text>"#,
                x * 9,
                y * 18,
                rgb(cell.bg, "#101010"),
                x * 9,
                y * 18 + 14,
                rgb(cell.fg, "#f2f2f0")
            );
        }
        text.push('\n');
    }
    if let Some(dir) = std::env::var_os("RA_WALK_DIR") {
        svg.push_str("</g></svg>");
        std::fs::write(std::path::Path::new(&dir).join(name), svg).unwrap();
    }
    text
}

#[test]
fn find_session_then_recover_from_empty_search() {
    let mut state = TuiState::new(
        PoolSnapshot::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.update_tasks(vec![
        task("a", "Review sidebar", "working"),
        task("b", "Search receipts", "waiting"),
    ]);
    state.handle_key(KeyCode::Char('1'));
    let regular = checkpoint(&state, 110, "regular.svg");
    assert!(regular.contains("Session detail"));
    assert!(regular.find("Needs you") < regular.find("Working"));
    state.handle_key(KeyCode::Char('/'));
    for c in "terminal receipts".chars() {
        state.handle_key(KeyCode::Char(c));
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.selected_task().unwrap().id, "b");
    state.handle_key(KeyCode::Enter);
    assert!(checkpoint(&state, 54, "compact.svg").contains("Read the search results"));
    state.handle_key(KeyCode::Esc);
    state.handle_key(KeyCode::Char('/'));
    state.handle_key(KeyCode::Char('z'));
    state.handle_key(KeyCode::Enter);
    assert!(checkpoint(&state, 54, "empty.svg").contains("No matching sessions"));
    state.handle_key(KeyCode::Esc);
    assert!(checkpoint(&state, 54, "recovered.svg").contains("Review sidebar"));
    state.handle_key(KeyCode::Char('n'));
    for c in "Build".chars() {
        state.handle_key(KeyCode::Char(c));
    }
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(TuiAction::Dispatch("Build".into()))
    );
    // A failed dispatch retains the editable prompt and never retries on a refresh.
    assert_eq!(state.draft, "Build");
    state.handle_key(KeyCode::Esc);
    state.handle_key(KeyCode::Char('r'));
    let target = state.selected_task().unwrap().id.clone();
    state.update_tasks(vec![task("x", "New session", "waiting")]);
    assert!(
        matches!(state.handle_key(KeyCode::Enter),Some(TuiAction::Rename{id,..}) if id == target)
    );
}

#[test]
fn rename_stays_pinned_to_the_host_selected_before_another_snapshot() {
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::UnicodeTruecolor,
        "rex",
        "relay",
    );
    let mut first = task("shared", "From studio", "working");
    first.host_id = Some(vapor_proto::HostId("studio".into()));
    let mut second = first.clone();
    second.host_id = Some(vapor_proto::HostId("laptop".into()));
    state.update_tasks(vec![first.clone()]);
    state.handle_key(KeyCode::Char('1'));
    state.handle_key(KeyCode::Char('r'));
    state.update_tasks(vec![second.clone(), first.clone()]);
    assert!(
        matches!(state.handle_key(KeyCode::Enter), Some(TuiAction::Rename { host: Some(host), id, .. }) if id == "shared" && host == "studio")
    );
    state.handle_key(KeyCode::Esc);
    state.handle_key(KeyCode::Char('r'));
    assert!(
        state
            .status_message
            .as_deref()
            .is_some_and(|s| s.contains("Multiple hosts"))
    );
}

#[test]
fn dictate_then_review() {
    use vapor_tui::SpeechEvent;
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.handle_key(KeyCode::Char('1'));
    state.handle_key(KeyCode::Char('n'));
    for c in "Please check".chars() {
        state.handle_key(KeyCode::Char(c));
    }
    let before = state.draft.clone();
    assert!(!SpeechEvent::Recording(String::new()).apply(&mut state, &before));
    assert!(!SpeechEvent::Preview("the buil".into()).apply(&mut state, &before));
    assert!(checkpoint(&state, 72, "voice-preview.svg").contains("Please check the buil"));
    assert!(SpeechEvent::Final("the build".into()).apply(&mut state, &before));
    assert!(checkpoint(&state, 72, "voice-review.svg").contains("Enter to dispatch"));
    let preserved = state.draft.clone();
    assert!(SpeechEvent::Error("Microphone unavailable".into()).apply(&mut state, &preserved));
    let recovery = checkpoint(&state, 72, "voice-recovery.svg");
    assert!(
        recovery.contains("Microphone unavailable") && recovery.contains("Please check the build")
    );
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(TuiAction::Dispatch(preserved))
    );
}

#[test]
fn review_a_scoped_session_lens() {
    use vapor_proto::{UiSlotId as S, ViewNode};
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.update_tasks(vec![task("a", "Review", "working")]);
    state.handle_key(KeyCode::Char('1'));
    let badge = ViewNode::BadgePill {
        label: "Build passed".into(),
        accent_hex: "#ff9900".into(),
    };
    let action = ViewNode::ActionButton {
        id: "session.open".into(),
        label: "Inspect result".into(),
        shortcut: None,
        accent_hex: None,
    };
    state.slots.insert(
        "a".into(),
        [
            (S::SESSION_ROW_BADGES.into(), badge),
            (S::SESSION_ROW_CONTEXT_MENU.into(), action),
        ]
        .into_iter()
        .collect(),
    );
    assert!(checkpoint(&state, 72, "lens-row.svg").contains("Build passed"));
    state.handle_key(KeyCode::Char('.'));
    assert!(checkpoint(&state, 72, "lens-menu.svg").contains("Inspect result"));
    state.handle_key(KeyCode::Enter);
    assert!(checkpoint(&state, 72, "lens-detail.svg").contains("Session detail"));
    state.handle_key(KeyCode::Esc);
    state.slots.clear();
    let fallback = checkpoint(&state, 72, "lens-default.svg");
    assert!(fallback.contains("Review") && !fallback.contains("Build passed"));
}

#[test]
fn approved_transform_requires_a_keypress_and_keeps_the_draft_editable() {
    use vapor_app_core::InputMode;
    use vapor_proto::{UiSlotId, ViewNode};
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.handle_key(KeyCode::Char('n'));
    state.draft = "one\ntwo".into();
    state.handle_key(KeyCode::F(4));
    assert_eq!(state.draft, "one\ntwo");
    let action = ViewNode::ActionButton {
        id: "composer.quote".into(),
        label: "Quote lines".into(),
        shortcut: None,
        accent_hex: None,
    };
    state
        .slots
        .entry(String::new())
        .or_default()
        .insert(UiSlotId::COMPOSER_TEXT_TRANSFORMS.into(), action);
    assert!(checkpoint(&state, 72, "draft-transform.svg").contains("F4 Quote lines"));
    assert!(state.handle_key(KeyCode::F(4)).is_none());
    assert_eq!(state.draft, "> one\n> two");
    assert_eq!(state.editor, InputMode::Composer);
    state.handle_key(KeyCode::Char('!'));
    assert_eq!(state.draft, "> one\n> two!");
    assert!(checkpoint(&state, 72, "draft-edited.svg").contains("> two!"));
    state.slots.clear();
    state.handle_key(KeyCode::F(4));
    assert_eq!(state.draft, "> one\n> two!");
}

#[test]
fn plugin_canvas_raster_is_visible_and_cleared_when_leaving_detail() {
    use vapor_proto::{DrawCmd, UiSlotId, ViewNode};
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::KittyGraphics,
        "Rex",
        "Local",
    );
    state.update_tasks(vec![task("a", "Weather chart", "working")]);
    state.handle_key(KeyCode::Char('1'));
    state.handle_key(KeyCode::Enter);
    state.slots.entry("a".into()).or_default().insert(
        UiSlotId::SESSION_DETAIL_BODY_CARDS.into(),
        ViewNode::Canvas2D {
            width: 120,
            height: 48,
            commands: vec![
                DrawCmd::Clear {
                    color_hex: "#1c1c1c".into(),
                },
                DrawCmd::FillRect {
                    x: 8.0,
                    y: 29.0,
                    w: 20.0,
                    h: 15.0,
                    radius: 1.0,
                    color_hex: "#38bdf8".into(),
                },
                DrawCmd::FillRect {
                    x: 36.0,
                    y: 20.0,
                    w: 20.0,
                    h: 24.0,
                    radius: 1.0,
                    color_hex: "#38bdf8".into(),
                },
                DrawCmd::FillRect {
                    x: 64.0,
                    y: 11.0,
                    w: 20.0,
                    h: 33.0,
                    radius: 1.0,
                    color_hex: "#38bdf8".into(),
                },
                DrawCmd::FillRect {
                    x: 92.0,
                    y: 6.0,
                    w: 20.0,
                    h: 38.0,
                    radius: 1.0,
                    color_hex: "#38bdf8".into(),
                },
            ],
        },
    );
    assert!(checkpoint(&state, 72, "lens-chart.svg").contains('▀'));
    let screen = ratatui::layout::Rect::new(0, 0, 72, 22);
    assert!(
        ui::render_kitty_overlay(&state, screen)
            .unwrap()
            .contains("f=100,i=2")
    );
    state.handle_key(KeyCode::Esc);
    assert!(!checkpoint(&state, 72, "lens-chart-back.svg").contains('▀'));
    assert!(ui::render_kitty_overlay(&state, screen).is_none());
}

#[test]
fn discover_workspace_page_and_recover_after_removal() {
    let mut state = TuiState::new(
        PoolSnapshot::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.workspace_pages = vec![vapor_proto::WorkspacePage {
        id: "review".into(),
        title: "Release notes".into(),
        plugin_id: "example/review".into(),
    }];
    assert!(matches!(
        state.handle_key(KeyCode::Char('4')),
        Some(TuiAction::LoadPlugins)
    ));
    assert!(checkpoint(&state, 64, "pages.svg").contains("Release notes"));
    let Some(TuiAction::OpenWorkspacePage(selected)) = state.handle_key(KeyCode::Enter) else {
        panic!("selectable page");
    };
    state.workspace_page = Some((
        selected,
        serde_json::from_value(serde_json::json!({
            "kind":"key_value_card", "title":"Review", "rows":[["Status","Ready"]]
        }))
        .unwrap(),
    ));
    assert!(checkpoint(&state, 64, "page.svg").contains("Status Ready"));
    let (selected, node) = state.workspace_page.as_mut().unwrap();
    *node = vapor_proto::ViewNode::IsolatedWebSurface {
        plugin_id: selected.plugin_id.clone(),
        title: "Release chart".into(),
        html: "<p>Private HTML fixture</p>".into(),
        height_pt: 96,
    };
    state.terminal_links = true;
    state.page_link =
        Some("vapor://workspace/page?id=review&plugin_id=example%2Freview&host_id=fixture".into());
    let web = checkpoint(&state, 64, "web-page.svg");
    assert!(web.contains("Release chart") && web.contains("Open in Vapor"));
    assert!(!web.contains("Private HTML fixture"));
    state.terminal_links = false;
    let plain = checkpoint(&state, 48, "plain-web-page.svg");
    assert!(plain.contains("Release chart") && !plain.contains("Open in Vapor"));
    assert!(matches!(
        state.handle_key(KeyCode::Esc),
        Some(TuiAction::LoadPlugins)
    ));
    state.workspace_pages.clear();
    assert!(checkpoint(&state, 48, "page-removed.svg").contains("No workspace pages available"));
    assert!(state.handle_key(KeyCode::Enter).is_none());
}

#[test]
fn choose_with_pointer_and_recover_in_a_compact_terminal() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind as M};
    use vapor_app_core::InputMode;
    let mut state = TuiState::new(
        Default::default(),
        GraphicsMode::UnicodeTruecolor,
        "Rex",
        "Local",
    );
    state.update_tasks(vec![
        task("a", "First fixture", "working"),
        task("b", "Second fixture", "waiting"),
    ]);
    state.handle_key(KeyCode::Char('1'));
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let screen = checkpoint(&state, 54, "pointer-list.svg");
    let row = |snapshot: &str, find: &str| {
        snapshot
            .lines()
            .position(|line| line.contains(find))
            .unwrap() as u16
    };
    let first = row(&screen, "First fixture");
    let second = row(&screen, "Second fixture");
    state.handle_key(KeyCode::Up);
    let starting_id = state.selected_task().unwrap().id.clone();
    state.handle_mouse(mouse(M::ScrollDown, 5, second));
    assert_ne!(state.selected_task().unwrap().id, starting_id);
    state.handle_mouse(mouse(M::Down(MouseButton::Left), 5, second));
    assert_eq!(state.selected_task().unwrap().id, "b");
    assert!(state.detail_open);
    let detail = checkpoint(&state, 54, "pointer-detail.svg");
    state.handle_mouse(mouse(
        M::Down(MouseButton::Left),
        3,
        row(&detail, "‹ Sessions"),
    ));
    assert!(!state.detail_open);
    checkpoint(&state, 54, "pointer-back.svg");
    state.handle_mouse(mouse(M::Down(MouseButton::Right), 5, first));
    assert_eq!(state.selected_task().unwrap().id, "a");
    assert_eq!(state.editor, InputMode::ContextMenu);
    let menu = checkpoint(&state, 54, "pointer-menu.svg");
    state.handle_mouse(mouse(
        M::Down(MouseButton::Left),
        5,
        row(&menu, "Rename session"),
    ));
    assert_eq!(state.editor, InputMode::Rename);
    state.handle_key(KeyCode::Esc);
    state.handle_key(KeyCode::Char('n'));
    state.paste_draft("Build\r\nReview \x1bchanges");
    assert_eq!(state.draft, "Build\nReview changes");
    assert!(checkpoint(&state, 54, "pointer-draft.svg").contains("Review changes"));
    state.handle_key(KeyCode::Esc);
    state.workspace_pages = vec![vapor_proto::WorkspacePage {
        id: "notes".into(),
        title: "Release notes".into(),
        plugin_id: "example/notes".into(),
    }];
    checkpoint(&state, 54, "pointer-session-return.svg");
    assert_eq!(
        state.handle_mouse(mouse(M::Down(MouseButton::Left), 35, 21)),
        Some(TuiAction::LoadPlugins)
    );
    let pages = checkpoint(&state, 54, "pointer-pages.svg");
    let action = state.handle_mouse(mouse(
        M::Down(MouseButton::Left),
        5,
        row(&pages, "Release notes"),
    ));
    let Some(TuiAction::OpenWorkspacePage(page)) = action else {
        panic!("expected page")
    };
    state.workspace_page = Some((
        page,
        vapor_proto::ViewNode::StatusBanner {
            message: (1..50).map(|n| format!("Line {n}\n")).collect(),
            tone: "info".into(),
        },
    ));
    let page = checkpoint(&state, 54, "pointer-open.svg");
    state.handle_mouse(mouse(M::ScrollDown, 5, 7));
    assert_eq!(state.page_scroll.get(), 1);
    assert_eq!(
        state.handle_mouse(mouse(M::Down(MouseButton::Left), 3, row(&page, "‹ Pages"))),
        Some(TuiAction::LoadPlugins)
    );
    assert!(state.workspace_page.is_none());
}
