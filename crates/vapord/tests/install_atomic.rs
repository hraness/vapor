//! Black-box installer upgrades preserve live executable inodes and lease state.

#[cfg(unix)]
#[test]
fn installer_replaces_paths_without_rewriting_a_running_daemon() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = std::process::Command::new("python3")
        .arg(root.join("scripts/test-install.py"))
        .arg(root.join("scripts/install.sh"))
        .arg(env!("CARGO_BIN_EXE_vapord"))
        .output()
        .expect("run black-box installer regression");
    assert!(
        output.status.success(),
        "installer regression failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
