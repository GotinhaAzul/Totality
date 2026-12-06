//! `bash` tool.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::sandbox::Sandbox;
use crate::text::head_and_tail;
use crate::tools::{
    Tool, ToolContext, ToolPack, ToolResult, object_schema, optional_str, optional_u64,
    required_str,
};

/// Default wall-clock limit for one command.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Hard ceiling; larger values are clamped.
const MAX_TIMEOUT_SECS: u64 = 600;
/// Combined bytes captured from the start of stdout and stderr.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
/// Bytes each stream also keeps from its end once the capture is full, so
/// a long build still shows how it finished.
const TAIL_CAPTURE_BYTES: usize = 256 * 1024;
/// Combined bytes returned to the model (start and end; the middle is
/// dropped first).
const MAX_PREVIEW_BYTES: usize = 64 * 1024;
/// Of `MAX_PREVIEW_BYTES`, the part kept from the start.
const PREVIEW_HEAD_BYTES: usize = 16 * 1024;
/// How often a running command's live tail is sent to the frontend.
const LIVE_INTERVAL: Duration = Duration::from_millis(250);
/// How long a terminated process group gets after SIGTERM.
const TERM_GRACE: Duration = Duration::from_secs(2);

pub struct BashTool;

/// Build a non-interactive shell command in its own process group.
///
/// Shared with `bg` so both tools agree on shell semantics and group
/// ownership: a timeout or stop can signal the whole tree. When `sandbox` is
/// present the command is wrapped by the OS sandbox; a failure is returned to
/// the caller and must never fall back to an unsandboxed run.
pub(crate) fn shell_command(
    command: &str,
    cwd: &Path,
    sandbox: Option<&Sandbox>,
) -> Result<tokio::process::Command, String> {
    if let Some(sandbox) = sandbox {
        return sandbox.wrap(command, cwd);
    }
    let mut cmd = crate::platform::shell::command()?;
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd)
}

/// Error returned when the sandbox cannot build a command. Fail closed: the
/// model gets an actionable message instead of an unsandboxed run.
pub(crate) fn sandbox_error(message: &str) -> ToolResult {
    if message.starts_with(crate::platform::SHELL_REQUIRED) {
        return ToolResult::err(crate::platform::SHELL_REQUIRED, message.to_string());
    }
    let hint = if message.contains("--no-sandbox") {
        String::new()
    } else {
        "\n\nNo command was run. Rerun with --no-sandbox only if unsandboxed shell access is acceptable.".to_string()
    };
    ToolResult::err("SANDBOX_UNAVAILABLE", format!("{message}{hint}"))
}

/// Signal a process group. Guarded so a missing pid can never hit our own
/// process group (`killpg(0, ...)` would do exactly that).
pub(crate) fn kill_group(pid: u32, signal: crate::platform::process::Signal) {
    crate::platform::process::kill_group(pid, signal);
}

/// SIGTERM the child's process group, wait up to two seconds, then SIGKILL.
///
/// Returns the exit status when the child could be reaped. The group is
/// SIGKILLed even after a clean exit so orphaned grandchildren cannot keep
/// running with the pipes open.
pub(crate) async fn terminate_group(
    child: &mut tokio::process::Child,
) -> Option<std::process::ExitStatus> {
    let pid = child.id();
    if let Some(pid) = pid {
        kill_group(pid, crate::platform::process::Signal::Term);
    }
    let status = match tokio::time::timeout(TERM_GRACE, child.wait()).await {
        Ok(result) => result.ok(),
        Err(_) => {
            if let Some(pid) = pid {
                kill_group(pid, crate::platform::process::Signal::Kill);
            }
            let _ = child.start_kill();
            match tokio::time::timeout(TERM_GRACE, child.wait()).await {
                Ok(result) => result.ok(),
                Err(_) => None,
            }
        }
    };
    if let Some(pid) = pid {
        kill_group(pid, crate::platform::process::Signal::Kill);
    }
    status
}

