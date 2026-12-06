//! Program lookup and native launchers.
//!
//! On Windows `npx`, `uvx`, formatter shims, and npm-installed LSP servers are
//! `.cmd` files, which `CreateProcess` cannot run directly; `.ps1` scripts
//! need PowerShell. This is the one place that knows about `PATHEXT` and the
//! launcher prefixes. Unix resolves an executable on `PATH` exactly as before.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Resolve `program` to a path. A name without a separator is searched on
/// `PATH` (with `PATHEXT` on Windows); a path is checked as given.
pub fn resolve(program: impl AsRef<OsStr>) -> Option<PathBuf> {
    let program = program.as_ref();
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return find(path);
    }
    let search = std::env::var_os("PATH")?;
    #[cfg(windows)]
    {
        let extensions = pathext();
        for dir in std::env::split_paths(&search) {
            let bare = dir.join(program);
            if bare.is_file() {
                return Some(bare);
            }
            for extension in &extensions {
                let candidate = dir.join(format!("{}{extension}", program.to_string_lossy()));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        std::env::split_paths(&search)
            .map(|dir| dir.join(program))
            .find(|candidate| crate::platform::fs::is_executable(candidate))
    }
}

fn find(path: &Path) -> Option<PathBuf> {
    if crate::platform::fs::is_executable(path) {
        return Some(path.to_path_buf());
    }
    #[cfg(windows)]
    {
        if path.extension().is_none() {
            for extension in pathext() {
                let mut candidate = path.as_os_str().to_os_string();
                candidate.push(extension);
                let candidate = PathBuf::from(candidate);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn pathext() -> Vec<String> {
    std::env::var_os("PATHEXT")
        .map(|value| {
            value
                .to_string_lossy()
                .split(';')
                .filter(|extension| !extension.is_empty())
                .map(|extension| {
                    if extension.starts_with('.') {
                        extension.to_ascii_lowercase()
                    } else {
                        format!(".{}", extension.to_ascii_lowercase())
                    }
                })
                .collect()
        })
        .filter(|extensions: &Vec<String>| !extensions.is_empty())
        .unwrap_or_else(|| {
            [".com", ".exe", ".bat", ".cmd"]
                .iter()
                .map(|extension| (*extension).to_string())
                .collect()
        })
}

/// An async command that runs `program` with `args`, using the native
/// launcher on Windows when the resolved file is a script.
pub fn tokio_command<I, S>(program: impl AsRef<OsStr>, args: I) -> tokio::process::Command
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let (program, args) = invocation(program.as_ref(), &args);
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    command
}

/// A synchronous command with the same launcher rules as [`tokio_command`].
pub fn std_command<I, S>(program: impl AsRef<OsStr>, args: I) -> std::process::Command
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let (program, args) = invocation(program.as_ref(), &args);
    let mut command = std::process::Command::new(program);
    command.args(args);
    command
}

/// The `(program, args)` pair to spawn. On Unix this is the program unchanged.
pub fn invocation(program: &OsStr, args: &[OsString]) -> (OsString, Vec<OsString>) {
    let resolved = resolve(program).unwrap_or_else(|| PathBuf::from(program));
    #[cfg(windows)]
    {
        let extension = resolved
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "cmd" | "bat" => {
                let mut line = quote_cmd(&resolved.as_os_str().to_string_lossy());
                for arg in args {
                    line.push(' ');
                    line.push_str(&quote_cmd(&arg.to_string_lossy()));
                }
                (
                    OsString::from("cmd"),
                    vec![
                        OsString::from("/d"),
                        OsString::from("/s"),
                        OsString::from("/c"),
                        OsString::from(line),
                    ],
                )
            }
            "ps1" => {
                let mut out = vec![
                    OsString::from("-NoProfile"),
                    OsString::from("-ExecutionPolicy"),
                    OsString::from("Bypass"),
                    OsString::from("-File"),
                    resolved.into_os_string(),
                ];
                out.extend(args.iter().cloned());
                (OsString::from("powershell.exe"), out)
            }
            _ => (resolved.into_os_string(), args.to_vec()),
        }
    }
    #[cfg(not(windows))]
    {
        (resolved.into_os_string(), args.to_vec())
    }
}

#[cfg(windows)]
fn quote_cmd(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.contains([' ', '\t', '"', '&', '|', '<', '>', '^', '(', ')']) {
        return arg.to_string();
    }
    // `cmd` quoting is not the C runtime's: wrap in quotes and escape embedded
    // quotes by doubling them.
    format!("\"{}\"", arg.replace('"', "\"\""))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn cmd_shims_go_through_cmd_exe() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("prettier.cmd");
        std::fs::write(&shim, "@echo off\r\n").unwrap();
        let (program, args) = invocation(shim.as_os_str(), &[OsString::from("--write")]);
        assert_eq!(program, OsString::from("cmd"));
        assert_eq!(args[0], OsString::from("/d"));
        assert_eq!(args[1], OsString::from("/s"));
        assert_eq!(args[2], OsString::from("/c"));
        assert!(args[3].to_string_lossy().contains("--write"));
    }

    #[test]
    fn powershell_scripts_go_through_powershell() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hook.ps1");
        std::fs::write(&script, "exit 0\r\n").unwrap();
        let (program, args) = invocation(script.as_os_str(), &[]);
        assert_eq!(program, OsString::from("powershell.exe"));
        assert!(args.iter().any(|arg| arg == "-NoProfile"));
        assert!(args.iter().any(|arg| arg == "-File"));
    }

    #[test]
    fn pathext_finds_a_cmd_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("tool.cmd");
        std::fs::write(&shim, "@echo off\r\n").unwrap();
        let old_path = std::env::var_os("PATH");
        let mut search = OsString::from(dir.path().as_os_str());
        if let Some(old) = &old_path {
            search.push(";");
            search.push(old);
        }
        unsafe {
            std::env::set_var("PATH", &search);
        }
        let resolved = resolve("tool");
        unsafe {
            match &old_path {
                Some(old) => std::env::set_var("PATH", old),
                None => std::env::remove_var("PATH"),
            }
        }
        assert_eq!(resolved, Some(shim));
    }
}

/// Configure a child so a console program cannot read the TUI. Used for
/// MCP/hook/extensions spawned outside the agent-command path.
pub fn quiet_stdin(command: &mut tokio::process::Command) {
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}
