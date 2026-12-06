use std::collections::BTreeMap;

use base64::Engine;
use crossterm::event::KeyCode;
use proptest::prelude::*;
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, BasisPoints, HostId, Lease, LeaseToken, ModelTier,
    PoolSnapshot, ProviderKind, QuotaWindow, SessionId, UsageSnapshot,
};
use vapor_tui::{
    GraphicsMode, TuiState,
    graphics::{
        encode_kitty_png, encode_osc8_link, render_capacity_gauge_pixmap,
        render_pool_sparkline_pixmap,
    },
    ui::{draw_frame, render_kitty_overlay},
};

const BASE_NOW: u64 = 1_700_000_000;

/// Fast character alphabet mixing ASCII, Unicode, emoji, and raw terminal control chars.
const TRICKY_CHARS: &[char] = &[
    'a', 'Z', '0', '-', '_', '/', ':', '?', ' ', 'é', '中', '🚀', '🔥', '\x1b', '\x07', '\n', '\r',
    '\0', '\x7f', '\u{009c}', '\u{009d}',
];

fn arb_provider() -> impl Strategy<Value = ProviderKind> {
    prop_oneof![
        Just(ProviderKind::Claude),
        Just(ProviderKind::Codex),
        Just(ProviderKind::Antigravity),
    ]
}

fn arb_tier() -> impl Strategy<Value = ModelTier> {
    prop_oneof![
        Just(ModelTier::Frontier),
        Just(ModelTier::Standard),
        Just(ModelTier::Hydrogen),
    ]
}

fn arb_graphics_mode() -> impl Strategy<Value = GraphicsMode> {
    prop_oneof![
        Just(GraphicsMode::KittyGraphics),
        Just(GraphicsMode::UnicodeTruecolor),
    ]
}

/// Fast palette of tricky labels/IDs mixing ASCII, Unicode, emoji, and raw control chars.
const TRICKY_LABELS: &[&str] = &[
    "",
    "a",
    "claude-alpha",
    "codex-beta-very-long-account-label-0123456789",
    "🚀🔥✨",
    "日本語アカウント",
    "café-é",
    "esc\x1b[31mred\x1b[0m",
    "bel\x07alert",
    "line1\nline2\r\n",
    "nul\0byte",
    "mix\x1b\x07\n\r\0\x7f\u{009c}\u{009d}🚀中",
];

fn arb_label() -> impl Strategy<Value = String> {
    prop::sample::select(TRICKY_LABELS).prop_map(str::to_string)
}

/// Fast strategy generating arbitrary strings with ASCII, Unicode, emoji, and control chars.
fn arb_tricky_string(max_len: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(0usize..TRICKY_CHARS.len(), 0..=max_len)
        .prop_map(|idxs| idxs.into_iter().map(|i| TRICKY_CHARS[i]).collect())
}

fn arb_readiness() -> impl Strategy<Value = AccountReadiness> {
    prop_oneof![
        Just(AccountReadiness::Ready),
        prop::option::of(BASE_NOW..BASE_NOW + 86_400).prop_map(|resets_at_secs| {
            AccountReadiness::Limited {
                resets_at_secs,
                reason: "quota".to_string(),
            }
        }),
        Just(AccountReadiness::Held {
            reason: "cooldown".to_string(),
        }),
        Just(AccountReadiness::SignedOut),
    ]
}

fn arb_quota_window(window_secs: u64) -> impl Strategy<Value = QuotaWindow> {
    (
        0u16..=15_000,
        prop::option::of(BASE_NOW.saturating_sub(3_600)..BASE_NOW + window_secs),
    )
        .prop_map(move |(used, resets_at_secs)| QuotaWindow {
            used: BasisPoints(used),
            resets_at_secs,
            window_secs,
        })
}

fn arb_usage() -> impl Strategy<Value = Option<UsageSnapshot>> {
    prop::option::of(
        (
            prop::option::of(arb_quota_window(18_000)),
            prop::option::of(arb_quota_window(604_800)),
            any::<bool>(),
        )
            .prop_map(
                |(five_hour, weekly, earned_reset_available)| UsageSnapshot {
                    observed_at_secs: BASE_NOW,
                    five_hour,
                    weekly,
                    groups: Vec::new(),
                    earned_reset_available,
                },
            ),
    )
}

