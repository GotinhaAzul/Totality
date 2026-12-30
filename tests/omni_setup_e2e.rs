//! The actual compiled CLI in a PTY/acknowledged native TSP fixture. Linux CI
//! runs this with cargo test --locked; Ubuntu provides Python 3 (stdlib only).
//! A held loopback ordinary backend proves local settings do not await it.
#![cfg(target_os = "linux")]

#[test]
fn native_setup_selection_does_not_wait_for_ordinary_backend() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/omni_setup_held_backend.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("execute the repository's Linux PTY test (Python 3.11+)");
    assert!(
        status.success(),
        "held-backend PTY regression failed: {status}"
    );
}
