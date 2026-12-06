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
    resolve_in(program, std::env::var_os("PATH"))
}

/// [`resolve`] against an explicit `PATH` value, such as a child's override.
pub fn resolve_in(program: impl AsRef<OsStr>, search: Option<OsString>) -> Option<PathBuf> {
    let program = program.as_ref();
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return find(path);
    }
    let search = search?;
    #[cfg(windows)]
    {
        let extensions = pathext();
        for dir in std::env::split_paths(&search) {
            let bare = dir.join(program);
            if crate::platform::fs::is_executable(&bare) {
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
    tokio_command_in(program, args, None)
}

/// [`tokio_command`] that looks the program up on `path` (the child's own
/// `PATH` override) instead of the harness's `PATH` when it is given.
pub fn tokio_command_in<I, S>(
    program: impl AsRef<OsStr>,
    args: I,
    path: Option<OsString>,
) -> tokio::process::Command
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let search = path.or_else(|| std::env::var_os("PATH"));
    let (program, args) = invocation_in(program.as_ref(), &args, search);
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    command
}

/// The `PATH` value an environment override table sets, if any. Windows
/// variable names are case-insensitive.
pub fn path_override<'a, I>(env: I) -> Option<OsString>
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    env.into_iter()
        .filter(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case("PATH")
            } else {
                key.as_str() == "PATH"
            }
        })
        .last()
        .map(|(_, value)| OsString::from(value))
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
    invocation_in(program, args, std::env::var_os("PATH"))
}

/// [`invocation`] with the program looked up on an explicit `PATH` value.
pub fn invocation_in(
    program: &OsStr,
    args: &[OsString],
    search: Option<OsString>,
) -> (OsString, Vec<OsString>) {
    let resolved = resolve_in(program, search).unwrap_or_else(|| PathBuf::from(program));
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
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tool(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_path_override_decides_where_the_program_is_found() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        tool(first.path(), "srv");
        let wanted = tool(second.path(), "srv");
        let override_path = std::env::join_paths([second.path(), first.path()]).unwrap();
        assert_eq!(
            resolve_in("srv", Some(override_path.clone())),
            Some(wanted.clone())
        );

        let env = std::collections::BTreeMap::from([(
            "PATH".to_string(),
            override_path.to_string_lossy().into_owned(),
        )]);
        let search = path_override(&env);
        let (program, _) = invocation_in(OsStr::new("srv"), &[], search);
        assert_eq!(PathBuf::from(program), wanted);
    }
}
