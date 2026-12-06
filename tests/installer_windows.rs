//! The Windows installer entry point.
//!
//! `install.ps1` is written by a parallel workstream. Until it lands this test
//! skips instead of failing, and once it exists it parses the script without
//! executing it: no network, no writing outside a temporary directory, and no
//! assumptions about switches the script may grow.

#![cfg(windows)]

use std::path::Path;

fn powershell_available() -> bool {
    totality::platform::program::resolve("powershell").is_some()
}

#[test]
fn install_ps1_is_a_parseable_powershell_script() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.ps1");
    if !script.is_file() {
        eprintln!("SKIP: install.ps1 is not in this tree yet (parallel workstream)");
        return;
    }
    if !powershell_available() {
        eprintln!("SKIP: powershell.exe is not installed");
        return;
    }
    // Single-quoted PowerShell literal: double any embedded single quote.
    let literal = script.to_string_lossy().replace('\'', "''");
    let command = format!(
        "$null = [scriptblock]::Create((Get-Content -Raw -LiteralPath '{literal}')); exit 0"
    );
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &command,
        ])
        .output()
        .expect("spawn powershell");
    assert!(
        output.status.success(),
        "install.ps1 does not parse:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
