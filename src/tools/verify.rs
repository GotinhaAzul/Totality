//! `verify` tool: run configured verification steps sequentially, without a
//! shell, and record a compact `verify-result` custom entry.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::task::JoinHandle;

use crate::config::VerifyStep;
use crate::tools::{Tool, ToolContext, ToolPack, ToolResult, optional_str, optional_u64};

/// Combined stdout+stderr cap for one verify call.
const OUTPUT_CAP_BYTES: usize = 1024 * 1024;
/// Failure excerpt shown in the tool result.
const FAILURE_EXCERPT_CHARS: usize = 1400;
/// Characters the attached failing locations may take.
const MAX_LOCATION_CHARS: usize = 1600;
/// Room kept for the lines after the locations (rerun, detection note).
const LOCATION_RESERVE_CHARS: usize = 300;
/// A step may not run longer than this, whatever its config says.
const MAX_STEP_SECS: u64 = 600;
/// How long to wait for pipe readers after the child exits.
const READER_GRACE_SECS: u64 = 2;

pub struct VerifyTool;

impl VerifyTool {}

struct StepRun {
    name: String,
    exit_code: Option<i32>,
    timed_out: bool,
    duration_ms: u64,
    output: String,
}

enum StepOutcome {
    Ran(StepRun),
    SpawnFailed(String),
    MissingScript,
    Cancelled,
}

/// A setup failure is not a project result. Preserve the pending mutation
/// and report why no check could be made, for model and harness calls alike.
fn setup_error(step: &VerifyStep, partial: bool, code: &str, message: String) -> ToolResult {
    let label = code.to_ascii_uppercase();
    ToolResult::err(&label, message).with_details(json!({
        "code": label,
        "session": [{
            "kind": "verify-unavailable",
            "code": code,
            "step": step.name,
            "targeted": partial,
        }]
    }))
}

pub(crate) fn unavailable(result: &ToolResult) -> bool {
    result.is_error
        && result
            .details
            .as_ref()
            .and_then(|details| details.pointer("/session/0/kind"))
            .and_then(Value::as_str)
            == Some("verify-unavailable")
}

fn no_verify_error(ctx: &ToolContext) -> ToolResult {
    // Name the command this project actually uses, so the error is a next
    // action instead of `cargo test` in a Python repository.
    let detected = crate::tools::project::detect_verify_steps(&ctx.cwd);
    let step = detected
        .steps
        .iter()
        .find(|step| step.name == "test")
        .or_else(|| detected.steps.last());
    let suggestion = match step {
        Some(step) => format!(
            "Detected from {}: {}. Run it through bash now, for example {{\"command\":\"{}\"}}, or save the detected steps with `tot verify accept` and call verify again.",
            detected.markers.join(", "),
            step.command,
            step.command
        ),
        None => "Add [[steps]] entries to .harness/verify.toml (trusted projects) or a [verify] section to your config, for example:\n[[steps]]\nname = \"test\"\ncommand = [\"cargo\", \"test\"]".into(),
    };
    ToolResult::err(
        "NO_VERIFY",
        format!("no verification steps are configured, so verify has nothing to run. {suggestion}"),
    )
}

fn select_steps<'a>(
    ctx: &'a ToolContext,
    filter: Option<&str>,
) -> Result<Vec<&'a VerifyStep>, ToolResult> {
    let steps: Vec<&VerifyStep> = ctx.policy.verify.steps.iter().collect();
    let Some(filter) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return Ok(steps);
    };
    if let Some(step) = steps.iter().find(|step| step.name == filter) {
        return Ok(vec![*step]);
    }
    let lower = filter.to_lowercase();
    let matched: Vec<&VerifyStep> = steps
        .iter()
        .copied()
        .filter(|step| step.name.to_lowercase().contains(&lower))
        .collect();
    if matched.is_empty() {
        let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
        return Err(ToolResult::err(
            "VERIFY_STEP_NOT_FOUND",
            format!(
                "no verify step matches {filter:?}; configured steps: {}. Call verify without \"step\" to run them all.",
                names.join(", ")
            ),
        ));
    }
    Ok(matched)
}

#[async_trait]
impl Tool for VerifyTool {
    fn preview_tail(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "verify"
    }

