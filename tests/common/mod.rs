//! Shared helpers for the integration tests.
//!
//! The suite runs on Linux, macOS, and Windows. Shell-backed tests need a
//! POSIX shell, and repository tests need Git; on a Windows runner either can
//! be absent (Git for Windows is what normally provides both). Tests call the
//! `*_available` helpers and return early with a printed skip rather than
//! failing for a missing host tool. The behaviour under test did not
//! disappear: it runs wherever the tool exists.
//!
//! This file is a module, not a test target; `mod common;` from each test
//! crate keeps the helpers private to that crate.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};

/// The POSIX shell the `bash`, `bg`, verify, and hook tools use.
pub fn bash_available() -> bool {
    totality::platform::shell::available()
}

/// `sh` on `PATH`. Some tools (the PoC verifier, the Homebrew renderer) still
/// spawn `sh` by name on every platform.
pub fn sh_available() -> bool {
    program_available("sh")
}

/// A program Cargo or the test can launch directly, honoring `PATHEXT` on
/// Windows (`git.cmd`, `npm.cmd`, `python.exe`, ...).
pub fn program_available(program: &str) -> bool {
    totality::platform::program::resolve(program).is_some()
}

pub fn git_available() -> bool {
    program_available("git")
}

/// The Windows launcher for `.ps1` fixtures. Tests that use one skip on a
/// host without PowerShell (including most Wine prefixes).
pub fn powershell_available() -> bool {
    program_available("powershell")
}

/// Print a skip reason in a form that shows up with `cargo test -- --nocapture`.
pub fn skip(reason: &str) {
    eprintln!("SKIP: {reason}");
}

/// Create a directory link: a symlink on Unix, a junction on Windows.
///
/// Junctions need no elevation, unlike Windows file symlinks, so a test can
/// prove that the path jail follows a reparse point instead of trusting mode
/// bits. Returns false when the host refuses (an old filesystem, a container
/// without the privilege); the caller skips.
pub fn dir_link_or_skip(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        // `mklink /J` is a cmd builtin and works without Developer Mode.
        Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            && link.exists()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

/// A hook fixture name (without extension) resolved for this platform.
///
/// Hooks are spawned through `platform::program`, so Windows fixtures are
/// `.cmd` (or `.ps1` where a native script is clearer) and Unix fixtures stay
/// `.sh`.
pub fn hook_fixture(name: &str) -> PathBuf {
    let extension = if cfg!(windows) { "cmd" } else { "sh" };
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hooks")
        .join(format!("{name}.{extension}"))
}

/// Normalize Windows separators in a model-facing string so assertions can
/// keep using the `/` spelling the prompt examples use.
pub fn slash(text: &str) -> String {
    text.replace('\\', "/")
}

/// The element separator the host uses in printed paths, as a `String` for
/// expected values.
pub fn native_sep() -> &'static str {
    if cfg!(windows) { "\\" } else { "/" }
}
