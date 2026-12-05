//! In-place PTY swap engine (`PtySessionRunner`) driving `portable-pty`,
//! `vapor-vt`, `vapor-core::InPlaceRotation`, and `vapor-providers`.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vapor_core::contracts::{
    OscStatus, PoolTransport, RotationEffect, RotationInput, RotationPhase, SpawnSpec,
};
use vapor_core::rotation::InPlaceRotation;
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, ClaimResetResponse, ClaimResetStatus,
    HandoffReceipt, HostId, ModelTier, PoolEvent, ProviderKind, QueuedPrompt, SessionId, SwapEpoch,
};
use vapor_providers::{adapter_for, claude, codex, stage};
use vapor_vt::{
    AntigravityState, ClaudeCodeState, CodexState, ProgramStatus, ScreenClassification, VtScreen,
    classify, encode_osc_7501,
};

const SCREEN_SCROLLBACK: usize = 256;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Optional hook to customize a `SpawnSpec` before launching a child process
/// (e.g., for deterministic test harnesses overriding the binary per account).
pub type SpawnCustomizer = Arc<dyn Fn(&AccountRecord, SpawnSpec) -> SpawnSpec + Send + Sync>;

/// Optional callback invoked whenever an in-place swap commits a `HandoffReceipt`.
pub type HandoffCallback = Arc<dyn Fn(&HandoffReceipt) + Send + Sync>;

/// Optional callback invoked whenever the session emits a lifecycle `PoolEvent`.
pub type EventCallback = Arc<dyn Fn(PoolEvent) + Send + Sync>;

/// Optional callback invoked to attempt inline earned-reset redemption on a limited account.
pub type ClaimResetCallback =
    Arc<dyn Fn(&AccountRecord) -> Option<ClaimResetResponse> + Send + Sync>;

/// Optional callback invoked right after the initial child PTY spawns (`pid`, `session_id`, `account_id`).
pub type SpawnCallback = Arc<dyn Fn(u32, &SessionId, &AccountId) + Send + Sync>;

/// Configuration for a `PtySessionRunner` invocation.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub provider: ProviderKind,
    pub tier: ModelTier,
    pub session_id: SessionId,
    pub host_id: HostId,
    pub cwd: String,
    pub model: Option<String>,
    pub extra_args: Vec<String>,
    pub initial_prompt: Option<String>,
    pub handoff_dir: PathBuf,
    pub rows: u16,
    pub cols: u16,
    pub admission_timeout: Duration,
    pub lease_ttl_secs: u64,
    pub allow_model_fallback: bool,
    pub allow_cross_provider: bool,
    pub initial_queued_prompts: Vec<QueuedPrompt>,
}

impl RunnerConfig {
    /// Creates a sensible default configuration for `provider` in `cwd`.
    pub fn new(provider: ProviderKind, cwd: impl Into<String>) -> Self {
        let pid = std::process::id();
        let now = now_secs();
        let host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("HOST"))
            .unwrap_or_else(|_| "local".to_string());
        let handoff_dir = default_handoff_dir();

        Self {
            provider,
            tier: ModelTier::Frontier,
            session_id: SessionId(format!("vapor-{pid}-{now}")),
            host_id: HostId(host),
            cwd: cwd.into(),
            model: None,
            extra_args: Vec::new(),
            initial_prompt: None,
            handoff_dir,
            rows: 24,
            cols: 80,
            admission_timeout: Duration::from_secs(15),
            lease_ttl_secs: 300,
            allow_model_fallback: true,
            allow_cross_provider: true,
            initial_queued_prompts: Vec::new(),
        }
    }
}

/// Summary returned when a `PtySessionRunner` finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOutcome {
    pub exit_code: i32,
    pub swap_epoch: SwapEpoch,
    pub active_account_id: AccountId,
    pub active_provider: ProviderKind,
    pub handoff_receipts: Vec<HandoffReceipt>,
}

enum PtyEvent {
    Output(Vec<u8>),
    Eof,
}

struct LivePty {
    _master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    rx: mpsc::Receiver<PtyEvent>,
    screen: VtScreen,
    account: AccountRecord,
    provider: ProviderKind,
}

impl LivePty {
    fn spawn(
        spec: &SpawnSpec,
        account: AccountRecord,
        provider: ProviderKind,
        rows: u16,
        cols: u16,
        session_id: &SessionId,
    ) -> Result<Self, String> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("failed to open PTY pair: {e}"))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.argv);
        cmd.cwd(&spec.cwd);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.env("VAPOR_ACCOUNT_ID", &account.id.0);
        cmd.env("VAPOR_SESSION_ID", &session_id.0);

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("failed to spawn `{}`: {e}", spec.program))?;

        // Drop the slave handle in the parent so master reads receive EOF when child exits.
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("failed to clone PTY reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("failed to take PTY writer: {e}"))?;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(PtyEvent::Eof);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(PtyEvent::Eof);
                        break;
                    }
                }
            }
        });

        Ok(Self {
            _master: pair.master,
            writer,
            child,
            rx,
            screen: VtScreen::new(
                usize::from(rows.max(1)),
                usize::from(cols.max(1)),
                SCREEN_SCROLLBACK,
            ),
            account,
            provider,
        })
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let collapsed = collapse_prompt_line(line);
        self.writer
            .write_all(collapsed.as_bytes())
            .and_then(|()| self.writer.write_all(b"\r"))
            .and_then(|()| self.writer.flush())
            .map_err(|e| format!("failed to write prompt to PTY: {e}"))
    }

    fn kill_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs a provider CLI inside a `portable-pty` pair and performs seamless in-place
