//! Host terminal control for interactive wrapped sessions.
//!
//! A wrapped provider CLI (Claude Code, Codex, `agy`) puts *its* PTY into raw mode, but
//! `vapor` sits between that PTY and the user's real terminal. Unless the real terminal is
//! raw too, the kernel line discipline echoes and line-buffers everything the terminal
//! sends back: replies to capability queries (`DA1`, `XTVERSION`, kitty keyboard, `OSC 7501`)
//! show up as `^[[?62;22c` garbage and never reach the child, and keys only arrive after
//! Enter. `RawModeGuard` makes the host terminal a transparent byte pipe for the lifetime
//! of the session and restores it on drop, panic, or a terminating signal.

use std::io;

/// Rows and columns of a terminal window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub rows: u16,
    pub cols: u16,
}

impl TermSize {
    /// Conservative fallback used when no terminal is attached.
    pub const FALLBACK: Self = Self { rows: 24, cols: 80 };
}

#[cfg(unix)]
mod imp {
    use super::TermSize;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::RawFd;
    use std::sync::Mutex;

    /// Terminal state to restore from a signal handler or panic hook. A plain `Mutex` is
    /// enough: the handler path uses `try_lock`, so it can never deadlock against the owner.
    static SAVED: Mutex<Option<(RawFd, libc::termios)>> = Mutex::new(None);

    pub fn is_tty(fd: RawFd) -> bool {
        // SAFETY: `isatty` only inspects the descriptor.
        unsafe { libc::isatty(fd) == 1 }
    }

    pub fn size(fd: RawFd) -> Option<TermSize> {
        let mut ws = MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: `TIOCGWINSZ` writes a `winsize` into the provided, correctly sized buffer.
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, ws.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        // SAFETY: the ioctl succeeded, so the struct is initialized.
        let ws = unsafe { ws.assume_init() };
        (ws.ws_row > 0 && ws.ws_col > 0).then_some(TermSize {
            rows: ws.ws_row,
            cols: ws.ws_col,
        })
    }

    fn get_attrs(fd: RawFd) -> io::Result<libc::termios> {
        let mut attrs = MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: `tcgetattr` fills the provided `termios` buffer.
        if unsafe { libc::tcgetattr(fd, attrs.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `tcgetattr` succeeded.
        Ok(unsafe { attrs.assume_init() })
    }

    fn set_attrs(fd: RawFd, attrs: &libc::termios) -> io::Result<()> {
        // SAFETY: `attrs` is a valid `termios` obtained from `tcgetattr`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, attrs) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn enter_raw(fd: RawFd) -> io::Result<libc::termios> {
        let original = get_attrs(fd)?;
        let mut raw = original;
        // SAFETY: `cfmakeraw` only mutates the provided struct.
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        set_attrs(fd, &raw)?;
        if let Ok(mut saved) = SAVED.lock() {
            *saved = Some((fd, original));
        }
        install_signal_restore();
        Ok(original)
    }

    pub fn restore(fd: RawFd, original: &libc::termios) {
        let _ = set_attrs(fd, original);
        if let Ok(mut saved) = SAVED.lock() {
            *saved = None;
        }
    }

    /// Restores the saved terminal state if a raw-mode session is active. Safe to call from
    /// a panic hook; uses `try_lock` so it never blocks.
    pub fn restore_saved() {
        if let Ok(saved) = SAVED.try_lock()
            && let Some((fd, original)) = saved.as_ref()
        {
            let _ = set_attrs(*fd, original);
        }
    }

    extern "C" fn on_terminating_signal(signum: libc::c_int) {
        restore_saved();
        // SAFETY: re-raise with the default disposition so the exit status reflects the signal.
        unsafe {
            libc::signal(signum, libc::SIG_DFL);
            libc::raise(signum);
        }
    }

    fn install_signal_restore() {
        use std::sync::Once;
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            for signum in [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
                // SAFETY: installs a handler whose body only calls async-signal-safe
                // `tcsetattr`/`signal`/`raise` behind a non-blocking `try_lock`.
                unsafe {
                    libc::signal(
                        signum,
                        on_terminating_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                    );
                }
            }
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_saved();
                previous(info);
            }));
        });
    }

    pub type SavedAttrs = libc::termios;
    pub const STDIN_FD: RawFd = libc::STDIN_FILENO;
    pub const STDOUT_FD: RawFd = libc::STDOUT_FILENO;
}

#[cfg(not(unix))]
mod imp {
    use super::TermSize;
    use std::io;

