//! In-place PTY swap engine (`PtySessionRunner`) driving `portable-pty`,
//! `vapor-vt`, `vapor-core::InPlaceRotation`, and `vapor-providers`.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vapor_core::contracts::{
    OscStatus, PoolTransport, RotationEffect, RotationInput, RotationPhase, SpawnSpec,
};
use vapor_core::rotation::InPlaceRotation;
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, AttentionKind, ClaimResetResponse,
    ClaimResetStatus, HandoffReceipt, HostId, LeaseToken, ModelTier, PoolEvent, ProviderKind,
    QueuedPrompt, SessionId, SwapEpoch,
};
use vapor_providers::conversation::session_conversation;
use vapor_providers::interrupted::{
    ContinuationPolicy, DEFAULT_TAIL_BYTES, TurnFailure, claude_turn_failure, codex_turn_failure,
    read_tail,
};
use vapor_providers::{adapter_for, claude, codex, stage};
use vapor_vt::{
    AntigravityState, CAPABILITY_REPLY, ClaudeCodeState, CodexState, FolderQuestion, ProgramStatus,
    ScreenClassification, StatusFrame, VtScreen, classify, encode_osc_7501, read_folder_question,
};

use crate::autopilot::{
    Continuation, ContinueAction, FolderAnswerer, Observed, Pace, Status, StatusTracker, TermModes,
};
use crate::host_tty::{self, RawModeGuard, TermSize};
use crate::title::TitleWatch;

const SCREEN_SCROLLBACK: usize = 256;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How often the interactive loop checks whether the host terminal was resized.
const RESIZE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Writer half of a child PTY, shared between the session loop and the host-input thread.
type SharedPtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Reports the current host terminal size, or `None` when it is unknown.
pub type SizeSource = Arc<dyn Fn() -> Option<TermSize> + Send + Sync>;

/// Routes host keystrokes straight to whichever child PTY is active, so typing never waits
/// on the session loop's output poll, and remembers when a person last typed.
#[derive(Clone)]
struct InputRouter {
    target: Arc<Mutex<SharedPtyWriter>>,
    started: Instant,
    last_typed_ms: Arc<AtomicU64>,
}

