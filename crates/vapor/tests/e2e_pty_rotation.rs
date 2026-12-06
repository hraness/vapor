//! Real-PTY end-to-end integration tests for `PtySessionRunner` in-place rotation.

#[cfg(unix)]
mod unix_e2e {
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use vapor::autopilot::Pace;
    use vapor::client::LocalPoolStore;
    use vapor::swap::{PtySessionRunner, RunnerConfig};
    use vapor_proto::{
        AccountId, AccountReadiness, AccountRecord, AttentionKind, PoolEvent, ProviderKind,
        SessionActivity, SessionId, SwapEpoch,
    };
    use vapor_providers::claude::slug_for_cwd;
    use vapor_providers::interrupted::CONTINUE_PROMPT;
    use vapor_vt::samples;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vapor-e2e-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Writes a whole screen frame to a file a mock CLI can `cat`, and returns its path.
    fn frame_file(dir: &Path, name: &str, frame: &str) -> String {
        let path = dir.join(format!("{name}.frame"));
        fs::write(&path, frame).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// Claude Code's folder question about `folder`, with the pointer on the given choice.
    fn claude_folder_question(folder: &str, pointer_on_accept: bool) -> String {
        let frame = samples::CLAUDE_FOLDER_QUESTION.replace(samples::FOLDER, folder);
        assert!(frame.contains(folder));
        if pointer_on_accept {
            let moved = frame
                .replace(" ❯ No, exit", "   No, exit")
                .replace("   Yes, I trust this folder", " ❯ Yes, I trust this folder");
            assert_ne!(moved, frame);
            moved
        } else {
            frame
        }
    }

    /// A mock Claude Code that asks the folder question the way the real client does: the
    /// pointer starts on "No, exit" and moves only when an arrow key arrives. It records the
    /// exact keys it was sent, then runs `after`.
    fn folder_question_script(dir: &Path, folder: &str, after: &str) -> String {
        let on_no = frame_file(dir, "question-no", &claude_folder_question(folder, false));
        let on_yes = frame_file(dir, "question-yes", &claude_folder_question(folder, true));
        format!(
            "#!/bin/sh\n\
             {WATCHDOG}\n\
             stty -icanon -echo\n\
             cat '{on_no}'\n\
             k1=$(dd bs=1 count=3 2>/dev/null | od -An -tx1 | tr -d ' \\n')\n\
             cat '{on_yes}'\n\
             k2=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n')\n\
             stty icanon\n\
             {after}\n"
        )
    }

    fn write_executable_script(path: &Path, body: &str) {
        fs::write(path, body).expect("write script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn as_string(&self) -> String {
            let guard = self.0.lock().unwrap();
            String::from_utf8_lossy(&guard).into_owned()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap();
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn make_claude_account(id: &str, label: &str, config_dir: &Path) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: label.to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: Some(config_dir.to_string_lossy().into_owned()),
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    #[test]
    fn real_pty_rotates_in_place_on_usage_limit_and_delivers_handoff() {
        let dir = unique_temp_dir("rotation");
        let cfg_a = dir.join("cfg-a");
        let cfg_b = dir.join("cfg-b");
        let handoff_dir = dir.join("handoffs");
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();

        let script_a = dir.join("mock_claude_a.sh");
        write_executable_script(
            &script_a,
            &format!(
                "#!/bin/sh\ncat '{}'\nsleep 30\n",
                frame_file(&dir, "limit", samples::CLAUDE_LIMIT_MENU)
            ),
        );

        let script_b = dir.join("mock_claude_b.sh");
        write_executable_script(
            &script_b,
            &format!(
                "#!/bin/sh\n\
                 cat '{}'\n\
                 IFS= read -r line\n\
                 printf \"\\033[2J\\033[HRECEIVED_HANDOFF: %s\\r\\n\" \"$line\"\n\
                 exit 0\n",
                frame_file(&dir, "idle", samples::CLAUDE_IDLE)
            ),
        );

        let store = LocalPoolStore::in_memory();
        // Account IDs sort lexicographically: claude:a is chosen first, then claude:b on rotation.
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg_a))
            .unwrap();
        store
            .upsert_account(make_claude_account("claude:b", "Account B", &cfg_b))
            .unwrap();

        let mut config = RunnerConfig::new(ProviderKind::Claude, dir.to_string_lossy().as_ref());
        config.session_id = SessionId("e2e-session-1".to_string());
        config.handoff_dir = handoff_dir.clone();
        config.admission_timeout = Duration::from_secs(10);

        let script_a_str = script_a.to_string_lossy().into_owned();
        let script_b_str = script_b.to_string_lossy().into_owned();

        let host_out = SharedBuf::default();
        // What the daemon is told, in the order it is told.
        let told: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let told_events = Arc::clone(&told);
        let told_spawns = Arc::clone(&told);
        let runner = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |account, mut spec| {
                spec.program = if account.id.0 == "claude:a" {
                    script_a_str.clone()
                } else {
                    script_b_str.clone()
                };
                spec
            })
            .with_event_callback(move |event| {
                if matches!(event, PoolEvent::HandoffCommitted(_)) {
                    told_events.lock().unwrap().push("handoff".to_string());
                }
            })
            .with_spawn_callback(move |pid, _, account| {
                assert_eq!(pid, std::process::id(), "the wrapper reports its own pid");
                told_spawns
                    .lock()
                    .unwrap()
                    .push(format!("registered {}", account.0));
            });

        let outcome = runner
            .run_with_writer(host_out.clone(), None)
            .expect("PtySessionRunner should complete cleanly");

        let captured = host_out.as_string();

        // The daemon forgets a task's process when it hears of the switch (older wrappers
        // reported a pid the switch replaced), so the wrapper registers again afterwards.
        // Registered before, its process would be unknown and never checked for liveness.
        assert_eq!(
            *told.lock().unwrap(),
            ["registered claude:a", "handoff", "registered claude:b"]
        );

        // 1. Swap epoch incremented from 0 -> 1 cleanly and exited 0 on Account B.
        assert_eq!(outcome.exit_code, 0, "captured output:\n{captured}");
        assert_eq!(outcome.swap_epoch, SwapEpoch(1));
        assert_eq!(outcome.active_account_id, AccountId("claude:b".to_string()));
        assert_eq!(outcome.handoff_receipts.len(), 1);
        assert_eq!(
            outcome.handoff_receipts[0].from_account,
            AccountId("claude:a".to_string())
        );
        assert_eq!(
            outcome.handoff_receipts[0].to_account,
            AccountId("claude:b".to_string())
        );

        // 2. OSC 7501 blocked and working sequences were emitted.
        assert!(
            captured.contains("\x1b]7501;state=blocked:app=vapor"),
            "expected OSC 7501 blocked in output:\n{captured}"
        );
        assert!(
            captured.contains("\x1b]7501;state=working:app=vapor"),
            "expected OSC 7501 working in output:\n{captured}"
        );

        // 3. In-place continuation banner was written to the host output.
        assert!(
            captured.contains("── Continued on Account B ──"),
            "expected continuation banner in output:\n{captured}"
        );

        // 4. Account B received the continuation prompt referencing the staged handoff JSON.
        let received_line = captured
            .lines()
            .find(|line| line.contains("RECEIVED_HANDOFF:"))
            .unwrap_or_else(|| panic!("expected RECEIVED_HANDOFF line in output:\n{captured}"));
        assert!(
            received_line.contains(".json"),
            "expected staged handoff JSON path in received prompt: {received_line}"
        );
        assert!(
            received_line.contains(&handoff_dir.to_string_lossy().to_string()),
            "expected handoff dir in received prompt: {received_line}"
        );

        // Verify the handoff JSON file actually exists on disk.
        let json_files: Vec<PathBuf> = fs::read_dir(&handoff_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        assert_eq!(json_files.len(), 1, "expected 1 staged handoff JSON file");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Mock clients redraw at once, so supervision can run at a fifth of its real waits.
    /// Not faster: on a loaded machine a mock takes tens of milliseconds to start `stty`
    /// or `cat`, and the waits have to stay well above that.
    fn fast_pace() -> Pace {
        Pace::default().faster(5)
    }

    /// Shell that ends a mock client stuck on a read, so a test that goes wrong fails on
    /// its assertions instead of hanging.
    const WATCHDOG: &str = "( sleep 20; kill -KILL $$ ) </dev/null >/dev/null 2>&1 &\n\
        watchdog=$!\n\
        trap 'kill $watchdog 2>/dev/null' EXIT";

    /// Shell that prints a UTC timestamp with milliseconds, as the clients write them.
    const STAMP: &str = "perl -MPOSIX=strftime -MTime::HiRes=time -e \
        '$t=time; printf \"%s.%03dZ\", strftime(\"%Y-%m-%dT%H:%M:%S\", gmtime($t)), ($t-int($t))*1000'";

    /// Collects the lifecycle events a runner emits.
    fn event_log() -> (
        Arc<Mutex<Vec<PoolEvent>>>,
        impl Fn(PoolEvent) + Send + Sync + 'static,
    ) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        (log, move |event| sink.lock().unwrap().push(event))
    }

    fn needs_you_kinds(events: &[PoolEvent]) -> Vec<AttentionKind> {
        events
            .iter()
            .filter_map(|event| match event {
                PoolEvent::SessionStatus {
                    activity: SessionActivity::NeedsYou,
                    attention: Some(attention),
                    ..
                } => Some(attention.kind),
                _ => None,
            })
            .collect()
    }

    /// Regression: the replacement's folder question used to be answered with a blind Enter.
    /// Claude Code opens that question with the pointer on "No, exit", so Enter declined it.
    #[test]
    fn real_pty_answers_the_replacements_folder_question_with_arrow_then_enter() {
        let dir = unique_temp_dir("trust-dialog");
        let cfg_a = dir.join("cfg-a");
        let cfg_b = dir.join("cfg-b");
        let handoff_dir = dir.join("handoffs");
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let script_a = dir.join("mock_claude_a.sh");
        write_executable_script(
            &script_a,
            &format!(
                "#!/bin/sh\ncat '{}'\nsleep 30\n",
                frame_file(&dir, "limit", samples::CLAUDE_LIMIT_MENU)
            ),
        );

        let script_b = dir.join("mock_claude_b_trust.sh");
        let after = format!(
            "cat '{}'\n\
             IFS= read -r line\n\
             printf \"\\033[2J\\033[HKEYS=%s,%s RECEIVED_HANDOFF: %s\\r\\n\" \"$k1\" \"$k2\" \"$line\"\n\
             exit 0",
            frame_file(&dir, "idle", samples::CLAUDE_IDLE)
        );
        write_executable_script(&script_b, &folder_question_script(&dir, &cwd, &after));

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg_a))
            .unwrap();
        store
            .upsert_account(make_claude_account("claude:b", "Account B", &cfg_b))
            .unwrap();