impl BashTool {
    async fn run(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let command = match required_str(args, "command") {
            Ok(command) => command,
            Err(err) => return err,
        };
        let timeout_secs = optional_u64(args, "timeout")
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let cwd = match optional_str(args, "cwd") {
            Some(raw) => match ctx.resolve(&raw) {
                Ok(path) => path,
                Err(err) => return err,
            },
            None => ctx.cwd.clone(),
        };

        // Scope gate first: nothing is spawned for an out-of-scope command.
        let gate = match crate::tools::security_gate(ctx, &command) {
            Ok(gate) => gate,
            Err(err) => return err,
        };
        if let Err(message) = gate {
            return ToolResult::err("SEC_SCOPE", message);
        }
        if !ctx.policy.unrestricted
            && let Some(message) = crate::tools::git::destructive_git(&command)
        {
            return ToolResult::err("GIT_DESTRUCTIVE", message);
        }

        // A command that deletes or overwrites is snapshotted first, so
        // `undo` and `/rewind` can bring the files back even though the
        // change happens outside the harness's own write path.
        let snapshots = crate::tools::undo::bash_snapshots(ctx, &command);
        // Anything else it writes is found by comparing the workspace before
        // and after, so the verify gate and review see a `python` script or
        // a code generator the same way they see an `edit`.
        let reads_only = crate::policy::command::reads_only(&command);
        let watch = if reads_only {
            None
        } else {
            crate::tools::changes::WorkspaceWatch::capture(&ctx.cwd)
        };

        if ctx.is_cancelled() {
            return cancelled_result();
        }

        let mut cmd = match shell_command(&command, &cwd, ctx.services.sandbox.as_deref()) {
            Ok(cmd) => cmd,
            Err(message) => return sandbox_error(&message),
        };
        cmd.kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let hint = if ctx.services.sandbox.is_some() {
                    "the sandbox backend failed to start the command; fix the backend or rerun with --no-sandbox"
                } else {
                    "check that bash is installed and the directory exists"
                };
                return ToolResult::err(
                    "SPAWN_FAILED",
                    format!(
                        "could not start bash in {}: {err}; {hint}, then retry with {{'command': '...'}}",
                        cwd.display()
                    ),
                );
            }
        };

        let captured = Arc::new(AtomicUsize::new(0));
        // The frontend's live tail of what the command prints.
        let sink = crate::tools::live::current();
        let live = sink
            .as_ref()
            .map(|_| crate::tools::live::LiveTail::default());
        let stdout_task = spawn_reader_live(child.stdout.take(), captured.clone(), live.clone());
        let stderr_task = spawn_reader_live(child.stderr.take(), captured.clone(), live.clone());
        let mut ticker = tokio::time::interval(LIVE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sent = 0u64;

        enum Outcome {
            Exited(std::io::Result<std::process::ExitStatus>),
            TimedOut,
            Cancelled,
        }

        let sleep = tokio::time::sleep(Duration::from_secs(timeout_secs));
        tokio::pin!(sleep);
        let cancel = ctx.cancel.cancelled();
        tokio::pin!(cancel);

        let outcome = loop {
            tokio::select! {
                status = child.wait() => break Outcome::Exited(status),
                _ = &mut sleep => break Outcome::TimedOut,
                _ = &mut cancel => break Outcome::Cancelled,
                _ = ticker.tick() => {
                    if let (Some(sink), Some(live)) = (&sink, &live) {
                        crate::tools::live::send_if_changed(sink, live, &mut sent);
                    }
                }
            }
        };

        let (status, timed_out, cancelled) = match outcome {
            Outcome::Exited(status) => (status.ok(), false, false),
            Outcome::TimedOut => (terminate_group(&mut child).await, true, false),
            Outcome::Cancelled => (terminate_group(&mut child).await, false, true),
        };

        // Drain both streams together: one stray grandchild must not add a
        // second grace period to the other stream.
        let (stdout, stderr) = tokio::join!(collect(stdout_task), collect(stderr_task));
        let exit_code = status.and_then(|status| status.code());

        let (body, shown_whole) = render_preview(&stdout, &stderr);
        let mut details = json!({
            "exit_code": exit_code,
            "timed_out": timed_out,
            "cancelled": cancelled,
        });
        let natives = crate::tools::bash_intent::classify(&command);
        if !natives.is_empty() {
            details["native"] = json!(
                natives
                    .iter()
                    .map(|native| native.tool())
                    .collect::<Vec<_>>()
            );
        }
        // A plain `cat`/`head`/`sed -n` whose whole output reached the result
        // showed the model those lines, like a `read`. The run loop credits
        // them to the read-before-edit guard once the result cap is known.
        if reads_only && shown_whole && exit_code == Some(0) && !timed_out && !cancelled {
            let credits = read_credits(ctx, &cwd, &command);
            if !credits.is_empty() {
                details["read_credit"] = json!(credits);
            }
        }
        let mut snapshot_note = String::new();
        let mut entries = crate::tools::undo::bash_change_entries(&snapshots);
        let mut observed_note = String::new();
        if let Some(watch) = &watch {
            let covered: Vec<&str> = snapshots
                .iter()
                .map(|snapshot| snapshot.display.as_str())
                .collect();
            let observed = observed_entries(ctx, watch, &covered);
            if !observed.is_empty() {
                let names: Vec<&str> = observed
                    .iter()
                    .take(5)
                    .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                    .collect();
                let more = observed.len().saturating_sub(names.len());
                let more = if more > 0 {
                    format!(", and {more} more")
                } else {
                    String::new()
                };
                observed_note = format!(
                    "[changed] this command changed {} file(s): {}{more}. They count as edits for verify and review. Undo can delete a file it created but cannot restore one it rewrote.\n",
                    observed.len(),
                    names.join(", ")
                );
                entries.extend(observed);
            }
        }
        if !entries.is_empty() {
            let snapshotted = entries
                .iter()
                .filter(|entry| entry.get("observed").is_none())
                .count();
            if snapshotted > 0 {
                let names: Vec<&str> = entries
                    .iter()
                    .filter(|entry| entry.get("observed").is_none())
                    .take(5)
                    .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                    .collect();
                let more = snapshotted.saturating_sub(names.len());
                let more = if more > 0 {
                    format!(", and {more} more")
                } else {
                    String::new()
                };
                let limit = if snapshots.len() >= crate::tools::undo::MAX_BASH_SNAPSHOTS {
                    " (snapshot limit reached; some files were not captured)"
                } else {
                    ""
                };
                snapshot_note = format!(
                    "[snapshot] saved {} file(s) before this command: {}{more}{limit}. If it deleted or overwrote something you need, undo restores it and /rewind brings it back.\n",
                    snapshotted,
                    names.join(", ")
                );
            }
            details["session"] = json!(entries);
        }

        let mut content = String::new();
        let is_error = if timed_out {
            content.push_str(&format!(
                "[timeout] command exceeded {timeout_secs}s and was terminated (SIGTERM, then SIGKILL after 2s); reduce the work, raise timeout up to {}s, or use bg for long-running commands.\n\n",
                MAX_TIMEOUT_SECS
            ));
            true
        } else if cancelled {
            content.push_str(
                "[cancelled] command was cancelled and its process group was terminated; the output below is partial (what it printed before that). Re-run it when ready.\n\n",
            );
            true
        } else if exit_code == Some(0) {
            false
        } else {
            match exit_code {
                Some(code) => content.push_str(&format!(
                    "[exit {code}] command failed; inspect the output below, then adjust the command or code and retry.\n\n"
                )),
                None => content.push_str(
                    "[exit -1] command ended without an exit code (killed by a signal); inspect the output and retry the command.\n\n",
                ),
            }
            true
        };
        content.push_str(&snapshot_note);
        content.push_str(&observed_note);
        content.push_str(&body);

        ToolResult {
            content,
            is_error,
            details: Some(details),
        }
    }
}

