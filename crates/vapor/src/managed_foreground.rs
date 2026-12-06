//! Give an authority-registered child its own foreground process group on Vapor's PTY.
use std::{
    io::Read,
    os::{fd::FromRawFd, unix::process::CommandExt},
    path::Path,
    process::{Command, ExitCode},
};

pub fn run(args: &[String]) -> ExitCode {
    let Some((executable, tail)) = args.split_first() else {
        return ExitCode::FAILURE;
    };
    if !Path::new(executable).is_absolute() {
        return ExitCode::FAILURE;
    }
    // Reserve the group before the broker releases the gate. Both a closed broker pipe
    // and a missing controlling terminal must leave the native client unstarted.
    unsafe {
        if libc::fcntl(3, libc::F_GETFD) < 0 || libc::isatty(0) != 1 || libc::setpgid(0, 0) != 0 {
            return ExitCode::FAILURE;
        }
    }
    let mut gate = unsafe { std::fs::File::from_raw_fd(3) };
    let mut byte = [0];
    if gate.read_exact(&mut byte).is_err() || byte != *b"G" {
        return ExitCode::FAILURE;
    }
    drop(gate);
    unsafe {
        let old = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        let ok = libc::tcsetpgrp(0, libc::getpid());
        libc::signal(libc::SIGTTOU, old);
        if ok != 0 {
            return ExitCode::FAILURE;
        }
    }
    let err = Command::new(executable).args(tail).exec();
    eprintln!("Bound Codex client could not start ({:?}).", err.kind());
    ExitCode::FAILURE
}