    fn description(&self) -> &'static str {
        "Run configured verification steps, or one test file/test with path or test."
    }

    fn schema(&self) -> Value {
        crate::tools::object_schema(
            json!({
                "step": {"type": "string", "description": "Run only this configured step (e.g. \"test\"); omit to run all."},
                "path": {"type": "string", "description": "Run the detected runner for this test file instead of the configured steps."},
                "test": {"type": "string", "description": "Test name filter for a targeted run."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": 600, "description": "Targeted run: seconds, default and maximum 600."}
            }),
            &[],
        )
    }

    fn pack(&self) -> ToolPack {
        ToolPack::Core
    }

    fn read_only(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult {
        if args.get("path").is_some() || args.get("test").is_some() {
            if args.get("step").is_some() {
                return ToolResult::err(
                    "invalid_args",
                    "`step` selects a configured step; omit it when running one file or test with `path` or `test`",
                );
            }
            return targeted(ctx, &args).await;
        }
        if ctx.policy.verify.steps.is_empty() {
            return no_verify_error(ctx);
        }
        let filter = optional_str(&args, "step");
        let steps = match select_steps(ctx, filter.as_deref()) {
            Ok(steps) => steps,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::err("cancelled", "verify cancelled before its first step");
        }

        // The content the steps run against, so a PR can tell whether its
        // commits are what passed (edits through the shell leave no trace in
        // the session).
        let cwd = ctx.cwd.clone();
        let tree = tokio::task::spawn_blocking(move || crate::tools::git::content_tree(&cwd))
            .await
            .ok()
            .flatten();
        let partial = steps.len() < ctx.policy.verify.steps.len();
        let mut runs: Vec<StepRun> = Vec::new();
        let mut failed: Option<(String, String, Vec<String>)> = None;
        for step in steps {
            if step.command.is_empty() {
                return setup_error(
                    step,
                    partial,
                    "verify_config",
                    format!(
                        "verify step {:?} has an empty command; add a program and arguments to [[steps]] in .harness/verify.toml",
                        step.name
                    ),
                );
            }
            match run_step(ctx, step).await {
                StepOutcome::Ran(run) => {
                    let passed = !run.timed_out && run.exit_code == Some(0);
                    if !passed {
                        failed = Some((run.name.clone(), run.output.clone(), step.command.clone()));
                    }
                    runs.push(run);
                    if !passed {
                        break;
                    }
                }
                StepOutcome::SpawnFailed(message) => {
                    return setup_error(
                        step,
                        partial,
                        "verify_spawn",
                        format!(
                            "verify step {:?} could not start: {message}. Check the configured executable on PATH or its path relative to the project working directory. Then retry verify.",
                            step.name
                        ),
                    );
                }
                StepOutcome::MissingScript => {
                    return setup_error(
                        step,
                        partial,
                        "verify_script_missing",
                        format!(
                            "verify step {:?} did not run: the configured script is missing. Restore it or correct the script path relative to the project working directory, then retry verify.",
                            step.name
                        ),
                    );
                }
                StepOutcome::Cancelled => {
                    return ToolResult::err(
                        "cancelled",
                        format!("verify cancelled while running {:?}", step.name),
                    );
                }
            }
        }

        let mut content = String::new();
        for run in &runs {
            let seconds = run.duration_ms as f64 / 1000.0;
            if run.timed_out {
                content.push_str(&format!("FAIL {} timeout after {seconds:.1}s\n", run.name));
            } else if run.exit_code == Some(0) {
                content.push_str(&format!("PASS {} ({seconds:.1}s)\n", run.name));
            } else {
                let code = run
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".into());
                content.push_str(&format!("FAIL {} exit {code} ({seconds:.1}s)\n", run.name));
            }
        }

        if let Some((name, output, command)) = &failed {
            let excerpt = failure_excerpt(output);
            content.push_str(&format!(
                "\n--- {name} output (last {FAILURE_EXCERPT_CHARS} chars) ---\n"
            ));
            content.push_str(&excerpt);
            if !excerpt.ends_with('\n') {
                content.push('\n');
            }
            content.push_str("---\n");
            // The spots the output names, already read for the model.
            let locations = crate::tools::locations::find(output, &ctx.cwd);
            let budget = ctx
                .caps
                .tool_budget()
                .saturating_sub(content.len() + LOCATION_RESERVE_CHARS)
                .min(MAX_LOCATION_CHARS);
            let attached = crate::tools::locations::attach(ctx, &locations, budget);
            if !attached.is_empty() {
                content.push_str("\n--- failing locations (read) ---\n");
                content.push_str(&attached);
                content.push_str("---\n");
            }
            content.push_str(&format!("rerun: {}\n", format_command(command)));
        } else {
            content.push_str(&format!("all {} steps passed\n", runs.len()));
        }
        if ctx.policy.verify.is_detected() {
            content.push_str(&format!(
                "(steps detected from {}; not saved)\n",
                ctx.policy.verify.detected_from.join(", ")
            ));
        }

        let steps: Vec<Value> = runs
            .iter()
            .map(|run| {
                json!({
                    "name": run.name,
                    "passed": !run.timed_out && run.exit_code == Some(0),
                    "exit_code": run.exit_code,
                    "duration_ms": run.duration_ms,
                })
            })
            .collect();
        let passed = failed.is_none();
        let failed_step = failed.as_ref().map(|(name, _, _)| name.clone());
        let proof = if passed && !partial {
            proof_state(&ctx.cwd, &ctx.policy.verify).await
        } else {
            None
        };
        let details = json!({
            "session": [{
                "kind": "verify-result",
                "passed": passed,
                "steps": steps,
                "failed_step": failed_step,
                "tree": tree,
                "targeted": partial,
                "proof_state": proof,
            }]
        });
        // A failing verify still ran successfully as a tool; keep it a success
        // result so the verify-result entry is persisted for the settle gate.
        ToolResult::ok(content).with_details(details)
    }
}

/// Cheap, read-only staleness signal for the next turn. Unlike the Git
/// tree used for PR provenance this also works outside repositories. Include
/// the commands, not just step names. This is not a content attestation.
pub(crate) async fn proof_state(
    cwd: &std::path::Path,
    config: &crate::config::VerifyConfig,
) -> Option<String> {
    let cwd = cwd.to_owned();
    let spec = serde_json::to_vec(&config.steps).ok()?;
    tokio::task::spawn_blocking(move || {
        let state = crate::agent::limits::workspace_state(&cwd)?;
        Some(format!(
            "{}:{}",
            state,
            crate::tools::undo::content_hash(&spec)
        ))
    })
    .await
    .ok()
    .flatten()
}

/// Execution of verify can succeed while a check itself failed.
pub(crate) fn check_failed(result: &ToolResult) -> bool {
    result
        .details
        .as_ref()
        .and_then(|d| d.pointer("/session/0/passed"))
        .and_then(Value::as_bool)
        == Some(false)
}

/// One test file or one test through the detected runner. The result carries a
/// `verify-result` entry marked `targeted`, so the settle gate never reads it
/// as a project verify.
async fn targeted(ctx: &ToolContext, args: &Value) -> ToolResult {
    let path = optional_str(args, "path");
    let test = optional_str(args, "test");
    let timeout = optional_u64(args, "timeout");
    let result = crate::tools::test::run(ctx, path.as_deref(), test.as_deref(), timeout).await;
    let ToolResult {
        content,
        is_error,
        details,
    } = result;
    let passed = !is_error
        && details
            .as_ref()
            .and_then(|details| details.get("exit_code"))
            .and_then(Value::as_i64)
            == Some(0);
    let mut details = details.unwrap_or_else(|| json!({}));
    if let Some(map) = details.as_object_mut() {
        map.insert("targeted".into(), Value::Bool(true));
        map.insert(
            "session".into(),
            json!([{
                "kind": "verify-result",
                "targeted": true,
                "passed": passed,
                "path": path,
                "test": test,
            }]),
        );
    }
    ToolResult {
        content,
        is_error,
        details: Some(details),
    }
}

/// Only inspect a conventional interpreter's direct script argument. Do
/// not guess at flags, shell expressions, module names or other commands.
fn script_argument(command: &[String]) -> Option<&str> {
    let program = std::path::Path::new(command.first()?)
        .file_stem()?
        .to_str()?;
    let arg = command.get(1)?;
    if arg.starts_with('-') {
        return None;
    }
    let extension = std::path::Path::new(arg).extension()?.to_str()?;
    matches!(
        (program, extension),
        ("python" | "python3" | "py", "py")
            | ("sh" | "bash", "sh" | "bash")
            | ("node" | "nodejs", "js" | "mjs" | "cjs")
    )
    .then_some(arg)
}

async fn run_step(ctx: &ToolContext, step: &VerifyStep) -> StepOutcome {
    // Keep bare executable names on PATH. Anchor explicit relative paths
    // before spawning: resolving them after current_dir is platform-specific.
    // Never search for a moved verifier or run a same-named replacement.
    let mut program = std::path::PathBuf::from(&step.command[0]);
    if program.is_relative() && program.components().count() > 1 {
        let Ok(resolved) = ctx.resolve(&step.command[0]) else {
            return StepOutcome::SpawnFailed("executable path is not permitted".into());
        };
        // On Unix the session launcher can start before the target does.
        // A known-missing executable must not look like a failing check.
        #[cfg(unix)]
        match resolved.try_exists() {
            Ok(false) => {
                return StepOutcome::SpawnFailed("the configured executable is missing".into());
            }
            Err(_) => return StepOutcome::SpawnFailed("cannot check the executable path".into()),
            Ok(true) => {}
        }
        program = resolved;
    }
    if let Some(script) = script_argument(&step.command) {
        let Ok(path) = ctx.resolve(script) else {
            return StepOutcome::SpawnFailed("script path is not permitted".into());
        };
        match path.try_exists() {
            Ok(false) => return StepOutcome::MissingScript,
            Err(_) => return StepOutcome::SpawnFailed("cannot check the script path".into()),
            Ok(true) => {}
        }
    }
    let mut command = crate::tools::procenv::command(program);
    command
        .args(&step.command[1..])
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return StepOutcome::SpawnFailed(err.to_string()),
    };

    let Some(stdout) = child.stdout.take() else {
        return StepOutcome::SpawnFailed("stdout pipe was not captured".into());
    };
    let Some(stderr) = child.stderr.take() else {
        return StepOutcome::SpawnFailed("stderr pipe was not captured".into());
    };
    let budget = Arc::new(AtomicUsize::new(0));
    let stdout_task = tokio::spawn(drain(stdout, budget.clone()));
    let stderr_task = tokio::spawn(drain(stderr, budget));

    let started = Instant::now();
    let timeout = Duration::from_secs(step.timeout_secs.clamp(1, MAX_STEP_SECS));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_code = None;

    let waited = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => None,
        result = tokio::time::timeout(timeout, child.wait()) => Some(result),
    };
    match waited {
        None => {
            cancelled = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Some(Ok(Ok(status))) => exit_code = status.code(),
        Some(Ok(Err(err))) => {
            let _ = child.kill().await;
            return StepOutcome::SpawnFailed(format!("could not wait for the process: {err}"));
        }
        Some(Err(_)) => {
            timed_out = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    let (stdout, stderr) = collect_readers(stdout_task, stderr_task).await;
    if cancelled {
        return StepOutcome::Cancelled;
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    let mut output = String::from_utf8_lossy(&stdout).into_owned();
    if !stderr.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&String::from_utf8_lossy(&stderr));
    }
    StepOutcome::Ran(StepRun {
        name: step.name.clone(),
        exit_code,
        timed_out,
        duration_ms,
        output: crate::sanitize::terminal_output(&output).into_owned(),
    })
}

/// Drain a pipe completely while keeping at most the shared byte budget.
async fn drain<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    budget: Arc<AtomicUsize>,
) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                let before = budget.fetch_add(n, Ordering::Relaxed);
                if before < OUTPUT_CAP_BYTES {
                    let take = n.min(OUTPUT_CAP_BYTES - before);
                    kept.extend_from_slice(&buffer[..take]);
                }
            }
            Err(_) => break,
        }
    }
    kept
}

