#[cfg(unix)]
fn probe(args: &[String]) {
    use std::io::Read;
    use std::path::Path;
    let [policy, port] = args else {
        panic!("invalid test arguments")
    };
    // The fixture parent deliberately leaves one unrelated descriptor open across exec.
    assert_eq!(unsafe { nix::libc::fcntl(42, nix::libc::F_GETFD) }, -1);
    #[cfg(target_os = "linux")]
    {
        // A query with no result buffer has no effect. It must still be rejected for a peer.
        let denied = unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                libc::getppid(),
                libc::RLIMIT_NOFILE,
                0usize,
                0usize,
            )
        };
        assert_eq!(denied, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        );
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    assert_eq!(input, "fixture");
    assert_eq!(std::fs::read_to_string("asset").unwrap(), "package fixture");
    assert!(std::fs::read_to_string("../private").is_err());
    assert!(std::fs::write("../outside", b"denied").is_err());
    assert!(std::fs::write("asset", b"denied").is_err());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).is_err());
    assert!(
        std::process::Command::new("/usr/bin/true")
            .status()
            .is_err()
    );
    if policy == "private-data" {
        std::fs::write("data/result", b"private state").unwrap();
    } else {
        assert!(!Path::new("data/result").exists());
        assert!(std::fs::write("data/result", b"denied").is_err());
    }
    println!("confinement active");
}

#[cfg(unix)]
fn main() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "--probe") {
        return probe(&args[1..]);
    }
    let root = std::env::temp_dir().join(format!("vapor-native-helper-{}", std::process::id()));
    let package = root.join("package");
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    std::fs::create_dir(&package).unwrap();
    std::fs::create_dir(package.join("data")).unwrap();
    std::fs::write(package.join("asset"), "package fixture").unwrap();
    std::fs::write(root.join("private"), "sibling fixture").unwrap();
    let exe = package.join("probe");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    for policy in ["read-only", "private-data"] {
        let public_file = std::fs::File::open(package.join("asset")).unwrap();
        let fd = public_file.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vapor-plugin-host"));
        // SAFETY: dup2 is async-signal-safe, and the owned file remains live through spawn.
        unsafe {
            command.pre_exec(move || {
                if nix::libc::dup2(fd, 42) < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command
            .env_clear()
            .current_dir(&package)
            .args(["--native-helper", policy])
            .arg(&exe)
            .args(["--probe", policy, &port])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"fixture").unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(result.stdout, b"confinement active\n");
    }
    assert_eq!(
        std::fs::read(package.join("data/result")).unwrap(),
        b"private state"
    );
    assert!(!root.join("outside").exists());
}

#[cfg(not(unix))]
fn main() {}
