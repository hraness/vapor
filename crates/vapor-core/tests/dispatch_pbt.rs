use proptest::prelude::*;
use vapor_core::{RexSessionInfo, RexWindowInfo, RoutePlacement, route_dispatch};
use vapor_proto::ProjectInfo;

fn arb_window(id_prefix: String) -> impl Strategy<Value = RexWindowInfo> {
    (
        prop::option::of(prop_oneof![
            Just("ci".to_string()),
            Just("ui".to_string()),
            Just("auth".to_string()),
            Just("main".to_string()),
            Just("ci-2".to_string()),
        ]),
        0usize..=4usize,
    )
        .prop_map(move |(label, block_count)| {
            let block_ids = (0..block_count)
                .map(|b| format!("{id_prefix}-blk-{b}"))
                .collect();
            RexWindowInfo {
                slots: Vec::new(),
                id: format!("{id_prefix}-win"),
                label,
                block_ids,
            }
        })
}

fn arb_session(idx: usize) -> impl Strategy<Value = RexSessionInfo> {
    let prefix = format!("s{idx}");
    prop::collection::vec(arb_window(prefix.clone()), 0..=4).prop_map(move |mut windows| {
        // Rex IDs identify one live object; generated windows must preserve that contract.
        for (window_index, window) in windows.iter_mut().enumerate() {
            window.id = format!("{prefix}-win-{window_index}");
            for (block_index, block) in window.block_ids.iter_mut().enumerate() {
                *block = format!("{prefix}-win-{window_index}-blk-{block_index}");
            }
        }
        RexSessionInfo {
            id: format!("sess-{idx}"),
            label: format!("proj-{idx}"),
            cwd: Some(format!("/Users/dev/src/proj-{idx}")),
            windows,
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn route_dispatch_preserves_pane_cap_determinism_and_slug_invariants(
        prompt in "[@a-zA-Z0-9 _/:.,-]{1,120}",
        max_panes in 0usize..=5usize,
        sessions in (0usize..=6usize).prop_flat_map(|n| {
            (0..n).map(arb_session).collect::<Vec<_>>()
        }),
    ) {
        let projects: Vec<ProjectInfo> = (0..6)
            .map(|i| ProjectInfo {
                facets: Default::default(),
                facet_id: String::new(),
                name: format!("proj-{i}"),
                path: format!("/Users/dev/src/proj-{i}"),
                active_rex_session: i < sessions.len(),
                host_id: None,
                worktree_of: None,
            })
            .collect();

        let first = route_dispatch(
            &prompt,
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            max_panes,
        );
        let second = route_dispatch(
            &prompt,
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            max_panes,
        );

        // 1. Determinism
        prop_assert_eq!(&first, &second);

        // 2. Pane slug bounds & ASCII safety
        prop_assert!(!first.pane_label.is_empty());
        prop_assert!(first.pane_label.len() <= 28);
        prop_assert!(first
            .pane_label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));

        // 3. Valid window bucket prefix
        let valid_prefix = ["ci", "ui", "auth", "main"]
            .iter()
            .any(|b| first.window_label == *b || first.window_label.starts_with(&format!("{b}-")));
        prop_assert!(valid_prefix, "unexpected window_label: {}", first.window_label);

        // 4. Pane density cap & valid anchor reference on SplitBlock
        let effective_cap = max_panes.max(1);
        if let RoutePlacement::SplitBlock {
            session_id,
            window_id,
            anchor_block_id,
            ..
        } = &first.placement
        {
            let sess = sessions
                .iter()
                .find(|s| s.id == *session_id)
                .expect("SplitBlock must reference an existing session");
            let win = sess
                .windows
                .iter()
                .find(|w| w.id == *window_id)
                .expect("SplitBlock must reference an existing window");
            prop_assert!(
                !win.block_ids.is_empty(),
                "SplitBlock must not target an empty window"
            );
            prop_assert!(
                win.block_ids.len() < effective_cap,
                "SplitBlock violated pane density cap: {} >= {}",
                win.block_ids.len(),
                effective_cap
            );
            prop_assert!(
                win.block_ids.contains(anchor_block_id),
                "SplitBlock anchor must exist in target window"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn routing_config_parsers_never_panic(raw in ".{0,2048}") {
        let _ = vapor_core::RoutingConfig::parse_toml(&raw);
        let _ = vapor_core::RoutingConfig::parse_json(&raw);
    }

    #[test]
    fn invalid_project_override_keeps_configured_session(
        invalid in "[!@#$%^&*() _-]{0,64}",
        session in "[a-z]{1,16}",
    ) {
        let config = vapor_core::RoutingConfig {
            rules: vec![vapor_core::RoutingRule {
                set_session: Some(session),
                ..Default::default()
            }],
            ..Default::default()
        };
        let resolved = vapor_core::resolve_dispatch_with_config(
            "build", Some("vapor"), None, None, &[], &[], "/home/dev", 2, &config,
        );
        let after = vapor_core::apply_route_override(
            resolved.intent,
            &vapor_core::RouteOverride { project: Some(invalid), ..Default::default() },
            &[], resolved.max_panes_per_window,
        );
        prop_assert_eq!(after, resolved.plan);
    }

    #[test]
    fn configured_dispatch_preserves_live_placement_and_label_bounds(
        prompt in ".{0,120}",
        label in ".{0,120}",
        cap in 1usize..=5usize,
        sessions in (0usize..=4usize).prop_flat_map(|n| {
            (0..n).map(arb_session).collect::<Vec<_>>()
        }),
    ) {
        let config = vapor_core::RoutingConfig {
            rules: vec![vapor_core::RoutingRule {
                set_session: Some("proj-0".into()),
                set_window: Some(label.clone()),
                set_pane: Some(label),
                max_panes_per_window: Some(cap),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = vapor_core::route_dispatch_with_config(
            &prompt, None, None, None, &[], &sessions, "/home/dev", 2, &config,
        );
        prop_assert!(!plan.pane_label.is_empty());
        prop_assert!(plan.pane_label.len() <= 28);
        if let RoutePlacement::SplitBlock { session_id, window_id, anchor_block_id, .. } = &plan.placement {
            let session = sessions.iter().find(|s| s.id == *session_id).unwrap();
            let window = session.windows.iter().find(|w| w.id == *window_id).unwrap();
            prop_assert!(window.block_ids.len() < cap);
            prop_assert!(window.block_ids.contains(anchor_block_id));
        }
    }
}
