//! Targeted test runs: detect the project's runner, run one file or one test,
//! and return only the first failure. Shared by the `verify` tool, which takes
//! a `path` or `test` target.

use std::ffi::OsString;
use std::path::{Component, Path};
use std::process::Stdio;
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, ChildStdout};

use crate::text::clip;
use crate::tools::project::{
    Runner, detect_runner, is_executable, is_python_test_file, python_program, unittest_discoveries,
};
use crate::tools::{ToolContext, ToolResult, display_path};

const DEFAULT_TIMEOUT_SECS: u64 = 600;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_RESULT_CHARS: usize = 2500;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// Run one test file or one test with the detected runner. A failure is a
/// successful tool call (it carries the first-failure output); only a spawn or
/// timeout problem is an error.
pub(crate) async fn run(
    ctx: &ToolContext,
    path: Option<&str>,
    test: Option<&str>,
    timeout: Option<u64>,
) -> ToolResult {
    match run_inner(ctx, path, test, timeout).await {
        Ok(result) => result,
        Err(error) => error,
    }
}

async fn run_inner(
    ctx: &ToolContext,
    path: Option<&str>,
    test: Option<&str>,
    timeout: Option<u64>,
) -> Result<ToolResult, ToolResult> {
    let path = match path {
        Some(raw) => {
            let resolved = ctx.resolve(raw)?;
            if !resolved.exists() {
                return Err(ToolResult::err(
                    "invalid_args",
                    format!(
                        "{} does not exist; pass an existing test file or omit \"path\"",
                        display_path(&ctx.cwd, &resolved)
                    ),
                ));
            }
            Some(resolved)
        }
        None => None,
    };
    let test = test.filter(|name| !name.trim().is_empty());
    let seconds = timeout
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    let runner = detect_runner(&ctx.cwd, path.as_deref())?;
    let mut invocations = build_invocations(&ctx.cwd, runner, path.as_deref(), test);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let mut output = run_invocations(&invocations, &ctx.cwd, deadline, test.is_some()).await?;
    // A model often names the source file it edited, which holds no tests. Run
    // the project's tests then, rather than report that none ran.
    let mut without_tests = None;
    if let Some(file) = &path
        && file.is_file()
        && !is_python_test_file(file)
        && no_python_tests(runner, &output)
    {
        without_tests = Some(display_path(&ctx.cwd, file));
        invocations = build_invocations(&ctx.cwd, runner, None, test);
        output = run_invocations(&invocations, &ctx.cwd, deadline, test.is_some()).await?;
    }
    let display = invocations
        .iter()
        .map(|invocation| invocation.display.as_str())
        .collect::<Vec<_>>()
        .join(" && ");
    if output.timed_out {
        return Err(ToolResult::err(
            "TEST_TIMEOUT",
            format!(
                "{} did not finish within {seconds}s; the process group was killed. Narrow the run with \"test\", pass a single \"path\", or raise \"timeout\" (max {MAX_TIMEOUT_SECS}).",
                display
            ),
        ));
    }

    let cleaned = crate::sanitize::terminal_output(&output.text).into_owned();
    let summary = summary_line(runner, &output, &cleaned);
    let body = match failure_excerpt(&cleaned) {
        Some(excerpt) => excerpt,
        None if output.success => String::new(),
        None => {
            let tail: Vec<&str> = cleaned.lines().rev().take(40).collect();
            let mut tail = tail;
            tail.reverse();
            format!(
                "no failure marker found; last output lines:\n{}",
                tail.join("\n")
            )
        }
    };
    let mut content = format!("{summary}\nrerun: {display}");
    if let Some(file) = without_tests {
        content.push_str(&format!(
            "\nnote: {file} has no matching tests; ran the project's tests instead"
        ));
    }
    if !body.is_empty() {
        content.push_str("\n\n");
        content.push_str(&body);
    }
    let content = clip(&content, MAX_RESULT_CHARS);

    Ok(ToolResult::ok(content).with_details(json!({
        "runner": runner.name(),
        "command": display,
        "exit_code": output.status,
        "timed_out": output.timed_out,
        "passed": count_matches(&cleaned, r"(\d+)\s+passed"),
        "failed": count_matches(&cleaned, r"(\d+)\s+failed"),
    })))
}

