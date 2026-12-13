//! `bg` tool: supervised background processes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::platform::process::Signal;
use crate::text::one_line;
use crate::tools::bash::{kill_group, sandbox_error, shell_command, terminate_group};
use crate::tools::{
    Tool, ToolContext, ToolPack, ToolResult, object_schema, optional_str, optional_u64,
    required_str,
};

/// Maximum live (not yet exited) processes per session.
const MAX_LIVE: usize = 4;
/// Log bytes kept per process; later output is drained but discarded.
const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_LOG_LINES: u64 = 120;
const MAX_LOG_LINES: u64 = 200;
const MAX_LOG_CHARS: usize = 4000;
const MAX_COMMAND_CHARS: usize = 80;
/// How much of the log tail is read from disk before line selection.
const LOG_READ_TAIL: u64 = 256 * 1024;
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Live background processes, owned by the harness and shared with the tool.
#[derive(Debug, Default)]
pub struct BgRegistry {
    pub processes: std::collections::HashMap<String, BgProcess>,
    pub next_id: u32,
}

#[derive(Debug)]
pub struct BgProcess {
    pub id: String,
    pub command: String,
    pub child: tokio::process::Child,
    pub log_path: PathBuf,
    pub started: Instant,
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub exited: bool,
    /// A `bg-exit` session entry was written for this exit.
    pub exit_recorded: bool,
}

/// Session entry kind written when a background job starts.
pub const JOB_ENTRY: &str = "bg-job";
/// Session entry kind written when a background job ends.
pub const EXIT_ENTRY: &str = "bg-exit";

/// A background job as the session recorded it. Survives a restart; the
/// process itself does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedJob {
    pub id: String,
    pub command: String,
    pub pid: u32,
    pub log: String,
    /// `Some` once a `bg-exit` entry was written: the exit code, `None`
    /// inside when it ended by a signal or was stopped.
    pub exit: Option<Option<i32>>,
}

/// Every job recorded on the session's active branch, oldest first.
pub fn persisted_jobs(session: &crate::session::Session) -> Vec<PersistedJob> {
    persisted_jobs_from_branch(&session.branch_entries())
}

