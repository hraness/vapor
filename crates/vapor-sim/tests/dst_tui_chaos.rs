//! Deterministic Simulation Testing (DST) TUI Chaos suite for `vapor-sim` + `vapor-tui`.
//!
//! Drives live `SimWorld` multi-host rotations under `FaultConfig::aggressive()` while
//! fuzzing `vapor_tui::TuiState` with deterministic seeded keystrokes, terminal resizes
//! (including tiny `(8, 4)` frames), and both Unicode and Kitty Graphics rendering modes.

use std::time::Instant;

use crossterm::event::KeyCode;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, layout::Rect};
use vapor_proto::AccountReadiness;
use vapor_sim::{FaultConfig, SimWorld};
use vapor_tui::{
    ActivePane, GraphicsMode, TuiAction, TuiState,
    ui::{draw_frame, render_kitty_overlay},
};

const NAV_AND_ACTION_KEYS: [KeyCode; 5] = [
    KeyCode::Char('j'),
    KeyCode::Char('k'),
    KeyCode::Tab,
    KeyCode::Char('p'),
    KeyCode::Char('r'),
];

const TERMINAL_DIMS: [(u16, u16); 13] = [
    (8, 4),
    (20, 8),
    (47, 10),
    (48, 11),
    (63, 14),
    (72, 11),
    (80, 24),
    (96, 28),
    (110, 32),
    (128, 38),
    (154, 42),
    (155, 42),
    (160, 48),
];

struct SeedChaosStats {
    swaps_committed: u64,
    lease_expirations: u64,
    saw_limited_account: bool,
    saw_ready_account: bool,
    saw_earned_reset: bool,
    saw_open_reset_action: bool,
    saw_probe_action: bool,
    saw_kitty_overlay: bool,
    saw_unicode_mode: bool,
    saw_tiny_frame: bool,
    saw_horizontal_split: bool,
    saw_vertical_split: bool,
    saw_sessions_pane: bool,
    captured_frames: Vec<(Buffer, Option<String>)>,
}

fn header_row_text(buf: &Buffer) -> String {
    let area = buf.area;
    if area.height < 2 {
        return String::new();
    }
    let y = area.top() + 1;
    let mut out = String::with_capacity(usize::from(area.width));
    for x in area.left()..area.right() {
        out.push_str(buf[(x, y)].symbol());
    }
    out
}

fn assert_selection_bounds(state: &TuiState, seed: u64, tick: usize, ctx: &str) {
    let acc_len = state.snapshot.accounts.len();
    if acc_len == 0 {
        assert_eq!(
            state.selected_account, 0,
            "seed={seed} tick={tick} ({ctx}): selected_account must be 0 when accounts empty"
        );
    } else {
        assert!(
            state.selected_account < acc_len,
            "seed={seed} tick={tick} ({ctx}): selected_account {} >= accounts.len() {acc_len}",
            state.selected_account
        );
    }

    let sess_len = state.snapshot.leases.len();
    if sess_len == 0 {
        assert_eq!(
            state.selected_session, 0,
            "seed={seed} tick={tick} ({ctx}): selected_session must be 0 when leases empty"
        );
    } else {
        assert!(
            state.selected_session < sess_len,
            "seed={seed} tick={tick} ({ctx}): selected_session {} >= leases.len() {sess_len}",
            state.selected_session
        );
    }
}

