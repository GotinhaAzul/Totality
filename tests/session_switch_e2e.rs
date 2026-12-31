//! Exercise live key input in Classic and Tern while a real local HTTP
//! request is held open. Linux's PTY fixture needs only Python stdlib.
#![cfg(target_os = "linux")]

#[test]
fn session_switching_keeps_the_terminal_live_while_backend_is_held() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/session_switch_held_backend.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("run the repository PTY test");
    assert!(status.success(), "session switch PTY regression: {status}");
}
