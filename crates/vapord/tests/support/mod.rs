// Run under the same sibling-helper layout as a released daemon. Cargo can place an
// integration executable in deps/ or build/<crate>/<hash>/out, depending on the toolchain.
pub fn rerun_in_installed_layout(test: &str) -> bool {
    let exe = std::env::current_exe().unwrap();
    if exe.file_name().and_then(|name| name.to_str()) == Some("vapord") {
        return false;
    }
    let dir = std::env::temp_dir().join(format!(
        "vapor-installed-test-{}-{test}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).unwrap();
    let installed = dir.join("vapord");
    let helper = std::path::Path::new(env!("CARGO_BIN_EXE_vapor-plugin-host"));
    for (source, target) in [
        (exe.as_path(), installed.clone()),
        (helper, dir.join("vapor-plugin-host")),
    ] {
        if std::fs::hard_link(source, &target).is_err() {
            std::fs::copy(source, target).unwrap();
        }
    }
    let status = std::process::Command::new(installed)
        .args(["--exact", test, "--nocapture"])
        .status()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(status.success(), "installed page fixture failed");
    true
}