/// account rotations whenever the VT screen classifier detects a usage limit.
pub struct PtySessionRunner<T: PoolTransport> {
    config: RunnerConfig,
    transport: T,
    spawn_customizer: Option<SpawnCustomizer>,
    on_handoff: Option<HandoffCallback>,
    on_event: Option<EventCallback>,
    on_claim_reset: Option<ClaimResetCallback>,
    on_spawn: Option<SpawnCallback>,
}

impl<T: PoolTransport> PtySessionRunner<T> {
    pub fn new(config: RunnerConfig, transport: T) -> Self {
        Self {
            config,
            transport,
            spawn_customizer: None,
            on_handoff: None,
            on_event: None,
            on_claim_reset: None,
            on_spawn: None,
        }
    }

    /// Attaches a customizer applied to every `SpawnSpec` before spawning.
    pub fn with_spawn_customizer<F>(mut self, f: F) -> Self
    where
        F: Fn(&AccountRecord, SpawnSpec) -> SpawnSpec + Send + Sync + 'static,
    {
        self.spawn_customizer = Some(Arc::new(f));
        self
    }

    /// Attaches a callback invoked when an in-place swap commits a `HandoffReceipt`.
    pub fn with_handoff_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(&HandoffReceipt) + Send + Sync + 'static,
    {
        self.on_handoff = Some(Arc::new(f));
        self
    }

    /// Attaches a callback invoked for session lifecycle `PoolEvent`s.
    pub fn with_event_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(PoolEvent) + Send + Sync + 'static,
    {
        self.on_event = Some(Arc::new(f));
        self
    }

    /// Attaches a callback used to attempt inline earned-reset redemption (e.g., Codex).
    pub fn with_claim_reset_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(&AccountRecord) -> Option<ClaimResetResponse> + Send + Sync + 'static,
    {
        self.on_claim_reset = Some(Arc::new(f));
        self
    }

    /// Attaches a callback invoked right after the initial child PTY spawns.
    pub fn with_spawn_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(u32, &SessionId, &AccountId) + Send + Sync + 'static,
    {
        self.on_spawn = Some(Arc::new(f));
        self
    }

    fn emit_event(&self, event: PoolEvent) {
        if let Some(cb) = &self.on_event {
            cb(event);
        }
    }