fn arb_account() -> impl Strategy<Value = AccountRecord> {
    (
        0u16..10_000,
        arb_label(),
        arb_provider(),
        arb_readiness(),
        arb_usage(),
        0u32..=12,
        0u32..=6,
        any::<bool>(),
    )
        .prop_map(
            |(
                id_num,
                label,
                provider,
                readiness,
                usage,
                active_sessions,
                active_frontier_sessions,
                supports_images,
            )| AccountRecord {
                facets: Default::default(),
                id: AccountId(format!("acc-{id_num}")),
                label,
                provider,
                host_id: None,
                pinned_host: None,
                config_dir: None,
                readiness,
                usage,
                active_sessions,
                active_frontier_sessions: active_frontier_sessions.min(active_sessions),
                supports_images,
            },
        )
}

fn arb_lease() -> impl Strategy<Value = Lease> {
    (
        any::<u64>(),
        arb_label(),
        arb_label(),
        arb_label(),
        arb_provider(),
        arb_tier(),
        0u64..=7_200,
        0u64..=7_200,
    )
        .prop_map(
            |(token, session_id, host_id, account_id, provider, tier, age, ttl)| Lease {
                token: LeaseToken(token),
                session_id: SessionId(session_id),
                host_id: HostId(host_id),
                account_id: AccountId(account_id),
                provider,
                tier,
                acquired_at_secs: BASE_NOW.saturating_sub(age),
                expires_at_secs: BASE_NOW.saturating_add(ttl).saturating_sub(1_800),
            },
        )
}

fn arb_snapshot(max_accounts: usize, max_leases: usize) -> impl Strategy<Value = PoolSnapshot> {
    (
        prop::collection::vec(arb_account(), 0..=max_accounts),
        prop::collection::vec(arb_lease(), 0..=max_leases),
    )
        .prop_map(|(accounts, leases)| PoolSnapshot {
            generated_at_secs: BASE_NOW,
            accounts,
            leases,
            metadata: BTreeMap::new(),
        })
}

fn arb_terminal_size() -> impl Strategy<Value = (u16, u16)> {
    prop_oneof![
        1 => Just((0, 0)),
        1 => Just((1, 1)),
        1 => Just((5, 2)),
        1 => Just((40, 10)),
        8 => (0u16..=240, 0u16..=80),
    ]
}

fn build_sized_snapshot(num_accounts: usize, num_leases: usize, reset_mask: u32) -> PoolSnapshot {
    let providers = [
        ProviderKind::Claude,
        ProviderKind::Codex,
        ProviderKind::Antigravity,
    ];
    let tiers = [
        ModelTier::Frontier,
        ModelTier::Standard,
        ModelTier::Hydrogen,
    ];

    let accounts = (0..num_accounts)
        .map(|i| AccountRecord {
            facets: Default::default(),
            id: AccountId(format!("acc-{i}")),
            label: format!("account-{i}"),
            provider: providers[i % providers.len()],
            host_id: None,
            pinned_host: None,
            config_dir: None,
            readiness: AccountReadiness::Ready,
            usage: Some(UsageSnapshot {
                observed_at_secs: BASE_NOW,
                five_hour: Some(QuotaWindow {
                    used: BasisPoints(((i as u16) * 500) % 10_000),
                    resets_at_secs: Some(BASE_NOW + 3_600),
                    window_secs: 18_000,
                }),
                weekly: None,
                groups: Vec::new(),
                earned_reset_available: ((reset_mask >> (i % 32)) & 1) == 1,
            }),
            active_sessions: (i % 3) as u32,
            active_frontier_sessions: 0,
            supports_images: true,
        })
        .collect();

    let leases = (0..num_leases)
        .map(|i| Lease {
            token: LeaseToken(i as u64),
            session_id: SessionId(format!("sess-{i}")),
            host_id: HostId(format!("host-{}", i % 4)),
            account_id: AccountId(format!("acc-{}", i % num_accounts.max(1))),
            provider: providers[i % providers.len()],
            tier: tiers[i % tiers.len()],
            acquired_at_secs: BASE_NOW - 60,
            expires_at_secs: BASE_NOW + 300,
        })
        .collect();

    PoolSnapshot {
        generated_at_secs: BASE_NOW,
        accounts,
        leases,
        metadata: BTreeMap::new(),
    }
}