#[async_trait]
impl Tool for BashTool {
    fn preview_tail(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Run a non-interactive shell command with a timeout (default 120s, max 600s)."
    }

    fn evidence_enabled(&self) -> bool {
        true
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "command": {"type": "string", "description": "Shell command run with bash -lc"},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS, "description": "Seconds (default 120). Use bg for servers and watchers."},
                "cwd": {"type": "string", "description": "Working directory, relative to the session cwd"}
            }),
            &["command"],
        )
    }

    fn pack(&self) -> ToolPack {
        ToolPack::Core
    }

    fn read_only(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult {
        self.run(ctx, &args).await
    }
}

fn cancelled_result() -> ToolResult {
    ToolResult {
        content: "[cancelled] command was not started because the turn was cancelled; re-run it when ready."
            .to_string(),
        is_error: true,
        details: Some(json!({
            "exit_code": null,
            "timed_out": false,
            "cancelled": true,
        })),
    }
}

/// A reader task plus the bytes it has already produced. The shared buffer
/// survives an abort, so a cancelled or timed-out command keeps the output
/// it printed before the pipe was orphaned.
pub(crate) struct ReaderTask {
    handle: JoinHandle<Vec<u8>>,
    seen: Arc<Mutex<Vec<u8>>>,
}

pub(crate) fn spawn_reader<R>(reader: Option<R>, captured: Arc<AtomicUsize>) -> ReaderTask
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    spawn_reader_live(reader, captured, None)
}

