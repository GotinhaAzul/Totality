//! Run the actual TUI with disposable loopback servers, credentials and HOME.
#![cfg(target_os = "linux")]
#[test]
fn guided_provider_is_cancelable_private_and_persists_after_restart() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/provider_setup_pty.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .arg("--contained")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("start stdlib provider setup PTY fixture");
    assert!(status.success(), "provider setup PTY regression: {status}");
}