impl InputRouter {
    fn new(target: SharedPtyWriter) -> Self {
        Self {
            target: Arc::new(Mutex::new(target)),
            started: Instant::now(),
            last_typed_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn retarget(&self, target: SharedPtyWriter) {
        if let Ok(mut current) = self.target.lock() {
            *current = target;
        }
    }

    fn forward(&self, bytes: &[u8]) {
        if !is_terminal_report(bytes) {
            let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.last_typed_ms.store(elapsed.max(1), Ordering::Relaxed);
        }
        let Ok(target) = self.target.lock().map(|t| Arc::clone(&t)) else {
            return;
        };
        if let Ok(mut writer) = target.lock() {
            let _ = writer.write_all(bytes);
            let _ = writer.flush();
        };
    }

    /// Time since a person last typed into the session, or `None` if they never have.
    fn since_last_typed(&self) -> Option<Duration> {
        let at = self.last_typed_ms.load(Ordering::Relaxed);
        if at == 0 {
            return None;
        }
        let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(Duration::from_millis(now.saturating_sub(at)))
    }
}

/// Returns `true` when `bytes` holds only replies a terminal generates by itself: answers
/// to capability queries (`DA`, `XTVERSION`, kitty keyboard, `DECRPM`, cursor position,
/// colour and `OSC 7501` replies), focus events, and mouse reports. Those arrive on stdin
/// like keystrokes but say nothing about whether a person is typing.
fn is_terminal_report(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1B || i + 1 >= bytes.len() {
            return false;
        }
        match bytes[i + 1] {
            b'[' => {
                let params_start = i + 2;
                let mut j = params_start;
                while j < bytes.len() && (0x20..=0x3F).contains(&bytes[j]) {
                    j += 1;
                }
                let Some(&final_byte) = bytes.get(j) else {
                    return false;
                };
                let params = &bytes[params_start..j];
                let private = matches!(params.first(), Some(b'?' | b'>' | b'<'));
                let is_report = match final_byte {
                    // Focus in/out carry no parameters.
                    b'I' | b'O' => params.is_empty(),
                    // Device attributes, cursor position, mode reports, window reports.
                    b'c' | b'R' | b'y' | b't' | b'n' => true,
                    // Kitty keyboard flags reply (`CSI ? flags u`) and SGR mouse reports.
                    b'u' | b'M' | b'm' => private,
                    _ => false,
                };
                if !is_report {
                    return false;
                }
                i = j + 1;
            }
            b']' | b'P' | b'_' => {
                // String sequences end with BEL or ST (`ESC \`).
                let mut j = i + 2;
                let mut end = None;
                while j < bytes.len() {
                    if bytes[j] == 0x07 {
                        end = Some(j + 1);
                        break;
                    }
                    if bytes[j] == 0x1B && bytes.get(j + 1) == Some(&b'\\') {
                        end = Some(j + 2);
                        break;
                    }
                    j += 1;
                }
                let Some(end) = end else {
                    return false;
                };
                i = end;
            }
            _ => return false,
        }
    }
    true
}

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
    /// Answer the child's `OSC 7501 ; ?` capability query on the terminal's behalf. Set when
    /// the host terminal is not Rex, so provider CLIs still report blocked/working/idle and
    /// Vapor can supervise them without guessing from the screen.
    pub answer_status_query: bool,
    /// Answer the question a client asks at launch about working in the session's own
    /// folder. Never answers for another folder, or once a person has typed.
    pub auto_approve_folder: bool,
    /// Retype a turn that ended in a transient failure (an overloaded or unreachable API).
    pub auto_continue: bool,
    /// How long a failed turn waits before it is retried, and how often.
    pub continue_policy: ContinuationPolicy,
    /// How long supervision waits at each step. Shorten only for mock clients.
    pub pace: Pace,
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
            answer_status_query: false,
            auto_approve_folder: true,
            auto_continue: true,
            continue_policy: ContinuationPolicy::default(),
            pace: Pace::default(),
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
    trail_source: Option<crate::trail::NativeSource>,
    master: Box<dyn MasterPty + Send>,
    writer: SharedPtyWriter,
    child: Box<dyn Child + Send + Sync>,
    rx: mpsc::Receiver<PtyEvent>,
    screen: VtScreen,
    account: AccountRecord,
    provider: ProviderKind,
    /// Input modes the client has switched on, which decide how keys must be encoded.
    modes: TermModes,
    started: Instant,
    started_at: SystemTime,
    last_output: Instant,
    /// The client reports its own status (`OSC 7501`), and this is its latest report.
    native_status: bool,
    reported: Option<Status>,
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
        let collect = vapor_providers::trail::archive_path().is_ok()
            && crate::trail::local_subscription(spec, provider);
        let explicit_id = if collect && provider == ProviderKind::Claude {
            let options: Vec<_> = spec
                .argv
                .iter()
                .take_while(|s| *s != "--")
                .cloned()
                .collect();
            vapor_providers::trail::new_claude_id(&options)
        } else {
            None
        };
        if let Some(id) = &explicit_id {
            cmd.args(["--session-id", id]);
        }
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

        let trail_source = if collect {
            child
                .process_id()
                .zip(account.config_dir.as_ref())
                .and_then(|(pid, profile)| {
                    Some(crate::trail::NativeSource {
                        bin: spec.program.clone(),
                        profile_key: vapor_providers::trail::profile_key(Path::new(profile))?,
                        kind: provider,
                        profile: PathBuf::from(profile),
                        cwd: spec.cwd.clone(),
                        explicit_id,
                        pid,
                    })
                })
        } else {
            None
        };
        Ok(Self {
            trail_source,
            master: pair.master,
            writer: Arc::new(Mutex::new(writer)),
            child,
            rx,
            screen: VtScreen::new(
                usize::from(rows.max(1)),
                usize::from(cols.max(1)),
                SCREEN_SCROLLBACK,
            ),
            account,
            provider,
            modes: TermModes::default(),
            started: Instant::now(),
            started_at: SystemTime::now(),
            last_output: Instant::now(),
            native_status: false,
            reported: None,
        })
    }

    /// Takes in a chunk of the client's output: the screen model, its input modes, and its
    /// status reports. With `answer_query` the status-protocol capability query is answered
    /// on the terminal's behalf.
    fn absorb(&mut self, chunk: &[u8], answer_query: bool) {
        self.last_output = Instant::now();
        self.modes.feed(chunk);
        self.screen.feed(chunk);
        for frame in self.screen.take_status_frames() {
            match frame {
                StatusFrame::Query => {
                    if answer_query {
                        let _ = self.write_bytes(CAPABILITY_REPLY.as_bytes());
                    }
                }
                StatusFrame::Report(report) => {
                    self.native_status = true;
                    self.reported = Some(Status::from_report(&report));
                }
                StatusFrame::Clear { .. } => {
                    self.native_status = true;
                    self.reported = Some(Status::idle());
                }
            }
        }
    }

    fn write_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("PTY writer lock poisoned"))?;
        writer.write_all(bytes)?;
        writer.flush()
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let collapsed = collapse_prompt_line(line);
        self.write_bytes(collapsed.as_bytes())
            .and_then(|()| self.write_bytes(b"\r"))
            .map_err(|e| format!("failed to write prompt to PTY: {e}"))
    }

    /// Resizes the child's PTY (delivering `SIGWINCH`) and the mirrored screen model.
    fn resize(&mut self, size: TermSize) {
        let _ = self.master.resize(PtySize {
            rows: size.rows.max(1),
            cols: size.cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        });
        self.screen
            .resize(usize::from(size.rows.max(1)), usize::from(size.cols.max(1)));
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
    transport: Arc<T>,
    spawn_customizer: Option<SpawnCustomizer>,
    on_handoff: Option<HandoffCallback>,
    on_event: Option<EventCallback>,
    on_claim_reset: Option<ClaimResetCallback>,
    on_spawn: Option<SpawnCallback>,
    size_source: Option<SizeSource>,
    /// Size every child PTY is created with and kept at; follows the host terminal.
    size: Cell<TermSize>,
}

