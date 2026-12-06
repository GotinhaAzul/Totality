//! The POSIX shell used by `bash`, `bg`, verify, and external tools.
//!
//! On Unix `bash` is expected at `bash` on `PATH`. On Windows the shell must
//! be Git for Windows Bash (or MSYS2): it is the same POSIX command language,
//! so the destructive-git guard, the read-only/network classifier, undo
//! snapshots, scope gates, and PoC replay keep working without a second
//! parser. Discovery follows `TOT_BASH`, the Git installation that owns
//! `git --exec-path`, `PATH`, then the standard install locations. The WSL
//! launcher in `%SystemRoot%\System32\bash.exe` is skipped unless `TOT_BASH`
//! names it: it would run Linux paths against a Windows working directory.
//!
//! When no shell is installed, shell-backed tools return `SHELL_REQUIRED` and
//! every other tool keeps working.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::platform::SHELL_REQUIRED;

/// The shell program, or an actionable `SHELL_REQUIRED` message.
pub fn bash() -> Result<&'static Path, String> {
    static CACHE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    CACHE
        .get_or_init(discover)
        .as_ref()
        .map(PathBuf::as_path)
        .map_err(Clone::clone)
}

/// Whether a POSIX shell is available.
pub fn available() -> bool {
    bash().is_ok()
}

/// A command for `bash` in the non-interactive agent environment.
pub fn command() -> Result<tokio::process::Command, String> {
    let program = bash()?;
    Ok(crate::platform::process::agent_command(program))
}

/// The synchronous form, for the external editor and other blocking helpers.
pub fn std_command() -> Result<std::process::Command, String> {
    let program = bash()?;
    let mut command = std::process::Command::new(program);
    command.envs(crate::tools::procenv::NONINTERACTIVE_ENV.iter().copied());
    Ok(command)
}

/// `SHELL_REQUIRED` with the platform's install hint.
pub fn required() -> String {
    format!(
        "{SHELL_REQUIRED}: the shell tools need bash. {}",
        install_hint()
    )
}

fn install_hint() -> &'static str {
    #[cfg(windows)]
    {
        "Install Git for Windows (https://git-scm.com/download/win), which provides bash.exe, or set TOT_BASH to an existing bash.exe. File tools, sessions, and git keep working without it."
    }
    #[cfg(not(windows))]
    {
        "Install bash or set TOT_BASH to its path. File tools, sessions, and git keep working without it."
    }
}

fn discover() -> Result<PathBuf, String> {
    if let Some(explicit) = crate::paths::env_os("BASH") {
        let path = PathBuf::from(explicit);
        if validate(&path) {
            return Ok(path);
        }
        return Err(format!(
            "{SHELL_REQUIRED}: TOT_BASH points at {}, but it is not a working bash. {}",
            path.display(),
            install_hint()
        ));
    }
    #[cfg(windows)]
    {
        if let Some(path) = discover_windows() {
            return Ok(path);
        }
    }
    #[cfg(not(windows))]
    {
        for candidate in ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"] {
            let path = PathBuf::from(candidate);
            if validate(&path) {
                return Ok(path);
            }
        }
        if let Some(path) = on_path("bash") {
            if validate(&path) {
                return Ok(path);
            }
        }
    }
    Err(required())
}

/// Resolve an installed bash and check it once with `bash --version`.
fn validate(path: &Path) -> bool {
    if !crate::platform::fs::is_executable(path) {
        return false;
    }
    std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(windows))]
fn on_path(name: &str) -> Option<PathBuf> {
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .map(|dir| dir.join(name))
        .find(|candidate| crate::platform::fs::is_executable(candidate))
}

#[cfg(windows)]
fn discover_windows() -> Option<PathBuf> {
    // The Git installation that owns `git` is the best predictor of the bash
    // the user actually uses.
    for root in git_roots() {
        for relative in [r"bin\bash.exe", r"usr\bin\bash.exe"] {
            let path = root.join(relative);
            if validate(&path) {
                return Some(path);
            }
        }
    }
    if let Some(path) = where_bash() {
        return Some(path);
    }
    let mut roots = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(variable) {
            roots.push(PathBuf::from(base).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join(r"Programs\Git"));
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(&profile).join(r"scoop\apps\git\current"));
        roots.push(PathBuf::from(profile).join(r"scoop\persist\git"));
    }
    roots.push(PathBuf::from(r"C:\msys64"));
    roots.push(PathBuf::from(r"C:\cygwin64"));
    for root in roots {
        for relative in [r"bin\bash.exe", r"usr\bin\bash.exe"] {
            let path = root.join(relative);
            if validate(&path) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(windows)]
fn git_roots() -> Vec<PathBuf> {
    let Ok(output) = std::process::Command::new("git")
        .args(["--exec-path"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let path = PathBuf::from(path);
    // <root>\mingw64\libexec\git-core -> <root>
    path.ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .into_iter()
        .collect()
}

#[cfg(windows)]
fn where_bash() -> Option<PathBuf> {
    let output = std::process::Command::new("where")
        .arg("bash")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        // `System32\bash.exe` is the WSL launcher, not Git Bash.
        .find(|path| {
            !path
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(r"\system32\")
                && validate(path)
        })
}

/// The command line used in diagnostics and tests.
pub fn display_name() -> OsString {
    bash()
        .map(|path| path.as_os_str().to_os_string())
        .unwrap_or_else(|_| OsString::from("bash"))
}