/// [`spawn_reader`] that also feeds `live` with everything read.
pub(crate) fn spawn_reader_live<R>(
    reader: Option<R>,
    captured: Arc<AtomicUsize>,
    live: Option<crate::tools::live::LiveTail>,
) -> ReaderTask
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let seen = Arc::new(Mutex::new(Vec::new()));
    let task_seen = seen.clone();
    let handle = tokio::spawn(async move {
        let Some(mut reader) = reader else {
            return Vec::new();
        };
        use tokio::io::AsyncReadExt;
        // What did not fit the head: the last TAIL_CAPTURE_BYTES of it, and
        // how much was dropped in between.
        let mut tail = std::collections::VecDeque::<u8>::new();
        let mut dropped = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Some(live) = &live {
                        live.push(&buf[..n]);
                    }
                    let previous = captured.fetch_add(n, Ordering::SeqCst);
                    let take = n.min(MAX_CAPTURE_BYTES.saturating_sub(previous));
                    let mut out = task_seen.lock().expect("reader buffer");
                    out.extend_from_slice(&buf[..take]);
                    drop(out);
                    tail.extend(&buf[take..n]);
                    if tail.len() > TAIL_CAPTURE_BYTES {
                        let excess = tail.len() - TAIL_CAPTURE_BYTES;
                        tail.drain(..excess);
                        dropped += excess;
                    }
                }
            }
        }
        let mut out = task_seen.lock().expect("reader buffer");
        if dropped > 0 {
            out.extend_from_slice(
                format!("\n[... {dropped} bytes of output omitted ...]\n").as_bytes(),
            );
        }
        out.extend(tail);
        out.clone()
    });
    ReaderTask { handle, seen }
}

/// Await a reader, but never block on a pipe held open by a stray grandchild.
pub(crate) async fn collect(task: ReaderTask) -> Vec<u8> {
    let ReaderTask { mut handle, seen } = task;
    tokio::select! {
        result = &mut handle => result.unwrap_or_default(),
        _ = tokio::time::sleep(TERM_GRACE) => {
            handle.abort();
            seen.lock().map(|bytes| bytes.clone()).unwrap_or_default()
        }
    }
}