impl<T: PoolTransport + 'static> PtySessionRunner<T> {
    pub fn new(config: RunnerConfig, transport: T) -> Self {
        let size = TermSize {
            rows: config.rows.max(1),
            cols: config.cols.max(1),
        };
        Self {
            config,
            transport: Arc::new(transport),
            spawn_customizer: None,
            on_handoff: None,
            on_event: None,
            on_claim_reset: None,
            on_spawn: None,
            size_source: None,
            size: Cell::new(size),
        }
    }

    /// Attaches a source the session polls to follow host terminal resizes.
    pub fn with_size_source<F>(mut self, f: F) -> Self
    where
        F: Fn() -> Option<TermSize> + Send + Sync + 'static,
    {
        self.size_source = Some(Arc::new(f));
        self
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

    /// Attaches a callback invoked right after the initial child PTY spawns, and again after
    /// each account switch, with the wrapper's pid, the session and the active account.
    ///
    /// After a switch it runs once [`PoolEvent::HandoffCommitted`] has been handed to the
    /// event callback. A caller that forwards both to the daemon must keep that order.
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
    ///
    /// The host terminal is switched to raw mode for the lifetime of the session (and
    /// restored on return, panic, or a terminating signal) so keys and the terminal's replies
    /// to capability queries reach the child untouched, and the child PTY tracks the real
    /// terminal size.
    pub fn run_interactive(mut self) -> Result<SessionOutcome, String> {
        let raw_guard = match RawModeGuard::enter() {
            Ok(guard) => guard,
            Err(err) => {
                eprintln!("vapor: warning: could not switch the terminal to raw mode: {err}");
                None
            }
        };
        if let Some(size) = host_tty::current_size() {
            self.size.set(size);
        }
        if self.size_source.is_none() {
            self.size_source = Some(Arc::new(host_tty::current_size));
        }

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

        let outcome = self.run_with_writer(io::stdout(), Some(in_rx));
        drop(raw_guard);
        outcome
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
            self.size.get().rows,
            self.size.get().cols,
            &self.config.session_id,
        )?;

        // Keystrokes go straight from the host to the active child on their own thread.
        let router = InputRouter::new(Arc::clone(&active.writer));
        if let Some(in_rx) = host_in {
            let input = router.clone();
            std::thread::spawn(move || {
                while let Ok(bytes) = in_rx.recv() {
                    input.forward(&bytes);
                }
            });
        }

        // Report the wrapper's own pid: it lives for the whole session, while the provider
        // child is replaced on every account switch.
        if let Some(cb) = &self.on_spawn {
            cb(
                std::process::id(),
                &self.config.session_id,
                &active.account.id,
            );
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

        // A lease expires unless renewed; a session can outlive its first lease by days.
        let heartbeat = LeaseHeartbeat::start(
            Arc::clone(&self.transport),
            Duration::from_secs((self.config.lease_ttl_secs / 3).max(1)),
            self.config.lease_ttl_secs,
            initial_lease.token,
            self.config.session_id.clone(),
            active.trail_source.clone(),
        );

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
        let mut last_resize_check = Instant::now();

        // Supervision: answer the launch folder question, tell the daemon what the session
        // is doing, and continue a turn that failed transiently.
        let allowed_folders = allowed_folders(active.provider, &self.config.cwd);
        let mut answerer = FolderAnswerer::new(
            self.config.auto_approve_folder,
            allowed_folders.clone(),
            active.started,
            self.config.pace,
        );
        let mut tracker = StatusTracker::new(
            self.config.session_id.clone(),
            Instant::now(),
            self.config.pace,
        );
        let mut continuation =
            Continuation::new(self.config.auto_continue, unix_ms(active.started_at))
                .with_timing(self.config.continue_policy, self.config.pace);
        let mut failures = FailureReader::new(&active, &self.config.cwd);
        let mut view = ScreenView::default();
        // The client's window title names what the session is working on.
        let mut titles = TitleWatch::new(self.config.pace.title_report_pause);

        emit_osc(
            &mut host_out,
            ProgramStatus::Working,
            &format!("Running on {}", active.account.label),
            &mut last_osc_status,
        )?;

        let exit_code = loop {
            if last_resize_check.elapsed() >= RESIZE_POLL_INTERVAL {
                last_resize_check = Instant::now();
                if let Some(size) = self.size_source.as_ref().and_then(|source| source())
                    && size != self.size.get()
                {
                    self.size.set(size);
                    active.resize(size);
                    if let Some(rep) = pending_pty.as_mut() {
                        rep.resize(size);
                    }
                    // Rows cut or padded to the new width are not something the client
                    // drew. Read the screen as it now stands (nothing, until the client
                    // redraws) instead of acting on what was read at the old width.
                    view = ScreenView::read(&active);
                }
            }

            match active.rx.recv_timeout(POLL_INTERVAL) {
                Ok(PtyEvent::Output(chunk)) => {
                    host_out
                        .write_all(&chunk)
                        .and_then(|()| host_out.flush())
                        .map_err(|e| format!("failed to write host output: {e}"))?;
                    active.absorb(&chunk, self.config.answer_status_query);
                    titles.feed(&chunk);

                    view = ScreenView::read(&active);
                    let cls = view.classification;
                    let limit_reason = is_limit_state(cls);
                    if limit_reason.is_none() {
                        reset_redeemed_active = false;
                        if tracker.hold_kind() == Some(AttentionKind::Limit) {
                            tracker.set_hold(None);
                        }
                    }
                    // Once the child reports its own status (`OSC 7501`), it is the
                    // authority for working/idle/blocked; Vapor then only reports what the
                    // child cannot know.
                    // A launch question is not reported here: the wrapper may be about to
                    // answer it, and a host told "blocked" would announce a session that
                    // needs nobody. Supervision reports it once it is left to the person.
                    if !active.native_status
                        && let Some(status) = osc_status_for_screen(cls)
                        && last_osc_status != Some(status)
                        && !(reset_redeemed_active && status == ProgramStatus::Blocked)
                        && !(view.folder_question.is_some() && status == ProgramStatus::Blocked)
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
                            &router,
                        )?;

                        heartbeat.follow(
                            rotation.active_lease().map(|lease| lease.token),
                            active.trail_source.clone(),
                        );
                        if swapped {
                            suppressed_limit_epoch = None;
                            reset_tried_epoch = None;
                            reset_redeemed_active = false;
                            // A new client is on screen; it was admitted before the swap.
                            answerer = FolderAnswerer::finished(Instant::now());
                            continuation.client_replaced(unix_ms(active.started_at));
                            failures = FailureReader::new(&active, &self.config.cwd);
                            tracker.set_hold(None);
                            view = ScreenView::read(&active);
                        } else {
                            suppressed_limit_epoch = Some(active.screen.screen_epoch());
                            // The rotation may have taken in more of the client's output
                            // while it waited.
                            view = ScreenView::read(&active);
                            // Nothing to switch to: only a person can get this moving.
                            if is_limit_state(view.classification).is_some() {
                                tracker.set_hold(Some(Status::needs_you(
                                    AttentionKind::Limit,
                                    format!("{reason}. No other account is available."),
                                )));
                            }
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
                            active.absorb(&chunk, false);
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

            // ---- Supervision, on every pass: after output and on every quiet tick. ----
            let now = Instant::now();
            let typed_ago = router.since_last_typed();
            if let Some(key) = answerer.observe(
                now,
                view.folder_question.as_ref(),
                now.duration_since(active.last_output),
                typed_ago.is_some(),
                &active.modes,
            ) {
                let _ = active.write_bytes(key);
            }
            let answering = answerer.answering(now);

            if let Some(status) = active.reported.clone() {
                tracker.set_base(status);
            } else if !active.native_status
                && let Some(status) = screen_status(view.classification)
            {
                tracker.set_base(status);
            }
            // A folder question nobody is going to answer waits on the person, whatever
            // else the client reports.
            let folder_waits = view.folder_question.is_some() && !answering;
            if folder_waits
                && !active.native_status
                && last_osc_status != Some(ProgramStatus::Blocked)
            {
                emit_osc(
                    &mut host_out,
                    ProgramStatus::Blocked,
                    "Asking whether to work in this folder",
                    &mut last_osc_status,
                )?;
            }
            match tracker.hold_kind() {
                None if folder_waits => tracker.set_hold(Some(Status::needs_you(
                    AttentionKind::Permission,
                    "Asking whether to work in this folder",
                ))),
                // Not while the screen is waiting to be redrawn at a new width: the
                // question is unreadable then, not gone.
                Some(AttentionKind::Permission)
                    if !folder_waits && active.screen.drawn_since_resize() =>
                {
                    tracker.set_hold(None);
                }
                // A person who is typing, or a turn that is running, has taken it from here.
                Some(AttentionKind::Error)
                    if tracker.is_working()
                        || typed_ago.is_some_and(|ago| ago < Duration::from_secs(2)) =>
                {
                    tracker.set_hold(None);
                }
                _ => {}
            }

            let at_empty_prompt = view.at_empty_prompt
                && tracker.is_idle()
                && active.screen.frame_complete()
                && rotation.phase() == RotationPhase::Running;
            let now_ms = unix_ms(SystemTime::now());
            let last_typed_ms = typed_ago.map(|ago| {
                now_ms.saturating_sub(u64::try_from(ago.as_millis()).unwrap_or(u64::MAX))
            });
            let seen = Observed {
                now,
                now_ms,
                at_empty_prompt,
                working: tracker.is_working(),
                last_typed_ms,
                clear_to_submit: view.folder_question.is_none()
                    && osc_status_for_screen(view.classification) != Some(ProgramStatus::Blocked)
                    && tracker.is_idle()
                    && tracker.hold_kind().is_none()
                    && rotation.phase() == RotationPhase::Running,
            };
            match continuation.tick(seen, &active.modes, &mut || failures.read()) {
                ContinueAction::Type(bytes) => {
                    let _ = active.write_bytes(&bytes);
                }
                ContinueAction::GaveUp(summary) => tracker.set_hold(Some(Status::needs_you(
                    AttentionKind::Error,
                    format!("Stopped retrying after repeated errors: {summary}"),
                ))),
                ContinueAction::Nothing => {}
            }

            if let Some(event) = tracker.poll(now, now_secs(), answering) {
                self.emit_event(event);
            }
            if let Some(title) = titles.take_due(now) {
                self.emit_event(PoolEvent::SessionTitle {
                    session_id: self.config.session_id.clone(),
                    title,
                });
            }
        };
        drop(heartbeat);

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
        router: &InputRouter,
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
                        self.size.get().rows,
                        self.size.get().cols,
                        &self.config.session_id,
                    )?;

                    let replacement_folders = allowed_folders(rep.provider, &self.config.cwd);
                    let admission = wait_for_replacement_admission(
                        &mut rep,
                        self.config.admission_timeout,
                        FolderAnswerer::new(
                            self.config.auto_approve_folder,
                            replacement_folders,
                            Instant::now(),
                            self.config.pace,
                        ),
                    );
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
                        active.absorb(&chunk, false);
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
                    router.retarget(Arc::clone(&active.writer));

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
                    // After the handoff, never before: the daemon forgets a task's process
                    // when it hears of a switch, and has to be told again whose it is.
                    if let Some(cb) = &self.on_spawn {
                        cb(
                            std::process::id(),
                            &self.config.session_id,
                            &active.account.id,
                        );
                    }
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

/// Waits for a replacement client to reach an empty prompt. It is not attached to the host
/// terminal yet, so nothing but this loop can answer its capability query or the folder
/// question it asks at launch.
fn wait_for_replacement_admission(
    rep: &mut LivePty,
    timeout: Duration,
    mut answerer: FolderAnswerer,
) -> AdmissionResult {
    let deadline = Instant::now() + timeout;
    let mut view = ScreenView::default();

    loop {
        let now = Instant::now();
        if now >= deadline {
            return AdmissionResult::TimedOut;
        }
        let remaining = deadline.saturating_duration_since(now).min(POLL_INTERVAL);

        match rep.rx.recv_timeout(remaining) {
            Ok(PtyEvent::Output(chunk)) => {
                rep.absorb(&chunk, true);
                view = ScreenView::read(rep);
            }
            Ok(PtyEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return AdmissionResult::TimedOut;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        let now = Instant::now();
        if let Some(key) = answerer.observe(
            now,
            view.folder_question.as_ref(),
            now.duration_since(rep.last_output),
            false,
            &rep.modes,
        ) {
            let _ = rep.write_bytes(key);
        }
        if view.folder_question.is_some() {
            continue;
        }
        if let Some(reason) = is_limit_state(view.classification) {
            return AdmissionResult::Limited(reason.to_string());
        }
        if view.at_empty_prompt {
            return AdmissionResult::Admitted;
        }
    }
}

/// What the session loop reads off a client's screen each time it changes.
#[derive(Clone)]
struct ScreenView {
    classification: ScreenClassification,
    /// The folder question the client is waiting on, read structurally.
    folder_question: Option<FolderQuestion>,
    at_empty_prompt: bool,
}

impl Default for ScreenView {
    fn default() -> Self {
        Self {
            classification: ScreenClassification::ClaudeCode(ClaudeCodeState::Unknown),
            folder_question: None,
            at_empty_prompt: false,
        }
    }
}

impl ScreenView {
    fn read(pty: &LivePty) -> Self {
        let provider = to_vt_provider(pty.provider);
        let classification = classify(provider, &pty.screen);
        Self {
            classification,
            folder_question: read_folder_question(provider, &pty.screen),
            at_empty_prompt: is_admitted_state(classification),
        }
    }
}

/// The status a screen shows, for a client that does not report its own.
fn screen_status(cls: ScreenClassification) -> Option<Status> {
    match cls {
        ScreenClassification::ClaudeCode(ClaudeCodeState::Working)
        | ScreenClassification::Codex(CodexState::Working)
        | ScreenClassification::Antigravity(AntigravityState::Working) => Some(Status::working()),
        ScreenClassification::ClaudeCode(ClaudeCodeState::EmptyInputBox)
        | ScreenClassification::Codex(CodexState::EmptyInputBox)
        | ScreenClassification::Antigravity(AntigravityState::EmptyInputBox) => {
            Some(Status::idle())
        }
        ScreenClassification::Antigravity(AntigravityState::CommandApprovalPrompt) => Some(
            Status::needs_you(AttentionKind::Permission, "Waiting to approve a command"),
        ),
        _ => None,
    }
}

/// The folders a launch question may be answered for; see [`allowed_folders_in`].
fn allowed_folders(provider: ProviderKind, cwd: &str) -> Vec<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    allowed_folders_in(provider, cwd, home.as_deref())
}

/// The session's folder in every spelling a client may print: as given and resolved. For
/// Codex, which saves its answer for the repository the folder belongs to, also that
/// repository's root, unless the root is the home folder, a folder above it or the
/// filesystem root: a home folder kept in git is not a project, and answering for it would
/// answer for everything.
fn allowed_folders_in(provider: ProviderKind, cwd: &str, home: Option<&Path>) -> Vec<String> {
    let mut folders = vec![cwd.to_string()];
    let mut add = |path: &Path| {
        let text = path.to_string_lossy().into_owned();
        if !folders.contains(&text) {
            folders.push(text);
        }
    };
    let given = PathBuf::from(cwd);
    let resolved = std::fs::canonicalize(&given).ok();
    if let Some(resolved) = &resolved {
        add(resolved);
    }
    if provider == ProviderKind::Codex {
        let home = home.map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.into()));
        // The home folder, anything above it, and the filesystem root.
        let too_wide = |root: &Path| {
            root.parent().is_none()
                || home.as_deref().is_some_and(|home| {
                    home.starts_with(root)
                        || std::fs::canonicalize(root).is_ok_and(|real| home.starts_with(real))
                })
        };
        for base in std::iter::once(&given).chain(resolved.as_ref()) {
            if let Some(root) = base.ancestors().find(|dir| dir.join(".git").exists())
                && !too_wide(root)
            {
                add(root);
            }
        }
    }
    folders
}

/// Reads the latest failed turn from the conversation the active client is writing.
struct FailureReader {
    provider: ProviderKind,
    config_dir: Option<PathBuf>,
    cwd: String,
    started_at: SystemTime,
    /// The file last parsed, its size and time, and what it held.
    last: Option<(PathBuf, u64, SystemTime, Option<TurnFailure>)>,
}

impl FailureReader {
    fn new(pty: &LivePty, cwd: &str) -> Self {
        Self {
            provider: pty.provider,
            config_dir: provider_config_dir(&pty.account, pty.provider),
            cwd: cwd.to_string(),
            started_at: pty.started_at,
            last: None,
        }
    }

    fn read(&mut self) -> Option<TurnFailure> {
        let config_dir = self.config_dir.as_deref()?;
        // Only a conversation that can be nobody else's: see `session_conversation`.
        let path = session_conversation(self.provider, config_dir, &self.cwd, self.started_at)?;
        let meta = std::fs::metadata(&path).ok()?;
        let modified = meta.modified().ok()?;
        if let Some((last_path, len, at, failure)) = &self.last
            && *last_path == path
            && *len == meta.len()
            && *at == modified
        {
            return failure.clone();
        }
        let tail = read_tail(&path, DEFAULT_TAIL_BYTES).ok()?;
        let failure = match self.provider {
            ProviderKind::Claude => claude_turn_failure(&tail),
            ProviderKind::Codex => codex_turn_failure(&tail),
            ProviderKind::Antigravity => None,
        };
        self.last = Some((path, meta.len(), modified, failure.clone()));
        failure
    }
}

/// Renews the session's lease in the background, so a slow or absent daemon never stalls
/// terminal output.
struct LeaseHeartbeat {
    shared: Arc<(Mutex<HeartbeatState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

struct HeartbeatState {
    source: Option<crate::trail::NativeSource>,
    token: Option<LeaseToken>,
    stop: bool,
}

impl LeaseHeartbeat {
    fn start<T: PoolTransport + 'static>(
        transport: Arc<T>,
        every: Duration,
        ttl_secs: u64,
        token: LeaseToken,
        session: SessionId,
        source: Option<crate::trail::NativeSource>,
    ) -> Self {
        let shared = Arc::new((
            Mutex::new(HeartbeatState {
                token: Some(token),
                source,
                stop: false,
            }),
            Condvar::new(),
        ));
        if let Some(mut tracker) = crate::trail::Tracker::new() {
            let trail_state = Arc::clone(&shared);
            let trail_client = Arc::clone(&transport);
            // SQLite, transcript scans, and external processes must never delay renewal
            // of a routing lease or the user's terminal.
            std::thread::spawn(move || {
                let (lock, wake) = &*trail_state;
                let Ok(mut state) = lock.lock() else { return };
                loop {
                    if state.stop {
                        return;
                    }
                    let token = state.token;
                    let source = state.source.clone();
                    drop(state);
                    if let (Some(token), Some(source)) = (token, source) {
                        tracker.sample(trail_client.as_ref(), token, &session, &source);
                    }
                    let Ok(relocked) = lock.lock() else { return };
                    let Ok((next, _)) =
                        wake.wait_timeout_while(relocked, Duration::from_secs(15), |s| {
                            !s.stop && s.token == token
                        })
                    else {
                        return;
                    };
                    state = next;
                }
            });
        }
        let worker = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            let (lock, wake) = &*worker;
            let Ok(mut state) = lock.lock() else { return };
            loop {
                let Ok((next, timeout)) = wake.wait_timeout_while(state, every, |s| !s.stop) else {
                    return;
                };
                state = next;
                if state.stop {
                    return;
                }
                if timeout.timed_out()
                    && let Some(token) = state.token
                {
                    drop(state);
                    let _ = transport.renew_lease(token, ttl_secs);
                    let Ok(relocked) = lock.lock() else { return };
                    state = relocked;
                }
            }
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Renew `token` from now on (the lease changes on every account switch).
    fn follow(&self, token: Option<LeaseToken>, source: Option<crate::trail::NativeSource>) {
        if let Ok(mut state) = self.shared.0.lock() {
            state.token = token;
            state.source = source;
            self.shared.1.notify_all();
        }
    }
}

impl Drop for LeaseHeartbeat {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.0.lock() {
            state.stop = true;
        }
        self.shared.1.notify_all();
        // Not joined: a renewal in flight to a daemon that has stopped answering would
        // hold up the session's exit for as long as that request takes to give up. The
        // thread ends on its own once it sees `stop`.
        drop(self.thread.take());
    }
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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

/// The directory a client keeps its conversations under for `account`.
fn provider_config_dir(account: &AccountRecord, provider: ProviderKind) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let own = account
        .config_dir
        .as_deref()
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    match provider {
        ProviderKind::Claude => own
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| home.map(|h| h.join(".claude"))),
        ProviderKind::Codex => own
            .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
            .or_else(|| home.map(|h| h.join(".codex"))),
        ProviderKind::Antigravity => None,
    }
}

fn discover_latest_transcript(
    account: &AccountRecord,
    provider: ProviderKind,
    cwd: &str,
) -> Option<String> {
    let dir = provider_config_dir(account, provider)?;
    match provider {
        ProviderKind::Claude => {
            claude::find_latest_transcript(&dir, cwd).map(|p| p.to_string_lossy().into_owned())
        }
        ProviderKind::Codex => {
            codex::find_latest_rollout(&dir).map(|p| p.to_string_lossy().into_owned())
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

    #[test]
    fn the_launch_question_is_answered_for_the_sessions_folder_and_little_else() {
        // The home folder sits one level down, so the test owns the folder above it too.
        let top = fs::canonicalize(unique_temp_dir("allowed-folders")).unwrap();
        let home = top.join("home");
        let repo = home.join("src").join("app");
        let below = repo.join("crates").join("core");
        fs::create_dir_all(&below).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let cwd = text(&below);

        // Claude Code and Antigravity ask about the folder itself, never about a parent.
        for provider in [ProviderKind::Claude, ProviderKind::Antigravity] {
            assert_eq!(
                allowed_folders_in(provider, &cwd, Some(&home)),
                vec![cwd.clone()],
                "{provider:?}"
            );
        }
        // Codex saves its answer for the repository the folder belongs to.
        assert_eq!(
            allowed_folders_in(ProviderKind::Codex, &cwd, Some(&home)),
            vec![cwd.clone(), text(&repo)]
        );

        // A home folder kept in git is not a project: a session started somewhere inside
        // it never answers for all of it.
        fs::create_dir_all(home.join(".git")).unwrap();
        let downloads = home.join("Downloads").join("unpacked");
        fs::create_dir_all(&downloads).unwrap();
        assert_eq!(
            allowed_folders_in(ProviderKind::Codex, &text(&downloads), Some(&home)),
            vec![text(&downloads)]
        );
        // Nor is anything above the home folder, however it came to hold a `.git`.
        fs::remove_dir_all(home.join(".git")).unwrap();
        fs::create_dir_all(top.join(".git")).unwrap();
        assert_eq!(
            allowed_folders_in(ProviderKind::Codex, &text(&downloads), Some(&home)),
            vec![text(&downloads)]
        );
        // Started in the home folder itself, that is the session's own folder.
        assert_eq!(
            allowed_folders_in(ProviderKind::Codex, &text(&home), Some(&home)),
            vec![text(&home)]
        );
        let _ = fs::remove_dir_all(&top);
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = SWAP_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-swap-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Writes a whole screen frame to a file a mock CLI can `cat`, and returns its path.
    fn frame_file(dir: &Path, name: &str, frame: &str) -> String {
        let path = dir.join(format!("{name}.frame"));
        fs::write(&path, frame).unwrap();
        path.to_string_lossy().into_owned()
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
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: label.to_string(),
            provider: ProviderKind::Codex,
            host_id: None,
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
            &format!(
                "#!/bin/sh\n\
                 cat '{limit}'\n\
                 sleep 0.1\n\
                 printf \"\\033[2J\\033[HContinuing after reset\\r\\n\"\n\
                 exit 0\n",
                limit = frame_file(&dir, "limit", vapor_vt::samples::CODEX_USAGE_LIMIT)
            ),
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
            captured.contains(&encode_osc_7501(
                ProgramStatus::Working,
                "Earned reset redeemed on Codex A"
            )),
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
            &format!(
                "#!/bin/sh\n\
                 cat '{limit}'\n\
                 while IFS= read -r line; do :; done\n",
                limit = frame_file(&dir, "limit", vapor_vt::samples::CODEX_USAGE_LIMIT)
            ),
        );

        // Admission precedes retiring A; B must stay alive until it receives
        // the handoff instead of racing the runner with a fixed exit timer.
        let script_b = dir.join("mock_b.sh");
        write_script(
            &script_b,
            &format!(
                "#!/bin/sh\n\
                 cat '{idle}'\n\
                 IFS= read -r line || exit 1\n\
                 printf \"\\033[2J\\033[HRECEIVED_HANDOFF: %s\\r\\n\" \"$line\"\n\
                 exit 0\n",
                idle = frame_file(&dir, "idle", vapor_vt::samples::CODEX_IDLE)
            ),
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