pub(crate) fn persisted_jobs_from_branch(branch: &[&crate::session::Entry]) -> Vec<PersistedJob> {
    use crate::session::EntryKind;
    let mut jobs: Vec<PersistedJob> = Vec::new();
    for entry in branch {
        let EntryKind::Custom(custom) = &entry.kind else {
            continue;
        };
        let text = |key: &str| {
            custom
                .payload
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        match custom.kind.as_str() {
            JOB_ENTRY => {
                let id = text("id");
                if id.is_empty() {
                    continue;
                }
                jobs.retain(|job| job.id != id);
                jobs.push(PersistedJob {
                    id,
                    command: text("command"),
                    pid: custom
                        .payload
                        .get("pid")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    log: text("log"),
                    exit: None,
                });
            }
            EXIT_ENTRY => {
                let id = text("id");
                if let Some(job) = jobs.iter_mut().rev().find(|job| job.id == id) {
                    job.exit = Some(
                        custom
                            .payload
                            .get("exit_code")
                            .and_then(Value::as_i64)
                            .map(|code| code as i32),
                    );
                }
            }
            _ => {}
        }
    }
    jobs
}

/// Jobs a session recorded that no process in `registry` supervises and
/// that never recorded an exit: they belonged to an earlier run of the
/// harness, so their state is unknown. They are never rerun.
pub fn orphaned_jobs(
    session: &crate::session::Session,
    registry: &BgRegistry,
) -> Vec<PersistedJob> {
    persisted_jobs(session)
        .into_iter()
        .filter(|job| job.exit.is_none() && !registry.processes.contains_key(&job.id))
        .collect()
}

/// One `bg-exit` session entry, in the `details.session` form tools use.
fn exit_entry(id: &str, exit_code: Option<i32>, reason: &str) -> Value {
    json!({
        "kind": EXIT_ENTRY,
        "id": id,
        "exit_code": exit_code,
        "reason": reason,
    })
}

impl BgRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record exits without blocking, so status and the live cap stay accurate.
    pub fn reap_all(&mut self) {
        for process in self.processes.values_mut() {
            reap(process);
        }
    }

    /// Exits not yet written to the session, as `bg-exit` entries. Each exit
    /// is handed out once.
    pub fn take_unrecorded_exits(&mut self) -> Vec<Value> {
        let mut ids: Vec<&String> = self.processes.keys().collect();
        ids.sort();
        let ids: Vec<String> = ids.into_iter().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            if let Some(process) = self.processes.get_mut(&id)
                && process.exited
                && !process.exit_recorded
            {
                process.exit_recorded = true;
                out.push(exit_entry(&id, process.exit_code, "exited"));
            }
        }
        out
    }

    /// Live processes, sorted by id: `(id, command)`.
    pub fn running(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .processes
            .values()
            .filter(|process| !process.exited)
            .map(|process| (process.id.clone(), process.command.clone()))
            .collect();
        out.sort();
        out
    }

    pub fn live_count(&self) -> usize {
        self.processes
            .values()
            .filter(|process| !process.exited)
            .count()
    }

    /// Kill every process group. Used on session shutdown. Returns a
    /// `bg-exit` entry for every job whose end was not recorded yet, so the
    /// caller can write them before the session closes.
    pub async fn shutdown(&mut self) -> Vec<Value> {
        self.reap_all();
        let mut exits = self.take_unrecorded_exits();
        let mut live: Vec<String> = self
            .processes
            .values()
            .filter(|process| !process.exited)
            .map(|process| process.id.clone())
            .collect();
        live.sort();
        exits.extend(
            live.iter()
                .map(|id| exit_entry(id, None, "stopped at shutdown")),
        );
        let drained: Vec<BgProcess> = self.processes.drain().map(|(_, process)| process).collect();
        for process in &drained {
            if !process.exited {
                kill_group(process.pid, Signal::Term);
            }
        }
        let deadline = Instant::now() + TERM_GRACE;
        for mut process in drained {
            if process.exited {
                // Descendants may still be alive in the process group.
                kill_group(process.pid, Signal::Kill);
                continue;
            }
            loop {
                match process.child.try_wait() {
                    Ok(Some(status)) => {
                        process.exited = true;
                        process.exit_code = status.code();
                        break;
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(_) => {
                        process.exited = true;
                        break;
                    }
                }
            }
            if !process.exited {
                kill_group(process.pid, Signal::Kill);
                let _ = process.child.start_kill();
                let _ = tokio::time::timeout(TERM_GRACE, process.child.wait()).await;
            }
            // Clean up any descendants that outlived the leader.
            kill_group(process.pid, Signal::Kill);
        }
        exits
    }
}

fn reap(process: &mut BgProcess) {
    if process.exited {
        return;
    }
    match process.child.try_wait() {
        Ok(Some(status)) => {
            process.exited = true;
            process.exit_code = status.code();
        }
        Ok(None) => {}
        Err(_) => {
            process.exited = true;
        }
    }
}

pub struct BgTool;