/// `details.session` entries for files the command changed that no
/// snapshot covers (`covered` names the snapshotted paths). They carry no snapshot, so undo refuses to rewrite them;
/// a file the command created can still be deleted.
fn observed_entries(
    ctx: &ToolContext,
    watch: &crate::tools::changes::WorkspaceWatch,
    covered: &[&str],
) -> Vec<Value> {
    let root = std::fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let mut out = Vec::new();
    for change in watch.changes() {
        let display = change
            .path
            .strip_prefix(&root)
            .map(|relative| relative.to_string_lossy().into_owned())
            .unwrap_or_else(|_| crate::tools::display_path(&ctx.cwd, &change.path));
        // A snapshotted path already has its entry, or was rewritten with the
        // same bytes and is no change at all.
        if covered.contains(&display.as_str()) {
            continue;
        }
        let after = if change.removed {
            crate::tools::undo::content_hash(b"")
        } else {
            match std::fs::read(&change.path) {
                Ok(bytes) => crate::tools::undo::content_hash(&bytes),
                Err(_) => continue,
            }
        };
        let mut entry = json!({
            "kind": "fs-change",
            "path": display,
            "bash": true,
            "observed": true,
            "removed": change.removed,
            "after_sha256": after,
        });
        if change.created {
            entry["created"] = json!(true);
        } else {
            entry["snapshot_error"] =
                json!("a bash command changed it without naming it, so no snapshot was taken");
        }
        out.push(entry);
    }
    out
}

/// `[{path, start, end}]` for the files a plain read printed, resolved
/// against the command's directory and the session's path jail.
fn read_credits(ctx: &ToolContext, cwd: &Path, command: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for read in crate::tools::bash_intent::plain_reads(command) {
        let joined = cwd.join(&read.path);
        let Ok(path) = ctx.resolve(&joined.to_string_lossy()) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let total = crate::tools::read::line_count(&String::from_utf8_lossy(&bytes));
        let (start, end) = read.lines.resolve(total).unwrap_or((0, 0));
        out.push(json!({
            "path": path.to_string_lossy(),
            "start": start,
            "end": end,
            "total": total,
        }));
    }
    out
}

/// The result body, and whether it holds the whole output (nothing dropped
/// by the capture or the preview).
fn render_preview(stdout: &[u8], stderr: &[u8]) -> (String, bool) {
    let mut body = String::new();
    // Color codes and redrawn progress lines are noise for the model.
    let stdout = String::from_utf8_lossy(stdout);
    let stdout = crate::sanitize::terminal_output(&stdout);
    if !stdout.is_empty() {
        body.push_str("stdout:\n");
        body.push_str(&stdout);
        if !body.ends_with('\n') {
            body.push('\n');
        }
    }
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = crate::sanitize::terminal_output(&stderr);
    if !stderr.is_empty() {
        body.push_str("stderr:\n");
        body.push_str(&stderr);
        if !body.ends_with('\n') {
            body.push('\n');
        }
    }
    if body.is_empty() {
        body.push_str("(no output)\n");
    }
    let preview = head_and_tail(
        &body,
        PREVIEW_HEAD_BYTES,
        MAX_PREVIEW_BYTES - PREVIEW_HEAD_BYTES,
    );
    // The preview bound is far below the capture bound, so an untouched
    // preview is also an untouched capture.
    let whole = preview == body;
    (preview, whole)
}

