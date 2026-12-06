//! Enter a platform-enforced sandbox in the isolated child before executing native plugin code.
use std::path::Path;

pub(super) fn run(args: &[String]) -> Result<(), String> {
    let [policy, program, argv @ ..] = args else {
        return Err("missing native helper policy or executable".into());
    };
    if !matches!(policy.as_str(), "read-only" | "private-data") {
        return Err("unknown native helper policy".into());
    }
    let root = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|e| e.to_string())?;
    if root.parent().is_none() {
        return Err("sandbox needs a package directory".into());
    }
    let data = if policy == "private-data" {
        let dir = root.join("data");
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
        if !std::fs::symlink_metadata(&dir)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_dir()
        {
            return Err("data must be a real package directory".into());
        }
        Some(dir)
    } else {
        None
    };
    platform(&root, data.as_deref(), program, argv)
}

#[cfg(target_os = "macos")]
fn platform(
    root: &Path,
    data: Option<&Path>,
    program: &str,
    args: &[String],
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    // A descriptor inherited from the daemon must never outlive the sandbox bootstrap.
    // Darwin exposes the current process's open descriptors through /dev/fd.
    for entry in std::fs::read_dir("/dev/fd").map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if let Some(fd) = name
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|fd| *fd > 2)
        {
            // SAFETY: fcntl sets a descriptor flag and has no pointer arguments.
            if unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(nix::libc::EBADF) {
                    return Err(error.to_string());
                }
            }
        }
    }
    let mut profile = String::from(
        r#"(version 1)
(deny default)
(import "dyld-support.sb")
(allow syscall*)
(allow process-exec)
(allow sysctl-read)
(allow file-read-metadata)
(allow file-read* file-map-executable (subpath "/System") (subpath "/usr/lib") (subpath "/usr/bin")
                  (subpath "/bin") (literal "/dev/null") (literal "/dev/urandom") (subpath (param "PACKAGE")))
(allow file-write* (literal "/dev/null"))
"#,
    );
    let mut cmd = std::process::Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D").arg(format!(
        "PACKAGE={}",
        root.to_str().ok_or("invalid package path")?
    ));
    if let Some(data) = data {
        profile.push_str("(allow file-write* (subpath (param \"DATA\")))\n");
        cmd.arg("-D").arg(format!(
            "DATA={}",
            data.to_str().ok_or("invalid data path")?
        ));
    }
    Err(cmd
        .args(["-p", &profile, program])
        .args(args)
        .exec()
        .to_string())
}