impl BgTool {
    async fn start(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let command = match required_str(args, "command") {
            Ok(command) => command,
            Err(err) => return err,
        };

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

        // Ids recorded by an earlier run stay reserved, so a resumed
        // session never reuses one for a different command.
        let taken: std::collections::HashSet<String> =
            session_jobs(ctx).into_iter().map(|job| job.id).collect();
        let (id, log_path) = {
            let mut registry = match ctx.services.bg.lock() {
                Ok(registry) => registry,
                Err(_) => return poisoned(),
            };
            registry.reap_all();
            if registry.live_count() >= MAX_LIVE {
                return limit_error();
            }
            let id = loop {
                registry.next_id += 1;
                let id = format!("bg-{}", registry.next_id);
                if !taken.contains(&id) && !registry.processes.contains_key(&id) {
                    break id;
                }
            };
            let directory = match log_dir(ctx) {
                Ok(directory) => directory,
                Err(err) => return log_error(err),
            };
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let log_path = directory.join(format!("{id}-{stamp:x}.log"));
            (id, log_path)
        };

        let stdout_file = match open_log(&log_path) {
            Ok(file) => file,
            Err(err) => return log_error(err),
        };
        let stderr_file = match open_log(&log_path) {
            Ok(file) => file,
            Err(err) => return log_error(err),
        };

        let mut cmd = match shell_command(&command, &ctx.cwd, ctx.services.sandbox.as_deref()) {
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
                    "check that bash is installed"
                };
                return ToolResult::err(
                    "SPAWN_FAILED",
                    format!("could not start bash: {err}; {hint}, then retry"),
                );
            }
        };
        let pid = child.id().unwrap_or(0);

        let used = Arc::new(AtomicU64::new(0));
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(pump(
                stdout,
                tokio::fs::File::from_std(stdout_file),
                used.clone(),
            ));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(pump(stderr, tokio::fs::File::from_std(stderr_file), used));
        }

        let started = Instant::now();
        let exits = {
            let mut registry = match ctx.services.bg.lock() {
                Ok(registry) => registry,
                Err(_) => return poisoned(),
            };
            registry.reap_all();
            let exits = registry.take_unrecorded_exits();
            registry.processes.insert(
                id.clone(),
                BgProcess {
                    id: id.clone(),
                    command: command.clone(),
                    child,
                    log_path: log_path.clone(),
                    started,
                    pid,
                    exit_code: None,
                    exited: false,
                    exit_recorded: false,
                },
            );
            exits
        };

        let mut entries = vec![json!({
            "kind": JOB_ENTRY,
            "id": id,
            "command": command,
            "pid": pid,
            "log": log_path.display().to_string(),
        })];
        entries.extend(exits);
        ToolResult::ok(format!(
            "started {id} (pid {pid}); log {}\npoll with bg {{\"action\":\"status\",\"id\":\"{id}\"}} then bg {{\"action\":\"logs\",\"id\":\"{id}\",\"lines\":120}}",
            log_path.display()
        ))
        .with_details(json!({
            "id": id,
            "pid": pid,
            "running": true,
            "exit_code": null,
            "log": log_path.display().to_string(),
            "session": entries,
        }))
    }

    fn status(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let wanted = optional_str(args, "id");
        let recorded = session_jobs(ctx);
        let mut registry = match ctx.services.bg.lock() {
            Ok(registry) => registry,
            Err(_) => return poisoned(),
        };
        registry.reap_all();
        let exits = registry.take_unrecorded_exits();
        let orphans: Vec<&PersistedJob> = recorded
            .iter()
            .filter(|job| job.exit.is_none() && !registry.processes.contains_key(&job.id))
            .collect();

        if let Some(id) = wanted {
            if let Some(process) = registry.processes.get(&id) {
                let (line, mut details) = describe(process);
                details["session"] = json!(exits);
                return ToolResult::ok(line).with_details(details);
            }
            if let Some(job) = orphans.iter().find(|job| job.id == id) {
                let (line, mut details) = describe_orphan(job);
                details["session"] = json!(exits);
                return ToolResult::ok(line).with_details(details);
            }
            return unknown_id(&id).with_details(json!({"session": exits}));
        }

        if registry.processes.is_empty() && orphans.is_empty() {
            return ToolResult::ok(
                "no background processes; start one with bg {\"action\":\"start\",\"command\":\"...\"}",
            )
            .with_details(json!({"processes": [], "max": MAX_LIVE, "session": exits}));
        }

        let mut ids: Vec<&String> = registry.processes.keys().collect();
        ids.sort();
        let mut lines = Vec::new();
        let mut details = Vec::new();
        for id in ids {
            let Some(process) = registry.processes.get(id) else {
                continue;
            };
            let (line, described) = describe(process);
            lines.push(line);
            details.push(described);
        }
        for job in &orphans {
            let (line, described) = describe_orphan(job);
            lines.push(line);
            details.push(described);
        }
        let running = registry.live_count();
        ToolResult::ok(lines.join("\n")).with_details(json!({
            "processes": details,
            "running": running,
            "max": MAX_LIVE,
            "session": exits,
        }))
    }

    fn logs(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let id = match required_str(args, "id") {
            Ok(id) => id,
            Err(_) => {
                return ToolResult::err(
                    "invalid_args",
                    "bg logs needs \"id\"; use bg {\"action\":\"status\"} to list background processes",
                );
            }
        };
        let lines = optional_u64(args, "lines")
            .unwrap_or(DEFAULT_LOG_LINES)
            .clamp(1, MAX_LOG_LINES) as usize;

        let recorded = session_jobs(ctx);
        let (log_path, running, exit_code, exits) = {
            let mut registry = match ctx.services.bg.lock() {
                Ok(registry) => registry,
                Err(_) => return poisoned(),
            };
            registry.reap_all();
            let exits = registry.take_unrecorded_exits();
            match registry.processes.get(&id) {
                Some(process) => (
                    process.log_path.clone(),
                    Some(!process.exited),
                    process.exit_code,
                    exits,
                ),
                // A job from an earlier run: its log is still on disk.
                None => match recorded.iter().rev().find(|job| job.id == id) {
                    Some(job) if !job.log.is_empty() => {
                        (PathBuf::from(&job.log), None, job.exit.flatten(), exits)
                    }
                    _ => return unknown_id(&id).with_details(json!({"session": exits})),
                },
            }
        };

        let raw = match read_log(&log_path) {
            Ok(raw) => raw,
            Err(err) => {
                return ToolResult::err(
                    "log_unreadable",
                    format!(
                        "could not read {}: {err}; the process may have been stopped and its log removed",
                        log_path.display()
                    ),
                )
                .with_details(json!({"session": exits}));
            }
        };
        // Dev servers and watchers color their output and redraw spinners;
        // resolve that before counting lines.
        // Not redacted: this is model-facing. The session entry for this
        // result is redacted when it is written to disk.
        let raw = crate::sanitize::terminal_output(&raw).into_owned();
        let body = tail_chars(&last_lines(&raw, lines), MAX_LOG_CHARS);
        let body = if body.is_empty() {
            "(log is empty; the process may not have written output yet)".to_string()
        } else {
            body
        };
        ToolResult::ok(format!(
            "{id} log (last {lines} lines, {})\n\n{body}",
            log_path.display()
        ))
        .with_details(json!({
            "id": id,
            "path": log_path.display().to_string(),
            "running": running,
            "exit_code": exit_code,
            "session": exits,
        }))
    }

    async fn stop(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let id = match required_str(args, "id") {
            Ok(id) => id,
            Err(_) => {
                return ToolResult::err(
                    "invalid_args",
                    "bg stop needs \"id\"; use bg {\"action\":\"status\"} to list background processes",
                );
            }
        };

        let recorded = session_jobs(ctx);
        let (removed, mut exits) = {
            let mut registry = match ctx.services.bg.lock() {
                Ok(registry) => registry,
                Err(_) => return poisoned(),
            };
            registry.reap_all();
            let removed = registry.processes.remove(&id);
            (removed, registry.take_unrecorded_exits())
        };
        let Some(mut process) = removed else {
            // A job from an earlier run is never signalled: its pid may
            // belong to another process by now. Stopping it only records
            // that nobody is waiting on it any more.
            if let Some(job) = recorded
                .iter()
                .find(|job| job.id == id && job.exit.is_none())
            {
                exits.push(exit_entry(&id, None, "dismissed; state unknown"));
                return ToolResult::ok(format!(
                    "{id} was started by an earlier run and is not supervised; it was not signalled (its pid may be reused). Marked as ended; its log is {}",
                    job.log
                ))
                .with_details(json!({
                    "id": id,
                    "running": null,
                    "exit_code": null,
                    "session": exits,
                }));
            }
            return unknown_id(&id).with_details(json!({"session": exits}));
        };
        if !process.exit_recorded {
            exits.push(exit_entry(
                &id,
                process.exit_code,
                if process.exited { "exited" } else { "stopped" },
            ));
        }

        let was_exited = process.exited;
        let exit_code = if was_exited {
            kill_group(process.pid, Signal::Kill);
            process.exit_code
        } else {
            let status = terminate_group(&mut process.child).await;
            let code = status.and_then(|status| status.code());
            kill_group(process.pid, Signal::Kill);
            code
        };

        let content = if was_exited {
            match process.exit_code {
                Some(code) => format!(
                    "{id} had already exited with code {code}; process group {} cleaned up",
                    process.pid
                ),
                None => format!(
                    "{id} had already exited after a signal; process group {} cleaned up",
                    process.pid
                ),
            }
        } else {
            format!(
                "stopped {id} (pid {}); log {}",
                process.pid,
                process.log_path.display()
            )
        };
        if !was_exited
            && let Some(last) = exits.last_mut()
            && last["id"] == json!(id)
        {
            last["exit_code"] = json!(exit_code);
        }
        ToolResult::ok(content).with_details(json!({
            "id": id,
            "pid": process.pid,
            "running": false,
            "exit_code": exit_code,
            "session": exits,
        }))
    }
}

