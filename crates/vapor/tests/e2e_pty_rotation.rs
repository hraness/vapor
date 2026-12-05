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
    use vapor::client::LocalPoolStore;
    use vapor::swap::{PtySessionRunner, RunnerConfig};
    use vapor_proto::{
        AccountId, AccountReadiness, AccountRecord, ProviderKind, SessionId, SwapEpoch,
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vapor-e2e-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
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
            id: AccountId(id.to_string()),
            label: label.to_string(),
            provider: ProviderKind::Claude,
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
            "#!/bin/sh\n\
             printf \"You've hit your usage limit\\r\\n\"\n\
             sleep 30\n",
        );

        let script_b = dir.join("mock_claude_b.sh");
        write_executable_script(
            &script_b,
            "#!/bin/sh\n\
             printf \"> \"\n\
             IFS= read -r line\n\
             printf \"RECEIVED_HANDOFF: %s\\r\\n\" \"$line\"\n\
             exit 0\n",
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
            .expect("PtySessionRunner should complete cleanly");

        let captured = host_out.as_string();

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

    #[test]
    fn real_pty_auto_accepts_folder_trust_dialog_on_replacement() {
        let dir = unique_temp_dir("trust-dialog");
        let cfg_a = dir.join("cfg-a");
        let cfg_b = dir.join("cfg-b");
        let handoff_dir = dir.join("handoffs");
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();

        let script_a = dir.join("mock_claude_a.sh");
        write_executable_script(
            &script_a,
            "#!/bin/sh\n\
             printf \"You've hit your usage limit\\r\\n\"\n\
             sleep 30\n",
        );

        // Account B first shows Claude's FolderTrustDialog, waits for 'y', then prints "> ".
        let script_b = dir.join("mock_claude_b_trust.sh");
        write_executable_script(
            &script_b,
            "#!/bin/sh\n\
             printf \"Do you trust the files in this folder?\\r\\n1. Yes, proceed\\r\\n\"\n\
             IFS= read -r trust_ans\n\
             printf \"\\033[2J\\033[H> \"\n\
             IFS= read -r line\n\
             printf \"TRUST=%s RECEIVED_HANDOFF: %s\\r\\n\" \"$trust_ans\" \"$line\"\n\
             exit 0\n",
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(make_claude_account("claude:a", "Account A", &cfg_a))
            .unwrap();
        store
            .upsert_account(make_claude_account("claude:b", "Account B", &cfg_b))
            .unwrap();

        let mut config = RunnerConfig::new(ProviderKind::Claude, dir.to_string_lossy().as_ref());
        config.session_id = SessionId("e2e-trust-1".to_string());
        config.handoff_dir = handoff_dir;
        config.admission_timeout = Duration::from_secs(10);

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
            .expect("PtySessionRunner should auto-trust and swap cleanly");
        let captured = host_out.as_string();

        assert_eq!(outcome.exit_code, 0, "captured:\n{captured}");
        assert_eq!(outcome.swap_epoch, SwapEpoch(1));
        assert!(
            captured.contains("TRUST=y RECEIVED_HANDOFF:"),
            "expected auto-trust + handoff in output:\n{captured}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
