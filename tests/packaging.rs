//! The Homebrew formula renderer: every release checksum must be present, and
//! no template placeholder may survive.
//!
//! Homebrew is the macOS/Linux package. Windows installs from `install.ps1`,
//! so this renderer and its `sh` script are Unix-only by design.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn sha(seed: u8) -> String {
    format!("{:02x}", seed).repeat(32)
}

fn sums(version: &str, targets: &[&str]) -> String {
    targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            format!("{}  tot-v{version}-{target}.tar.gz\n", sha(index as u8 + 1))
        })
        .collect()
}

fn render(root: &Path, version: &str, checksums: &str) -> Output {
    let path = root.join("SHA256SUMS");
    fs::write(&path, checksums).unwrap();
    Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/homebrew/render.sh"))
        .arg(version)
        .arg(&path)
        .output()
        .expect("sh must run render.sh")
}

const TARGETS: &[&str] = &[
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

#[test]
fn the_homebrew_formula_renders_all_four_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let output = render(dir.path(), "1.2.3", &sums("1.2.3", TARGETS));
    let formula = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "render failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(formula.contains("version \"1.2.3\""), "{formula}");
    for (index, target) in TARGETS.iter().enumerate() {
        assert!(formula.contains(target), "{target} missing from {formula}");
        assert!(
            formula.contains(&sha(index as u8 + 1)),
            "{target} checksum missing from {formula}"
        );
    }
    assert!(!formula.contains("__"), "an unreplaced placeholder remains");
    assert!(
        !formula.contains("depends_on \"rust\""),
        "macOS now gets a binary"
    );
}

#[test]
fn the_renderer_refuses_a_missing_macos_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let incomplete = sums(
        "1.2.3",
        &["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"],
    );
    let output = render(dir.path(), "1.2.3", &incomplete);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a missing artifact must fail");
    assert!(stderr.contains("missing or malformed SHA-256"), "{stderr}");
}