#[async_trait]
impl Tool for BgTool {
    fn preview_tail(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "bg"
    }

    fn description(&self) -> &'static str {
        "Start and supervise background processes: start, status, logs, stop (max 4 live)."
    }

    fn evidence_enabled(&self) -> bool {
        true
    }

    fn evidence_command(&self, args: &Value) -> Option<String> {
        if let Some(command) = args.get("command").and_then(Value::as_str) {
            return Some(command.to_string());
        }
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status");
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        Some(format!("bg {action} {id}").trim().to_string())
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "action": {"type": "string", "enum": ["start", "status", "logs", "stop"]},
                "command": {"type": "string", "description": "start: shell command to run in the background."},
                "id": {"type": "string", "description": "logs/stop: process id from start, e.g. bg-1; status lists all when omitted."},
                "lines": {"type": "integer", "minimum": 1, "maximum": MAX_LOG_LINES, "description": "logs: trailing lines to show."}
            }),
            &["action"],
        )
    }

    fn pack(&self) -> ToolPack {
        ToolPack::Core
    }

    fn read_only(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult {
        match args.get("action").and_then(Value::as_str) {
            Some("start") => self.start(ctx, &args).await,
            Some("status") => self.status(ctx, &args),
            Some("logs") => self.logs(ctx, &args),
            Some("stop") => self.stop(ctx, &args).await,
            Some(other) => ToolResult::err(
                "invalid_args",
                format!("unknown action {other:?}; use start, status, logs, or stop"),
            ),
            None => ToolResult::err(
                "invalid_args",
                "missing required argument \"action\"; use start, status, logs, or stop",
            ),
        }
    }
}