        let mut config = RunnerConfig::new(ProviderKind::Claude, cwd);
        config.session_id = SessionId("e2e-trust-1".to_string());
        config.handoff_dir = handoff_dir;
        config.admission_timeout = Duration::from_secs(10);
        config.cols = 200;
        config.pace = fast_pace();

        let script_a_str = script_a.to_string_lossy().into_owned();
        let script_b_str = script_b.to_string_lossy().into_owned();

        let host_out = SharedBuf::default();
        let runner =
            PtySessionRunner::new(config, store).with_spawn_customizer(move |account, mut spec| {
                spec.program = if account.id.0 == "claude:a" {
                    script_a_str.clone()
                } else {
                    script_b_str.clone()
                };
                spec
            });

        let outcome = runner
            .run_with_writer(host_out.clone(), None)
            .expect("PtySessionRunner should answer the question and swap cleanly");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert_eq!(outcome.swap_epoch, SwapEpoch(1));
        // Down arrow, then Enter (which the terminal delivers as a newline).
        assert!(
            captured.contains("KEYS=1b5b42,0a RECEIVED_HANDOFF:"),
            "expected arrow then Enter, then the handoff:\n{captured}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_pty_answers_the_launch_folder_question_for_its_own_folder() {
        let dir = unique_temp_dir("launch-question");
        let cfg = dir.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let script = dir.join("mock_claude.sh");
        let after = format!(
            "cat '{}'\nprintf \"\\033[2J\\033[HKEYS=%s,%s\\r\\n\" \"$k1\" \"$k2\"\nexit 0",
            frame_file(&dir, "idle", samples::CLAUDE_IDLE)
        );
        write_executable_script(&script, &folder_question_script(&dir, &cwd, &after));

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg))
            .unwrap();
        let mut config = RunnerConfig::new(ProviderKind::Claude, cwd);
        config.session_id = SessionId("e2e-launch-1".to_string());
        config.cols = 200;
        config.pace = fast_pace();

        let script_str = script.to_string_lossy().into_owned();
        let (events, sink) = event_log();
        let host_out = SharedBuf::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_, mut spec| {
                spec.program = script_str.clone();
                spec
            })
            .with_event_callback(sink)
            .run_with_writer(host_out.clone(), None)
            .expect("session should run");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert!(captured.contains("KEYS=1b5b42,0a"), "captured:\n{captured}");
        // A question the wrapper answers itself never has the terminal told the session is
        // blocked, which a host would show, or announce, as waiting on a person.
        assert!(
            !captured.contains("\x1b]7501;state=blocked"),
            "captured:\n{captured}"
        );
        // A question the wrapper answers itself never asks for the person.
        assert_eq!(needs_you_kinds(&events.lock().unwrap()), Vec::new());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_pty_reports_the_clients_window_title_without_its_animated_glyph() {
        let dir = unique_temp_dir("window-title");
        let cfg = dir.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        // As Claude Code does: its own name first, then the topic behind a spinning glyph.
        let script = dir.join("mock_claude.sh");
        let idle = frame_file(&dir, "idle", samples::CLAUDE_IDLE);
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 printf '\\033]0;\\342\\234\\263 Claude Code\\007'\n\
                 cat '{idle}'\n\
                 sleep 0.1\n\
                 for glyph in '\\342\\227\\220' '\\342\\227\\221' '\\342\\227\\220' '\\342\\234\\263'; do\n\
                   printf \"\\033]0;$glyph Router lint cleanup\\007\"\n\
                   sleep 0.02\n\
                 done\n\
                 printf '\\033]0;\\007'\n\
                 sleep 0.03\n\
                 exit 0\n"
            ),
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg))
            .unwrap();
        let mut config = RunnerConfig::new(ProviderKind::Claude, cwd);
        config.session_id = SessionId("e2e-title-1".to_string());
        config.cols = 200;
        config.pace = fast_pace();
        config.pace.title_report_pause = Duration::from_millis(60);

        let script_str = script.to_string_lossy().into_owned();
        let (events, sink) = event_log();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_, mut spec| {
                spec.program = script_str.clone();
                spec
            })
            .with_event_callback(sink)
            .run_with_writer(SharedBuf::default(), None)
            .expect("session should run");
        assert_eq!(outcome.exit_code, 0);

        let titles: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                PoolEvent::SessionTitle { session_id, title } => {
                    assert_eq!(session_id.0, "e2e-title-1");
                    Some(title.clone())
                }
                _ => None,
            })
            .collect();
        // Once per change: the glyph spinning in front of the same title is not a change,
        // and the title cleared on exit is not a name.
        assert_eq!(titles, vec!["Claude Code", "Router lint cleanup"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_pty_leaves_a_question_about_another_folder_and_reports_it_needs_you() {
        let dir = unique_temp_dir("other-folder");
        let cfg = dir.join("cfg");
        fs::create_dir_all(&cfg).unwrap();

        // The question names a folder the session was not started in. The mock waits half a second
        // for a key (a timed read) and reports any it gets.
        let script = dir.join("mock_claude.sh");
        let question = frame_file(
            &dir,
            "question",
            &claude_folder_question("/srv/somewhere-else", false),
        );
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 stty -icanon -echo min 0 time 2\n\
                 cat '{question}'\n\
                 keys=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n')\n\
                 printf \"\\033[2J\\033[HDONE keys=[%s]\\r\\n\" \"$keys\"\n\
                 exit 0\n"
            ),
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg))
            .unwrap();
        let mut config = RunnerConfig::new(ProviderKind::Claude, dir.to_string_lossy().as_ref());
        config.session_id = SessionId("e2e-other-1".to_string());
        config.cols = 200;
        config.pace = fast_pace();
        config.pace.needs_you_hold = Duration::from_millis(50);

        let script_str = script.to_string_lossy().into_owned();
        let (events, sink) = event_log();
        let host_out = SharedBuf::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_, mut spec| {
                spec.program = script_str.clone();
                spec
            })
            .with_event_callback(sink)
            .run_with_writer(host_out.clone(), None)
            .expect("session should run");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert!(
            captured.contains("DONE keys=[]"),
            "no key may be sent for another folder:\n{captured}"
        );
        // Left to the person, so the terminal is told the session is blocked.
        assert!(
            captured.contains("\x1b]7501;state=blocked:app=vapor"),
            "captured:\n{captured}"
        );
        assert_eq!(
            needs_you_kinds(&events.lock().unwrap()),
            vec![AttentionKind::Permission],
            "the unanswered question is reported once"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_pty_continues_a_turn_that_failed_transiently_and_only_once() {
        let dir = unique_temp_dir("auto-continue");
        let cfg = dir.join("cfg");
        let cwd = dir.to_string_lossy().into_owned();
        let project = cfg.join("projects").join(slug_for_cwd(&cwd));
        fs::create_dir_all(&project).unwrap();
        let transcript = project.join("conversation.jsonl");

        // Runs a turn, records an API failure the client marks as transient, and returns to
        // an empty prompt. The first line typed there is echoed back. The mock then runs
        // another turn and returns to the prompt with that same failure still the last
        // thing in the conversation, and reports anything typed in the next 0.6 s.
        let script = dir.join("mock_claude.sh");
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 {WATCHDOG}\n\
                 cat '{working}'\n\
                 sleep 0.08\n\
                 now=$({STAMP})\n\
                 printf '{{\"type\":\"assistant\",\"isApiErrorMessage\":true,\"error\":\"rate_limit\",\"apiError\":null,\"apiErrorStatus\":429,\"apiErrorIsTransient\":true,\"sessionId\":\"s\",\"timestamp\":\"%s\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"API Error\"}}]}}}}\\n' \"$now\" > '{transcript}'\n\
                 cat '{idle}'\n\
                 IFS= read -r line\n\
                 cat '{working}'\n\
                 sleep 0.08\n\
                 stty -icanon -echo min 0 time 3\n\
                 cat '{idle}'\n\
                 more=$(dd bs=64 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n')\n\
                 printf \"\\033[2J\\033[HTYPED: %s\\r\\nAFTER more=[%s]\\r\\n\" \"$line\" \"$more\"\n\
                 exit 0\n",
                working = frame_file(&dir, "working", samples::CLAUDE_WORKING),
                idle = frame_file(&dir, "idle", samples::CLAUDE_IDLE),
                transcript = transcript.to_string_lossy(),
            ),
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg))
            .unwrap();
        let mut config = RunnerConfig::new(ProviderKind::Claude, cwd);
        config.session_id = SessionId("e2e-continue-1".to_string());
        config.continue_policy.first_wait_ms = 0;
        config.pace = fast_pace();
        config.pace.idle_settle = Duration::from_millis(60);
        // Read the conversation again several times while the mock waits at its second
        // prompt: every one of those readings finds the failure already continued.
        config.pace.idle_recheck = Duration::from_millis(50);

        let script_str = script.to_string_lossy().into_owned();
        let host_out = SharedBuf::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_, mut spec| {
                spec.program = script_str.clone();
                spec
            })
            .run_with_writer(host_out.clone(), None)
            .expect("session should run");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert!(
            captured.contains(&format!("TYPED: {CONTINUE_PROMPT}")),
            "the interrupted turn should be continued:\n{captured}"
        );
        assert!(
            captured.contains("AFTER more=[]"),
            "one failure is continued once, however often it is read again:\n{captured}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_pty_types_nothing_when_auto_continue_is_off() {
        let dir = unique_temp_dir("auto-continue-off");
        let cfg = dir.join("cfg");
        let cwd = dir.to_string_lossy().into_owned();
        let project = cfg.join("projects").join(slug_for_cwd(&cwd));
        fs::create_dir_all(&project).unwrap();
        let transcript = project.join("conversation.jsonl");

        let script = dir.join("mock_claude.sh");
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 {WATCHDOG}\n\
                 cat '{working}'\n\
                 sleep 0.08\n\
                 now=$({STAMP})\n\
                 printf '{{\"type\":\"assistant\",\"isApiErrorMessage\":true,\"error\":\"rate_limit\",\"apiError\":null,\"apiErrorStatus\":429,\"apiErrorIsTransient\":true,\"sessionId\":\"s\",\"timestamp\":\"%s\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"API Error\"}}]}}}}\\n' \"$now\" > '{transcript}'\n\
                 stty -icanon -echo min 0 time 3\n\
                 cat '{idle}'\n\
                 keys=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n')\n\
                 printf \"\\033[2J\\033[HDONE keys=[%s]\\r\\n\" \"$keys\"\n\
                 exit 0\n",
                working = frame_file(&dir, "working", samples::CLAUDE_WORKING),
                idle = frame_file(&dir, "idle", samples::CLAUDE_IDLE),
                transcript = transcript.to_string_lossy(),
            ),
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg))
            .unwrap();
        let mut config = RunnerConfig::new(ProviderKind::Claude, cwd);
        config.session_id = SessionId("e2e-continue-off".to_string());
        config.continue_policy.first_wait_ms = 0;
        config.pace = fast_pace();
        config.pace.idle_settle = Duration::from_millis(60);
        config.auto_continue = false;

        let script_str = script.to_string_lossy().into_owned();
        let host_out = SharedBuf::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_, mut spec| {
                spec.program = script_str.clone();
                spec
            })
            .run_with_writer(host_out.clone(), None)
            .expect("session should run");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert!(
            captured.contains("DONE keys=[]"),
            "nothing may be typed with auto-continue off:\n{captured}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