fn run_tui_chaos_seed(seed: u64, ticks: usize, capture_frames: bool) -> SeedChaosStats {
    let mut world = SimWorld::new(seed, FaultConfig::aggressive());
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x5455_495F_4348_414F);

    let mut state = TuiState::new(
        world.snapshot(),
        GraphicsMode::UnicodeTruecolor,
        "rex: 3 hosts",
        "sim",
    );
    assert_selection_bounds(&state, seed, 0, "init");

    let mut stats = SeedChaosStats {
        swaps_committed: 0,
        lease_expirations: 0,
        saw_limited_account: false,
        saw_ready_account: false,
        saw_earned_reset: false,
        saw_open_reset_action: false,
        saw_probe_action: false,
        saw_kitty_overlay: false,
        saw_unicode_mode: false,
        saw_tiny_frame: false,
        saw_horizontal_split: false,
        saw_vertical_split: false,
        saw_sessions_pane: false,
        captured_frames: if capture_frames {
            Vec::with_capacity(ticks)
        } else {
            Vec::new()
        },
    };

    for tick in 0..ticks {
        world.step_tick();
        world.verify_all_invariants();

        // Capture live PoolSnapshot from SimWorld and deterministically flip earned-reset flags
        // so both RESET badges and the `r` (OpenResetUrl) action are exercised under chaos.
        let mut snap = world.snapshot();
        for acc in &mut snap.accounts {
            if let Some(usage) = acc.usage.as_mut() {
                let earned = rng.random_bool(0.25);
                usage.earned_reset_available = earned;
                if earned && rng.random_bool(0.5) {
                    snap.metadata.insert(
                        format!("reset_url:{}", acc.id.0),
                        format!("https://example.test/reset/{}", acc.id.0),
                    );
                }
            }
        }

        let total_accounts = snap.accounts.len();
        let ready_accounts = snap
            .accounts
            .iter()
            .filter(|a| a.readiness == AccountReadiness::Ready)
            .count();
        let limited_accounts = snap
            .accounts
            .iter()
            .filter(|a| matches!(a.readiness, AccountReadiness::Limited { .. }))
            .count();
        let earned_reset_accounts = snap
            .accounts
            .iter()
            .filter(|a| a.usage.as_ref().is_some_and(|u| u.earned_reset_available))
            .count();
        let active_sessions = snap.leases.len();

        stats.saw_ready_account |= ready_accounts > 0;
        stats.saw_limited_account |= limited_accounts > 0;
        stats.saw_earned_reset |= earned_reset_accounts > 0;

        state.update_snapshot(snap);
        assert_selection_bounds(&state, seed, tick, "after update_snapshot");

        // Inject 1..=2 deterministic seeded keystrokes (`j`, `k`, `Tab`, `g`, `p`, `r`).
        // Toggle `g` back to Unicode on the tick after entering KittyGraphics so every seed
        // exercises real `tiny-skia` PNG Kitty overlays while keeping debug-mode runtime < 0.5s.
        let key_count = rng.random_range(1..=2usize);
        for key_idx in 0..key_count {
            let should_toggle_gfx = key_idx == 0
                && (state.graphics_mode == GraphicsMode::KittyGraphics
                    || tick == (seed.wrapping_mul(7) as usize) % ticks);
            let key = if should_toggle_gfx {
                KeyCode::Char('g')
            } else {
                NAV_AND_ACTION_KEYS[rng.random_range(0..NAV_AND_ACTION_KEYS.len())]
            };
            let action = state.handle_key(key);
            assert!(
                !state.should_quit,
                "seed={seed} tick={tick}: chaos key {key:?} unexpectedly set should_quit"
            );
            assert_selection_bounds(&state, seed, tick, "after handle_key");

            match (key, action) {
                (KeyCode::Char('p'), Some(TuiAction::ProbeNow)) => {
                    stats.saw_probe_action = true;
                }
                (KeyCode::Char('r'), Some(TuiAction::OpenResetUrl(url))) => {
                    assert!(
                        url.starts_with("https://"),
                        "seed={seed} tick={tick}: unexpected reset url {url}"
                    );
                    stats.saw_open_reset_action = true;
                }
                (KeyCode::Char('r'), None) => {}
                (KeyCode::Char('p'), other) => {
                    panic!("seed={seed} tick={tick}: expected ProbeNow for 'p', got {other:?}");
                }
                (_, Some(other)) => {
                    panic!("seed={seed} tick={tick}: unexpected action {other:?} for key {key:?}");
                }
                (_, None) => {}
            }
        }

        if state.active_pane == ActivePane::Sessions {
            stats.saw_sessions_pane = true;
        }
        if state.graphics_mode == GraphicsMode::UnicodeTruecolor {
            stats.saw_unicode_mode = true;
        }

        // Pick deterministic terminal dimensions covering (20, 8)..(160, 48) plus occasional tiny (8, 4),
        // exercising every layout breakpoint (48, 64, 72, 155 cols; 4, 8, 11, 48 rows) while keeping
        // ratatui's cassowary layout cache warm.
        let (w, h) = if rng.random_bool(0.10) {
            stats.saw_tiny_frame = true;
            TERMINAL_DIMS[0]
        } else {
            let (w, h) = TERMINAL_DIMS[rng.random_range(1..TERMINAL_DIMS.len())];
            if w >= 155 {
                stats.saw_horizontal_split = true;
            } else {
                stats.saw_vertical_split = true;
            }
            (w, h)
        };

        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).expect("create TestBackend terminal");
        let mut frame_area = Rect::default();
        terminal
            .draw(|frame| {
                frame_area = frame.area();
                draw_frame(frame, &state);
            })
            .expect("draw_frame must never fail");

        assert_eq!(frame_area, Rect::new(0, 0, w, h));

        let overlay = render_kitty_overlay(&state, frame_area);
        let expect_overlay =
            state.graphics_mode == GraphicsMode::KittyGraphics && w >= 48 && h >= 6;
        if expect_overlay {
            let payload = overlay
                .as_deref()
                .expect("expected Kitty overlay when KittyGraphics active and frame >= 48x6");
            assert!(
                payload.starts_with("\x1b[s") && payload.contains("\x1b_Ga=T,f=100"),
                "seed={seed} tick={tick}: malformed Kitty overlay payload"
            );
            stats.saw_kitty_overlay = true;
        } else {
            assert!(
                overlay.is_none(),
                "seed={seed} tick={tick}: unexpected Kitty overlay for mode={:?} size={w}x{h}",
                state.graphics_mode
            );
        }

        // Verify live account/session counts appear accurately in the header whenever large enough
        // (root layout requires 3 header + 6 body + 2 footer = 11 rows for the header inner line).
        if w >= 72 && h >= 11 {
            let header = header_row_text(terminal.backend().buffer());
            let expected_ready = format!("{ready_accounts}/{total_accounts} ready");
            let expected_sess = format!("{active_sessions} sess");
            assert!(
                header.contains(&expected_ready),
                "seed={seed} tick={tick} ({w}x{h}): rendered header missing '{expected_ready}': '{header}'"
            );
            assert!(
                header.contains(&expected_sess),
                "seed={seed} tick={tick} ({w}x{h}): rendered header missing '{expected_sess}': '{header}'"
            );
        }

        if capture_frames {
            stats
                .captured_frames
                .push((terminal.backend().buffer().clone(), overlay));
        }
    }

    let report = world.report();
    stats.swaps_committed = report.total_swaps_committed;
    stats.lease_expirations = report.total_lease_expirations;
    stats
}