#[derive(Debug, Clone)]
enum NavStep {
    Key(KeyCode),
    UpdateSnapshot {
        accounts: usize,
        leases: usize,
        reset_mask: u32,
    },
}

fn arb_key() -> impl Strategy<Value = KeyCode> {
    prop_oneof![
        Just(KeyCode::Char('j')),
        Just(KeyCode::Char('k')),
        Just(KeyCode::Up),
        Just(KeyCode::Down),
        Just(KeyCode::Tab),
        Just(KeyCode::Char('p')),
        Just(KeyCode::Char('r')),
        Just(KeyCode::Char('g')),
        Just(KeyCode::Char('q')),
    ]
}

fn arb_nav_step() -> impl Strategy<Value = NavStep> {
    prop_oneof![
        4 => arb_key().prop_map(NavStep::Key),
        1 => prop_oneof![
            1 => Just(NavStep::UpdateSnapshot {
                accounts: 0,
                leases: 0,
                reset_mask: 0,
            }),
            3 => (0usize..=25, 0usize..=15, any::<u32>()).prop_map(
                |(accounts, leases, reset_mask)| NavStep::UpdateSnapshot {
                    accounts,
                    leases,
                    reset_mask,
                }
            ),
        ],
    ]
}

fn assert_selections_in_bounds(state: &TuiState) {
    if state.snapshot.accounts.is_empty() {
        assert_eq!(state.selected_account, 0);
        assert!(state.selected_account_record().is_none());
    } else {
        assert!(
            state.selected_account < state.snapshot.accounts.len(),
            "selected_account {} out of bounds for {} accounts",
            state.selected_account,
            state.snapshot.accounts.len()
        );
        assert!(state.selected_account_record().is_some());
    }

    if state.snapshot.leases.is_empty() {
        assert_eq!(state.selected_session, 0);
    } else {
        assert!(
            state.selected_session < state.snapshot.leases.len(),
            "selected_session {} out of bounds for {} leases",
            state.selected_session,
            state.snapshot.leases.len()
        );
    }
}

