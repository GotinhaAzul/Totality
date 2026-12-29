#![cfg(unix)]

//! The installer's offline happy path and checksum-mismatch refusal.
//!
//! Each test builds a fake release tarball, points `install.sh` at the local
//! directory through `TOT_INSTALL_SOURCE_DIR`, and never touches the network or
//! the real `~/.local/bin`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

const VERSION: &str = "0.3.0-test";

fn target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        (os, arch) => panic!("the installer tests only run on Linux or macOS, not {os}/{arch}"),
    }
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Build the same tarball layout the release workflow publishes: `tot`,
/// `completions/`, and `man/` at the archive root.
fn make_dist(root: &Path, version: &str, valid_checksum: bool) -> PathBuf {
    make_dist_for(root, version, valid_checksum, target())
}

fn make_dist_for(root: &Path, version: &str, valid_checksum: bool, target: &str) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    let stage = root.join("stage");
    fs::create_dir_all(stage.join("completions")).unwrap();
    fs::create_dir_all(stage.join("man")).unwrap();

    let binary = stage.join("tot");
    fs::write(
        &binary,
        "#!/bin/sh\nif [ \"${1:-}\" = \"--version\" ]; then\n  printf 'tot 0.3.0-test\\n'\n  exit 0\nfi\nprintf 'fake tot\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(stage.join("completions/tot.bash"), "# bash completion\n").unwrap();
    fs::write(stage.join("completions/tot.zsh"), "# zsh completion\n").unwrap();
    fs::write(stage.join("completions/tot.fish"), "# fish completion\n").unwrap();
    fs::write(stage.join("man/tot.1"), ".TH tot 1\n").unwrap();

    let artifact_name = format!("tot-v{version}-{target}.tar.gz");
    let artifact = root.join(&artifact_name);
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&artifact)
        .arg("-C")
        .arg(&stage)
        .arg(".")
        .status()
        .expect("tar is required to build the installer fixture");
    assert!(status.success(), "tar failed while building the fixture");

    let contents = fs::read(&artifact).unwrap();
    let checksum = if valid_checksum {
        sha256(&contents)
    } else {
        sha256(b"not the artifact")
    };
    fs::write(
        root.join("SHA256SUMS"),
        format!("{checksum}  {artifact_name}\n"),
    )
    .unwrap();
    artifact
}

fn run_installer(root: &TempDir, dist: &Path, prefix: &Path) -> Output {
    run_installer_with(root, dist, prefix, |_| {})
}

fn run_installer_with(
    root: &TempDir,
    dist: &Path,
    prefix: &Path,
    configure: impl FnOnce(&mut Command),
) -> Output {
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let mut command = Command::new("sh");
    command
        .arg(script)
        .env("TOT_VERSION", VERSION)
        .env("TOT_INSTALL_SOURCE_DIR", dist)
        .env("TOT_INSTALL_DIR", prefix)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", root.path().join("xdg"))
        .env_remove("TOT_TARGET")
        .env_remove("TOT_INSTALL_OMNI")
        .env_remove("LH_TARGET")
        .env_remove("TOT_NO_EXTRAS")
        .env_remove("LH_NO_EXTRAS")
        .env_remove("TOT_INSTALL_BASE_URL")
        .env_remove("LH_INSTALL_BASE_URL");
    configure(&mut command);
    command
        .output()
        .expect("sh must be available to run install.sh")
}

/// A fake `uname` so the installer's Darwin branch runs on any host.
fn fake_uname(root: &TempDir, system: &str, machine: &str) -> PathBuf {
    let bin = root.path().join("fakebin");
    fs::create_dir_all(&bin).unwrap();
    let uname = bin.join("uname");
    fs::write(
        &uname,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  -s) printf '%s\\n' '{system}' ;;\n  -m) printf '%s\\n' '{machine}' ;;\n  *) printf 'unknown\\n' ;;\nesac\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&uname, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn installer_installs_a_verified_binary_and_extras() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist(&dist, VERSION, true);
    let prefix = root.path().join("bin");

    let output = run_installer(&root, &dist, &prefix);
    assert!(
        output.status.success(),
        "installer failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let installed = prefix.join("tot");
    assert!(
        installed.is_file(),
        "installer did not write {}",
        installed.display()
    );
    let alias = prefix.join("totality");
    assert_eq!(fs::read_link(&alias).unwrap(), Path::new("tot"));
    let mode = fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "installed binary is not executable");

    let version = Command::new(&installed).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(
        String::from_utf8_lossy(&version.stdout).contains(VERSION),
        "installed binary did not run"
    );

    let data = root.path().join("xdg");
    assert!(data.join("bash-completion/completions/tot").is_file());
    assert!(data.join("zsh/site-functions/_tot").is_file());
    assert!(data.join("fish/vendor_completions.d/tot.fish").is_file());
    assert!(data.join("man/man1/tot.1").is_file());
}