/// Whether a Python runner finished without finding a test. Pytest exits 5, or
/// 4 when the file has no test of the requested name; unittest exited 0 before
/// Python 3.12.
fn no_python_tests(runner: Runner, output: &RunOutput) -> bool {
    match runner {
        Runner::Pytest => matches!(output.status, Some(4 | 5)),
        Runner::Unittest => output.text.contains("Ran 0 tests"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Command construction
// ---------------------------------------------------------------------------

struct Builder {
    program: OsString,
    args: Vec<OsString>,
}

impl Builder {
    fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    fn arg(&mut self, value: impl Into<OsString>) -> &mut Self {
        self.args.push(value.into());
        self
    }
}

struct Invocation {
    program: OsString,
    args: Vec<OsString>,
    display: String,
}

fn build_invocations(
    cwd: &Path,
    runner: Runner,
    path: Option<&Path>,
    test: Option<&str>,
) -> Vec<Invocation> {
    if runner != Runner::Unittest || path.is_some() {
        return vec![build_invocation(cwd, runner, path, test)];
    }
    unittest_discoveries(cwd)
        .into_iter()
        .map(|discovery| {
            let mut invocation = build_invocation(cwd, runner, None, test);
            invocation
                .args
                .splice(2..2, discovery.into_iter().map(OsString::from));
            let mut display = vec![quote(&invocation.program.to_string_lossy())];
            display.extend(
                invocation
                    .args
                    .iter()
                    .map(|arg| quote(&arg.to_string_lossy())),
            );
            invocation.display = display.join(" ");
            invocation
        })
        .collect()
}

fn build_invocation(
    cwd: &Path,
    runner: Runner,
    path: Option<&Path>,
    test: Option<&str>,
) -> Invocation {
    let shown_path = path.map(|path| argument_path(cwd, path));
    let builder = match runner {
        Runner::Cargo => {
            let mut builder = Builder::new("cargo");
            builder.arg("test");
            if let Some(path) = path {
                let in_tests_dir = path.components().any(
                    |component| matches!(component, Component::Normal(name) if name == "tests"),
                );
                let stem = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("");
                if in_tests_dir && !stem.is_empty() {
                    builder.arg("--test").arg(stem);
                }
            }
            if let Some(test) = test {
                builder.arg("--").arg(test);
            }
            builder
        }
        Runner::Vitest => {
            let (program, needs_name) = node_program(cwd, "vitest");
            let mut builder = Builder::new(program);
            if needs_name {
                builder.arg("vitest");
            }
            builder.arg("run");
            if let Some(path) = &shown_path {
                builder.arg(path);
            }
            if let Some(test) = test {
                builder.arg("-t").arg(test);
            }
            builder
        }
        Runner::Jest => {
            let (program, needs_name) = node_program(cwd, "jest");
            let mut builder = Builder::new(program);
            if needs_name {
                builder.arg("jest");
            }
            if let Some(path) = &shown_path {
                builder.arg("--runTestsByPath").arg(path);
            }
            if let Some(test) = test {
                builder.arg("-t").arg(test);
            }
            builder
        }
        Runner::Pytest => {
            let mut builder = Builder::new(python_program());
            builder.arg("-m").arg("pytest");
            match (&shown_path, test) {
                (Some(path), Some(test)) => {
                    builder.arg(format!("{path}::{test}"));
                }
                (Some(path), None) => {
                    builder.arg(path);
                }
                (None, Some(test)) => {
                    builder.arg("-k").arg(test);
                }
                (None, None) => {}
            }
            builder
        }
        Runner::Unittest => {
            let mut builder = Builder::new(python_program());
            builder.arg("-m").arg("unittest");
            if let Some(test) = test {
                builder.arg("-k").arg(test);
            }
            if let Some(path) = &shown_path {
                builder.arg(path);
            }
            builder
        }
        Runner::Go => {
            let package = match path {
                Some(path) => {
                    let dir = if path.is_dir() {
                        path
                    } else {
                        path.parent().unwrap_or(cwd)
                    };
                    let relative = dir.strip_prefix(cwd).unwrap_or(Path::new("."));
                    // Go accepts `/` on every platform; normalize the native
                    // separator so a Windows rerun line is pasteable.
                    let relative = relative.to_string_lossy().replace('\\', "/");
                    if relative.is_empty() || relative == "." {
                        ".".to_string()
                    } else {
                        format!("./{relative}")
                    }
                }
                None => "./...".to_string(),
            };
            let mut builder = Builder::new("go");
            builder.arg("test").arg(package);
            if let Some(test) = test {
                builder.arg("-run").arg(test);
            }
            builder
        }
        Runner::Npm => {
            let mut builder = Builder::new("npm");
            builder.arg("test");
            if let Some(test) = test {
                builder.arg("--").arg(test);
            }
            builder
        }
    };

    let display = {
        let mut parts = vec![quote(&builder.program.to_string_lossy())];
        parts.extend(builder.args.iter().map(|arg| quote(&arg.to_string_lossy())));
        parts.join(" ")
    };
    Invocation {
        program: builder.program,
        args: builder.args,
        display,
    }
}

fn node_program(cwd: &Path, name: &str) -> (OsString, bool) {
    let bin = cwd.join("node_modules/.bin");
    let local = [
        name.to_string(),
        format!("{name}.cmd"),
        format!("{name}.ps1"),
    ]
    .into_iter()
    .map(|name| bin.join(name))
    .find(|candidate| is_executable(candidate));
    match local {
        Some(local) => (local.into_os_string(), false),
        None => (OsString::from("npx"), true),
    }
}

fn argument_path(cwd: &Path, path: &Path) -> String {
    if path.starts_with(cwd) {
        display_path(cwd, path)
    } else {
        path.to_string_lossy().to_string()
    }
}

fn quote(arg: &str) -> String {
    if arg.is_empty() {
        return if cfg!(windows) {
            "\"\"".to_string()
        } else {
            "''".to_string()
        };
    }
    if cfg!(windows) {
        // The `rerun:` line is meant to be pasted into cmd.exe or
        // PowerShell; quote only when the argument would otherwise split.
        if arg
            .chars()
            .any(|character| character.is_whitespace() || "\"&|<>^()".contains(character))
        {
            return format!("\"{}\"", arg.replace('"', "\"\""));
        }
        return arg.to_string();
    }
    let safe = arg
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "-_./:=@,".contains(character));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

struct RunOutput {
    status: Option<i32>,
    success: bool,
    text: String,
    timed_out: bool,
}

/// Use one wall-time budget for all discovered suites (and any fallback).
/// No matches for a name filter in one suite is fine if another suite ran it.
async fn run_invocations(
    invocations: &[Invocation],
    cwd: &Path,
    deadline: tokio::time::Instant,
    filtered: bool,
) -> Result<RunOutput, ToolResult> {
    let mut result = RunOutput {
        status: Some(0),
        success: true,
        text: String::new(),
        timed_out: false,
    };
    let mut ran = false;
    for invocation in invocations {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            result.timed_out = true;
            result.success = false;
            result.status = None;
            break;
        }
        let output = run_invocation(invocation, cwd, remaining).await?;
        let mut combined = std::mem::take(&mut result.text).into_bytes();
        extend_capped(&mut combined, output.text.as_bytes(), MAX_CAPTURE_BYTES);
        result.text = String::from_utf8_lossy(&combined).into_owned();
        if filtered
            && invocations.len() > 1
            && no_python_tests(Runner::Unittest, &output)
            && !output.timed_out
        {
            continue;
        }
        ran = true;
        if !output.success {
            result.success = false;
            result.status = output.status;
            result.timed_out = output.timed_out;
            break;
        }
    }
    if !ran && !result.timed_out {
        result.success = false;
        result.status = Some(5);
    }
    Ok(result)
}

async fn run_invocation(
    invocation: &Invocation,
    cwd: &Path,
    timeout: Duration,
) -> Result<RunOutput, ToolResult> {
    let mut command =
        crate::platform::program::tokio_command(&invocation.program, &invocation.args);
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::platform::process::own_group(&mut command);

    let mut child = command.spawn().map_err(|error| {
        ToolResult::err(
            "NO_TEST_RUNNER",
            format!(
                "could not start {}: {error}; install the tool, check PATH, or pass another \"path\"",
                invocation.display
            ),
        )
    })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let reader = match (stdout, stderr) {
        (Some(stdout), Some(stderr)) => {
            Some(tokio::spawn(read_merged(stdout, stderr, MAX_CAPTURE_BYTES)))
        }
        _ => None,
    };

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            let bytes = collect(reader).await;
            Ok(RunOutput {
                status: status.code(),
                success: status.success(),
                text: String::from_utf8_lossy(&bytes).into_owned(),
                timed_out: false,
            })
        }
        Ok(Err(error)) => Err(ToolResult::err(
            "NO_TEST_RUNNER",
            format!("could not wait for {}: {error}", invocation.display),
        )),
        Err(_) => {
            if let Some(pid) = child.id() {
                crate::platform::process::kill_group(pid, crate::platform::process::Signal::Kill);
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let bytes = collect(reader).await;
            Ok(RunOutput {
                status: None,
                success: false,
                text: String::from_utf8_lossy(&bytes).into_owned(),
                timed_out: true,
            })
        }
    }
}

async fn collect(reader: Option<tokio::task::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    match reader {
        Some(handle) => tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .ok()
            .and_then(|result| result.ok())
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

async fn read_merged(mut stdout: ChildStdout, mut stderr: ChildStderr, cap: usize) -> Vec<u8> {
    let mut combined = Vec::new();
    let mut out_buffer = vec![0u8; 8192];
    let mut err_buffer = vec![0u8; 8192];
    let mut out_open = true;
    let mut err_open = true;
    while out_open || err_open {
        tokio::select! {
            result = stdout.read(&mut out_buffer), if out_open => {
                match result {
                    Ok(0) => out_open = false,
                    Ok(read) => extend_capped(&mut combined, &out_buffer[..read], cap),
                    Err(_) => out_open = false,
                }
            }
            result = stderr.read(&mut err_buffer), if err_open => {
                match result {
                    Ok(0) => err_open = false,
                    Ok(read) => extend_capped(&mut combined, &err_buffer[..read], cap),
                    Err(_) => err_open = false,
                }
            }
        }
    }
    combined
}

fn extend_capped(target: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    let room = cap.saturating_sub(target.len());
    if room > 0 {
        target.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
}

// ---------------------------------------------------------------------------
// Output parsing
// ---------------------------------------------------------------------------

fn is_failure_marker(line: &str) -> bool {
    line.contains("FAILED") || line.starts_with("--- FAIL") || line.contains('✕')
}

fn is_section_header(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("failures:") || trimmed.contains("FAILURES")
}

/// The first failure section, without ANSI noise. Cargo and pytest put the
/// useful detail after a `failures:`/`FAILURES` header; jest/vitest and go use
/// per-test markers instead.
fn failure_excerpt(output: &str) -> Option<String> {
    let lines: Vec<&str> = output.lines().collect();
    let start = lines
        .iter()
        .position(|line| is_section_header(line))
        .or_else(|| lines.iter().position(|line| is_failure_marker(line)))?;
    Some(lines[start..].join("\n"))
}

fn count_matches(output: &str, pattern: &str) -> Option<u64> {
    let regex = regex::Regex::new(pattern).ok()?;
    let mut total: u64 = 0;
    let mut found = false;
    for captures in regex.captures_iter(output) {
        if let Some(value) = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<u64>().ok())
        {
            total = total.saturating_add(value);
            found = true;
        }
    }
    found.then_some(total)
}

fn summary_line(runner: Runner, output: &RunOutput, cleaned: &str) -> String {
    let label = runner.name();
    let passed = count_matches(cleaned, r"(\d+)\s+passed");
    let failed = count_matches(cleaned, r"(\d+)\s+failed");
    if output.success {
        return match passed {
            Some(passed) => format!("PASS  {label}: {passed} passed"),
            None => format!("PASS  {label}"),
        };
    }
    if output.timed_out {
        return format!("TIMEOUT  {label}");
    }
    if runner == Runner::Go {
        let failing = cleaned
            .lines()
            .filter(|line| line.trim_start().starts_with("--- FAIL"))
            .count();
        if failing > 0 {
            return format!("FAIL  go: {failing} failing test(s)");
        }
    }
    match (failed, passed) {
        (Some(failed), Some(passed)) => format!("FAIL  {label}: {failed} failed, {passed} passed"),
        (Some(failed), None) => format!("FAIL  {label}: {failed} failed"),
        _ => match output.status {
            Some(code) => format!("FAIL  {label} (exit {code})"),
            None => format!("FAIL  {label}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        for (name, contents) in files {
            std::fs::write(dir.path().join(name), contents).expect("write fixture");
        }
        dir
    }

    #[test]
    fn cargo_integration_path_becomes_test_target() {
        let dir = temp_project(&[("Cargo.toml", "")]);
        let path = dir.path().join("tests/unit.rs");
        std::fs::create_dir_all(dir.path().join("tests")).expect("tests dir");
        std::fs::write(&path, "").expect("test file");
        let invocation = build_invocation(dir.path(), Runner::Cargo, Some(&path), Some("parses"));
        let args: Vec<String> = invocation
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, vec!["test", "--test", "unit", "--", "parses"]);
        assert_eq!(invocation.display, "cargo test --test unit -- parses");
    }

    #[test]
    fn pytest_target_joins_file_and_test() {
        let dir = temp_project(&[("pyproject.toml", "")]);
        let path = dir.path().join("tests/test_api.py");
        let invocation = build_invocation(dir.path(), Runner::Pytest, Some(&path), Some("test_ok"));
        let args: Vec<String> = invocation
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, vec!["-m", "pytest", "tests/test_api.py::test_ok"]);
    }

    #[test]
    fn unittest_target_joins_file_and_filter() {
        let dir = temp_project(&[]);
        let path = dir.path().join("test_x.py");
        let invocation =
            build_invocation(dir.path(), Runner::Unittest, Some(&path), Some("test_ok"));
        let args: Vec<String> = invocation
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, vec!["-m", "unittest", "-k", "test_ok", "test_x.py"]);
    }

    fn python_available() -> bool {
        std::process::Command::new(python_program())
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[tokio::test]
    async fn bare_python_test_file_passes_without_a_manifest() {
        if !python_available() {
            return;
        }
        let dir = temp_project(&[(
            "test_x.py",
            "import unittest\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
        )]);
        let ctx = crate::tools::bash::test_context(dir.path());
        let result = run(&ctx, Some("test_x.py"), None, None).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.starts_with("PASS"), "{}", result.content);
        assert_eq!(result.details.unwrap()["exit_code"].as_i64(), Some(0));
    }

    #[tokio::test]
    async fn bare_python_test_file_failure_is_reported() {
        if !python_available() {
            return;
        }
        let dir = temp_project(&[(
            "test_x.py",
            "import unittest\n\nclass T(unittest.TestCase):\n    def test_fails(self):\n        self.assertEqual(1, 2)\n",
        )]);
        let ctx = crate::tools::bash::test_context(dir.path());
        let result = run(&ctx, Some("test_x.py"), None, None).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.starts_with("FAIL"), "{}", result.content);
        assert_ne!(result.details.unwrap()["exit_code"].as_i64(), Some(0));
    }

    #[test]
    fn ansi_noise_is_stripped() {
        let raw = "\u{1b}[31mFAILED\u{1b}[0m test_x\r\nprogress\rdone\n";
        assert_eq!(
            crate::sanitize::terminal_output(raw),
            "FAILED test_x\ndone\n"
        );
    }

    #[test]
    fn cargo_first_failure_section_is_returned() {
        let output = "\u{1b}[32mrunning 3 tests\u{1b}[0m\n\
test a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\nassertion `left == right` failed\n";
        let cleaned = crate::sanitize::terminal_output(output);
        let excerpt = failure_excerpt(&cleaned).expect("failure section");
        assert!(excerpt.starts_with("failures:"));
        assert!(excerpt.contains("assertion `left == right` failed"));
    }

    #[test]
    fn vitest_failure_marker_is_found_without_section_header() {
        let output = " ✓ passes\n ✕ fails the thing\nTests  1 failed | 1 passed (2)\n";
        let excerpt = failure_excerpt(output).expect("marker");
        assert!(excerpt.starts_with(" ✕ fails the thing"));
    }

    #[test]
    fn go_failures_are_counted_in_summary() {
        let output = RunOutput {
            status: Some(1),
            success: false,
            text: String::new(),
            timed_out: false,
        };
        let cleaned = "--- FAIL: TestOne (0.00s)\n--- FAIL: TestTwo (0.00s)\nFAIL\tpkg\t0.01s\n";
        assert_eq!(
            summary_line(Runner::Go, &output, cleaned),
            "FAIL  go: 2 failing test(s)"
        );
    }

    #[test]
    fn counts_are_summed_across_test_binaries() {
        let output =
            "test result: FAILED. 3 passed; 1 failed\ntest result: ok. 4 passed; 0 failed\n";
        assert_eq!(count_matches(output, r"(\d+)\s+passed"), Some(7));
        assert_eq!(count_matches(output, r"(\d+)\s+failed"), Some(1));
    }

    #[test]
    fn result_is_capped() {
        // Exactly the cap: one more character would push the result over
        // the harness's archive limit and replace it with a preview.
        let long = "x".repeat(4000);
        assert_eq!(
            clip(&long, MAX_RESULT_CHARS).chars().count(),
            MAX_RESULT_CHARS
        );
        const { assert!(MAX_RESULT_CHARS <= crate::context::RESULT_CAP_CHARS) };
    }
}
