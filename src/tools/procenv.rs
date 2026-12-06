//! The process environment every agent-run command gets.
//!
//! Commands the model starts (`bash`, `bg`, `verify`, `test`) must never wait
//! on a human. Two things make that hold regardless of what the command is:
//!
//! - On Unix the child starts a new session, so it has no controlling terminal
//!   and its own process group. Anything that opens `/dev/tty` to prompt (git
//!   credentials, ssh passphrases and host keys, sudo) fails at once instead of
//!   hanging the run or reading keystrokes meant for the TUI.
//! - On Windows the child gets `CREATE_NO_WINDOW` and a null stdin. Console
//!   programs that would prompt fail instead of taking the TUI's console.
//! - A small fixed set of variables turns off prompts, editors, and pagers.
//!
//! The platform details live in [`crate::platform::process`]; this module owns
//! the shared variable list so sandbox setup and commands agree.

use std::ffi::{OsStr, OsString};

/// Variables set on every agent-run command. Each one removes a way a command
/// could block on input; none of them changes what a build or test computes.
pub(crate) const NONINTERACTIVE_ENV: &[(&str, &str)] = &[
    // git asks for credentials on the terminal; fail instead.
    ("GIT_TERMINAL_PROMPT", "0"),
    // `git commit` without -m, `git rebase -i`, `git tag -a`: no editor. git
    // aborts an empty message and keeps the default one elsewhere.
    ("GIT_EDITOR", "true"),
    ("EDITOR", "true"),
    ("VISUAL", "true"),
    // Output is a pipe already, but some tools page anyway when asked to.
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    // Package managers that would otherwise ask.
    ("DEBIAN_FRONTEND", "noninteractive"),
];

/// The same variables as bubblewrap `--setenv` arguments, for a sandbox that
/// clears the environment first.
pub(crate) fn setenv_args() -> Vec<OsString> {
    let mut args = Vec::with_capacity(NONINTERACTIVE_ENV.len() * 3);
    for (name, value) in NONINTERACTIVE_ENV {
        args.push("--setenv".into());
        args.push((*name).into());
        args.push((*value).into());
    }
    args
}

/// A command for `program` in the non-interactive agent environment.
pub(crate) fn command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    crate::platform::process::agent_command(program)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader};

    async fn run(script: &str) -> String {
        let mut cmd = command("bash");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let out = cmd.output().await.expect("spawn bash");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Start a detached shell that prints its pid and stays alive, so the
    /// parent can ask the OS for its session and process group. `ps` keywords
    /// differ between Linux and macOS; `getsid`/`getpgid` do not.
    async fn spawn_detached(mut cmd: tokio::process::Command) -> (tokio::process::Child, i32) {
        cmd.arg("-c")
            .arg("echo $$; sleep 5")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn bash");
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let line = lines
            .next_line()
            .await
            .expect("read pid")
            .expect("pid line");
        let pid: i32 = line.trim().parse().expect("pid");
        (child, pid)
    }

    /// Kill the process group the child leads, then reap it.
    async fn stop_group(mut child: tokio::process::Child, pid: i32) {
        // SAFETY: `kill` with a negated pid signals the process group; the
        // child was started as its leader.
        unsafe {
            nix::libc::kill(-pid, nix::libc::SIGKILL);
        }
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn detached_command_leads_a_new_session() {
        // A session leader started by setsid has no controlling terminal, so
        // git, ssh, and sudo cannot open /dev/tty to prompt.
        let (child, pid) = spawn_detached(command("bash")).await;
        // SAFETY: `getsid` is a pure query for a live child.
        let sid = unsafe { nix::libc::getsid(pid) };
        stop_group(child, pid).await;
        assert_eq!(sid, pid, "the child is its own session leader");
    }

    #[tokio::test]
    async fn detached_command_has_no_controlling_terminal() {
        let out = run("if (: < /dev/tty) 2>/dev/null; then echo tty; else echo no-tty; fi").await;
        assert_eq!(out, "no-tty");
    }

    #[tokio::test]
    async fn detached_command_leads_its_own_process_group() {
        // kill_group signals the group named by the child's pid.
        let (child, pid) = spawn_detached(command("bash")).await;
        // SAFETY: `getpgid` is a pure query for a live child.
        let pgid = unsafe { nix::libc::getpgid(pid) };
        stop_group(child, pid).await;
        assert_eq!(pgid, pid, "the child leads its own process group");
    }

    #[tokio::test]
    async fn detached_command_cannot_prompt_through_git() {
        let out = run("echo \"$GIT_TERMINAL_PROMPT $GIT_EDITOR $PAGER\"").await;
        assert_eq!(out, "0 true cat");
    }
}