#[test]
fn dst_tui_chaos_10_seeds_aggressive() {
    let start = Instant::now();

    let all_stats: Vec<SeedChaosStats> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..10u64)
            .map(|seed| scope.spawn(move || run_tui_chaos_seed(seed, 80, false)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("chaos worker thread panicked"))
            .collect()
    });

    let mut total_swaps = 0u64;
    let mut total_expirations = 0u64;
    let mut saw_limited = false;
    let mut saw_ready = false;
    let mut saw_earned_reset = false;
    let mut saw_open_reset = false;
    let mut saw_probe = false;
    let mut saw_kitty_overlay = false;
    let mut saw_unicode = false;
    let mut saw_tiny = false;
    let mut saw_horiz = false;
    let mut saw_vert = false;
    let mut saw_sessions_pane = false;

    for stats in all_stats {
        total_swaps += stats.swaps_committed;
        total_expirations += stats.lease_expirations;
        saw_limited |= stats.saw_limited_account;
        saw_ready |= stats.saw_ready_account;
        saw_earned_reset |= stats.saw_earned_reset;
        saw_open_reset |= stats.saw_open_reset_action;
        saw_probe |= stats.saw_probe_action;
        saw_kitty_overlay |= stats.saw_kitty_overlay;
        saw_unicode |= stats.saw_unicode_mode;
        saw_tiny |= stats.saw_tiny_frame;
        saw_horiz |= stats.saw_horizontal_split;
        saw_vert |= stats.saw_vertical_split;
        saw_sessions_pane |= stats.saw_sessions_pane;
    }

    let elapsed = start.elapsed();
    assert!(total_swaps > 0, "expected real multi-host swaps");
    assert!(total_expirations > 0, "expected expiring leases");
    assert!(saw_limited, "expected accounts flipping to Limited");
    assert!(saw_ready, "expected Ready accounts");
    assert!(saw_earned_reset, "expected earned-reset accounts");
    assert!(saw_open_reset, "expected OpenResetUrl actions");
    assert!(saw_probe, "expected ProbeNow actions");
    assert!(saw_kitty_overlay, "expected Kitty overlay renders");
    assert!(saw_unicode, "expected UnicodeTruecolor renders");
    assert!(saw_tiny, "expected tiny (8, 4) renders");
    assert!(saw_horiz, "expected horizontal split (>= 155 cols) renders");
    assert!(saw_vert, "expected vertical split (< 155 cols) renders");
    assert!(saw_sessions_pane, "expected Sessions pane focus");

    let max_secs = if cfg!(debug_assertions) { 5.0 } else { 2.0 };
    assert!(
        elapsed.as_secs_f64() < max_secs,
        "10 seeds x 80 ticks TUI chaos took {:.3}s (must be < {max_secs:.1}s)",
        elapsed.as_secs_f64()
    );
}

#[test]
fn dst_tui_chaos_determinism_identical_buffers() {
    let seed = 0x5641_504F_5254_5549u64;
    let run_a = run_tui_chaos_seed(seed, 80, true);
    let run_b = run_tui_chaos_seed(seed, 80, true);

    assert_eq!(run_a.captured_frames.len(), 80);
    assert_eq!(run_a.captured_frames.len(), run_b.captured_frames.len());
    assert_eq!(run_a.swaps_committed, run_b.swaps_committed);
    assert_eq!(run_a.lease_expirations, run_b.lease_expirations);

    for (tick, ((buf_a, overlay_a), (buf_b, overlay_b))) in run_a
        .captured_frames
        .iter()
        .zip(run_b.captured_frames.iter())
        .enumerate()
    {
        assert_eq!(
            buf_a, buf_b,
            "rendered terminal buffer diverged on tick {tick} for seed {seed:#x}"
        );
        assert_eq!(
            overlay_a, overlay_b,
            "Kitty overlay payload diverged on tick {tick} for seed {seed:#x}"
        );
    }
}
