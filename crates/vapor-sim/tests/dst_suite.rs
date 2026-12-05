//! Deterministic Simulation Testing (DST) integration suite for `vapor-sim`.

use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use vapor_sim::{FaultConfig, run_seed, write_trace_jsonl};

#[test]
fn dst_100_seeds_fast() {
    let start = Instant::now();
    let mut total_events = 0usize;
    let mut total_swaps = 0u64;
    let mut total_withdrawals = 0u64;
    let mut total_typed_kept = 0u64;
    let mut total_prompts_queued = 0u64;
    let mut total_prompts_delivered = 0u64;
    let mut total_vt_limits = 0u64;
    let mut total_network_drops = 0u64;
    let mut total_lease_expirations = 0u64;

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4);
    let reports: Vec<_> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for worker in 0..workers {
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                let mut seed = worker as u64;
                while seed < 100 {
                    local.push(run_seed(seed, 200, FaultConfig::aggressive()));
                    seed += workers as u64;
                }
                local
            }));
        }
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("DST seed worker panicked"))
            .collect()
    });
    for report in reports {
        total_events += report.total_events;
        total_swaps += report.total_swaps_committed;
        total_withdrawals += report.total_withdrawals;
        total_typed_kept += report.total_typed_replacements_kept;
        total_prompts_queued += report.total_prompts_queued;
        total_prompts_delivered += report.total_prompts_delivered;
        total_vt_limits += report.total_vt_limits_detected;
        total_network_drops += report.total_network_drops;
        total_lease_expirations += report.total_lease_expirations;
    }

    let elapsed = start.elapsed();
    let max_secs = if cfg!(debug_assertions) { 5.0 } else { 2.0 };
    assert!(
        elapsed.as_secs_f64() < max_secs,
        "100 seeds x 200 ticks took {:.3}s (must be < {max_secs:.1}s)",
        elapsed.as_secs_f64()
    );

    // Ensure aggressive fault injection actually exercised every major mechanism.
    assert!(
        total_events > 1_000,
        "expected >1000 trace events, got {total_events}"
    );
    assert!(total_swaps > 0, "expected committed swaps");
    assert!(total_withdrawals > 0, "expected withdrawals");
    assert!(
        total_typed_kept > 0,
        "expected KeepTypedReplacement triggers"
    );
    assert!(total_prompts_queued > 0, "expected queued prompts");
    assert!(total_prompts_delivered > 0, "expected delivered prompts");
    assert!(total_vt_limits > 0, "expected VT limit classifications");
    assert!(total_network_drops > 0, "expected network drop faults");
    assert!(total_lease_expirations > 0, "expected lease expirations");
}

#[test]
fn dst_determinism_same_seed_identical_trace() {
    let seed = 0xDEAD_BEEF_CAFE_BABEu64;
    let report_a = run_seed(seed, 200, FaultConfig::aggressive());
    let report_b = run_seed(seed, 200, FaultConfig::aggressive());

    assert_eq!(report_a.final_now_secs, report_b.final_now_secs);
    assert_eq!(report_a.total_events, report_b.total_events);
    assert_eq!(
        report_a.total_swaps_committed,
        report_b.total_swaps_committed
    );
    assert_eq!(report_a.total_withdrawals, report_b.total_withdrawals);
    assert_eq!(
        report_a.total_typed_replacements_kept,
        report_b.total_typed_replacements_kept
    );
    assert_eq!(report_a.session_traces, report_b.session_traces);

    // Also prove byte-identical JSONL serialization on disk.
    let tmp = std::env::temp_dir();
    let path_a = tmp.join("vapor_dst_det_a.jsonl");
    let path_b = tmp.join("vapor_dst_det_b.jsonl");
    write_trace_jsonl(&path_a, report_a.primary_trace()).expect("write trace A");
    write_trace_jsonl(&path_b, report_b.primary_trace()).expect("write trace B");

    let bytes_a = std::fs::read(&path_a).expect("read trace A");
    let bytes_b = std::fs::read(&path_b).expect("read trace B");
    assert!(!bytes_a.is_empty());
    assert_eq!(
        bytes_a, bytes_b,
        "JSONL traces for identical seed must be byte-identical"
    );

    let _ = std::fs::remove_file(&path_a);
    let _ = std::fs::remove_file(&path_b);
}

#[test]
fn dst_traces_pass_tla_validator() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let validator_path = manifest_dir.join("../../specs/validate_trace.py");
    assert!(
        validator_path.exists(),
        "TLA+ trace validator not found at {}",
        validator_path.display()
    );

    let scenarios = [
        ("aggressive", 42u64, 250usize, FaultConfig::aggressive()),
        ("default", 1337u64, 200usize, FaultConfig::default()),
        ("clean", 7u64, 150usize, FaultConfig::none()),
    ];

    let tmp = std::env::temp_dir();
    let mut validated_files = 0usize;
    let mut validated_events = 0usize;

    let mut trace_jobs = Vec::new();
    for (label, seed, ticks, config) in scenarios {
        let report = run_seed(seed, ticks, config);
        for (sess_id, trace) in &report.session_traces {
            assert!(
                !trace.is_empty(),
                "expected non-empty trace for {label}/{}",
                sess_id.0
            );
            let trace_file = tmp.join(format!("vapor_dst_tla_{label}_{seed}_{}.jsonl", sess_id.0));
            write_trace_jsonl(&trace_file, trace).expect("write JSONL trace");
            validated_files += 1;
            validated_events += trace.len();
            trace_jobs.push((label, sess_id.0.clone(), trace_file));
        }
    }

    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(trace_jobs.len());
        for (label, sess_id, trace_file) in trace_jobs {
            let validator = &validator_path;
            handles.push(s.spawn(move || {
                let output = Command::new("python3")
                    .arg(validator)
                    .arg(&trace_file)
                    .output()
                    .expect("failed to invoke python3 validate_trace.py");
                let _ = std::fs::remove_file(&trace_file);
                (label, sess_id, output)
            }));
        }
        for h in handles {
            let (label, sess_id, output) = h.join().expect("validator thread panicked");
            assert!(
                output.status.success(),
                "validate_trace.py failed for {label}/{sess_id} (status={}):\nstdout: {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    });

    assert_eq!(
        validated_files, 9,
        "expected 3 scenarios x 3 sessions = 9 validated traces"
    );
    assert!(validated_events > 100, "expected >100 validated events");
}
