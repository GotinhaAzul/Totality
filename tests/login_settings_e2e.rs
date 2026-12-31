//! Original keyboard and TSP transports against a local held HTTP backend.
#![cfg(target_os = "linux")]

#[test]
fn explicit_login_and_scalar_settings_keep_terminal_live() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/login_settings_held_backend.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("run the repository PTY test");
    assert!(status.success(), "login/settings PTY regression: {status}");
}