async fn collect_readers(
    stdout: JoinHandle<Vec<u8>>,
    stderr: JoinHandle<Vec<u8>>,
) -> (Vec<u8>, Vec<u8>) {
    let joined = async {
        let (out, err) = tokio::join!(stdout, stderr);
        (out.unwrap_or_default(), err.unwrap_or_default())
    };
    // A grandchild may still hold the pipe; do not wait forever.
    tokio::time::timeout(Duration::from_secs(READER_GRACE_SECS), joined)
        .await
        .unwrap_or_default()
}

fn failure_excerpt(output: &str) -> String {
    let trimmed = output.trim_end_matches(['\n', '\r']);
    if trimmed.trim().is_empty() {
        return "(no output)".into();
    }
    let count = trimmed.chars().count();
    if count <= FAILURE_EXCERPT_CHARS {
        return trimmed.to_string();
    }
    let skip = count - FAILURE_EXCERPT_CHARS;
    let tail: String = trimmed.chars().skip(skip).collect();
    format!("…{}", tail.trim_start())
}

fn format_command(command: &[String]) -> String {
    command
        .iter()
        .map(|part| crate::tools::test::quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VerifyConfig;

    use serde_json::json;

    /// `verify` steps in these tests are POSIX shell scripts.
    macro_rules! require_sh {
        () => {
            if !crate::platform::testkit::sh_available() {
                eprintln!("SKIP: the verify step runs `sh -c`, and sh is not installed");
                return;
            }
        };
    }

    fn test_ctx(steps: Vec<VerifyStep>) -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = crate::tools::test_session_context(dir.path().to_path_buf());
        ctx.policy.trust = true;
        ctx.policy.verify = VerifyConfig {
            steps,
            ..Default::default()
        };
        (dir, ctx)
    }

    fn step(name: &str, script: &str) -> VerifyStep {
        VerifyStep {
            name: name.into(),
            command: vec!["sh".into(), "-c".into(), script.into()],
            timeout_secs: 10,
        }
    }

    #[tokio::test]
    async fn runs_a_passing_step() {
        require_sh!();
        let (_dir, ctx) = test_ctx(vec![step("ok", "echo fine; exit 0")]);
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("PASS ok"), "{}", result.content);
        let entry = &result.details.as_ref().expect("details")["session"][0];
        assert_eq!(entry["kind"], "verify-result");
        assert_eq!(entry["passed"], true);
        assert_eq!(entry["steps"][0]["name"], "ok");
        assert_eq!(entry["steps"][0]["passed"], true);
        assert_eq!(entry["steps"][0]["exit_code"], 0);
    }

    #[tokio::test]
    async fn stops_at_the_first_failing_step() {
        require_sh!();
        let (_dir, ctx) = test_ctx(vec![
            step("ok", "exit 0"),
            step("bad", "echo boom >&2; exit 7"),
            step("never", "exit 0"),
        ]);
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("PASS ok"), "{}", result.content);
        assert!(
            result.content.contains("FAIL bad exit 7"),
            "{}",
            result.content
        );
        assert!(result.content.contains("boom"), "{}", result.content);
        assert!(!result.content.contains("PASS never"), "{}", result.content);
        let entry = &result.details.as_ref().expect("details")["session"][0];
        assert_eq!(entry["passed"], false);
        assert_eq!(entry["failed_step"], "bad");
        assert_eq!(entry["steps"].as_array().expect("steps").len(), 2);
    }

    #[tokio::test]
    async fn a_failure_attaches_the_location_it_names_and_records_the_read() {
        require_sh!();
        let (dir, ctx) = test_ctx(vec![step(
            "check",
            "printf 'error[E0308]: mismatched types\\n  --> src/lib.rs:5:3\\n'; exit 101",
        )]);
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let body: String = (1..=12).map(|n| format!("fn f{n}() {{}}\n")).collect();
        std::fs::write(dir.path().join("src/lib.rs"), body).unwrap();

        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(
            result.content.contains("--- failing locations (read) ---"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("src/lib.rs:5\n"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains(">    5  fn f5() {}"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("     2  fn f2() {}"),
            "{}",
            result.content
        );
        assert!(!result.content.contains("fn f9()"), "{}", result.content);

        // The attached lines count as read, so an edit there needs no re-read.
        let path = ctx.resolve("src/lib.rs").unwrap();
        let reads = crate::tools::write::lock_reads(&ctx);
        assert!(reads.is_current(&path));
        assert!(!reads.is_fully_read(&path), "only the window was shown");
    }

    #[tokio::test]
    async fn a_failure_naming_no_project_file_attaches_nothing() {
        let (_dir, ctx) = test_ctx(vec![step("t", "echo 'at /usr/lib/x.rs:3:1'; exit 1")]);
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(
            !result.content.contains("failing locations"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn detected_steps_run_and_say_where_they_came_from() {
        require_sh!();
        let (_dir, mut ctx) = test_ctx(vec![step("test", "exit 0")]);
        ctx.policy.verify.detected_from = vec!["Cargo.toml".into()];
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(result.content.contains("PASS test"), "{}", result.content);
        assert!(
            result
                .content
                .contains("(steps detected from Cargo.toml; not saved)"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn step_filter_runs_only_the_named_step() {
        require_sh!();
        let (_dir, ctx) = test_ctx(vec![step("unit", "exit 0"), step("lint", "exit 0")]);
        let result = VerifyTool.call(&ctx, json!({"step":"lint"})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("PASS lint"), "{}", result.content);
        assert!(!result.content.contains("PASS unit"), "{}", result.content);
    }

    fn python_available() -> bool {
        std::process::Command::new(crate::tools::project::python_program())
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[tokio::test]
    async fn a_targeted_run_is_marked_and_needs_no_configured_steps() {
        if !python_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("test_x.py"),
            "import unittest\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
        )
        .unwrap();
        let ctx = crate::tools::write::test_context(dir.path());
        assert!(ctx.policy.verify.steps.is_empty());
        let result = VerifyTool.call(&ctx, json!({"path": "test_x.py"})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.starts_with("PASS"), "{}", result.content);
        let details = result.details.as_ref().expect("details");
        assert_eq!(details["targeted"], true);
        let entry = &details["session"][0];
        assert_eq!(entry["kind"], "verify-result");
        assert_eq!(entry["targeted"], true);
        assert_eq!(entry["passed"], true);
        assert!(entry.get("tree").is_none(), "{entry}");
    }

    /// The model names the file it edited, in a project with only `tests/`.
    #[tokio::test]
    async fn a_targeted_source_file_runs_the_project_tests() {
        if !python_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tests")).unwrap();
        let ctx = crate::tools::write::test_context(dir.path());
        std::fs::write(
            dir.path().join("tests/test_mod.py"),
            "import unittest\nimport mod\n\nclass T(unittest.TestCase):\n    def test_value(self):\n        self.assertEqual(mod.VALUE, 1)\n",
        )
        .unwrap();
        for (source, passes) in [("VALUE = 1\n", true), ("VALUE = 22\n", false)] {
            std::fs::write(dir.path().join("mod.py"), source).unwrap();
            let result = VerifyTool.call(&ctx, json!({"path": "mod.py"})).await;
            let content = &result.content;
            assert!(
                content.contains("mod.py has no matching tests"),
                "{content}"
            );
            let details = result.details.as_ref().expect("details");
            assert_eq!(details["session"][0]["passed"], passes, "{content}");
            assert_eq!(details["targeted"], true);
        }

        // The `*_test.py` name counts too, with whichever runner is installed.
        std::fs::rename(
            dir.path().join("tests/test_mod.py"),
            dir.path().join("tests/mod_test.py"),
        )
        .unwrap();
        for (source, passes) in [("VALUE = 1\n", true), ("VALUE = 22\n", false)] {
            std::fs::write(dir.path().join("mod.py"), source).unwrap();
            let result = VerifyTool.call(&ctx, json!({"path": "mod.py"})).await;
            let details = result.details.as_ref().expect("details");
            let content = &result.content;
            assert_eq!(details["session"][0]["passed"], passes, "{content}");
        }

        // A file that does hold tests is run alone, whatever its name.
        std::fs::write(
            dir.path().join("checks.py"),
            "import unittest\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
        )
        .unwrap();
        let result = VerifyTool.call(&ctx, json!({"path": "checks.py"})).await;
        assert!(result.content.starts_with("PASS"), "{}", result.content);
        assert!(!result.content.contains("note:"), "{}", result.content);
    }

    #[tokio::test]
    async fn a_step_filter_and_a_target_are_mutually_exclusive() {
        let (_dir, ctx) = test_ctx(vec![step("unit", "exit 0")]);
        let result = VerifyTool
            .call(&ctx, json!({"step": "unit", "path": "tests/x.rs"}))
            .await;
        assert!(result.is_error);
        assert!(
            result.content.starts_with("[invalid_args]"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn no_steps_is_prescriptive() {
        let (_dir, ctx) = test_ctx(Vec::new());
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(result.is_error);
        assert!(
            result.content.starts_with("[NO_VERIFY]"),
            "{}",
            result.content
        );
        assert!(result.content.contains("verify.toml"), "{}", result.content);
    }

    #[tokio::test]
    async fn no_steps_suggests_the_detected_project_command() {
        // Go detection is deterministic: the Python path depends on whether
        // pytest is importable on the machine, which differs in CI.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("go.mod"), "module example.com/demo\n").unwrap();
        let ctx = crate::tools::write::test_context(dir.path());
        let result = VerifyTool.call(&ctx, json!({})).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("go.mod"),
            "must name the marker it detected: {}",
            result.content
        );
        assert!(
            result.content.contains("bash") && result.content.contains("go test ./..."),
            "must offer a runnable detected command: {}",
            result.content
        );
        assert!(
            !result.content.contains("cargo test"),
            "must not suggest cargo in a Go project: {}",
            result.content
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_rerun_line_can_be_pasted_into_a_shell() {
        let command = ["python", "-c", "print('$x')", ""].map(String::from);
        assert_eq!(
            format_command(&command),
            r#"python -c 'print('\''$x'\'')' ''"#
        );
    }
}