#[cfg(test)]
pub(crate) fn test_context(dir: &Path) -> ToolContext {
    use std::sync::{Arc, Mutex};

    use crate::paths::Paths;
    use crate::session::{APP_VERSION, ArtifactStore, Session, SessionData};
    use crate::tools::SessionHandle;

    let mut paths = Paths::discover(dir).expect("discover paths");
    paths.data_dir = dir.join("data");
    paths.config_dir = dir.join("config");
    let session = Session::create(
        &paths,
        SessionData {
            cwd: dir.display().to_string(),
            endpoint: "http://127.0.0.1:0".into(),
            model: "test".into(),
            profile: "full".into(),
            app: APP_VERSION.into(),
            redact: true,
            context: None,
            permissions: None,
        },
        true,
    )
    .expect("ephemeral session");
    let artifacts =
        Arc::new(ArtifactStore::new("test", Some(dir.join("artifacts"))).expect("artifacts"));
    let handle: SessionHandle = Arc::new(Mutex::new(session));
    ToolContext {
        path_jail: false,
        artifacts,
        paths,
        packs: vec!["core".into(), "coding".into(), "security".into()],
        ..ToolContext::for_dir(dir.to_path_buf(), handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell tool keeps POSIX command semantics on Windows; a host
    /// without Git for Windows returns `SHELL_REQUIRED` before running
    /// anything, so these tests skip instead of asserting on that error.
    macro_rules! require_bash {
        () => {
            if !crate::platform::testkit::bash_available() {
                eprintln!("SKIP: bash (Git for Windows) is not installed");
                return;
            }
        };
    }

    #[tokio::test]
    async fn sandbox_blocks_home_and_git_writes_and_allows_workspace_writes() {
        use crate::config::SandboxMode;
        use crate::sandbox::Sandbox;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::write(workspace.join(".git/config"), "[core]\n").unwrap();
        let sandbox = match Sandbox::new(SandboxMode::WorkspaceWrite, workspace.clone()) {
            Ok(sandbox) => sandbox,
            Err(_) => return, // no backend on this host; fail-closed is unit-tested
        };
        let mut ctx = test_context(dir.path());
        ctx.services.sandbox = Some(Arc::new(sandbox));

        let ssh = BashTool
            .call(&ctx, json!({"command": "cat ~/.ssh/id_ed25519"}))
            .await;
        assert!(ssh.is_error, "home read must fail: {}", ssh.content);

        let inside = BashTool
            .call(
                &ctx,
                json!({"command": "echo ok > inside.txt && cat inside.txt"}),
            )
            .await;
        assert!(!inside.is_error, "{}", inside.content);
        assert!(workspace.join("inside.txt").is_file());

        let home = BashTool
            .call(&ctx, json!({"command": "echo no > $HOME/outside.txt"}))
            .await;
        assert!(home.is_error, "$HOME write must fail: {}", home.content);

        let git = BashTool
            .call(&ctx, json!({"command": "echo no > .git/config"}))
            .await;
        assert!(git.is_error, ".git write must fail: {}", git.content);

        if std::process::Command::new("curl")
            .arg("--version")
            .output()
            .is_ok()
        {
            let net = BashTool
                .call(
                    &ctx,
                    json!({"command": "curl -sS --max-time 2 https://example.com"}),
                )
                .await;
            assert!(net.is_error, "network must be closed: {}", net.content);
        }
    }

    #[tokio::test]
    async fn read_only_sandbox_blocks_workspace_writes() {
        use crate::config::SandboxMode;
        use crate::sandbox::Sandbox;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let sandbox = match Sandbox::new(SandboxMode::ReadOnly, workspace.clone()) {
            Ok(sandbox) => sandbox,
            Err(_) => return,
        };
        let mut ctx = test_context(dir.path());
        ctx.services.sandbox = Some(Arc::new(sandbox));

        let denied = BashTool
            .call(&ctx, json!({"command": "echo no > inside.txt"}))
            .await;
        assert!(denied.is_error, "{}", denied.content);

        let temp = BashTool
            .call(&ctx, json!({"command": "echo ok > /tmp/tot-sandbox-test"}))
            .await;
        assert!(
            !temp.is_error,
            "private /tmp must be writable: {}",
            temp.content
        );
    }

    #[tokio::test]
    async fn the_destructive_git_guard_is_off_only_when_unrestricted() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let command = json!({"command": "git tag -d does-not-exist 2>/dev/null; echo ran"});
        let mut ctx = test_context(dir.path());
        let refused = BashTool.call(&ctx, command.clone()).await;
        assert!(refused.is_error, "{}", refused.content);
        assert!(
            refused.content.contains("GIT_DESTRUCTIVE"),
            "{}",
            refused.content
        );

        ctx.policy.unrestricted = true;
        let ran = BashTool.call(&ctx, command).await;
        assert!(!ran.content.contains("GIT_DESTRUCTIVE"), "{}", ran.content);
        assert!(ran.content.contains("ran"), "{}", ran.content);
    }

    #[tokio::test]
    async fn a_running_command_streams_its_tail_and_cancel_keeps_what_it_printed() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = crate::tools::live::LiveSink {
            call_id: "call_1".into(),
            tx,
        };
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1600)).await;
            cancel.cancel();
        });
        let command = json!({"command": "for i in 1 2 3 4 5 6; do echo tick $i; sleep 0.5; done"});
        let result = crate::tools::live::with_sink(sink, BashTool.call(&ctx, command)).await;
        let mut tails = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::agent::AgentEvent::ToolProgress { call_id, tail } = event {
                assert_eq!(call_id, "call_1");
                tails.push(tail);
            }
        }
        assert!(
            tails.iter().any(|tail| tail.contains("tick 2")),
            "{tails:?}"
        );
        assert!(result.is_error);
        assert!(result.content.contains("partial"), "{}", result.content);
        assert!(result.content.contains("tick 1"), "{}", result.content);
        assert!(result.content.contains("tick 3"), "{}", result.content);
        assert!(!result.content.contains("tick 6"), "{}", result.content);
    }

    #[tokio::test]
    async fn huge_output_keeps_how_the_command_ended() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        // ~2 MB of noise, then the line that matters.
        let command = "i=0; while [ \"$i\" -lt 40000 ]; do i=$((i + 1)); echo \"   Compiling crate-$i v0.1.0 (padding padding)\"; done; echo 'error: THE-REAL-FAILURE' >&2; exit 1";
        let result = BashTool.call(&ctx, json!({"command": command})).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("THE-REAL-FAILURE"),
            "the end of stderr is kept"
        );
        assert!(
            result.content.contains("Compiling crate-40000 "),
            "the end of stdout is kept"
        );
        assert!(
            result.content.contains("Compiling crate-1 "),
            "the start is kept"
        );
        assert!(result.content.contains("bytes of output omitted"));
        assert!(
            result.content.len() <= MAX_PREVIEW_BYTES + 512,
            "{}",
            result.content.len()
        );
    }

    #[tokio::test]
    async fn timeout_terminates_process_group() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let started = std::time::Instant::now();
        let result = BashTool
            .call(&ctx, json!({"command": "sleep 5", "timeout": 1}))
            .await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took {:?}",
            started.elapsed()
        );
        assert!(result.is_error);
        assert!(
            result.content.starts_with("[timeout]"),
            "{}",
            result.content
        );
        assert_eq!(result.details.unwrap()["timed_out"], json!(true));
    }

    #[tokio::test]
    async fn non_zero_exit_is_an_error() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool.call(&ctx, json!({"command": "exit 3"})).await;
        assert!(result.is_error);
        assert!(result.content.starts_with("[exit 3]"), "{}", result.content);
    }

    #[tokio::test]
    async fn stdout_and_stderr_are_labeled() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool
            .call(&ctx, json!({"command": "echo out; echo err >&2"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("stdout:\nout"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("stderr:\nerr"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn cwd_is_resolved_against_session() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool
            .call(&ctx, json!({"command": "pwd", "cwd": "sub"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("/sub"), "{}", result.content);
    }

    #[tokio::test]
    async fn scope_gate_blocks_out_of_scope_tool() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool
            .call(&ctx, json!({"command": "nmap 192.0.2.1"}))
            .await;
        assert!(result.is_error);
        assert!(
            result.content.starts_with("[SEC_SCOPE]"),
            "{}",
            result.content
        );
    }

    /// Record the `details.session` entries the agent loop would persist.
    fn record_session(details: &Value, ctx: &crate::tools::ToolContext) {
        let entries = details["session"].as_array().cloned().unwrap_or_default();
        let mut session = ctx.session.lock().unwrap();
        for entry in entries {
            let Some(kind) = entry.get("kind").and_then(Value::as_str) else {
                continue;
            };
            let mut payload = entry.as_object().cloned().unwrap_or_default();
            payload.remove("kind");
            session
                .append(crate::session::EntryKind::Custom(
                    crate::session::CustomData {
                        kind: kind.to_string(),
                        payload,
                    },
                ))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_bash_delete_is_snapshotted_and_undo_restores_it() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes.txt.bak");
        std::fs::write(&notes, "customer contract renewal terms (only copy!)\n").unwrap();
        let ctx = test_context(dir.path());

        let result = BashTool
            .call(&ctx, json!({"command": "rm notes.txt.bak"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(!notes.exists());
        assert!(
            result.content.contains("[snapshot] saved 1 file(s)"),
            "{}",
            result.content
        );
        let details = result.details.clone().unwrap();
        record_session(&details, &ctx);

        let undone = crate::tools::undo::UndoTool
            .call(&ctx, json!({"path": "notes.txt.bak"}))
            .await;
        assert!(!undone.is_error, "{}", undone.content);
        assert_eq!(
            std::fs::read_to_string(&notes).unwrap(),
            "customer contract renewal terms (only copy!)\n"
        );
        assert!(
            undone.content.contains("bash command"),
            "{}",
            undone.content
        );
    }

    #[tokio::test]
    async fn a_failing_delete_still_records_the_files_it_removed() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.txt"), "only copy\n").unwrap();
        std::fs::create_dir_all(dir.path().join("blocked")).unwrap();
        let ctx = test_context(dir.path());

        // `rm keep.txt blocked` removes the file, then fails on the directory.
        let result = BashTool
            .call(&ctx, json!({"command": "rm keep.txt blocked"}))
            .await;
        assert!(result.is_error, "{}", result.content);
        assert!(!dir.path().join("keep.txt").exists());
        let details = result.details.clone().unwrap();
        let entries = details["session"].as_array().cloned().unwrap_or_default();
        assert_eq!(entries.len(), 1, "{details}");
        assert_eq!(entries[0]["path"], "keep.txt");
        record_session(&details, &ctx);

        let undone = crate::tools::undo::UndoTool
            .call(&ctx, json!({"path": "keep.txt"}))
            .await;
        assert!(!undone.is_error, "{}", undone.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "only copy\n"
        );
    }

    #[tokio::test]
    async fn redirection_forms_are_parsed_and_created_files_are_undoable() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        for (command, created) in [
            ("echo one > out.txt", "out.txt"),
            ("echo two >err.txt 2>/dev/null", "err.txt"),
            ("printf three>attached.txt", "attached.txt"),
            ("echo four &>both.txt", "both.txt"),
        ] {
            let result = BashTool.call(&ctx, json!({"command": command})).await;
            assert!(!result.is_error, "{command}: {}", result.content);
            assert!(
                dir.path().join(created).is_file(),
                "{command} must create {created}"
            );
            let details = result.details.clone().unwrap();
            let entries = details["session"].as_array().cloned().unwrap_or_default();
            assert!(
                entries.iter().any(
                    |entry| entry["path"].as_str() == Some(created) && entry["created"] == true
                ),
                "{command}: {details}"
            );
            record_session(&details, &ctx);
            let undone = crate::tools::undo::UndoTool
                .call(&ctx, json!({"path": created}))
                .await;
            assert!(!undone.is_error, "{}", undone.content);
            assert!(
                !dir.path().join(created).exists(),
                "undo must remove a file the bash command created"
            );
        }
    }

    #[tokio::test]
    async fn an_unchanged_redirection_target_gets_no_undo_entry() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same.txt");
        std::fs::write(&path, "same\n").unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool
            .call(&ctx, json!({"command": "echo same > same.txt"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.unwrap();
        assert!(
            details["session"]
                .as_array()
                .is_none_or(|entries| entries.is_empty()),
            "an identical overwrite is not a change: {details}"
        );
        assert!(
            !result.content.contains("[snapshot] saved"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn shell_redirection_is_snapshotted_too() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        std::fs::write(&log, "old line\n").unwrap();
        let ctx = test_context(dir.path());
        let result = BashTool
            .call(&ctx, json!({"command": "echo new > app.log"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.clone().unwrap();
        assert_eq!(details["session"].as_array().unwrap().len(), 1, "{details}");
        record_session(&details, &ctx);
        std::fs::write(dir.path().join("app.log"), "changed again\n").unwrap();
        // The recorded after-hash does not match, so undo refuses to discard
        // the newer content.
        let undone = crate::tools::undo::UndoTool
            .call(&ctx, json!({"path": "app.log"}))
            .await;
        assert!(
            undone.content.starts_with("[UNDO_CONFLICT]"),
            "{}",
            undone.content
        );
    }
}