#[cfg(target_os = "linux")]
fn platform(
    root: &Path,
    data: Option<&Path>,
    program: &str,
    args: &[String],
) -> Result<(), String> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus,
    };
    use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
    let abi = ABI::V3;
    let ro = AccessFs::from_read(abi);
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))
        .map_err(|e| e.to_string())?
        .create()
        .map_err(|e| e.to_string())?;
    for path in [
        root,
        Path::new("/usr/bin"),
        Path::new("/bin"),
        Path::new("/lib"),
        Path::new("/lib64"),
        Path::new("/usr/lib"),
        Path::new("/usr/lib64"),
        Path::new("/usr/share/locale"),
        Path::new("/usr/share/zoneinfo"),
        Path::new("/etc/ld.so.cache"),
        Path::new("/dev/null"),
        Path::new("/dev/urandom"),
    ] {
        if !path.exists() {
            continue;
        }
        let access = if path.is_dir() {
            ro
        } else if path == Path::new("/dev/null") {
            AccessFs::ReadFile | AccessFs::WriteFile
        } else {
            AccessFs::ReadFile.into()
        };
        rules = rules
            .add_rule(PathBeneath::new(
                PathFd::new(path).map_err(|e| e.to_string())?,
                access,
            ))
            .map_err(|e| e.to_string())?;
    }
    if let Some(dir) = data {
        let fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .map_err(|e| e.to_string())?;
        let writable = ro
            | AccessFs::WriteFile
            | AccessFs::Truncate
            | AccessFs::RemoveFile
            | AccessFs::RemoveDir
            | AccessFs::MakeDir
            | AccessFs::MakeReg
            | AccessFs::Refer;
        rules = rules
            .add_rule(PathBeneath::new(fd, writable))
            .map_err(|e| e.to_string())?;
    }
    let status = rules
        .restrict_self()
        .map_err(|e| format!("Landlock confinement unavailable: {e}"))?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        return Err("Landlock confinement unavailable".into());
    }
    // The native executable receives only the three pipes owned by vapord.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    restrict_syscalls()?;
    Err(std::process::Command::new(program)
        .args(args)
        .exec()
        .to_string())
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn restrict_syscalls() -> Result<(), String> {
    use libc::*;
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    use std::collections::BTreeMap;
    // Positive list for ordinary dynamically linked compute/file helpers. Network, process tracing,
    // signal delivery to peers, session escape and new kernel interfaces stay closed.
    let calls = [
        SYS_read,
        SYS_write,
        SYS_readv,
        SYS_writev,
        SYS_close,
        SYS_fstat,
        SYS_newfstatat,
        SYS_statx,
        SYS_lseek,
        SYS_pread64,
        SYS_pwrite64,
        SYS_openat,
        SYS_faccessat,
        SYS_faccessat2,
        SYS_getdents64,
        SYS_readlinkat,
        SYS_mkdirat,
        SYS_unlinkat,
        SYS_renameat,
        SYS_renameat2,
        SYS_ftruncate,
        SYS_fsync,
        SYS_fdatasync,
        SYS_copy_file_range,
        SYS_getcwd,
        SYS_chdir,
        SYS_fchdir,
        SYS_dup,
        SYS_dup3,
        SYS_fcntl,
        SYS_pipe2,
        SYS_ppoll,
        SYS_pselect6,
        SYS_mmap,
        SYS_munmap,
        SYS_mremap,
        SYS_mprotect,
        SYS_madvise,
        SYS_brk,
        SYS_rt_sigaction,
        SYS_rt_sigprocmask,
        SYS_rt_sigreturn,
        SYS_sigaltstack,
        SYS_exit,
        SYS_exit_group,
        SYS_execve,
        SYS_set_tid_address,
        SYS_set_robust_list,
        SYS_rseq,
        SYS_futex,
        SYS_sched_yield,
        SYS_sched_getaffinity,
        SYS_clock_gettime,
        SYS_clock_nanosleep,
        SYS_nanosleep,
        SYS_gettimeofday,
        SYS_getrandom,
        SYS_uname,
        SYS_sysinfo,
        SYS_getpid,
        SYS_getppid,
        SYS_gettid,
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
        SYS_getgroups,
        SYS_getpgid,
        SYS_wait4,
        SYS_getrlimit,
        SYS_umask,
        SYS_times,
        #[cfg(target_arch = "x86_64")]
        SYS_arch_prctl,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        #[cfg(target_arch = "x86_64")]
        SYS_stat,
        #[cfg(target_arch = "x86_64")]
        SYS_lstat,
        #[cfg(target_arch = "x86_64")]
        SYS_access,
        #[cfg(target_arch = "x86_64")]
        SYS_readlink,
        #[cfg(target_arch = "x86_64")]
        SYS_dup2,
        #[cfg(target_arch = "x86_64")]
        SYS_pipe,
        #[cfg(target_arch = "x86_64")]
        SYS_poll,
        #[cfg(target_arch = "x86_64")]
        SYS_select,
        #[cfg(target_arch = "x86_64")]
        SYS_getpgrp,
        #[cfg(target_arch = "x86_64")]
        SYS_time,
        #[cfg(target_arch = "x86_64")]
        SYS_mkdir,
        #[cfg(target_arch = "x86_64")]
        SYS_unlink,
        #[cfg(target_arch = "x86_64")]
        SYS_rename,
    ];
    let mut allowed: BTreeMap<i64, Vec<SeccompRule>> =
        calls.into_iter().map(|n| (n, vec![])).collect();
    // libc uses prlimit64 to read its own process limits. Restrict both the target PID
    // and the optional update pointer so a helper cannot change any process's limits.
    let null = |index| {
        SeccompCondition::new(index, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)
            .map_err(|e| e.to_string())
    };
    let own_limits = SeccompRule::new(vec![null(0)?, null(2)?]).map_err(|e| e.to_string())?;
    allowed.insert(SYS_prlimit64, vec![own_limits]);
    let target = std::env::consts::ARCH
        .try_into()
        .map_err(|_| "unsupported seccomp ABI")?;
    let filter: BpfProgram = SeccompFilter::new(
        allowed,
        SeccompAction::Errno(EPERM as u32),
        SeccompAction::Allow,
        target,
    )
    .map_err(|e| e.to_string())?
    .try_into()
    .map_err(|e: seccompiler::BackendError| e.to_string())?;
    seccompiler::apply_filter(&filter).map_err(|e| e.to_string())
}
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
fn restrict_syscalls() -> Result<(), String> {
    Err("unsupported native sandbox architecture".into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform(_: &Path, _: Option<&Path>, _: &str, _: &[String]) -> Result<(), String> {
    Err("native sandbox unavailable on this OS".into())
}
