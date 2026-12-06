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

#![allow(dead_code, unused_imports)]

use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};

// The library exposes its test kit so integration tests share the exact
// discovery and DACL code the unit tests use.
pub use totality::platform::testkit::{
    bash_available, git_available, powershell_available, program_available, sh_available,
};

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
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hooks")
        .join(format!("{name}.{extension}"));
    // Under Wine `CARGO_MANIFEST_DIR` is a Unix path and `cmd.exe` cannot
    // launch it; canonicalizing turns it into the `Z:\...` spelling a child
    // process understands. On a native Windows or Unix host this is the same
    // absolute path.
    let path = path.canonicalize().unwrap_or(path);
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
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