fn describe(process: &BgProcess) -> (String, Value) {
    let elapsed = process.started.elapsed().as_secs_f32();
    let state = if process.exited {
        match process.exit_code {
            Some(code) => format!("exited code={code}"),
            None => "exited (signal)".to_string(),
        }
    } else {
        "running".to_string()
    };
    (
        format!(
            "{} {state} pid={} elapsed={elapsed:.1}s command={}",
            process.id,
            process.pid,
            one_line(&process.command, MAX_COMMAND_CHARS)
        ),
        json!({
            "id": process.id,
            "pid": process.pid,
            "running": !process.exited,
            "exit_code": process.exit_code,
        }),
    )
}

fn describe_orphan(job: &PersistedJob) -> (String, Value) {
    (
        format!(
            "{} unknown (started by an earlier run; not rerun) command={} log={}",
            job.id,
            one_line(&job.command, MAX_COMMAND_CHARS),
            job.log
        ),
        json!({
            "id": job.id,
            "pid": job.pid,
            "running": null,
            "state": "unknown",
            "exit_code": null,
            "log": job.log,
        }),
    )
}

/// Jobs the session recorded, read without holding the registry lock.
fn session_jobs(ctx: &ToolContext) -> Vec<PersistedJob> {
    match ctx.session.lock() {
        Ok(session) => persisted_jobs(&session),
        Err(_) => Vec::new(),
    }
}

fn tail_chars(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[earlier output truncated]\n{}", &text[start..])
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

fn read_log(path: &Path) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LOG_READ_TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    let mut text = String::from_utf8_lossy(&buffer).to_string();
    if start > 0
        && let Some(newline) = text.find('\n')
    {
        text = text[newline + 1..].to_string();
    }
    Ok(text)
}

async fn pump<R>(mut reader: R, mut file: tokio::fs::File, used: Arc<AtomicU64>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let previous = used.fetch_add(n as u64, Ordering::SeqCst);
                if previous < MAX_LOG_BYTES {
                    let take = (n as u64).min(MAX_LOG_BYTES - previous) as usize;
                    if take > 0 {
                        let _ = file.write_all(&buffer[..take]).await;
                    }
                }
            }
        }
    }
    let _ = file.flush().await;
}

