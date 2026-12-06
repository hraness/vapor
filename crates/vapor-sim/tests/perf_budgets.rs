use std::hint::black_box;
use std::time::Instant;

use vapor_core::{DEFAULT_MAX_PANES_PER_WINDOW, RexSessionInfo, RexWindowInfo, route_dispatch};
use vapor_proto::ProjectInfo;
use vapor_vt::VtScreen;

#[test]
fn measure_hot_path_budgets() {
    // 1. route_dispatch p99 latency across 100 active Rex sessions
    let projects: Vec<ProjectInfo> = (0..50)
        .map(|i| ProjectInfo {
            facets: Default::default(),
            facet_id: String::new(),
            name: format!("project-{i}"),
            path: format!("/Users/dev/src/project-{i}"),
            active_rex_session: i % 2 == 0,
            host_id: None,
            worktree_of: None,
        })
        .collect();
    let sessions: Vec<RexSessionInfo> = (0..100)
        .map(|i| RexSessionInfo {
            id: format!("sess-{i}"),
            label: format!("project-{i}"),
            cwd: Some(format!("/Users/dev/src/project-{i}")),
            windows: vec![RexWindowInfo {
                slots: Vec::new(),
                id: format!("win-{i}-0"),
                label: Some("ci".to_string()),
                block_ids: vec![format!("blk-{i}-0")],
            }],
        })
        .collect();

    // Warmup
    for _ in 0..20 {
        let _ = black_box(route_dispatch(
            "@project-42 fix flaky ci build timeout",
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            DEFAULT_MAX_PANES_PER_WINDOW,
        ));
    }

    let mut samples_us = Vec::with_capacity(200);
    for i in 0..200 {
        let prompt = format!("@project-{} fix flaky ci test shard {i}", i % 50);
        let t0 = Instant::now();
        let plan = route_dispatch(
            &prompt,
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            DEFAULT_MAX_PANES_PER_WINDOW,
        );
        let dt_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        black_box(plan);
        samples_us.push(dt_us);
    }
    samples_us.sort_by(|a, b| a.total_cmp(b));
    let dispatch_p99_us = samples_us[(samples_us.len() * 99) / 100];

    // 2. vapor-vt ANSI byte-stream parsing throughput (2 MB realistic colored output)
    let line = b"\x1b[38;5;208m[vapor]\x1b[0m \x1b[1mClaude Code\x1b[0m streaming output chunk \x1b[32mOK\x1b[0m 0123456789abcdef\r\n";
    let mut payload = Vec::with_capacity(2 * 1024 * 1024);
    while payload.len() < 2 * 1024 * 1024 {
        payload.extend_from_slice(line);
    }

    let mut screen = VtScreen::new(40, 120, 2000);
    let t0 = Instant::now();
    screen.feed(black_box(&payload));
    let elapsed_s = t0.elapsed().as_secs_f64().max(1e-6);
    let mb_per_sec = (payload.len() as f64 / (1024.0 * 1024.0)) / elapsed_s;
    black_box(screen.tail_text(40));

    println!("PERF_METRIC route_dispatch_us_p99={dispatch_p99_us:.2}");
    println!("PERF_METRIC vt_parse_mb_per_sec={mb_per_sec:.2}");
}
