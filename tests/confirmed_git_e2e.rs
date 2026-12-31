//! Exercise live key input in Classic and Tern while a local Git or gh
//! request is held open. Linux's PTY fixture needs only Python stdlib.
#![cfg(target_os = "linux")]

#[test]
fn confirmed_git_effects_keep_both_frontends_live_and_never_replay() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/confirmed_git_held_effect.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("run the repository PTY test");
    assert!(status.success(), "confirmed Git PTY regression: {status}");
}