fn log_dir(ctx: &ToolContext) -> std::io::Result<PathBuf> {
    let directory = match ctx.artifacts.root() {
        Some(root) => root.to_path_buf(),
        None => {
            std::env::temp_dir().join(format!("tot-bg-{}", sanitize(ctx.artifacts.session_id())))
        }
    };
    crate::platform::fs::create_private_dir(&directory)?;
    Ok(directory)
}

fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    crate::platform::fs::apply_private_mode(&mut options);
    options.open(path)
}

fn sanitize(value: &str) -> String {
    let cleaned = crate::text::slug(value, '-');
    if cleaned.is_empty() {
        "session".into()
    } else {
        cleaned
    }
}

fn poisoned() -> ToolResult {
    ToolResult::err(
        "internal",
        "background registry lock is poisoned; restart the session",
    )
}

fn limit_error() -> ToolResult {
    ToolResult::err(
        "bg_limit",
        format!(
            "{} background processes are already running; stop one with bg {{\"action\":\"stop\",\"id\":\"bg-1\"}} or wait for one to exit",
            MAX_LIVE
        ),
    )
}

fn unknown_id(id: &str) -> ToolResult {
    ToolResult::err(
        "unknown_bg",
        format!("no background process {id:?}; use bg {{\"action\":\"status\"}} to list ids"),
    )
}

