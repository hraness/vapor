use std::collections::BTreeMap;

use base64::Engine;
use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, BasisPoints, HostId, Lease, LeaseToken, ModelTier,
    PoolSnapshot, ProviderKind, QuotaWindow, SessionId, UsageSnapshot,
};
use vapor_tui::{
    ActivePane, GraphicsMode, TuiAction, TuiState,
    graphics::{
        SYNC_BEGIN, SYNC_END, detect_graphics_mode_from, encode_kitty_delete_all, encode_kitty_png,
        encode_osc8_link, render_capacity_gauge_pixmap, render_pool_sparkline_pixmap,
    },
    ui::{draw_frame, render_kitty_overlay},
};

const NOW: u64 = 1_700_000_000;
const FIVE_H_SECS: u64 = 18_000;
const WEEK_SECS: u64 = 604_800;

fn sample_snapshot() -> PoolSnapshot {
    let claude_ready = AccountRecord {
        facets: Default::default(),
        id: AccountId("claude-alpha".into()),
        label: "claude-alpha".into(),
        provider: ProviderKind::Claude,
        host_id: None,
        pinned_host: None,
        config_dir: None,
        readiness: AccountReadiness::Ready,
        usage: Some(UsageSnapshot {
            observed_at_secs: NOW,
            five_hour: Some(QuotaWindow {
                used: BasisPoints::from_percent(25),
                resets_at_secs: Some(NOW + 9_000),
                window_secs: FIVE_H_SECS,
            }),
            weekly: Some(QuotaWindow {
                used: BasisPoints::from_percent(30),
                resets_at_secs: Some(NOW + WEEK_SECS / 2),
                window_secs: WEEK_SECS,
            }),
            groups: vec![],
            earned_reset_available: false,
        }),
        active_sessions: 1,
        active_frontier_sessions: 1,
        supports_images: true,
    };

    let codex_limited = AccountRecord {
        facets: Default::default(),
        id: AccountId("codex-beta".into()),
        label: "codex-beta".into(),
        provider: ProviderKind::Codex,
        host_id: None,
        pinned_host: None,
        config_dir: None,
        readiness: AccountReadiness::Limited {
            resets_at_secs: Some(NOW + 1_800),
            reason: "5h quota reached".into(),
        },
        usage: Some(UsageSnapshot {
            observed_at_secs: NOW,
            five_hour: Some(QuotaWindow {
                used: BasisPoints::from_percent(95),
                resets_at_secs: Some(NOW + 1_800),
                window_secs: FIVE_H_SECS,
            }),
            weekly: Some(QuotaWindow {
                used: BasisPoints::from_percent(60),
                resets_at_secs: Some(NOW + WEEK_SECS / 2),
                window_secs: WEEK_SECS,
            }),
            groups: vec![],
            earned_reset_available: true,
        }),
        active_sessions: 0,
        active_frontier_sessions: 0,
        supports_images: true,
    };

    let lease = Lease {
        token: LeaseToken(7),
        session_id: SessionId("sess-01".into()),
        host_id: HostId("hra2".into()),
        account_id: AccountId("claude-alpha".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Frontier,
        acquired_at_secs: NOW - 120,
        expires_at_secs: NOW + 305,
    };

    let mut metadata = BTreeMap::new();
    metadata.insert(
        "reset_url:codex-beta".to_string(),
        "https://chatgpt.com/codex/reset-claim".to_string(),
    );

    PoolSnapshot {
        generated_at_secs: NOW,
        accounts: vec![codex_limited, claude_ready],
        leases: vec![lease],
        metadata,
    }
}

fn buffer_to_string(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let area = buf.area;
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn headless_render_with_accounts_and_sessions() {
    let backend = TestBackend::new(130, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let state = TuiState::new(
        sample_snapshot(),
        GraphicsMode::KittyGraphics,
        "rex: 2 hosts",
        "vapord",
    );

    terminal
        .draw(|frame| draw_frame(frame, &state))
        .expect("draw frame");

    let rendered = buffer_to_string(&terminal);
    assert!(rendered.contains("VAPOR"), "header should show VAPOR title");
    assert!(rendered.contains("rex: 2 hosts"));
    assert!(rendered.contains("vapord"));
    assert!(rendered.contains("KITTY-GFX"));
    assert!(rendered.contains("1/2 ready"));
    assert!(rendered.contains("1 sess"));
    assert!(rendered.contains("claude-alpha"));
    assert!(rendered.contains("codex-beta"));
    assert!(rendered.contains("READY"));
    assert!(rendered.contains("LIMITED"));
    assert!(rendered.contains("RESET"));
    assert!(rendered.contains("sess-01"));
    assert!(rendered.contains("hra2"));
    assert!(rendered.contains("Frontier"));
    assert!(rendered.contains("5m05s"));
    assert!(rendered.contains("j/k nav"));

    // claude-alpha must rank above codex-beta (codex-beta has 95% 5h usage -> demoted).
    let pos_claude = rendered.find("claude-alpha").expect("claude-alpha present");
    let pos_codex = rendered.find("codex-beta").expect("codex-beta present");
    assert!(
        pos_claude < pos_codex,
        "ranked pool table should list claude-alpha before demoted codex-beta"
    );
}

#[test]
fn headless_render_empty_pool_and_unicode_mode() {
    let backend = TestBackend::new(90, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let state = TuiState::new(
        PoolSnapshot::default(),
        GraphicsMode::UnicodeTruecolor,
        "rex: offline",
        "local",
    );

    terminal
        .draw(|frame| draw_frame(frame, &state))
        .expect("draw frame");

    let rendered = buffer_to_string(&terminal);
    assert!(rendered.contains("UNICODE"));
    assert!(rendered.contains("0/0 ready"));
    assert!(rendered.contains("No accounts enrolled in pool."));
    assert!(rendered.contains("No active sessions."));
}

#[test]
fn key_navigation_pane_switching_and_actions() {
    let mut state = TuiState::new(
        sample_snapshot(),
        GraphicsMode::KittyGraphics,
        "rex: mesh",
        "vapord",
    );

    assert_eq!(state.active_pane, ActivePane::Pool);
    assert_eq!(state.selected_account, 0);

    // Move down to demoted codex-beta (index 1 in ranked order).
    assert_eq!(state.handle_key(KeyCode::Char('j')), None);
    assert_eq!(state.selected_account, 1);

    // Press 'r' on codex-beta (which has earned_reset_available = true).
    assert_eq!(
        state.handle_key(KeyCode::Char('r')),
        Some(TuiAction::OpenResetUrl(
            "https://chatgpt.com/codex/reset-claim".to_string()
        ))
    );

    // Move up back to claude-alpha (no earned reset).
    assert_eq!(state.handle_key(KeyCode::Char('k')), None);
    assert_eq!(state.selected_account, 0);
    assert_eq!(state.handle_key(KeyCode::Char('r')), None);

    // Switch pane with Tab.
    assert_eq!(state.handle_key(KeyCode::Tab), None);
    assert_eq!(state.active_pane, ActivePane::Sessions);
    assert_eq!(state.handle_key(KeyCode::Tab), None);
    assert_eq!(state.active_pane, ActivePane::Pool);

    // Probe action.
    assert_eq!(
        state.handle_key(KeyCode::Char('p')),
        Some(TuiAction::ProbeNow)
    );

    // Toggle graphics mode.
    assert_eq!(state.handle_key(KeyCode::Char('g')), None);
    assert_eq!(state.graphics_mode, GraphicsMode::UnicodeTruecolor);
    assert_eq!(state.handle_key(KeyCode::Char('g')), None);
    assert_eq!(state.graphics_mode, GraphicsMode::KittyGraphics);

    // Quit with 'q'.
    assert!(!state.should_quit);
    assert_eq!(state.handle_key(KeyCode::Char('q')), None);
    assert!(state.should_quit);
}

#[test]
fn graphics_mode_detection_respects_overrides_and_env() {
    let empty_env = |_: &str| None;
    assert_eq!(
        detect_graphics_mode_from(Some(true), empty_env),
        GraphicsMode::KittyGraphics
    );
    assert_eq!(
        detect_graphics_mode_from(Some(false), |_| Some("1".to_string())),
        GraphicsMode::UnicodeTruecolor
    );
    assert_eq!(
        detect_graphics_mode_from(None, empty_env),
        GraphicsMode::UnicodeTruecolor
    );

    for var in ["REX_SESSION", "REX_SERVER", "REX_BLOCK", "KITTY_WINDOW_ID"] {
        assert_eq!(
            detect_graphics_mode_from(None, |k| (k == var).then(|| "active".to_string())),
            GraphicsMode::KittyGraphics,
            "expected KittyGraphics when {var} is set"
        );
    }

    for term in ["ghostty", "WezTerm"] {
        assert_eq!(
            detect_graphics_mode_from(None, |k| {
                (k == "TERM_PROGRAM").then(|| term.to_string())
            }),
            GraphicsMode::KittyGraphics,
            "expected KittyGraphics for TERM_PROGRAM={term}"
        );
    }
}

#[test]
fn tiny_skia_pixmaps_and_kitty_chunking() {
    assert!(render_capacity_gauge_pixmap(0, 20, 5_000, [122, 162, 247]).is_none());
    assert!(render_pool_sparkline_pixmap(100, 0, &[1_000, 5_000]).is_none());

    // Large enough pixmap to guarantee multi-chunk (>4096 base64 bytes) Kitty PNG output.
    let gauge = render_capacity_gauge_pixmap(640, 64, 7_500, [122, 162, 247])
        .expect("gauge pixmap should render");
    assert!(gauge.data().iter().any(|&b| b != 0));

    let spark = render_pool_sparkline_pixmap(320, 64, &[1_500, 4_200, 7_800, 9_600])
        .expect("sparkline pixmap should render");
    assert!(spark.data().iter().any(|&b| b != 0));

    let seq = encode_kitty_png(42, &gauge, 20, 2).expect("encode kitty png");
    let chunks: Vec<&str> = seq.split("\x1b\\").filter(|s| !s.is_empty()).collect();
    assert!(!chunks.is_empty());

    // Verify first chunk header and base64 payload lengths.
    assert!(
        chunks[0].starts_with("\x1b_Ga=T,f=100,i=42,c=20,r=2,q=2,m="),
        "first chunk header mismatch: {}",
        &chunks[0][..chunks[0].len().min(60)]
    );

    let mut reassembled_b64 = String::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let (header, payload) = chunk
            .split_once(';')
            .expect("chunk must have ';' separator");
        assert!(payload.len() <= 4096, "chunk payload exceeded 4096 bytes");
        let is_last = idx + 1 == chunks.len();
        if is_last {
            assert!(header.ends_with("m=0"), "last chunk must end with m=0");
        } else {
            assert!(header.ends_with("m=1"), "non-last chunk must end with m=1");
        }
        reassembled_b64.push_str(payload);
    }

    // Reassembled base64 must decode to a valid PNG signature.
    let decoded_png = base64::engine::general_purpose::STANDARD
        .decode(&reassembled_b64)
        .expect("valid base64");
    assert_eq!(&decoded_png[..8], b"\x89PNG\r\n\x1a\n");

    // Verify multi-chunk case explicitly with a noisy/rich sparkline or larger image if gauge compressed small.
    let big_spark = render_pool_sparkline_pixmap(
        900,
        140,
        &(0..40)
            .map(|i| ((i * 733) % 10_000) as u16)
            .collect::<Vec<_>>(),
    )
    .expect("large sparkline");
    let big_seq = encode_kitty_png(99, &big_spark, 40, 4).expect("encode large kitty png");
    let big_chunks: Vec<&str> = big_seq.split("\x1b\\").filter(|s| !s.is_empty()).collect();
    assert!(
        big_chunks.len() > 1,
        "expected multi-chunk Kitty Graphics output, got {} chunk(s)",
        big_chunks.len()
    );
    assert!(big_chunks[0].contains("m=1;"));
    assert!(big_chunks.last().unwrap().contains("m=0;"));

    assert_eq!(encode_kitty_delete_all(), "\x1b_Ga=d,d=A,q=2\x1b\\");
}

#[test]
fn dec_2026_osc8_and_kitty_overlay() {
    assert_eq!(SYNC_BEGIN, "\x1b[?2026h");
    assert_eq!(SYNC_END, "\x1b[?2026l");
    assert_eq!(
        encode_osc8_link("https://claude.ai/settings/usage", "Usage"),
        "\x1b]8;;https://claude.ai/settings/usage\x1b\\Usage\x1b]8;;\x1b\\"
    );

    let mut state = TuiState::new(
        sample_snapshot(),
        GraphicsMode::KittyGraphics,
        "rex: mesh",
        "vapord",
    );
    let area = Rect::new(0, 0, 120, 30);
    let overlay = render_kitty_overlay(&state, area).expect("overlay emitted in KittyGraphics");
    assert!(overlay.starts_with("\x1b[s\x1b["));
    assert!(overlay.contains("\x1b_Ga=T,f=100,i=1,c=20,r=1,q=2,m="));
    assert!(overlay.ends_with("\x1b[u"));

    state.graphics_mode = GraphicsMode::UnicodeTruecolor;
    assert!(render_kitty_overlay(&state, area).is_none());
}

#[test]
fn trail_runway_tracks_selected_account_meter_evidence() {
    let mut snapshot = sample_snapshot();
    let account = &mut snapshot.accounts[0];
    assert_eq!(vapor_tui::ui::account_runway(account), "runway unknown");
    account.facets.insert(
        "vapor-trail-runway".into(),
        serde_json::json!({"bucket":"weekly","hours":[1.5,3.7],"reset_first":false}),
    );
    assert_eq!(
        vapor_tui::ui::account_runway(account),
        "weekly meter · 1.5–3.7h at recent pace"
    );
    account.facets.get_mut("vapor-trail-runway").unwrap()["reset_first"] = true.into();
    assert_eq!(
        vapor_tui::ui::account_runway(account),
        "weekly meter resets before projected exhaustion"
    );
}