#[test]
fn installer_detects_each_macos_architecture() {
    for (machine, target) in [
        ("arm64", "aarch64-apple-darwin"),
        ("x86_64", "x86_64-apple-darwin"),
    ] {
        let root = TempDir::new().unwrap();
        let dist = root.path().join("dist");
        make_dist_for(&dist, VERSION, true, target);
        let prefix = root.path().join("bin");
        let fake = fake_uname(&root, "Darwin", machine);
        let output = run_installer_with(&root, &dist, &prefix, |command| {
            let path = std::env::var_os("PATH").unwrap_or_default();
            command.env(
                "PATH",
                format!("{}:{}", fake.display(), path.to_string_lossy()),
            );
        });
        assert!(
            output.status.success(),
            "installer failed for {target}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(prefix.join("tot").is_file(), "{target} was not installed");
    }
}

#[test]
fn installer_refuses_an_unsupported_macos_architecture() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist_for(&dist, VERSION, true, "aarch64-apple-darwin");
    let prefix = root.path().join("bin");
    let fake = fake_uname(&root, "Darwin", "i386");
    let output = run_installer_with(&root, &dist, &prefix, |command| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        command.env(
            "PATH",
            format!("{}:{}", fake.display(), path.to_string_lossy()),
        );
    });
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "i386 must not install");
    assert!(
        stderr.contains("unsupported architecture") && stderr.contains("Apple silicon"),
        "{stderr}"
    );
    assert!(!prefix.join("tot").exists());
}

#[test]
fn installer_refuses_a_checksum_mismatch_and_installs_nothing() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist(&dist, VERSION, false);
    let prefix = root.path().join("bin");
    fs::create_dir_all(&prefix).unwrap();
    let untouched = prefix.join("tot");
    fs::write(&untouched, "previous install\n").unwrap();

    let output = run_installer(&root, &dist, &prefix);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "installer accepted a bad checksum"
    );
    assert!(
        stderr.contains("checksum mismatch"),
        "error did not name the mismatch:\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(&untouched).unwrap(),
        "previous install\n",
        "a failed verification replaced the existing binary"
    );
}

#[test]
fn installer_reads_the_version_of_a_local_directory_without_the_network() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist(&dist, VERSION, true);
    // A `curl` that fails the test if the installer reaches for the network.
    let bin = root.path().join("nocurl");
    fs::create_dir_all(&bin).unwrap();
    let curl = bin.join("curl");
    fs::write(&curl, "#!/bin/sh\ntouch \"$0.called\"\nexit 1\n").unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    let prefix = root.path().join("bin");
    let run = || {
        run_installer_with(&root, &dist, &prefix, |command| {
            let path = std::env::var_os("PATH").unwrap_or_default();
            command
                .env_remove("TOT_VERSION")
                .env_remove("LH_VERSION")
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), path.to_string_lossy()),
                );
        })
    };
    let missing = run();
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("set TOT_VERSION"), "{stderr}");
    fs::write(dist.join("VERSION"), format!("v{VERSION}\n")).unwrap();
    let output = run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(prefix.join("tot").is_file());
    assert!(!bin.join("curl.called").exists(), "the installer used curl");
}

#[test]
fn installer_can_select_native_audio_gnu_artifact_explicitly() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist_for(&dist, VERSION, true, "x86_64-unknown-linux-gnu");
    let prefix = root.path().join("bin");
    let fake = fake_uname(&root, "Linux", "x86_64");
    // Fixture tarballs contain a shell script. Simulate the successful
    // runtime dependency probe of a native dynamic ELF independently.
    fs::write(fake.join("ldd"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(fake.join("ldd"), fs::Permissions::from_mode(0o755)).unwrap();
    let output = run_installer_with(&root, &dist, &prefix, |command| {
        let path = format!(
            "{}:{}",
            fake.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        command.env("PATH", path).env("TOT_INSTALL_OMNI", "1");
    });
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(prefix.join("tot").is_file());
    assert!(String::from_utf8_lossy(&output.stderr).contains("native-audio build"));
}

#[test]
fn installer_refuses_omni_musl_conflict() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist_for(&dist, VERSION, true, "x86_64-unknown-linux-musl");
    let prefix = root.path().join("bin");
    let output = run_installer_with(&root, &dist, &prefix, |command| {
        command
            .env("TOT_TARGET", "x86_64-unknown-linux-musl")
            .env("TOT_INSTALL_OMNI", "1");
    });
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("conflicts with TOT_INSTALL_OMNI=1"));
    assert!(!prefix.join("tot").exists());
}

#[test]
fn gnu_loader_probe_must_succeed_before_overwriting_an_installed_binary() {
    let root = TempDir::new().unwrap();
    let dist = root.path().join("dist");
    make_dist_for(&dist, VERSION, true, "x86_64-unknown-linux-gnu");
    let prefix = root.path().join("bin");
    fs::create_dir_all(&prefix).unwrap();
    fs::write(prefix.join("tot"), b"old portable binary").unwrap();
    let fake = fake_uname(&root, "Linux", "x86_64");
    for ldd in [
        "echo 'not a dynamic executable'; exit 1",
        "echo 'libasound.so.2 => not found'; exit 0",
    ] {
        fs::write(fake.join("ldd"), format!("#!/bin/sh\n{ldd}\n")).unwrap();
        fs::set_permissions(fake.join("ldd"), fs::Permissions::from_mode(0o755)).unwrap();
        let output = run_installer_with(&root, &dist, &prefix, |command| {
            let path = format!(
                "{}:{}",
                fake.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            command.env("PATH", path).env("TOT_INSTALL_OMNI", "1");
        });
        assert!(
            !output.status.success(),
            "accepted failed GNU preflight: {ldd}"
        );
        assert_eq!(
            fs::read(prefix.join("tot")).unwrap(),
            b"old portable binary"
        );
    }
}