fn log_error(err: std::io::Error) -> ToolResult {
    ToolResult::err(
        "log_failed",
        format!(
            "could not create the background log: {err}; check permissions on the artifacts directory"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::bash::test_context;

    macro_rules! require_bash {
        () => {
            if !crate::platform::testkit::bash_available() {
                eprintln!("SKIP: bash (Git for Windows) is not installed");
                return;
            }
        };
    }

    fn id_from(result: &ToolResult) -> String {
        result.details.as_ref().expect("details")["id"]
            .as_str()
            .expect("id")
            .to_string()
    }

    #[tokio::test]
    async fn start_status_logs_stop_roundtrip() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let started = BgTool
            .call(&ctx, json!({"action": "start", "command": "echo hello-bg"}))
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id = id_from(&started);

        let mut logs = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let result = BgTool
                .call(&ctx, json!({"action": "logs", "id": id, "lines": 50}))
                .await;
            assert!(!result.is_error, "{}", result.content);
            logs = result.content;
            if logs.contains("hello-bg") {
                break;
            }
        }
        assert!(logs.contains("hello-bg"), "logs were {logs:?}");

        let status = BgTool
            .call(&ctx, json!({"action": "status", "id": id}))
            .await;
        assert!(!status.is_error, "{}", status.content);
        assert!(status.content.contains(&id), "{}", status.content);

        let stopped = BgTool.call(&ctx, json!({"action": "stop", "id": id})).await;
        assert!(!stopped.is_error, "{}", stopped.content);
        assert_eq!(stopped.details.as_ref().unwrap()["running"], json!(false));
    }

    #[tokio::test]
    async fn status_lists_all_and_unknown_ids_are_recovery_errors() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let started = BgTool
            .call(&ctx, json!({"action": "start", "command": "sleep 30"}))
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id = id_from(&started);

        let all = BgTool.call(&ctx, json!({"action": "status"})).await;
        assert!(!all.is_error, "{}", all.content);
        assert!(all.content.contains(&id), "{}", all.content);

        let missing = BgTool
            .call(&ctx, json!({"action": "status", "id": "bg-99"}))
            .await;
        assert!(missing.is_error);
        assert!(
            missing.content.starts_with("[unknown_bg]"),
            "{}",
            missing.content
        );

        let _ = BgTool.call(&ctx, json!({"action": "stop", "id": id})).await;
    }

    #[tokio::test]
    async fn live_process_cap_is_four() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let mut ids = Vec::new();
        for _ in 0..MAX_LIVE {
            let result = BgTool
                .call(&ctx, json!({"action": "start", "command": "sleep 30"}))
                .await;
            assert!(!result.is_error, "{}", result.content);
            ids.push(id_from(&result));
        }
        let fifth = BgTool
            .call(&ctx, json!({"action": "start", "command": "sleep 30"}))
            .await;
        assert!(fifth.is_error);
        assert!(fifth.content.starts_with("[bg_limit]"), "{}", fifth.content);

        for id in ids {
            let _ = BgTool.call(&ctx, json!({"action": "stop", "id": id})).await;
        }
    }

    fn record(ctx: &ToolContext, result: &ToolResult) {
        let Some(entries) = result
            .details
            .as_ref()
            .and_then(|details| details.get("session"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let mut session = ctx.session.lock().unwrap();
        for entry in entries {
            let mut payload = entry.as_object().cloned().unwrap();
            let kind = payload.remove("kind").unwrap();
            session
                .append(crate::session::EntryKind::Custom(
                    crate::session::CustomData {
                        kind: kind.as_str().unwrap().to_string(),
                        payload,
                    },
                ))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn jobs_are_recorded_and_survive_a_restart_as_unknown() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let started = BgTool
            .call(
                &ctx,
                json!({"action": "start", "command": "echo from-before; sleep 30"}),
            )
            .await;
        assert!(!started.is_error, "{}", started.content);
        let entries = &started.details.as_ref().unwrap()["session"];
        assert_eq!(entries[0]["kind"], JOB_ENTRY);
        assert_eq!(entries[0]["id"], "bg-1");
        record(&ctx, &started);
        let log = entries[0]["log"].as_str().unwrap().to_string();
        for _ in 0..40 {
            if std::fs::read_to_string(&log).is_ok_and(|text| text.contains("from-before")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A restart: same session, new registry. The old process is gone
        // from supervision; kill it the way a dying harness would.
        let old = std::mem::take(&mut *ctx.services.bg.lock().unwrap());
        let mut old = old;
        for process in old.processes.values_mut() {
            kill_group(process.pid, Signal::Kill);
            let _ = process.child.start_kill();
        }
        drop(old);

        let status = BgTool.call(&ctx, json!({"action": "status"})).await;
        assert!(!status.is_error, "{}", status.content);
        assert!(
            status.content.contains("bg-1 unknown") && status.content.contains(&log),
            "{}",
            status.content
        );
        let logs = BgTool
            .call(&ctx, json!({"action": "logs", "id": "bg-1"}))
            .await;
        assert!(logs.content.contains("from-before"), "{}", logs.content);

        // The old id stays reserved, and nothing was rerun.
        let next = BgTool
            .call(&ctx, json!({"action": "start", "command": "true"}))
            .await;
        assert_eq!(id_from(&next), "bg-2");
        record(&ctx, &next);

        let stopped = BgTool
            .call(&ctx, json!({"action": "stop", "id": "bg-1"}))
            .await;
        assert!(!stopped.is_error, "{}", stopped.content);
        assert!(
            stopped.content.contains("not signalled"),
            "{}",
            stopped.content
        );
        record(&ctx, &stopped);
        {
            let session = ctx.session.lock().unwrap();
            let jobs = persisted_jobs(&session);
            assert_eq!(jobs.len(), 2);
            assert!(jobs[0].exit.is_some(), "bg-1 is recorded as ended");
            let registry = ctx.services.bg.lock().unwrap();
            assert!(orphaned_jobs(&session, &registry).is_empty());
        }
        let _ = BgTool
            .call(&ctx, json!({"action": "stop", "id": "bg-2"}))
            .await;
    }

    #[tokio::test]
    async fn an_exit_is_recorded_once() {
        require_bash!();
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let started = BgTool
            .call(&ctx, json!({"action": "start", "command": "exit 3"}))
            .await;
        let id = id_from(&started);
        let mut exits = Vec::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let status = BgTool.call(&ctx, json!({"action": "status"})).await;
            let entries = status.details.as_ref().unwrap()["session"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            exits.extend(entries);
            if !exits.is_empty() {
                break;
            }
        }
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0]["id"], json!(id));
        assert_eq!(exits[0]["exit_code"], 3);
        let again = BgTool.call(&ctx, json!({"action": "status"})).await;
        assert_eq!(again.details.as_ref().unwrap()["session"], json!([]));
    }

    #[tokio::test]
    async fn scope_gate_blocks_background_tool() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let result = BgTool
            .call(
                &ctx,
                json!({"action": "start", "command": "nmap 192.0.2.1"}),
            )
            .await;
        assert!(result.is_error);
        assert!(
            result.content.starts_with("[SEC_SCOPE]"),
            "{}",
            result.content
        );
        let status = BgTool.call(&ctx, json!({"action": "status"})).await;
        assert!(
            status.content.contains("no background processes"),
            "{}",
            status.content
        );
    }
}