fn verify_kitty_png_sequence(seq: &str, image_id: u32, cols: u16, rows: u16) {
    assert!(!seq.is_empty(), "encoded Kitty sequence must not be empty");
    assert!(
        seq.ends_with("\x1b\\"),
        "encoded Kitty sequence must terminate with ST (\\x1b\\\\)"
    );

    let chunks: Vec<&str> = seq.split("\x1b\\").collect();
    // Trailing empty slice after final ST delimiter.
    assert_eq!(chunks.last(), Some(&""));
    let chunks = &chunks[..chunks.len() - 1];
    assert!(!chunks.is_empty(), "must emit at least one Kitty chunk");

    let expected_first_prefix = format!("\x1b_Ga=T,f=100,i={image_id},c={cols},r={rows},q=2,m=");
    let mut reassembled_b64 = String::new();

    for (idx, chunk) in chunks.iter().enumerate() {
        let (header, payload) = chunk
            .split_once(';')
            .expect("every Kitty chunk must contain a ';' payload separator");

        if idx == 0 {
            assert!(
                header.starts_with(&expected_first_prefix),
                "unexpected first chunk header: {header}"
            );
        } else {
            assert!(
                header.starts_with("\x1b_Gm="),
                "unexpected continuation chunk header: {header}"
            );
        }

        assert!(
            payload.len() <= 4096,
            "base64 chunk payload exceeded 4096 bytes: {}",
            payload.len()
        );

        let is_last = idx + 1 == chunks.len();
        if is_last {
            assert!(header.ends_with("m=0"), "final chunk must have m=0");
        } else {
            assert!(header.ends_with("m=1"), "non-final chunk must have m=1");
        }

        reassembled_b64.push_str(payload);
    }

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&reassembled_b64)
        .expect("reassembled Kitty payload must be valid base64");
    assert!(
        decoded.len() >= 8 && &decoded[..8] == b"\x89PNG\r\n\x1a\n",
        "decoded Kitty payload must start with PNG magic bytes"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn draw_frame_and_kitty_overlay_never_panic_at_any_terminal_size(
        (width, height) in arb_terminal_size(),
        snapshot in arb_snapshot(25, 15),
        graphics_mode in arb_graphics_mode(),
        rex_summary in arb_tricky_string(16),
        daemon_label in arb_tricky_string(12),
    ) {
        let state = TuiState::new(snapshot, graphics_mode, rex_summary, daemon_label);
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        terminal
            .draw(|frame| draw_frame(frame, &state))
            .expect("draw_frame must not fail");

        let _overlay = render_kitty_overlay(&state, Rect::new(0, 0, width, height));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn kitty_png_chunking_invariants_and_round_trip(
        width in 1u32..=256,
        height in 1u32..=64,
        used_bps in 0u16..=15_000,
        accent in any::<[u8; 3]>(),
        samples_bps in prop::collection::vec(0u16..=15_000, 0..=16),
        image_id in any::<u32>(),
        cols in any::<u16>(),
        rows in any::<u16>(),
        use_sparkline in any::<bool>(),
    ) {
        let pixmap = if use_sparkline {
            render_pool_sparkline_pixmap(width, height, &samples_bps)
        } else {
            render_capacity_gauge_pixmap(width, height, used_bps, accent)
        }
        .expect("non-zero dimensions must produce a pixmap");

        let seq = encode_kitty_png(image_id, &pixmap, cols, rows)
            .expect("encode_kitty_png must succeed");
        verify_kitty_png_sequence(&seq, image_id, cols, rows);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn random_key_sequences_and_snapshot_updates_keep_selection_in_bounds(
        initial_accounts in 0usize..=25,
        initial_leases in 0usize..=15,
        initial_mask in any::<u32>(),
        graphics_mode in arb_graphics_mode(),
        steps in prop::collection::vec(arb_nav_step(), 1..=64),
    ) {
        let initial = build_sized_snapshot(initial_accounts, initial_leases, initial_mask);
        let mut state = TuiState::new(initial, graphics_mode, "rex: pbt", "vapord");
        assert_selections_in_bounds(&state);

        for step in steps {
            match step {
                NavStep::Key(key) => {
                    let _ = state.handle_key(key);
                }
                NavStep::UpdateSnapshot {
                    accounts,
                    leases,
                    reset_mask,
                } => {
                    state.update_snapshot(build_sized_snapshot(accounts, leases, reset_mask));
                }
            }
            assert_selections_in_bounds(&state);
        }
    }

    #[test]
    fn osc8_link_never_leaks_raw_control_bytes(
        url in prop_oneof![3 => arb_tricky_string(48), 1 => any::<String>()],
        label in prop_oneof![3 => arb_tricky_string(48), 1 => any::<String>()],
    ) {
        let encoded = encode_osc8_link(&url, &label);
        let prefix = "\x1b]8;;";
        let suffix = "\x1b]8;;\x1b\\";

        prop_assert!(
            encoded.starts_with(prefix),
            "OSC 8 link must start with opening delimiter"
        );
        prop_assert!(
            encoded.ends_with(suffix),
            "OSC 8 link must end with closing delimiter"
        );

        let inner = &encoded[prefix.len()..encoded.len() - suffix.len()];
        let parts: Vec<&str> = inner.split("\x1b\\").collect();
        prop_assert_eq!(
            parts.len(),
            2,
            "OSC 8 body must contain exactly one ST delimiter between URL and label"
        );

        for part in parts {
            prop_assert!(
                !part.contains('\x1b') && !part.contains('\x07'),
                "OSC 8 payload leaked raw ESC or BEL: {:?}",
                part
            );
            prop_assert!(
                !part.chars().any(char::is_control),
                "OSC 8 payload leaked raw control character: {:?}",
                part
            );
        }
    }
}

#[test]
fn draw_frame_and_overlay_explicit_tiny_sizes_both_modes() {
    let tiny_sizes = [(0, 0), (1, 1), (5, 2), (40, 10)];
    for mode in [GraphicsMode::KittyGraphics, GraphicsMode::UnicodeTruecolor] {
        let state = TuiState::new(PoolSnapshot::default(), mode, "rex", "local");
        for (width, height) in tiny_sizes {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).expect("create test terminal");
            terminal
                .draw(|frame| draw_frame(frame, &state))
                .expect("draw_frame at tiny size");
            let _ = render_kitty_overlay(&state, Rect::new(0, 0, width, height));
        }
    }
}
