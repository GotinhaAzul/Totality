//! The direct command paths guard credentials even without the new editor.
//! No real model, endpoint, credentials or audio devices; Linux PTY fixture.
#![cfg(target_os = "linux")]

#[test]
fn endpoint_edits_and_login_do_not_rebind_existing_credentials() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/endpoint_binding_pty.py");
    let status = std::process::Command::new("python3")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_tot"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .expect("execute Linux credential-binding PTY regression");
    assert!(
        status.success(),
        "credential-binding PTY regression failed: {status}"
    );
}