    pub type RawFd = i32;
    pub type SavedAttrs = ();
    pub const STDIN_FD: RawFd = 0;
    pub const STDOUT_FD: RawFd = 1;

    pub fn is_tty(_fd: RawFd) -> bool {
        false
    }
    pub fn size(_fd: RawFd) -> Option<TermSize> {
        None
    }
    pub fn enter_raw(_fd: RawFd) -> io::Result<SavedAttrs> {
        Err(io::Error::other("raw mode is only supported on unix"))
    }
    pub fn restore(_fd: RawFd, _original: &SavedAttrs) {}
}

/// Returns `true` when both stdin and stdout are attached to a terminal.
#[must_use]
pub fn stdio_is_interactive() -> bool {
    imp::is_tty(imp::STDIN_FD) && imp::is_tty(imp::STDOUT_FD)
}

/// Current size of the terminal attached to stdout (falling back to stdin).
#[must_use]
pub fn current_size() -> Option<TermSize> {
    imp::size(imp::STDOUT_FD).or_else(|| imp::size(imp::STDIN_FD))
}

/// Puts the terminal on stdin into raw mode and restores it when dropped.
pub struct RawModeGuard {
    original: imp::SavedAttrs,
}

impl RawModeGuard {
    /// Enters raw mode on stdin. Returns `Ok(None)` when stdin is not a terminal (piped
    /// input, tests), in which case there is nothing to change or restore.
    pub fn enter() -> io::Result<Option<Self>> {
        if !imp::is_tty(imp::STDIN_FD) {
            return Ok(None);
        }
        let original = imp::enter_raw(imp::STDIN_FD)?;
        Ok(Some(Self { original }))
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        imp::restore(imp::STDIN_FD, &self.original);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn open_pty_pair() -> (std::fs::File, std::fs::File) {
        use std::os::fd::FromRawFd;
        let mut master: libc::c_int = 0;
        let mut slave: libc::c_int = 0;
        // SAFETY: `openpty` writes two valid descriptors on success.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        // SAFETY: both descriptors were just returned by `openpty` and are owned here.
        unsafe {
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        }
    }

    fn lflag(fd: i32) -> libc::tcflag_t {
        let mut attrs = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: `fd` is a live terminal descriptor owned by the test.
        assert_eq!(unsafe { libc::tcgetattr(fd, attrs.as_mut_ptr()) }, 0);
        // SAFETY: `tcgetattr` succeeded.
        unsafe { attrs.assume_init() }.c_lflag
    }

    /// Regression: without raw mode the kernel echoes terminal query replies
    /// (`^[[?62;22c`) into the session and line-buffers keys until Enter.
    #[test]
    fn raw_mode_disables_echo_and_line_buffering_then_restores() {
        let (_master, slave) = open_pty_pair();
        let fd = slave.as_raw_fd();
        assert!(imp::is_tty(fd));

        let before = lflag(fd);
        assert_ne!(
            before & libc::ECHO,
            0,
            "fresh PTY starts in cooked echo mode"
        );
        assert_ne!(before & libc::ICANON, 0);

        let original = imp::enter_raw(fd).expect("enter raw mode");
        let raw = lflag(fd);
        assert_eq!(raw & libc::ECHO, 0, "raw mode must not echo input");
        assert_eq!(raw & libc::ICANON, 0, "raw mode must not line-buffer input");
        assert_eq!(raw & libc::ISIG, 0, "Ctrl-C must reach the child as a byte");

        imp::restore(fd, &original);
        // `PENDIN` is kernel bookkeeping the tty sets by itself when canonical mode returns.
        assert_eq!(
            lflag(fd) & !libc::PENDIN,
            before & !libc::PENDIN,
            "terminal state must be restored exactly"
        );
    }

    #[test]
    fn size_reads_the_window_size_of_a_terminal() {
        let (_master, slave) = open_pty_pair();
        let fd = slave.as_raw_fd();
        let ws = libc::winsize {
            ws_row: 41,
            ws_col: 132,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `TIOCSWINSZ` reads a valid `winsize`.
        assert_eq!(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) }, 0);
        assert_eq!(
            imp::size(fd),
            Some(TermSize {
                rows: 41,
                cols: 132
            })
        );
    }

    #[test]
    fn non_terminal_descriptors_are_reported_as_such() {
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        assert!(!imp::is_tty(file.as_raw_fd()));
        assert_eq!(imp::size(file.as_raw_fd()), None);
    }
}