    /// Runs interactively attached to the current process's stdin and stdout.
    pub fn run_interactive(self) -> Result<SessionOutcome, String> {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 1024];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if in_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        self.run_with_writer(io::stdout(), Some(in_rx))
    }

    /// Runs the PTY session forwarding all host terminal output (including OSC 7501
    /// and swap banners) into `host_out`.
    pub fn run_with_writer<W: Write>(
        self,
        mut host_out: W,
        host_in: Option<mpsc::Receiver<Vec<u8>>>,
    ) -> Result<SessionOutcome, String> {
        let initial_req = AcquireLeaseRequest {
            session_id: self.config.session_id.clone(),
            host_id: self.config.host_id.clone(),
            provider: self.config.provider,
            tier: self.config.tier,
            exclude_accounts: Vec::new(),
            allow_model_fallback: self.config.allow_model_fallback,
            allow_cross_provider: self.config.allow_cross_provider,
            has_queued_images: self
                .config
                .initial_queued_prompts
                .iter()
                .any(|p| p.has_images),
            ttl_secs: self.config.lease_ttl_secs,
        };

        let initial_lease = self.transport.acquire_lease(initial_req)?.ok_or_else(|| {
            format!(
                "no eligible account available in pool for provider `{}`",
                self.config.provider.as_str()
            )
        })?;

        let initial_account = self.find_account(&initial_lease.account_id)?;
        let initial_spec = self.build_spawn_spec(&initial_account, true)?;

        let mut active = LivePty::spawn(
            &initial_spec,
            initial_account,
            initial_lease.provider,
            self.config.rows,
            self.config.cols,
            &self.config.session_id,
        )?;

        if let Some(cb) = &self.on_spawn {
            let pid = active.child.process_id().unwrap_or_else(std::process::id);
            cb(pid, &self.config.session_id, &active.account.id);
        }

        let started_at_secs = now_secs();
        let started_instant = Instant::now();
        self.emit_event(PoolEvent::SessionStarted {
            session_id: self.config.session_id.clone(),
            account_id: active.account.id.clone(),
            provider: active.provider,
            cwd: self.config.cwd.clone(),
            started_at_secs,
        });

        let mut rotation = InPlaceRotation::new(Some(initial_lease));
        for prompt in &self.config.initial_queued_prompts {
            let _ = rotation.step(RotationInput::UserQueuedPrompt {
                prompt: prompt.clone(),
            });
        }

        let mut pending_pty: Option<LivePty> = None;
        let mut handoff_receipts: Vec<HandoffReceipt> = Vec::new();
        let mut last_osc_status: Option<ProgramStatus> = None;
        let mut suppressed_limit_epoch: Option<u64> = None;
        let mut reset_tried_epoch: Option<u64> = None;
        let mut reset_redeemed_active = false;

        emit_osc(
            &mut host_out,
            ProgramStatus::Working,
            &format!("Running on {}", active.account.label),
            &mut last_osc_status,
        )?;

        let exit_code = loop {
            // Forward any host stdin bytes to the active PTY.
            if let Some(in_rx) = &host_in {
                while let Ok(bytes) = in_rx.try_recv() {
                    let _ = active.writer.write_all(&bytes);
                    let _ = active.writer.flush();
                }
            }

            match active.rx.recv_timeout(POLL_INTERVAL) {
                Ok(PtyEvent::Output(chunk)) => {
                    host_out
                        .write_all(&chunk)
                        .and_then(|()| host_out.flush())
                        .map_err(|e| format!("failed to write host output: {e}"))?;
                    active.screen.feed(&chunk);

                    let cls = classify(to_vt_provider(active.provider), &active.screen);
                    let limit_reason = is_limit_state(cls);
                    if limit_reason.is_none() {
                        reset_redeemed_active = false;
                    }
                    if let Some(status) = osc_status_for_screen(cls)
                        && last_osc_status != Some(status)
                        && !(reset_redeemed_active && status == ProgramStatus::Blocked)
                    {
                        let msg = if status == ProgramStatus::Blocked {
                            limit_reason.unwrap_or("Blocked")
                        } else {
                            ""
                        };
                        emit_osc(&mut host_out, status, msg, &mut last_osc_status)?;
                    }

                    if rotation.phase() == RotationPhase::Running
                        && !reset_redeemed_active
                        && let Some(reason) = limit_reason
                        && suppressed_limit_epoch != Some(active.screen.screen_epoch())
                    {
                        let screen_epoch = active.screen.screen_epoch();
                        self.emit_event(PoolEvent::LimitHit {
                            session_id: self.config.session_id.clone(),
                            account_id: active.account.id.clone(),
                            provider: active.provider,
                            reason: reason.to_string(),
                        });

                        // Inline Codex earned-reset redemption: try claiming before rotating.
                        let earned_reset_hint = active
                            .account
                            .usage
                            .as_ref()
                            .is_some_and(|u| u.earned_reset_available);
                        if active.provider == ProviderKind::Codex
                            && (earned_reset_hint || self.on_claim_reset.is_some())
                            && reset_tried_epoch != Some(screen_epoch)
                            && let Some(cb) = &self.on_claim_reset
                        {
                            reset_tried_epoch = Some(screen_epoch);
                            if let Some(resp) = cb(&active.account)
                                && resp.status == ClaimResetStatus::Restored
                            {
                                let banner = format!(
                                    "\r\n── Earned reset redeemed on {} ──\r\n",
                                    active.account.label
                                );
                                host_out
                                    .write_all(banner.as_bytes())
                                    .and_then(|()| host_out.flush())
                                    .map_err(|e| {
                                        format!("failed to write earned-reset banner: {e}")
                                    })?;
                                emit_osc_force(
                                    &mut host_out,
                                    ProgramStatus::Working,
                                    &format!("Earned reset redeemed on {}", active.account.label),
                                    &mut last_osc_status,
                                )?;
                                suppressed_limit_epoch = Some(screen_epoch);
                                reset_redeemed_active = true;
                                continue;
                            }
                        }

                        // Ensure OSC 7501 blocked is emitted before transitioning to rotation.
                        emit_osc_force(
                            &mut host_out,
                            ProgramStatus::Blocked,
                            reason,
                            &mut last_osc_status,
                        )?;

                        let (effects, _trace) = rotation.step(RotationInput::LimitDetected {
                            now_secs: now_secs(),
                            watermark: None,
                            reason: reason.to_string(),
                        });

                        let swapped = self.drive_rotation_effects(
                            effects,
                            &mut rotation,
                            &mut active,
                            &mut pending_pty,
                            &mut host_out,
                            &mut last_osc_status,
                            &mut handoff_receipts,
                        )?;

                        if swapped {
                            suppressed_limit_epoch = None;
                            reset_tried_epoch = None;
                            reset_redeemed_active = false;
                        } else {
                            suppressed_limit_epoch = Some(active.screen.screen_epoch());
                        }
                    }
                }
                Ok(PtyEvent::Eof) => {
                    let code = active
                        .child
                        .wait()
                        .map(|status| i32::try_from(status.exit_code()).unwrap_or(1))
                        .unwrap_or(1);
                    break code;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Check if the child exited without closing yet.
                    if let Ok(Some(status)) = active.child.try_wait() {
                        // Drain remaining buffered output before exiting.
                        while let Ok(PtyEvent::Output(chunk)) = active.rx.try_recv() {
                            let _ = host_out.write_all(&chunk);
                            let _ = host_out.flush();
                            active.screen.feed(&chunk);
                        }
                        break i32::try_from(status.exit_code()).unwrap_or(1);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let code = active
                        .child
                        .wait()
                        .map(|status| i32::try_from(status.exit_code()).unwrap_or(1))
                        .unwrap_or(1);
                    break code;
                }
            }
        };

        if let Some(mut rep) = pending_pty.take() {
            rep.kill_and_reap();
        }

        if let Some(active_lease) = rotation.active_lease() {
            let _ = self.transport.release_lease(active_lease.token);
        }

        let final_status = if exit_code == 0 {
            ProgramStatus::Done
        } else {
            ProgramStatus::Error
        };
        let _ = emit_osc_force(
            &mut host_out,
            final_status,
            &format!("Exited with status {exit_code}"),
            &mut last_osc_status,
        );

        let duration_secs = started_instant.elapsed().as_secs();
        let transcript_path =
            discover_latest_transcript(&active.account, active.provider, &self.config.cwd);
        self.emit_event(PoolEvent::SessionEnded {
            session_id: self.config.session_id.clone(),
            account_id: active.account.id.clone(),
            provider: active.provider,
            cwd: self.config.cwd.clone(),
            exit_code,
            transcript_path,
            duration_secs,
        });

        Ok(SessionOutcome {
            exit_code,
            swap_epoch: rotation.swap_epoch(),
            active_account_id: active.account.id.clone(),
            active_provider: active.provider,
            handoff_receipts,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_rotation_effects<W: Write>(
        &self,
        initial_effects: Vec<RotationEffect>,
        rotation: &mut InPlaceRotation,
        active: &mut LivePty,
        pending_pty: &mut Option<LivePty>,
        host_out: &mut W,
        last_osc_status: &mut Option<ProgramStatus>,
        handoff_receipts: &mut Vec<HandoffReceipt>,
    ) -> Result<bool, String> {
        let mut queue: VecDeque<RotationEffect> = initial_effects.into();
        let mut swapped = false;

        while let Some(effect) = queue.pop_front() {
            match effect {
                RotationEffect::EmitOsc7501 { status, message } => {
                    emit_osc_force(
                        host_out,
                        map_osc_status(status),
                        message.as_deref().unwrap_or(""),
                        last_osc_status,
                    )?;
                }

                RotationEffect::ShowInlineNotice { text } => {
                    let notice = format!("\r\n[vapor] {text}\r\n");
                    host_out
                        .write_all(notice.as_bytes())
                        .and_then(|()| host_out.flush())
                        .map_err(|e| format!("failed to write inline notice: {e}"))?;
                }

                RotationEffect::ReleaseLease { lease_token } => {
                    let _ = self.transport.release_lease(lease_token);
                }

                RotationEffect::RequestReplacementLease { exclude } => {
                    let req = AcquireLeaseRequest {
                        session_id: self.config.session_id.clone(),
                        host_id: self.config.host_id.clone(),
                        provider: active.provider,
                        tier: self.config.tier,
                        exclude_accounts: exclude,
                        allow_model_fallback: self.config.allow_model_fallback,
                        allow_cross_provider: self.config.allow_cross_provider,
                        has_queued_images: rotation.queued_prompts().iter().any(|p| p.has_images),
                        ttl_secs: self.config.lease_ttl_secs,
                    };

                    match self.transport.acquire_lease(req) {
                        Ok(Some(new_lease)) => {
                            let target_account = match self.find_account(&new_lease.account_id) {
                                Ok(acc) => acc,
                                Err(err) => {
                                    let _ = self.transport.release_lease(new_lease.token);
                                    let (next, _) =
                                        rotation.step(RotationInput::NoAccountAvailable {
                                            now_secs: now_secs(),
                                            reason: err,
                                        });
                                    queue.extend(next);
                                    continue;
                                }
                            };

                            let adapter = adapter_for(active.provider);
                            let screen_tail = active.screen.tail_text(80);
                            match adapter.build_handoff(
                                &self.config.session_id,
                                &self.config.cwd,
                                &active.account,
                                &target_account,
                                &screen_tail,
                                &self.config.handoff_dir,
                            ) {
                                Ok(handoff) => {
                                    let (next, _) =
                                        rotation.step(RotationInput::ReplacementLeased {
                                            now_secs: now_secs(),
                                            lease: new_lease,
                                            handoff,
                                        });
                                    queue.extend(next);
                                }
                                Err(err) => {
                                    let _ = self.transport.release_lease(new_lease.token);
                                    let (next, _) =
                                        rotation.step(RotationInput::NoAccountAvailable {
                                            now_secs: now_secs(),
                                            reason: format!("handoff staging failed: {err}"),
                                        });
                                    queue.extend(next);
                                }
                            }
                        }
                        Ok(None) => {
                            let (next, _) = rotation.step(RotationInput::NoAccountAvailable {
                                now_secs: now_secs(),
                                reason: "all eligible accounts exhausted".to_string(),
                            });
                            queue.extend(next);
                        }
                        Err(err) => {
                            let (next, _) = rotation.step(RotationInput::NoAccountAvailable {
                                now_secs: now_secs(),
                                reason: err,
                            });
                            queue.extend(next);
                        }
                    }
                }

                RotationEffect::StageAndSpawnReplacement { lease, .. } => {
                    let target_account = self.find_account(&lease.account_id)?;
                    let spec = self.build_spawn_spec(&target_account, false)?;
                    let mut rep = LivePty::spawn(
                        &spec,
                        target_account,
                        lease.provider,
                        self.config.rows,
                        self.config.cols,
                        &self.config.session_id,
                    )?;

                    let admission =
                        wait_for_replacement_admission(&mut rep, self.config.admission_timeout);
                    *pending_pty = Some(rep);

                    let input = match admission {
                        AdmissionResult::Admitted => RotationInput::ReplacementAdmitted {
                            now_secs: now_secs(),
                        },
                        AdmissionResult::Limited(reason) => RotationInput::ReplacementLimited {
                            now_secs: now_secs(),
                            reason,
                        },
                        AdmissionResult::TimedOut => RotationInput::ReplacementTimedOut {
                            now_secs: now_secs(),
                        },
                    };
                    let (next, _) = rotation.step(input);
                    queue.extend(next);
                }

                RotationEffect::CheckOriginalBeforeStop => {
                    // Drain any freshly arrived output from Child A before deciding.
                    while let Ok(PtyEvent::Output(chunk)) = active.rx.try_recv() {
                        let _ = host_out.write_all(&chunk);
                        let _ = host_out.flush();
                        active.screen.feed(&chunk);
                    }

                    let still_limited =
                        is_limit_state(classify(to_vt_provider(active.provider), &active.screen))
                            .is_some();
                    let transcript_advanced = rotation
                        .watermark()
                        .map(|wm| !stage::watermark_unchanged(wm).unwrap_or(true))
                        .unwrap_or(false);
                    let quota_renewed = false;

                    let (next, _) = rotation.step(RotationInput::OriginalCheckResult {
                        now_secs: now_secs(),
                        still_limited,
                        transcript_advanced,
                        quota_renewed,
                    });
                    queue.extend(next);
                }

                RotationEffect::RetireUntypedReplacement {
                    lease_token,
                    discard_handoff_id,
                } => {
                    if let Some(mut rep) = pending_pty.take() {
                        rep.kill_and_reap();
                    }
                    if !discard_handoff_id.is_empty() {
                        let path =
                            stage::handoff_json_path(&self.config.handoff_dir, &discard_handoff_id);
                        let _ = std::fs::remove_file(path);
                    }
                    let _ = self.transport.release_lease(lease_token);
                }

                RotationEffect::ReleaseTypedReplacement { lease_token } => {
                    // KeepTypedReplacement: do not kill a replacement the user typed into.
                    let _ = pending_pty.take();
                    let _ = self.transport.release_lease(lease_token);
                }

                RotationEffect::CommitInPlaceSwap {
                    new_epoch,
                    new_lease,
                    deliver_prompts,
                    banner: _,
                } => {
                    let from_account = active.account.id.clone();

                    // Stop Child A and swap in Child B.
                    active.kill_and_reap();
                    let replacement = pending_pty
                        .take()
                        .ok_or_else(|| "missing replacement PTY during commit".to_string())?;
                    *active = replacement;

                    let banner_line =
                        format!("\r\n── Continued on {} ──\r\n", active.account.label);
                    host_out
                        .write_all(banner_line.as_bytes())
                        .and_then(|()| host_out.flush())
                        .map_err(|e| format!("failed to write swap banner: {e}"))?;

                    emit_osc_force(
                        host_out,
                        ProgramStatus::Working,
                        &format!("Continued on {}", active.account.label),
                        last_osc_status,
                    )?;

                    for prompt in &deliver_prompts {
                        active.write_line(&prompt.text)?;
                    }

                    let receipt = HandoffReceipt {
                        session_id: self.config.session_id.clone(),
                        swap_epoch: new_epoch,
                        from_account,
                        to_account: new_lease.account_id.clone(),
                        to_provider: new_lease.provider,
                        committed_at_secs: now_secs(),
                    };
                    self.emit_event(PoolEvent::HandoffCommitted(receipt.clone()));
                    if let Some(cb) = &self.on_handoff {
                        cb(&receipt);
                    }
                    handoff_receipts.push(receipt);
                    swapped = true;
                }
            }
        }

        Ok(swapped)
    }

    fn find_account(&self, id: &AccountId) -> Result<AccountRecord, String> {
        let accounts = self.transport.list_accounts()?;
        accounts
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| format!("account `{}` not found in pool", id.0))
    }

    fn build_spawn_spec(
        &self,
        account: &AccountRecord,
        include_initial_prompt: bool,
    ) -> Result<SpawnSpec, String> {
        let adapter = adapter_for(account.provider);
        let mut extra = self.config.extra_args.clone();
        if include_initial_prompt
            && let Some(prompt) = self
                .config
                .initial_prompt
                .as_deref()
                .filter(|p| !p.trim().is_empty())
        {
            extra.push("--".to_string());
            extra.push(prompt.to_string());
        }
        let spec = adapter.build_spawn_spec(
            account,
            &self.config.cwd,
            self.config.model.as_deref(),
            &extra,
        )?;
        Ok(match &self.spawn_customizer {
            Some(customizer) => customizer(account, spec),
            None => spec,
        })
    }
}

enum AdmissionResult {
    Admitted,
    Limited(String),
    TimedOut,
}

fn wait_for_replacement_admission(rep: &mut LivePty, timeout: Duration) -> AdmissionResult {
    let deadline = Instant::now() + timeout;
    let mut trust_ack_sent = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return AdmissionResult::TimedOut;
        }
        let remaining = deadline.saturating_duration_since(now).min(POLL_INTERVAL);

        match rep.rx.recv_timeout(remaining) {
            Ok(PtyEvent::Output(chunk)) => {
                rep.screen.feed(&chunk);
                let cls = classify(to_vt_provider(rep.provider), &rep.screen);
                if is_trust_dialog(cls) && !trust_ack_sent {
                    let _ = rep.writer.write_all(b"y\r");
                    let _ = rep.writer.flush();
                    trust_ack_sent = true;
                } else if let Some(reason) = is_limit_state(cls) {
                    return AdmissionResult::Limited(reason.to_string());
                } else if is_admitted_state(cls) {
                    return AdmissionResult::Admitted;
                }
            }
            Ok(PtyEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return AdmissionResult::TimedOut;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn to_vt_provider(provider: ProviderKind) -> vapor_vt::ProviderKind {
    match provider {
        ProviderKind::Claude => vapor_vt::ProviderKind::ClaudeCode,
        ProviderKind::Codex => vapor_vt::ProviderKind::Codex,
        ProviderKind::Antigravity => vapor_vt::ProviderKind::Antigravity,
    }
}

fn map_osc_status(status: OscStatus) -> ProgramStatus {
    match status {
        OscStatus::Idle => ProgramStatus::Idle,
        OscStatus::Working => ProgramStatus::Working,
        OscStatus::Blocked => ProgramStatus::Blocked,
        OscStatus::Done => ProgramStatus::Done,
        OscStatus::Error => ProgramStatus::Error,
    }
}

fn is_limit_state(cls: ScreenClassification) -> Option<&'static str> {
    match cls {
        ScreenClassification::ClaudeCode(ClaudeCodeState::LimitDialog) => {
            Some("Claude usage limit reached")
        }
        ScreenClassification::ClaudeCode(ClaudeCodeState::ClientResetWait) => {
            Some("Claude waiting for usage reset")
        }
        ScreenClassification::Codex(CodexState::UsageLimitRefusal) => {
            Some("Codex usage limit reached")
        }
        _ => None,
    }
}

fn is_admitted_state(cls: ScreenClassification) -> bool {
    matches!(
        cls,
        ScreenClassification::ClaudeCode(ClaudeCodeState::EmptyInputBox)
            | ScreenClassification::Codex(CodexState::EmptyInputBox)
            | ScreenClassification::Antigravity(AntigravityState::EmptyInputBox)
    )
}

fn is_trust_dialog(cls: ScreenClassification) -> bool {
    matches!(
        cls,
        ScreenClassification::ClaudeCode(ClaudeCodeState::FolderTrustDialog)
            | ScreenClassification::Antigravity(AntigravityState::WorkspaceTrustDialog)
    )
}

fn osc_status_for_screen(cls: ScreenClassification) -> Option<ProgramStatus> {
    match cls {
        ScreenClassification::ClaudeCode(ClaudeCodeState::Working)
        | ScreenClassification::Codex(CodexState::Working)
        | ScreenClassification::Antigravity(AntigravityState::Working) => {
            Some(ProgramStatus::Working)
        }
        ScreenClassification::ClaudeCode(ClaudeCodeState::EmptyInputBox)
        | ScreenClassification::Codex(CodexState::EmptyInputBox)
        | ScreenClassification::Antigravity(AntigravityState::EmptyInputBox) => {
            Some(ProgramStatus::Idle)
        }
        ScreenClassification::ClaudeCode(
            ClaudeCodeState::LimitDialog
            | ClaudeCodeState::ClientResetWait
            | ClaudeCodeState::FolderTrustDialog,
        )
        | ScreenClassification::Codex(CodexState::UsageLimitRefusal)
        | ScreenClassification::Antigravity(
            AntigravityState::WorkspaceTrustDialog | AntigravityState::CommandApprovalPrompt,
        ) => Some(ProgramStatus::Blocked),
        ScreenClassification::ClaudeCode(ClaudeCodeState::Unknown)
        | ScreenClassification::Codex(CodexState::Unknown)
        | ScreenClassification::Antigravity(AntigravityState::Unknown) => None,
    }
}

fn emit_osc<W: Write>(
    out: &mut W,
    status: ProgramStatus,
    message: &str,
    last: &mut Option<ProgramStatus>,
) -> Result<(), String> {
    if *last == Some(status) {
        return Ok(());
    }
    emit_osc_force(out, status, message, last)
}

fn emit_osc_force<W: Write>(
    out: &mut W,
    status: ProgramStatus,
    message: &str,
    last: &mut Option<ProgramStatus>,
) -> Result<(), String> {
    let seq = encode_osc_7501(status, message);
    out.write_all(seq.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| format!("failed to write OSC 7501 sequence: {e}"))?;
    *last = Some(status);
    Ok(())
}

fn collapse_prompt_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn default_handoff_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".local")
        .join("state")
        .join("vapor")
        .join("handoffs")
}

fn discover_latest_transcript(
    account: &AccountRecord,
    provider: ProviderKind,
    cwd: &str,
) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match provider {
        ProviderKind::Claude => {
            let config_dir = account
                .config_dir
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
                .or_else(|| home.map(|h| h.join(".claude")))?;
            claude::find_latest_transcript(&config_dir, cwd)
                .map(|p| p.to_string_lossy().into_owned())
        }
        ProviderKind::Codex => {
            let codex_home = account
                .config_dir
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
                .or_else(|| home.map(|h| h.join(".codex")))?;
            codex::find_latest_rollout(&codex_home).map(|p| p.to_string_lossy().into_owned())
        }
        ProviderKind::Antigravity => None,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::client::LocalPoolStore;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use vapor_proto::{AccountReadiness, UsageSnapshot};

    static SWAP_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = SWAP_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-swap-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).expect("write script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }

    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl BufWriter {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn codex_account(
        id: &str,
        label: &str,
        config_dir: &Path,
        earned_reset: bool,
    ) -> AccountRecord {
        AccountRecord {
            id: AccountId(id.to_string()),
            label: label.to_string(),
            provider: ProviderKind::Codex,
            pinned_host: None,
            config_dir: Some(config_dir.to_string_lossy().into_owned()),
            readiness: AccountReadiness::Ready,
            usage: Some(UsageSnapshot {
                observed_at_secs: 100,
                five_hour: None,
                weekly: None,
                groups: vec![],
                earned_reset_available: earned_reset,
            }),
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    #[test]
    fn codex_inline_earned_reset_skips_rotation_and_emits_lifecycle_events() {
        let dir = unique_temp_dir("codex-reset");
        let cfg_a = dir.join("codex-a");
        let cfg_b = dir.join("codex-b");
        let rollout_dir = cfg_a.join("sessions").join("2026");
        fs::create_dir_all(&rollout_dir).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();
        let rollout_file = rollout_dir.join("rollout-1.jsonl");
        fs::write(&rollout_file, "{}\n").unwrap();

        let script = dir.join("mock_codex.sh");
        write_script(
            &script,
            "#!/bin/sh\n\
             printf \"You've hit your usage limit for Codex\\r\\n\"\n\
             sleep 0.1\n\
             printf \"Continuing after reset\\r\\n\"\n\
             exit 0\n",
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(codex_account("codex:a", "Codex A", &cfg_a, true))
            .unwrap();
        store
            .upsert_account(codex_account("codex:b", "Codex B", &cfg_b, false))
            .unwrap();

        let mut config = RunnerConfig::new(ProviderKind::Codex, dir.to_string_lossy().as_ref());
        config.session_id = SessionId("codex-reset-sess".to_string());
        config.handoff_dir = dir.join("handoffs");

        let events: Arc<Mutex<Vec<PoolEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let claim_calls = Arc::new(AtomicUsize::new(0));
        let claim_calls_cb = Arc::clone(&claim_calls);
        let script_str = script.to_string_lossy().into_owned();

        let out = BufWriter::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |_acc, mut spec| {
                spec.program = script_str.clone();
                spec.argv.clear();
                spec
            })
            .with_event_callback(move |ev| {
                events_cb.lock().unwrap().push(ev);
            })
            .with_claim_reset_callback(move |acc| {
                claim_calls_cb.fetch_add(1, Ordering::SeqCst);
                Some(ClaimResetResponse {
                    account_id: acc.id.clone(),
                    provider: acc.provider,
                    status: ClaimResetStatus::Restored,
                    reason: Some("redeemed".into()),
                    claim_url: None,
                    source: "native:codex".into(),
                })
            })
            .run_with_writer(out.clone(), None)
            .expect("runner should succeed");

        let captured = out.text();
        assert_eq!(outcome.exit_code, 0, "output:\n{captured}");
        assert_eq!(
            outcome.swap_epoch,
            SwapEpoch(0),
            "rotation should be skipped"
        );
        assert_eq!(outcome.active_account_id, AccountId("codex:a".into()));
        assert_eq!(claim_calls.load(Ordering::SeqCst), 1);
        assert!(
            captured.contains("── Earned reset redeemed on Codex A ──"),
            "expected earned reset banner in:\n{captured}"
        );
        assert!(
            captured.contains("\x1b]7501;working;Earned reset redeemed on Codex A"),
            "expected OSC 7501 working after reset in:\n{captured}"
        );

        let recorded = events.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|e| matches!(e, PoolEvent::SessionStarted { .. })),
            "expected SessionStarted event: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|e| matches!(e, PoolEvent::LimitHit { .. })),
            "expected LimitHit event: {recorded:?}"
        );
        let ended = recorded.iter().find_map(|e| match e {
            PoolEvent::SessionEnded {
                exit_code,
                transcript_path,
                ..
            } => Some((*exit_code, transcript_path.clone())),
            _ => None,
        });
        assert_eq!(
            ended,
            Some((0, Some(rollout_file.to_string_lossy().into_owned())))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn initial_prompt_only_on_first_spawn_and_handoff_emits_pool_event() {
        let dir = unique_temp_dir("initial-prompt-handoff");
        let cfg_a = dir.join("claude-a");
        let cfg_b = dir.join("claude-b");
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();

        let script_a = dir.join("mock_a.sh");
        write_script(
            &script_a,
            "#!/bin/sh\n\
             printf \"You've hit your usage limit for Codex\\r\\n\"\n\
             while IFS= read -r line; do :; done\n",
        );

        // Admission precedes retiring A; B must stay alive until it receives
        // the handoff instead of racing the runner with a fixed exit timer.
        let script_b = dir.join("mock_b.sh");
        write_script(
            &script_b,
            "#!/bin/sh\n\
             printf \"\\r\\n› \\r\\n\"\n\
             IFS= read -r line || exit 1\n\
             printf \"RECEIVED_HANDOFF: %s\\r\\n\" \"$line\"\n\
             exit 0\n",
        );

        let store = LocalPoolStore::in_memory();
        store
            .upsert_account(codex_account("codex:a", "Codex A", &cfg_a, false))
            .unwrap();
        store
            .upsert_account(codex_account("codex:b", "Codex B", &cfg_b, false))
            .unwrap();

        let mut config = RunnerConfig::new(ProviderKind::Codex, dir.to_string_lossy().as_ref());
        config.session_id = SessionId("prompt-handoff-sess".to_string());
        config.handoff_dir = dir.join("handoffs");
        config.initial_prompt = Some("--flag-like prompt text".to_string());

        type RecordedArgvs = Arc<Mutex<Vec<(String, Vec<String>)>>>;
        let observed_argvs: RecordedArgvs = Arc::new(Mutex::new(Vec::new()));
        let observed_argvs_cb = Arc::clone(&observed_argvs);
        let events: Arc<Mutex<Vec<PoolEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let script_a_str = script_a.to_string_lossy().into_owned();
        let script_b_str = script_b.to_string_lossy().into_owned();

        let out = BufWriter::default();
        let outcome = PtySessionRunner::new(config, store)
            .with_spawn_customizer(move |acc, mut spec| {
                observed_argvs_cb
                    .lock()
                    .unwrap()
                    .push((acc.id.0.clone(), spec.argv.clone()));
                spec.program = if acc.id.0 == "codex:a" {
                    script_a_str.clone()
                } else {
                    script_b_str.clone()
                };
                spec.argv.clear();
                spec
            })
            .with_event_callback(move |ev| {
                events_cb.lock().unwrap().push(ev);
            })
            .run_with_writer(out.clone(), None)
            .expect("runner should complete handoff");

        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.swap_epoch, SwapEpoch(1));
        assert_eq!(outcome.active_account_id, AccountId("codex:b".into()));
        assert!(
            out.text().contains("RECEIVED_HANDOFF: "),
            "replacement must acknowledge the handoff before exiting"
        );

        let argvs = observed_argvs.lock().unwrap();
        assert_eq!(argvs.len(), 2, "expected initial + replacement spawn");
        assert_eq!(
            argvs[0].1,
            vec!["--".to_string(), "--flag-like prompt text".to_string()],
            "initial spawn must receive [--, initial_prompt]"
        );
        assert!(
            argvs[1].1.is_empty(),
            "replacement spawn must NEVER receive initial_prompt: {:?}",
            argvs[1].1
        );

        let recorded = events.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|e| matches!(e, PoolEvent::HandoffCommitted(r) if r.to_account == AccountId("codex:b".into()))),
            "expected HandoffCommitted PoolEvent: {recorded:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
