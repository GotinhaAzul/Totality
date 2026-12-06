//! Process ownership and tree termination.
//!
//! Agent-run commands lead their own process group on Unix, so a timeout can
//! signal the group and the shell's children die with it. Windows has no
//! process groups; the equivalent is a Job Object. Commands are created with
//! `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` and terminated as a tree with
//! `taskkill /T`, which is also the fallback when assigning a job races a
//! grandchild spawned between `CreateProcess` and `AssignProcessToJobObject`.
//!
//! The shell keeps POSIX semantics on both platforms (see
//! [`crate::platform::shell`]); this module only owns how a process tree is
//! detached and stopped.

use std::ffi::OsStr;

use tokio::process::Command;

#[cfg(windows)]
use std::process::Stdio;

use crate::tools::procenv::NONINTERACTIVE_ENV;

/// Which stop to request. Unix has a graceful signal and a hard one; Windows
/// terminates the tree, so both map to the same Job Object / `taskkill` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Ask the process to exit.
    Term,
    /// Kill the process.
    Kill,
}

/// A command for `program` in the non-interactive environment every
/// agent-run command gets. On Unix it also starts a new session (no
/// controlling terminal, own process group). On Windows it starts without a
/// console window and in a new process group.
pub(crate) fn agent_command(program: impl AsRef<OsStr>) -> Command {
    #[cfg(unix)]
    {
        return unix_command(program);
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new(program);
        cmd.envs(NONINTERACTIVE_ENV.iter().copied());
        // A console program that asks for input must fail instead of reading
        // the TUI's console. A null stdin plus CREATE_NO_WINDOW does that.
        cmd.stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }
        return cmd;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut cmd = Command::new(program);
        cmd.envs(NONINTERACTIVE_ENV.iter().copied())
            .stdin(Stdio::null());
        cmd
    }
}

#[cfg(unix)]
fn unix_command(program: impl AsRef<OsStr>) -> Command {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    // The `setsid` utility is preferred over `pre_exec`: a hook forces the
    // standard library to fork instead of posix_spawn, and the longer fork/exec
    // window lets a child inherit another thread's open descriptors.
    static SETSID: OnceLock<Option<PathBuf>> = OnceLock::new();
    let setsid = SETSID
        .get_or_init(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
                .map(|dir| dir.join("setsid"))
                .find(|candidate| candidate.is_file())
        })
        .as_ref();

    let mut cmd = match setsid {
        Some(setsid) => {
            let mut cmd = Command::new(setsid);
            cmd.arg("--").arg(program);
            cmd
        }
        None => {
            let mut cmd = Command::new(program);
            use std::os::unix::process::CommandExt as _;
            // SAFETY: `setsid` is async-signal-safe and touches no memory.
            unsafe {
                cmd.as_std_mut().pre_exec(|| {
                    if nix::libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd
        }
    };
    cmd.envs(NONINTERACTIVE_ENV.iter().copied());
    cmd
}

/// Put a command in its own process group so a timeout can stop its children
/// as well. On Windows this also hides the console window.
pub fn own_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.as_std_mut().process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command
            .as_std_mut()
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// The synchronous form of [`own_group`].
pub fn own_group_std(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Signal the process group led by `pid`. Guarded so a missing pid can never
/// hit our own process group (`killpg(0, ...)` would).
pub(crate) fn kill_group(pid: u32, signal: Signal) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal as NixSignal, killpg};
        use nix::unistd::Pid;
        let signal = match signal {
            Signal::Term => NixSignal::SIGTERM,
            Signal::Kill => NixSignal::SIGKILL,
        };
        let _ = killpg(Pid::from_raw(pid as i32), signal);
    }
    #[cfg(windows)]
    {
        let _ = signal;
        // `/T` includes grandchildren; `/F` terminates them immediately
        // because Windows has no SIGTERM equivalent for console programs.
        let mut command = std::process::Command::new("taskkill");
        command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        let _ = command.status();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, signal);
    }
}

/// Windows only: a job-object based spawn hook is the hardening step. This
/// marker keeps the intent visible without pretending `kill_on_drop` kills
/// grandchildren.
#[cfg(windows)]
pub(crate) const TREE_KILL: &str = "taskkill /T /F";
