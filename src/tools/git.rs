//! `git`: gated repository actions with safe defaults.
//!
//! The model can run `git status`, `diff`, `log`, and `blame` through `bash`,
//! where the policy classifies them as read-only. This tool does the rest:
//! `stage`/`unstage` limited to the workspace; `commit` that previews and, by
//! default, waits for the user (`/commit confirm`); `branch` and `worktree`
//! that refuse to lose work; and `undo`, a soft reset of the last commit this
//! harness made. Every mutation returns the exact command and its output.
//!
//! History surgery (`reset --hard`, `clean -f`, `push --force`, `rebase`,
//! tag deletion) is not an action here, and [`destructive_git`] refuses it in
//! `bash` and `bg` too. Removing files from history is the one exception: it
//! is the `rewrite_history` action ([`rewrite`]), whose backup, verification
//! and rollback run in the action itself, and whose permission is the policy's
//! (it asks in `normal` mode like any other mutation).

mod rewrite;

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{Tool, ToolContext, ToolPack, ToolResult, object_schema, optional_bool, optional_str};
use crate::config::{GitApproval, GitConfig, SandboxMode};
use crate::session::{EntryKind, Session};

/// Session entry holding a preview that waits for the user's approval.
pub const PENDING_KIND: &str = "git-pending";
/// Session entry closing a pending preview (approved, cancelled, replaced).
pub const RESOLVED_KIND: &str = "git-resolved";
/// Session entry recording a commit this harness made, for `undo`.
pub const COMMIT_KIND: &str = "git-commit";
/// Session entry recording that `undo` reverted a recorded commit.
pub const UNDO_KIND: &str = "git-undo";

/// Recent subjects read to learn the repository's commit style.
const STYLE_SAMPLE: usize = 20;

pub struct GitTool {
    config: GitConfig,
}

impl GitTool {
    pub fn new(config: GitConfig) -> Self {
        Self { config }
    }
}

impl Default for GitTool {
    fn default() -> Self {
        Self::new(GitConfig::default())
    }
}

#[async_trait]
impl Tool for GitTool {
    fn name(&self) -> &'static str {
        "git"
    }

    fn description(&self) -> &'static str {
        "Gated git: stage, unstage, commit_message (style + draft), commit (user approves), branch, worktree, undo, rewrite_history (remove paths from every branch and tag, with backup and verification). Read status/diff/log/blame with bash."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "action": {
                    "type": "string",
                    "enum": ["stage", "unstage", "commit_message", "commit", "branch", "worktree", "undo", "rewrite_history"],
                },
                "paths": {"type": "array", "items": {"type": "string"}, "description": "stage/unstage: workspace files. rewrite_history: files or directories to remove from all history."},
                "path": {"type": "string", "description": "worktree add: directory."},
                "message": {"type": "string", "description": "commit: subject, blank line, body saying why."},
                "op": {"type": "string", "enum": ["create", "switch", "list", "add", "remove"], "description": "branch: create|switch|list; worktree: add|remove|list."},
                "name": {"type": "string", "description": "branch name."},
                "branch": {"type": "string", "description": "worktree add: branch (created if missing)."},
                "base": {"type": "string", "description": "start point (default HEAD)."},
                "stash": {"type": "boolean", "description": "switch: stash changes first."},
            }),
            &["action"],
        )
    }

    fn pack(&self) -> ToolPack {
        ToolPack::Coding
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult {
        let ctx = ctx.clone();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || dispatch(&ctx, &config, &args))
            .await
            .unwrap_or_else(|error| {
                ToolResult::err("internal", format!("git task failed: {error}"))
            })
    }
}

fn dispatch(ctx: &ToolContext, config: &GitConfig, args: &Value) -> ToolResult {
    let action = optional_str(args, "action").unwrap_or_default();
    if !is_repo(&ctx.cwd) {
        return ToolResult::err(
            "GIT_NO_REPO",
            format!(
                "{} is not inside a git repository; run git init with the user's agreement first",
                ctx.cwd.display()
            ),
        );
    }
    let mutating = match action.as_str() {
        "stage" | "unstage" | "commit" | "undo" | "rewrite_history" => true,
        "branch" | "worktree" => {
            !matches!(optional_str(args, "op").as_deref(), Some("list") | None)
        }
        _ => false,
    };
    // The session root is the boundary. A workspace without a repository of
    // its own must not mutate the repository that happens to contain it.
    if mutating && let Some(top) = enclosing_repo(&ctx.cwd) {
        return ToolResult::err(
            "GIT_REPO_OUTSIDE_ROOT",
            format!(
                "{} is inside the git work tree at {}, not at its root, so the harness will not change that repository from here. commit_message stays limited to {}; read with bash from {} if that is the history you mean, or run \"git init\" here with the user's agreement, or start the session at {}.",
                ctx.cwd.display(),
                top.display(),
                ctx.cwd.display(),
                ctx.cwd.display(),
                top.display()
            ),
        );
    }
    if mutating && read_only_mode(ctx) {
        return ToolResult::err(
            "GIT_READ_ONLY",
            "the session runs with --sandbox read-only, so git is limited to commit_message",
        );
    }
    match action.as_str() {
        "status" | "diff" | "log" | "blame" => read_action_via_bash(&action, args),
        "stage" => stage(ctx, args, true),
        "unstage" => stage(ctx, args, false),
        "commit_message" => commit_message(ctx, config),
        "commit" => commit(ctx, config, args),
        "branch" => branch(ctx, args),
        "worktree" => worktree(ctx, args),
        "undo" => undo(ctx),
        "rewrite_history" => rewrite::rewrite_history(ctx, args),
        other => ToolResult::err(
            "invalid_args",
            format!(
                "unknown git action {other:?}; use stage, unstage, commit_message, commit, branch, worktree, undo or rewrite_history. For status, diff, log, or blame use bash with the git command."
            ),
        ),
    }
}

/// The `bash` command that replaces a read action this tool no longer runs.
/// `None` for actions the tool still gates.
pub fn read_command(action: &str, args: &Value) -> Option<String> {
    let path = optional_str(args, "path");
    let command = match action {
        "status" => "git status --short".to_string(),
        "diff" => {
            let mut parts = vec!["git diff".to_string()];
            if optional_bool(args, "staged").unwrap_or(false) {
                parts.push("--staged".into());
            }
            if optional_bool(args, "stat").unwrap_or(false) {
                parts.push("--stat".into());
            }
            if let Some(path) = &path {
                parts.push("--".into());
                parts.push(path.clone());
            }
            parts.join(" ")
        }
        "log" => {
            let count = args
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 200);
            let mut command = format!("git log --oneline -n {count}");
            if let Some(path) = &path {
                command.push_str(" -- ");
                command.push_str(path);
            }
            command
        }
        "blame" => {
            let start = args.get("start").and_then(Value::as_u64);
            let end = args.get("end").and_then(Value::as_u64);
            let range = match (start, end) {
                (Some(start), Some(end)) => Some(format!("{start},{end}")),
                (Some(start), None) => Some(format!("{start},+40")),
                (None, Some(end)) => Some(format!("1,{end}")),
                (None, None) => None,
            };
            let mut command = "git blame".to_string();
            if let Some(range) = range {
                command.push_str(&format!(" -L {range}"));
            }
            command.push(' ');
            command.push_str(path.as_deref().unwrap_or("PATH"));
            command
        }
        _ => return None,
    };
    Some(command)
}

/// `git status|diff|log|blame` are plain reads the model can run through
/// `bash`; the error names the exact command so the next call is right.
fn read_action_via_bash(action: &str, args: &Value) -> ToolResult {
    let Some(command) = read_command(action, args) else {
        return ToolResult::err("invalid_args", format!("unknown git action {action:?}"));
    };
    ToolResult::err(
        "GIT_READ_VIA_BASH",
        format!(
            "git {action} is not an action of this tool; it is a plain read, so run it through bash, for example {{\"command\":\"{command}\"}}. This tool keeps the gated actions: stage, unstage, commit_message, commit, branch, worktree, undo."
        ),
    )
}

fn read_only_mode(ctx: &ToolContext) -> bool {
    ctx.services
        .sandbox
        .as_ref()
        .is_some_and(|sandbox| sandbox.mode() == SandboxMode::ReadOnly)
}

// ---------------------------------------------------------------------------
// Process helpers

/// One finished `git` (or `gh`) invocation.
#[derive(Debug, Clone)]
pub struct Run {
    pub command: String,
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// The command and its combined output, as returned for mutations.
    pub fn transcript(&self) -> String {
        let mut out = format!("$ {}", self.command);
        for stream in [&self.stdout, &self.stderr] {
            let text = stream.trim_end();
            if !text.is_empty() {
                out.push('\n');
                out.push_str(text);
            }
        }
        out
    }

    /// The most useful single error text.
    pub fn error(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        format!("`{}` failed: {}", self.command, text)
    }
}

pub(crate) fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,^~{}".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Run `program args` in `cwd` without a terminal prompt; `input` goes to
/// stdin when given.
pub fn run(program: &str, cwd: &Path, args: &[&str], input: Option<&str>) -> Run {
    run_env(program, cwd, args, input, &[])
}

fn run_env(
    program: &str,
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
    env: &[(&str, &std::ffi::OsStr)],
) -> Run {
    let command = std::iter::once(program.to_string())
        .chain(args.iter().map(|arg| quote(arg)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut process = Command::new(program);
    process
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_PAGER", "cat")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let spawned = process.spawn().and_then(|mut child| {
        if let Some(input) = input
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(input.as_bytes())?;
        }
        child.wait_with_output()
    });
    match spawned {
        Ok(output) => Run {
            command,
            ok: output.status.success(),
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(error) => Run {
            command,
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: format!("cannot run {program}: {error}"),
        },
    }
}

pub fn git(cwd: &Path, args: &[&str]) -> Run {
    run("git", cwd, args, None)
}

fn git_line(cwd: &Path, args: &[&str]) -> Option<String> {
    let run = git(cwd, args);
    let line = run.stdout.trim();
    (run.ok && !line.is_empty()).then(|| line.to_string())
}

/// The tree object of the working directory as it is on disk: tracked and
/// untracked files, without ignored ones. Built in a throwaway index, so the
/// real index is untouched. `None` outside a repository.
pub fn content_tree(cwd: &Path) -> Option<String> {
    if !is_repo(cwd) {
        return None;
    }
    let real = git_line(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    // A sibling of the real index, removed afterwards.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let index = std::path::PathBuf::from(format!("{real}.totality-{}-{nonce}", std::process::id()));
    // Starting from the real index reuses its stat cache; a missing one (a
    // repository without commits) just means a slower first add.
    let _ = std::fs::copy(&real, &index);
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let add = run_env("git", cwd, &["add", "--all", "--", ":/"], None, &env);
    let tree = add
        .ok
        .then(|| run_env("git", cwd, &["write-tree"], None, &env))
        .filter(|tree| tree.ok);
    let _ = std::fs::remove_file(&index);
    let tree = tree?;
    let tree = tree.stdout.trim();
    (!tree.is_empty()).then(|| tree.to_string())
}

/// A cheap identity of the working tree that writes nothing to the object
/// store: `git status --porcelain=v1 -z --untracked-files=all -- .` from
/// `cwd`, plus HEAD, plus the size and modification time of every path the
/// status lists. `content_tree` hashes file *content* by adding it to a
/// throwaway index, which writes a blob per untracked file into the real
/// `.git/objects` (a 64 MB file becomes a 69 MB loose object); the loop guard
/// fingerprints on many distinct calls, so it uses this instead. Scoping the
/// status to `.` keeps a workspace nested in a larger repository from reading
/// the whole parent. `None` outside a repository or when git fails.
pub fn working_state(cwd: &Path) -> Option<String> {
    if !is_repo(cwd) {
        return None;
    }
    let top = git_line(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(&top);
    let status = git(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ],
    );
    if !status.ok {
        return None;
    }
    let head = git_line(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    head.hash(&mut hasher);
    // Porcelain paths are repository-root relative even when run from a
    // subdirectory, so they resolve against the top level.
    let mut entries = status.stdout.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        // `XY path`; after a rename or copy the next entry is the original
        // path alone, without the status prefix.
        let Some((code, path)) = entry.split_at_checked(3) else {
            continue;
        };
        hash_path_metadata(&top.join(path), &mut hasher);
        if code.contains(['R', 'C'])
            && let Some(source) = entries.next()
        {
            hash_path_metadata(&top.join(source), &mut hasher);
        }
    }
    Some(format!("{:016x}", hasher.finish()))
}

/// Hash a path's size and modification time, not its content: enough to see a
/// `sed -i` or a new file without reading or storing the bytes.
fn hash_path_metadata(path: &Path, hasher: &mut impl Hasher) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.len().hash(hasher);
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_nanos());
            modified.hash(hasher);
        }
        Err(_) => {
            // A deleted path: stable, and different from any existing file.
            u8::MAX.hash(hasher);
        }
    }
}

/// Whether HEAD holds exactly the content recorded in `tree`. Files present
/// in `tree` but not in HEAD are allowed only while they are still on disk
/// (untracked leftovers that the commit does not carry).
pub fn head_matches_tree(cwd: &Path, tree: &str) -> bool {
    let diff = git(
        cwd,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-status",
            "-z",
            tree,
            "HEAD",
        ],
    );
    let Some(top) = git_line(cwd, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    if !diff.ok {
        return false;
    }
    let top = Path::new(&top);
    let mut fields = diff.stdout.split('\0').filter(|field| !field.is_empty());
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        if status != "D" || !top.join(path).exists() {
            return false;
        }
    }
    true
}

pub fn is_repo(cwd: &Path) -> bool {
    git_line(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true")
}

/// The work-tree root that contains `cwd`, when it is an ancestor of the
/// session root rather than the root itself. `None` when `cwd` is the root.
fn enclosing_repo(cwd: &Path) -> Option<PathBuf> {
    let top = git_line(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top);
    let top = top.canonicalize().unwrap_or(top);
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    (top != root).then_some(top)
}

pub fn head(cwd: &Path) -> Option<String> {
    git_line(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"])
}

pub fn current_branch(cwd: &Path) -> Option<String> {
    git_line(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
}

/// Tracked files with uncommitted (staged or unstaged) changes.
pub fn dirty_tracked(cwd: &Path) -> Vec<String> {
    git(cwd, &["status", "--porcelain", "--untracked-files=no"])
        .stdout
        .lines()
        .filter(|line| line.len() > 3)
        .map(|line| line[3..].to_string())
        .collect()
}

/// `(status letter, path)` for each staged file under the session root.
pub fn staged_files(cwd: &Path) -> Vec<(char, String)> {
    git(
        cwd,
        &[
            "diff",
            "--cached",
            "--name-status",
            "-M",
            "--no-color",
            "--relative",
            "--",
            ".",
        ],
    )
    .stdout
    .lines()
    .filter_map(|line| {
        let mut parts = line.split('\t');
        let status = parts.next()?.chars().next()?;
        let path = parts.next_back()?.to_string();
        Some((status, path))
    })
    .collect()
}

/// Fingerprint and human-readable stat from one read of the index. A second
/// git diff to build the preview could observe a different staging operation.
fn staged_snapshot(cwd: &Path) -> Result<(String, String), String> {
    let head = head(cwd).unwrap_or_default();
    let mut args = vec![
        "diff",
        "--cached",
        "--patch-with-stat",
        "--binary",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--submodule=short",
    ];
    if !head.is_empty() {
        args.push(&head); // use the same base we fingerprint
    }
    args.push("--");
    let run = git(cwd, &args);
    if !run.ok {
        return Err(run.error());
    }
    // Git separates --stat from the first patch header with a blank line.
    // The prefix is only saved for display; formatting it must not change
    // the guard. Only the path/content patch and HEAD identify the change.
    let Some(at) = run.stdout.find("\ndiff --git ") else {
        return Err("no staged patch is available for a commit preview".into());
    };
    let (stat, patch) = run.stdout.split_at(at + 1);
    let mut hasher = Sha256::new();
    hasher.update(head);
    hasher.update(b"\0");
    hasher.update(patch);
    Ok((
        format!("{:x}", hasher.finalize()),
        stat.trim_end().to_owned(),
    ))
}

fn ok_with_session(content: String, entries: Vec<Value>) -> ToolResult {
    ToolResult::ok(content).with_details(json!({ "session": entries }))
}

// ---------------------------------------------------------------------------
// Staging

/// File names that hold credentials; staging them is refused.
fn credential_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name == ".env"
        || (name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".sample"))
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name == "id_rsa"
        || name == "id_ed25519"
        || name == "auth.json"
        || name == "token"
        || name.ends_with("token.json")
        || name.ends_with("token.txt")
}

fn stage(ctx: &ToolContext, args: &Value, add: bool) -> ToolResult {
    let verb = if add { "stage" } else { "unstage" };
    let paths: Vec<String> = match args.get("paths") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    if paths.is_empty() {
        return ToolResult::err(
            "missing_argument",
            format!(
                "{verb} needs paths, for example {{\"action\":\"{verb}\",\"paths\":[\"src/lib.rs\"]}}"
            ),
        );
    }
    let workspace = ctx.cwd.canonicalize().unwrap_or_else(|_| ctx.cwd.clone());
    let mut relative = Vec::new();
    for raw in &paths {
        let resolved = match ctx.resolve(raw) {
            Ok(path) => path,
            Err(err) => return err,
        };
        let real = resolved
            .canonicalize()
            .or_else(|_| {
                resolved
                    .parent()
                    .map(|parent| {
                        parent
                            .canonicalize()
                            .map(|parent| parent.join(resolved.file_name().unwrap_or_default()))
                    })
                    .unwrap_or_else(|| Ok(resolved.clone()))
            })
            .unwrap_or(resolved);
        let Ok(inside) = real.strip_prefix(&workspace) else {
            return ToolResult::err(
                "GIT_OUTSIDE_WORKSPACE",
                format!(
                    "{raw} is outside the workspace {}; only files under it can be staged",
                    workspace.display()
                ),
            );
        };
        let inside = inside.to_string_lossy().to_string();
        if add && credential_file(&inside) {
            return ToolResult::err(
                "GIT_SECRET_FILE",
                format!(
                    "{inside} looks like a credential file and is never staged by the harness; add it to .gitignore, or ask the user to stage it themselves if it is safe"
                ),
            );
        }
        relative.push(if inside.is_empty() {
            ".".to_string()
        } else {
            inside
        });
    }
    let mut argv: Vec<&str> = if add {
        vec!["add", "--"]
    } else if head(&ctx.cwd).is_some() {
        vec!["restore", "--staged", "--"]
    } else {
        vec!["rm", "--cached", "--quiet", "-r", "--"]
    };
    argv.extend(relative.iter().map(String::as_str));
    let run = git(&ctx.cwd, &argv);
    if !run.ok {
        return ToolResult::err("GIT_FAILED", run.error());
    }
    let staged = staged_files(&ctx.cwd);
    let mut out = run.transcript();
    if staged.is_empty() {
        out.push_str("\nnothing is staged");
    } else {
        out.push_str(&format!("\nstaged ({}):", staged.len()));
        for (status, path) in &staged {
            out.push_str(&format!("\n  {status} {path}"));
        }
    }
    ToolResult::ok(out)
}

// ---------------------------------------------------------------------------
// Commit messages

/// The dominant shape of a repository's recent commit subjects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Style {
    /// `type(scope): subject` (Conventional Commits).
    Conventional,
    /// `area: subject`, where the area is a module or directory.
    Area,
    /// A plain sentence, capitalized or not.
    Sentence { lowercase: bool },
}

/// What [`detect_style`] learned, with the evidence it used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleReport {
    pub style: Style,
    /// Subjects in the dominant style, out of `sampled`.
    pub matching: usize,
    pub sampled: usize,
    /// Most subjects end with a period.
    pub period: bool,
    pub example: Option<String>,
}

impl StyleReport {
    pub fn label(&self) -> String {
        let name = match self.style {
            Style::Conventional => "Conventional Commits (type(scope): subject)",
            Style::Area => "area prefix (area: subject)",
            Style::Sentence { lowercase: false } => "capitalized sentence",
            Style::Sentence { lowercase: true } => "lowercase sentence",
        };
        if self.sampled == 0 {
            return format!("{name}; no history, so this is the default");
        }
        format!(
            "{name}, {} of {} recent subjects{}",
            self.matching,
            self.sampled,
            if self.period {
                ", ending with a period"
            } else {
                ""
            }
        )
    }
}

const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "tests", "build", "ci", "chore",
    "revert",
];

fn is_conventional(subject: &str) -> bool {
    let Some((head, rest)) = subject.split_once(':') else {
        return false;
    };
    if !rest.starts_with(' ') {
        return false;
    }
    let head = head.trim_end_matches('!');
    let kind = head.split('(').next().unwrap_or("");
    let scope_ok = match head.find('(') {
        Some(open) => head.ends_with(')') && open + 2 < head.len(),
        None => true,
    };
    scope_ok && CONVENTIONAL_TYPES.contains(&kind.to_ascii_lowercase().as_str())
}

fn is_area(subject: &str) -> bool {
    let Some((head, rest)) = subject.split_once(": ") else {
        return false;
    };
    !rest.is_empty()
        && !head.is_empty()
        && head.len() <= 40
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./,".contains(c))
}

/// Learn the dominant style from recent subjects. Ties and an empty history
/// fall back to a capitalized sentence.
pub fn detect_style(subjects: &[String]) -> StyleReport {
    let subjects: Vec<&str> = subjects
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.starts_with("Merge "))
        .collect();
    let sampled = subjects.len();
    let conventional = subjects.iter().filter(|s| is_conventional(s)).count();
    let area = subjects
        .iter()
        .filter(|s| !is_conventional(s) && is_area(s))
        .count();
    let plain: Vec<&&str> = subjects
        .iter()
        .filter(|s| !is_conventional(s) && !is_area(s))
        .collect();
    let lowercase = plain
        .iter()
        .filter(|s| s.chars().next().is_some_and(char::is_lowercase))
        .count();
    let period = sampled > 0 && subjects.iter().filter(|s| s.ends_with('.')).count() * 2 > sampled;
    let (style, matching, example) = if sampled > 0 && conventional * 2 > sampled {
        (
            Style::Conventional,
            conventional,
            subjects.iter().find(|s| is_conventional(s)),
        )
    } else if sampled > 0 && area * 2 > sampled {
        (
            Style::Area,
            area,
            subjects.iter().find(|s| !is_conventional(s) && is_area(s)),
        )
    } else {
        let lower = lowercase * 2 > plain.len() && !plain.is_empty();
        let matching = if lower {
            lowercase
        } else {
            plain.len() - lowercase
        };
        (
            Style::Sentence { lowercase: lower },
            matching,
            plain.first().copied(),
        )
    };
    StyleReport {
        style,
        matching,
        sampled,
        period,
        example: example.map(|s| s.to_string()),
    }
}

fn is_doc(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".rst")
        || lower.ends_with(".txt")
        || lower.starts_with("docs/")
}

fn is_test(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || name.starts_with("test_")
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// The module or directory a set of paths belongs to.
fn area_of(paths: &[&str]) -> String {
    let dirs: Vec<Vec<&str>> = paths
        .iter()
        .map(|path| {
            let mut parts: Vec<&str> = path.split('/').collect();
            parts.pop();
            if parts.first() == Some(&"src") && parts.len() > 1 {
                parts.remove(0);
            }
            parts
        })
        .collect();
    let mut common: Vec<&str> = dirs.first().cloned().unwrap_or_default();
    for dir in &dirs[1.min(dirs.len())..] {
        let shared = common.iter().zip(dir).take_while(|(a, b)| a == b).count();
        common.truncate(shared);
    }
    if let Some(last) = common.last() {
        return last.to_string();
    }
    if paths.len() == 1 {
        let name = paths[0].rsplit('/').next().unwrap_or(paths[0]);
        return name.split('.').next().unwrap_or(name).to_string();
    }
    "repo".to_string()
}

/// A deterministic subject for the staged files in `report`'s style. It is a
/// fallback that works with no model; the model should write a better one.
pub fn draft_subject(report: &StyleReport, files: &[(char, String)], max: usize) -> String {
    let paths: Vec<&str> = files.iter().map(|(_, path)| path.as_str()).collect();
    let all = |status: char| !files.is_empty() && files.iter().all(|(s, _)| *s == status);
    let verb = if all('A') {
        "add"
    } else if all('D') {
        "remove"
    } else if all('R') {
        "rename"
    } else {
        "update"
    };
    let object = match paths.as_slice() {
        [] => "files".to_string(),
        [one] => one.rsplit('/').next().unwrap_or(one).to_string(),
        many => {
            let area = area_of(many);
            if area == "repo" {
                format!("{} files", many.len())
            } else {
                area
            }
        }
    };
    let mut subject = match &report.style {
        Style::Conventional => {
            let kind = if !paths.is_empty() && paths.iter().all(|p| is_doc(p)) {
                "docs"
            } else if !paths.is_empty() && paths.iter().all(|p| is_test(p)) {
                "test"
            } else if verb == "add" {
                "feat"
            } else {
                "chore"
            };
            format!("{kind}: {verb} {object}")
        }
        Style::Area => format!("{}: {verb} {object}", area_of(&paths)),
        Style::Sentence { lowercase } => {
            let text = format!("{verb} {object}");
            if *lowercase { text } else { capitalize(&text) }
        }
    };
    if subject.chars().count() > max {
        subject = subject
            .chars()
            .take(max.saturating_sub(1))
            .collect::<String>()
            + "…";
    }
    if report.period && !subject.ends_with('.') && subject.chars().count() < max {
        subject.push('.');
    }
    subject
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn recent_subjects(cwd: &Path) -> Vec<String> {
    let count = STYLE_SAMPLE.to_string();
    let mut args = vec!["log", "--no-merges", "--format=%s", "-n", count.as_str()];
    // Inside an enclosing repository, sample only commits that touched the
    // session root, so unrelated subjects from the parent never show.
    if enclosing_repo(cwd).is_some() {
        args.extend(["--", "."]);
    }
    let run = git(cwd, &args);
    if !run.ok {
        return Vec::new();
    }
    run.stdout.lines().map(str::to_string).collect()
}

/// A deterministic draft for the staged changes: the style report, the staged
/// files with their line counts, and a subject. `None` when nothing is staged.
pub struct Draft {
    pub report: StyleReport,
    pub files: Vec<(char, String)>,
    pub shortstat: String,
    pub subject: String,
}

pub fn draft(cwd: &Path, subject_max: usize) -> Option<Draft> {
    let files = staged_files(cwd);
    if files.is_empty() {
        return None;
    }
    let report = detect_style(&recent_subjects(cwd));
    let subject = draft_subject(&report, &files, subject_max);
    let shortstat = git(
        cwd,
        &["diff", "--cached", "--shortstat", "--no-color", "--", "."],
    )
    .stdout
    .trim()
    .to_string();
    Some(Draft {
        report,
        files,
        shortstat,
        subject,
    })
}

fn commit_message(ctx: &ToolContext, config: &GitConfig) -> ToolResult {
    let Some(draft) = draft(&ctx.cwd, config.subject_max) else {
        return ToolResult::err(
            "GIT_NOTHING_STAGED",
            "nothing is staged; stage the files that belong to this change with {\"action\":\"stage\",\"paths\":[...]} first",
        );
    };
    let mut out = format!("style: {}\n", draft.report.label());
    if let Some(example) = &draft.report.example {
        out.push_str(&format!("example: {example}\n"));
    }
    out.push_str(&format!(
        "staged: {} file(s){}\n",
        draft.files.len(),
        if draft.shortstat.is_empty() {
            String::new()
        } else {
            format!(" ({})", draft.shortstat)
        }
    ));
    for (status, path) in draft.files.iter().take(30) {
        out.push_str(&format!("  {status} {path}\n"));
    }
    out.push_str(&format!("draft subject: {}\n\n", draft.subject));
    out.push_str(&format!(
        "Write the final message: a subject in this style (at most {} characters) that says what changed, a blank line, then a short body that says why the change was made. Do not list the files. Then call git with action \"commit\" and the message.",
        config.subject_max
    ));
    ToolResult::ok(out)
}

/// Reject a message that would make a poor log entry. The file list is the
/// staged set; a body that mostly repeats it explains nothing.
pub fn check_message(message: &str, subject_max: usize, staged: &[String]) -> Result<(), String> {
    let message = message.trim();
    let mut lines = message.lines();
    let subject = lines.next().unwrap_or("").trim();
    if subject.is_empty() {
        return Err("the commit message is empty; write a subject line".into());
    }
    let length = subject.chars().count();
    if length > subject_max {
        return Err(format!(
            "the subject is {length} characters; keep it at or under {subject_max} and move detail into the body"
        ));
    }
    let rest: Vec<&str> = lines.collect();
    if let Some(first) = rest.first()
        && !first.trim().is_empty()
    {
        return Err("put a blank line between the subject and the body".into());
    }
    let body: Vec<&str> = rest
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    let file_like = body
        .iter()
        .filter(|line| {
            let bare = line.trim_start_matches(['-', '*', '•', ' ']).trim();
            let bare = bare.trim_matches('`');
            staged.iter().any(|path| {
                bare == path
                    || bare.starts_with(&format!("{path}:"))
                    || bare.starts_with(&format!("{path} "))
            }) || (!bare.contains(' ') && bare.contains('/') && bare.contains('.'))
        })
        .count();
    if file_like >= 2 && file_like * 2 >= body.len() {
        return Err(
            "the body lists files; git already records which files changed. Explain why the change was made instead"
                .into(),
        );
    }
    Ok(())
}

/// Secret-shaped values in lines the staged diff adds, as `(path, kind)`.
pub fn staged_secrets(cwd: &Path) -> Vec<(String, String)> {
    let diff = git(cwd, &["diff", "--cached", "-U0", "--no-color"]).stdout;
    let redactor = crate::security::redact::Redactor::new(true);
    let mut found = Vec::new();
    let mut file = String::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").unwrap_or(path).to_string();
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        let redacted = redactor.redact(added);
        if let std::borrow::Cow::Owned(text) = redacted
            && let Some(kind) = text
                .split("[REDACTED:")
                .nth(1)
                .and_then(|rest| rest.split(':').next())
            && !found
                .iter()
                .any(|(f, k): &(String, String)| *f == file && k == kind)
        {
            found.push((file.clone(), kind.to_string()));
        }
    }
    found
}

/// Everything a commit needs checked before it is previewed or made.
fn prepare_commit(
    cwd: &Path,
    message: &str,
    subject_max: usize,
) -> Result<Vec<String>, ToolResult> {
    let staged: Vec<String> = staged_files(cwd)
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    if staged.is_empty() {
        return Err(ToolResult::err(
            "GIT_NOTHING_STAGED",
            "nothing is staged; stage the files that belong to this change first",
        ));
    }
    if let Err(message) = check_message(message, subject_max, &staged) {
        return Err(ToolResult::err("GIT_MESSAGE", message));
    }
    let secrets = staged_secrets(cwd);
    if !secrets.is_empty() {
        let list = secrets
            .iter()
            .map(|(file, kind)| format!("{file} ({kind})"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ToolResult::err(
            "GIT_SECRET",
            format!(
                "the staged diff adds a secret-shaped value in {list}; unstage it and load the value from the environment instead"
            ),
        ));
    }
    Ok(staged)
}

/// Name the exact ref to which a commit would be written. An unborn branch
/// is symbolic too. Detached HEAD is a distinct destination, not a git error.
fn commit_target_ref(cwd: &Path) -> Result<String, String> {
    let run = git(cwd, &["symbolic-ref", "--quiet", "HEAD"]);
    if run.ok && !run.stdout.trim().is_empty() {
        Ok(run.stdout.trim().to_string())
    } else if run.code == Some(1) {
        Ok("HEAD".into())
    } else {
        Err(run.error())
    }
}

fn commit_payload(cwd: &Path, message: &str) -> Result<Map<String, Value>, String> {
    let target = commit_target_ref(cwd)?;
    let (fingerprint, stat) = staged_snapshot(cwd)?;
    if target != commit_target_ref(cwd)? {
        return Err("the branch changed while preparing the preview; try again".into());
    }
    let mut payload = Map::new();
    payload.insert("action".into(), json!("commit"));
    payload.insert("message".into(), json!(message.trim()));
    payload.insert("target_ref".into(), json!(target));
    payload.insert("fingerprint".into(), json!(fingerprint));
    payload.insert("staged_stat".into(), json!(stat));
    Ok(payload)
}

const RENEW_PREVIEW: &str = "run /commit cancel, then /commit to review the current index";

fn check_commit_snapshot(cwd: &Path, open: &Map<String, Value>) -> Result<(), String> {
    let (Some(target), Some(expected), Some(_)) = (
        open.get("target_ref").and_then(Value::as_str),
        open.get("fingerprint").and_then(Value::as_str),
        open.get("staged_stat").and_then(Value::as_str),
    ) else {
        return Err(format!(
            "this commit preview lacks a complete snapshot; {RENEW_PREVIEW}"
        ));
    };
    if target != commit_target_ref(cwd)? {
        return Err(format!(
            "the checked-out branch differs from the preview; switch back or {RENEW_PREVIEW}"
        ));
    }
    if !staged_snapshot(cwd).is_ok_and(|(actual, _)| actual == expected) {
        return Err(format!(
            "the staged changes differ from the preview; {RENEW_PREVIEW}"
        ));
    }
    Ok(())
}

/// Reopening (including after restart) must show precisely the facts captured
/// together, not a cached branch/message beside today's staged filenames.
pub(crate) fn pending_commit_preview(payload: &Map<String, Value>) -> String {
    let branch = match payload.get("target_ref").and_then(Value::as_str) {
        Some("HEAD") => "(detached HEAD)",
        Some(reference) => reference.strip_prefix("refs/heads/").unwrap_or(reference),
        None => "(not recorded)",
    };
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let Some(stat) = payload.get("staged_stat").and_then(Value::as_str) else {
        return format!(
            "Local branch: {branch}\n\nmessage:\n{}\n\nstaged snapshot not recorded; {RENEW_PREVIEW}",
            indent(message.trim())
        );
    };
    format!(
        "Local branch: {branch}\n\n{}",
        format_commit_stat(message, stat)
    )
}

fn format_commit_stat(message: &str, stat: &str) -> String {
    format!(
        "message:\n{}\n\nstaged:\n{}",
        indent(message.trim()),
        indent(stat.trim_end())
    )
}

/// A live preview for callers that are not displaying a persisted approval.
pub fn commit_preview(cwd: &Path, message: &str) -> String {
    let stat = git(cwd, &["diff", "--cached", "--stat", "--no-color"]).stdout;
    format_commit_stat(message, &stat)
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The outcome of a commit: transcript plus the session entry for `undo`.
pub struct Committed {
    pub transcript: String,
    pub entry: Value,
}

/// Commit what is staged with `message`. Hooks run (`--no-verify` is never
/// passed).
pub fn make_commit(cwd: &Path, message: &str) -> Result<Committed, String> {
    let previous = head(cwd);
    let run = run("git", cwd, &["commit", "--file=-"], Some(message.trim()));
    if !run.ok {
        return Err(run.error());
    }
    let now = head(cwd).unwrap_or_default();
    Ok(Committed {
        transcript: run.transcript(),
        entry: json!({
            "kind": COMMIT_KIND,
            "previous": previous,
            "head": now,
        }),
    })
}

fn commit(ctx: &ToolContext, config: &GitConfig, args: &Value) -> ToolResult {
    let Some(message) = optional_str(args, "message").filter(|m| !m.trim().is_empty()) else {
        return ToolResult::err(
            "missing_argument",
            "commit needs message; call git with action \"commit_message\" for the repository's style first",
        );
    };
    if let Err(err) = prepare_commit(&ctx.cwd, &message, config.subject_max) {
        return err;
    }
    match config.commit {
        GitApproval::Allow => match make_commit(&ctx.cwd, &message) {
            Ok(committed) => ok_with_session(committed.transcript, vec![committed.entry]),
            Err(error) => ToolResult::err("GIT_FAILED", error),
        },
        GitApproval::Ask => {
            let mut entry = match commit_payload(&ctx.cwd, &message) {
                Ok(entry) => entry,
                Err(error) => return ToolResult::err("GIT_FAILED", error),
            };
            let preview = pending_commit_preview(&entry);
            entry.insert("kind".into(), json!(PENDING_KIND));
            ok_with_session(
                format!(
                    "commit preview recorded; nothing is committed yet.\n{preview}\n\nThe user approves it with /commit confirm (or /commit edit <message>, /commit cancel). Tell the user the commit is ready for review and stop; do not call commit again."
                ),
                vec![Value::Object(entry)],
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Pending approvals

/// The open preview for `action` on the active branch, if any.
pub fn pending(session: &Session, action: &str) -> Option<Map<String, Value>> {
    for entry in session.branch_entries().into_iter().rev() {
        let EntryKind::Custom(custom) = &entry.kind else {
            continue;
        };
        let matches = custom.payload.get("action").and_then(Value::as_str) == Some(action);
        if !matches {
            continue;
        }
        if custom.kind == RESOLVED_KIND {
            return None;
        }
        if custom.kind == PENDING_KIND {
            return Some(custom.payload.clone());
        }
    }
    None
}

fn append(session: &mut Session, kind: &str, payload: Value) -> anyhow::Result<()> {
    let payload = match payload {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    session.append(EntryKind::Custom(crate::session::CustomData {
        kind: kind.to_string(),
        payload,
    }))?;
    Ok(())
}

/// Close the open preview for `action` with `outcome`.
pub fn resolve(session: &mut Session, action: &str, outcome: &str) -> anyhow::Result<()> {
    append(
        session,
        RESOLVED_KIND,
        json!({"action": action, "outcome": outcome}),
    )
}

/// The same boundary for the user's `/commit` path, which calls the helpers
/// below directly instead of going through [`dispatch`].
pub(crate) fn refuse_outside_root(cwd: &Path) -> Result<(), String> {
    let Some(top) = enclosing_repo(cwd) else {
        return Ok(());
    };
    Err(format!(
        "{} is inside the git work tree at {}, not at its root, so the harness will not commit or publish in that repository. Run \"git init\" here with the user's agreement, or start the session at {}.",
        cwd.display(),
        top.display(),
        top.display()
    ))
}

/// `/commit` without an argument: the open preview, or a new one drafted from
/// the staged diff with no model.
pub fn show_or_draft_commit(
    cwd: &Path,
    session: &mut Session,
    subject_max: usize,
) -> Result<String, String> {
    refuse_outside_root(cwd)?;
    if let Some(open) = pending(session, "commit") {
        return Ok(format!(
            "{}\n\n/commit confirm commits it; /commit edit <message> replaces the message; /commit cancel drops it.",
            pending_commit_preview(&open)
        ));
    }
    let Some(draft) = draft(cwd, subject_max) else {
        return Err("nothing is staged; stage files first (git add, or ask the agent)".into());
    };
    record_commit_preview(cwd, session, &draft.subject, subject_max).map(|preview| {
        format!(
            "drafted from the staged diff ({}).\n{preview}",
            draft.report.label()
        )
    })
}

/// `/commit edit <message>`: replace the preview with the user's message.
pub fn record_commit_preview(
    cwd: &Path,
    session: &mut Session,
    message: &str,
    subject_max: usize,
) -> Result<String, String> {
    refuse_outside_root(cwd)?;
    // Editing changes the message only. It must not bind a stale/legacy
    // approval to a branch or files the user never saw in this preview.
    let open = pending(session, "commit");
    if let Some(open) = &open {
        check_commit_snapshot(cwd, open)?;
    }
    prepare_commit(cwd, message, subject_max).map_err(|err| err.content)?;
    let payload = match open {
        Some(mut original) => {
            original.insert("message".into(), json!(message.trim()));
            resolve(session, "commit", "replaced").map_err(|e| e.to_string())?;
            original
        }
        None => commit_payload(cwd, message)?,
    };
    let preview = pending_commit_preview(&payload);
    append(session, PENDING_KIND, Value::Object(payload)).map_err(|e| e.to_string())?;
    Ok(format!(
        "{preview}\n\n/commit confirm commits it; /commit edit <message> replaces the message; /commit cancel drops it."
    ))
}

/// `/commit confirm`: commit the approved preview, provided the staged
/// changes are still exactly what was previewed.
pub fn confirm_commit(
    cwd: &Path,
    session: &mut Session,
    subject_max: usize,
) -> Result<String, String> {
    refuse_outside_root(cwd)?;
    let Some(open) = pending(session, "commit") else {
        return Err("no commit is waiting for approval; run /commit to draft one".into());
    };
    let committed = commit_approved_payload(cwd, &open, subject_max, || Ok(()))?;
    resolve(session, "commit", "committed").map_err(|e| e.to_string())?;
    record_committed(session, committed.entry)?;
    Ok(committed.transcript)
}

pub(crate) fn record_committed(session: &mut Session, entry: Value) -> Result<(), String> {
    append(session, COMMIT_KIND, entry).map_err(|error| error.to_string())
}

/// Claim the exact confirmation only after read-only checks, before git commit.
/// No caller needs to hold a session lock while hooks or Git are running.
pub(crate) fn commit_approved_payload(
    cwd: &Path,
    open: &Map<String, Value>,
    subject_max: usize,
    claim: impl FnOnce() -> Result<(), String>,
) -> Result<Committed, String> {
    refuse_outside_root(cwd)?;
    let message = open
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    prepare_commit(cwd, &message, subject_max).map_err(|err| err.content)?;
    check_commit_snapshot(cwd, open)?;
    claim()?;
    // Claiming an approval may block on the session writer and durable I/O.
    // A change during that interval is not covered by the user's preview.
    // Keep normal git commit semantics (including hooks), and fail closed
    // before invoking Git if either the branch or the staged patch changed.
    check_commit_snapshot(cwd, open)?;
    make_commit(cwd, &message)
}

// ---------------------------------------------------------------------------
// Undo

fn undo(ctx: &ToolContext) -> ToolResult {
    let (previous, recorded) = {
        let session = match ctx.session.lock() {
            Ok(session) => session,
            Err(_) => return ToolResult::err("internal", "session lock is poisoned"),
        };
        let mut undone: Vec<String> = Vec::new();
        let mut found = None;
        for entry in session.branch_entries().into_iter().rev() {
            let EntryKind::Custom(custom) = &entry.kind else {
                continue;
            };
            let head = custom
                .payload
                .get("head")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if custom.kind == UNDO_KIND {
                undone.push(head);
            } else if custom.kind == COMMIT_KIND && !undone.contains(&head) {
                found = Some((
                    custom
                        .payload
                        .get("previous")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    head,
                ));
                break;
            }
        }
        match found {
            Some(found) => found,
            None => {
                return ToolResult::err(
                    "GIT_NOTHING_TO_UNDO",
                    "no commit made in this session is left to undo",
                );
            }
        }
    };
    if head(&ctx.cwd).as_deref() != Some(recorded.as_str()) {
        return ToolResult::err(
            "GIT_MOVED",
            format!(
                "HEAD is no longer {}, the commit made here; undo only reverts the latest commit it made",
                crate::text::short_hash(&recorded)
            ),
        );
    }
    let Some(previous) = previous else {
        return ToolResult::err(
            "GIT_FIRST_COMMIT",
            "that was the repository's first commit; there is no earlier commit to return to",
        );
    };
    let run = git(&ctx.cwd, &["reset", "--soft", &previous]);
    if !run.ok {
        return ToolResult::err("GIT_FAILED", run.error());
    }
    ok_with_session(
        format!(
            "{}\nthe commit is undone; its changes are still staged",
            run.transcript()
        ),
        vec![json!({"kind": UNDO_KIND, "head": recorded})],
    )
}

// ---------------------------------------------------------------------------
// Branches and worktrees

fn valid_branch(cwd: &Path, name: &str) -> Result<(), ToolResult> {
    if git(cwd, &["check-ref-format", "--branch", name]).ok && !name.starts_with('-') {
        Ok(())
    } else {
        Err(ToolResult::err(
            "invalid_args",
            format!("{name:?} is not a valid branch name"),
        ))
    }
}

fn branch_exists(cwd: &Path, name: &str) -> bool {
    git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
    .ok
}

fn branch(ctx: &ToolContext, args: &Value) -> ToolResult {
    let op = optional_str(args, "op").unwrap_or_else(|| "list".into());
    if op == "list" {
        let run = git(&ctx.cwd, &["branch", "--list", "-vv", "--no-color"]);
        return if run.ok {
            ToolResult::ok(run.stdout)
        } else {
            ToolResult::err("GIT_FAILED", run.error())
        };
    }
    let Some(name) = optional_str(args, "name").filter(|n| !n.trim().is_empty()) else {
        return ToolResult::err(
            "missing_argument",
            format!(
                "branch {op} needs name, for example {{\"action\":\"branch\",\"op\":\"{op}\",\"name\":\"fix-parser\"}}"
            ),
        );
    };
    if let Err(err) = valid_branch(&ctx.cwd, &name) {
        return err;
    }
    match op.as_str() {
        "create" => {
            if branch_exists(&ctx.cwd, &name) {
                return ToolResult::err(
                    "GIT_EXISTS",
                    format!("branch {name} already exists; use op switch"),
                );
            }
            let base = optional_str(args, "base");
            let mut argv = vec!["switch", "-c", name.as_str()];
            if let Some(base) = &base {
                argv.push(base);
            }
            let run = git(&ctx.cwd, &argv);
            if run.ok {
                ToolResult::ok(run.transcript())
            } else {
                ToolResult::err("GIT_FAILED", run.error())
            }
        }
        "switch" => {
            let dirty = dirty_tracked(&ctx.cwd);
            let stash = optional_bool(args, "stash").unwrap_or(false);
            let mut out = String::new();
            if !dirty.is_empty() {
                if !stash {
                    return ToolResult::err(
                        "GIT_DIRTY",
                        format!(
                            "{} tracked file(s) have uncommitted changes ({}); commit them, or switch with stash: true to stash them first",
                            dirty.len(),
                            dirty.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                        ),
                    );
                }
                let note = format!("totality: before switching to {name}");
                let run = git(&ctx.cwd, &["stash", "push", "-m", &note]);
                if !run.ok {
                    return ToolResult::err("GIT_FAILED", run.error());
                }
                out.push_str(&run.transcript());
                out.push('\n');
            }
            let run = git(&ctx.cwd, &["switch", &name]);
            if !run.ok {
                return ToolResult::err("GIT_FAILED", format!("{out}{}", run.error()));
            }
            out.push_str(&run.transcript());
            if !dirty.is_empty() {
                out.push_str("\nthe changes are in stash@{0}; restore them with git stash pop on the original branch");
            }
            ToolResult::ok(out)
        }
        other => ToolResult::err(
            "invalid_args",
            format!("branch op {other:?} is not supported; use create, switch or list"),
        ),
    }
}

/// Registered worktrees, main one first.
fn worktree_paths(cwd: &Path) -> Vec<PathBuf> {
    git(cwd, &["worktree", "list", "--porcelain"])
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect()
}

fn worktree(ctx: &ToolContext, args: &Value) -> ToolResult {
    let op = optional_str(args, "op").unwrap_or_else(|| "list".into());
    match op.as_str() {
        "list" => {
            let run = git(&ctx.cwd, &["worktree", "list"]);
            if run.ok {
                ToolResult::ok(run.stdout)
            } else {
                ToolResult::err("GIT_FAILED", run.error())
            }
        }
        "add" => worktree_add(ctx, args),
        "remove" => worktree_remove(ctx, args),
        other => ToolResult::err(
            "invalid_args",
            format!("worktree op {other:?} is not supported; use add, remove or list"),
        ),
    }
}

fn worktree_add(ctx: &ToolContext, args: &Value) -> ToolResult {
    let Some(branch) = optional_str(args, "branch").filter(|b| !b.trim().is_empty()) else {
        return ToolResult::err(
            "missing_argument",
            "worktree add needs branch, for example {\"action\":\"worktree\",\"op\":\"add\",\"branch\":\"fix-parser\"}",
        );
    };
    if let Err(err) = valid_branch(&ctx.cwd, &branch) {
        return err;
    }
    let path = match optional_str(args, "path") {
        Some(raw) => match ctx.resolve(&raw) {
            Ok(path) => path,
            Err(err) => return err,
        },
        None => {
            if ctx.path_jail {
                return ToolResult::err(
                    "missing_argument",
                    "--path-jail is active; pass a worktree path inside the working directory",
                );
            }
            let top = git_line(&ctx.cwd, &["rev-parse", "--show-toplevel"])
                .map(PathBuf::from)
                .unwrap_or_else(|| ctx.cwd.clone());
            let repo = top
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "repo".into());
            let slug: String = branch
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            top.parent().unwrap_or(&top).join(format!("{repo}-{slug}"))
        }
    };
    let existed = path.exists();
    if existed
        && std::fs::read_dir(&path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true)
    {
        return ToolResult::err(
            "GIT_EXISTS",
            format!(
                "{} already exists and is not empty; pick another path",
                path.display()
            ),
        );
    }
    let path_text = path.to_string_lossy().to_string();
    let base = optional_str(args, "base");
    let mut argv = vec!["worktree", "add"];
    if branch_exists(&ctx.cwd, &branch) {
        argv.extend([path_text.as_str(), branch.as_str()]);
    } else {
        argv.extend(["-b", branch.as_str(), path_text.as_str()]);
        if let Some(base) = &base {
            argv.push(base);
        }
    }
    let run = git(&ctx.cwd, &argv);
    if !run.ok {
        // Leave no orphan directory behind: remove what git created, then
        // drop any half-registered entry.
        if !existed && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
        let _ = git(&ctx.cwd, &["worktree", "prune"]);
        return ToolResult::err("GIT_FAILED", run.error());
    }
    ToolResult::ok(format!(
        "{}\nworktree ready at {}",
        run.transcript(),
        path.display()
    ))
}

fn worktree_remove(ctx: &ToolContext, args: &Value) -> ToolResult {
    let Some(raw) = optional_str(args, "path") else {
        return ToolResult::err(
            "missing_argument",
            "worktree remove needs path; list them with {\"action\":\"worktree\",\"op\":\"list\"}",
        );
    };
    let path = if Path::new(&raw).is_absolute() || Path::new(&raw).has_root() {
        PathBuf::from(&raw)
    } else {
        ctx.cwd.join(&raw)
    };
    let path = super::normalize(&path);
    let real = path.canonicalize().unwrap_or_else(|_| path.clone());
    let registered = worktree_paths(&ctx.cwd);
    let Some(index) = registered
        .iter()
        .position(|known| known.canonicalize().unwrap_or_else(|_| known.clone()) == real)
    else {
        return ToolResult::err(
            "GIT_NOT_WORKTREE",
            format!("{} is not a worktree of this repository", path.display()),
        );
    };
    if index == 0 {
        return ToolResult::err(
            "GIT_MAIN_WORKTREE",
            "that is the main worktree; it cannot be removed",
        );
    }
    let target = registered[index].to_string_lossy().to_string();
    let run = git(&ctx.cwd, &["worktree", "remove", &target]);
    if !run.ok {
        return ToolResult::err(
            "GIT_FAILED",
            format!(
                "{}; commit or stash the changes in that worktree first (it is never force-removed)",
                run.error()
            ),
        );
    }
    let prune = git(&ctx.cwd, &["worktree", "prune"]);
    ToolResult::ok(format!("{}\n{}", run.transcript(), prune.transcript()))
}

// ---------------------------------------------------------------------------
// Destructive command guard for bash and bg

/// Why a shell command that rewrites or discards git history is refused, or
/// `None` when it is allowed. Best effort, like the scope gate: it reads each
/// command in the line, including after `&&`, `;`, `|`, inside heredoc
/// bodies, and inside `sh -c` / `bash -c` scripts, and knows the standalone
/// rewriters (`git-filter-repo`, `bfg`, `python -m git_filter_repo`) as well
/// as the `git` subcommands. It cannot see a rewrite a script performs
/// internally, which is why removing files from history has a sanctioned
/// route instead: `git` action `rewrite_history`.
pub fn destructive_git(command: &str) -> Option<String> {
    destructive_git_within(command, 0)
}

/// How deep `-c` scripts are read before the command is refused as opaque.
const MAX_SHELL_DEPTH: usize = 8;

fn destructive_git_within(command: &str, depth: usize) -> Option<String> {
    let segments = command.split(['\n', ';', '|', '&', '(', ')', '`']);
    for segment in segments {
        let tokens: Vec<String> = segment
            .split_whitespace()
            .map(|token| {
                // `$'...'` and `$"..."` are quoting, not part of the word.
                token
                    .strip_prefix('$')
                    .unwrap_or(token)
                    .trim_matches(['"', '\''])
                    .to_string()
            })
            .collect();
        if let Some(shape) = standalone_rewriter(&tokens) {
            return Some(history_refusal(shape));
        }
        // A rewrite can hide one level down: `bash -c 'git-filter-repo ...'`
        // has no `git` token, so the scan below would let it through.
        if let Some(script) = shell_script(&tokens) {
            if depth >= MAX_SHELL_DEPTH {
                return Some(format!(
                    "a shell nested more than {MAX_SHELL_DEPTH} levels deep is refused in bash and bg: nothing inside it can be checked. Run the command itself, without wrapping it in `-c`."
                ));
            }
            if let Some(refusal) = destructive_git_within(&script, depth + 1) {
                return Some(refusal);
            }
        }
        let Some(start) = tokens
            .iter()
            .position(|token| token.rsplit('/').next() == Some("git"))
        else {
            continue;
        };
        let mut rest = tokens[start + 1..].iter().map(String::as_str);
        let mut subcommand = None;
        while let Some(token) = rest.next() {
            if token == "-C" || token == "-c" {
                rest.next();
            } else if token.starts_with('-') {
                continue;
            } else {
                subcommand = Some(token);
                break;
            }
        }
        let Some(subcommand) = subcommand else {
            continue;
        };
        let args: Vec<&str> = rest.collect();
        let has = |flag: &str| args.contains(&flag);
        let short_has = |letter: char| {
            args.iter().any(|arg| {
                arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains(letter)
            })
        };
        let reason = match subcommand {
            "reset" if has("--hard") || has("--merge") || has("--keep") => {
                Some(("git reset --hard", "it discards uncommitted work"))
            }
            "clean"
                if (short_has('f') || has("--force")) && !short_has('n') && !has("--dry-run") =>
            {
                Some(("git clean -f", "it deletes untracked files permanently"))
            }
            "push"
                if has("--force")
                    || has("--mirror")
                    || has("--delete")
                    || has("--prune")
                    || short_has('f')
                    || short_has('d')
                    || args.iter().any(|arg| {
                        arg.starts_with("--force-with-lease")
                            || arg.starts_with("--force-if-includes")
                            || (arg.starts_with('+') && arg.len() > 1)
                            || (arg.starts_with(':') && arg.len() > 1)
                    }) =>
            {
                Some((
                    "git push --force",
                    "it rewrites or deletes history on the remote",
                ))
            }
            "rebase" if !(has("--abort") || has("--quit")) => {
                Some(("git rebase", "it rewrites commit history"))
            }
            "filter-branch" | "filter-repo" => return Some(history_refusal("git filter-branch")),
            "tag" if has("-d") || has("--delete") => Some(("git tag -d", "it deletes a tag")),
            _ => None,
        };
        if let Some((shape, why)) = reason {
            return Some(format!(
                "`{shape}` is refused in bash and bg: {why}. Use the git tool (stage, commit, branch, undo) for ordinary changes. No harness action performs this one; if it is really needed, say so and stop, because a person has to run it outside the session. Do not edit files under .git to get the same effect."
            ));
        }
    }
    None
}

/// The refusal for a whole-history rewrite: it names the sanctioned action.
fn history_refusal(shape: &str) -> String {
    format!(
        "`{shape}` is refused in bash and bg: history surgery is not available through the shell, where nothing backs it up or checks the result. To remove files from every branch and tag, call the git tool with {{\"action\":\"rewrite_history\",\"paths\":[...]}}: it writes a backup bundle, verifies every commit and tag, and rolls back on any mismatch. It needs the user's approval (or an allow rule, or --yolo); when the session cannot ask, it is denied, and the right move is to report that and stop. Do not install another rewriter or edit files under .git to get the same effect."
    )
}

/// Program names that only exist to rewrite history.
const REWRITERS: &[&str] = &["git-filter-repo", "git-filter-branch", "bfg"];
/// Prefixes that run the next word as the command.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "exec", "command", "nice", "nohup", "time", "xargs", "uvx", "pipx",
];
/// Programs whose `-c` argument is a script to run. Windows launchers count
/// too: `cmd /c "git reset --hard"` must not hide a destructive command.
const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "mksh",
    "ash",
    "fish",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
];

/// Index of the word that runs as the command: `VAR=value` assignments,
/// wrappers, and their flags (`env -i`, `pipx run`, `uvx --from x`) come
/// first.
fn command_index(tokens: &[String]) -> usize {
    let mut index = 0;
    while let Some(word) = tokens.get(index) {
        let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
        let is_assignment = word.contains('=') && !word.starts_with('-');
        if is_assignment || WRAPPERS.contains(&base) || word.starts_with('-') || word == "run" {
            index += 1;
        } else {
            break;
        }
    }
    index
}

/// The script a shell segment runs with `-c`: `bash -lc '...'`, `sh -c
/// "..."`, `env bash -c ...`. The script is the rest of the segment, because
/// the tokens have already been split on whitespace.
fn shell_script(tokens: &[String]) -> Option<String> {
    let start = command_index(tokens);
    let program = tokens.get(start)?;
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    // `eval` runs its arguments as shell text, so a rewrite can hide there
    // without any `-c`.
    if base == "eval" {
        let script: Vec<&str> = tokens[start + 1..].iter().map(String::as_str).collect();
        return (!script.is_empty()).then(|| script.join(" "));
    }
    if !SHELLS.contains(&base) {
        return None;
    }
    let windows_launcher =
        base.starts_with("cmd") || base.starts_with("powershell") || base.starts_with("pwsh");
    let mut words = tokens[start + 1..].iter();
    while let Some(word) = words.next() {
        let windows_flag = windows_launcher
            && (word.eq_ignore_ascii_case("/c")
                || word.eq_ignore_ascii_case("/k")
                || word.eq_ignore_ascii_case("-Command")
                || word.eq_ignore_ascii_case("-c")
                || word.eq_ignore_ascii_case("-File"));
        // `-c`, or a cluster such as `-lc` / `-ec`. `-Command` and `/c` are
        // the Windows launchers' forms.
        let unix_flag = !windows_launcher
            && word.starts_with('-')
            && !word.starts_with("--")
            && word[1..].contains('c');
        if windows_flag || unix_flag {
            let script: Vec<&str> = words.map(String::as_str).collect();
            return (!script.is_empty()).then(|| script.join(" "));
        }
        if !word.starts_with('-') && !word.starts_with('/') {
            // A script file or an option argument before `-c`.
            return None;
        }
    }
    None
}

/// The rewriter a shell segment runs as its command, if any: `git-filter-repo`,
/// `bfg`, `java -jar bfg.jar`, `python -m git_filter_repo`, `uvx git-filter-repo`.
/// Only the command position counts, so `pip install git-filter-repo` or a
/// path argument that happens to contain the name does not.
fn standalone_rewriter(tokens: &[String]) -> Option<&'static str> {
    let start = command_index(tokens);
    let program = tokens.get(start)?;
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let rest: Vec<&str> = tokens[start + 1..].iter().map(String::as_str).collect();
    if REWRITERS.contains(&base) || is_bfg_jar(base) {
        return Some("git-filter-repo / bfg");
    }
    if base == "java"
        && rest
            .iter()
            .any(|arg| is_bfg_jar(arg.rsplit('/').next().unwrap_or(arg)))
    {
        return Some("git-filter-repo / bfg");
    }
    let python = base.starts_with("python") || base == "py";
    if python
        && let Some(index) = rest.iter().position(|arg| *arg == "-m")
        && rest
            .get(index + 1)
            .is_some_and(|module| module.contains("filter_repo"))
    {
        return Some("python -m git_filter_repo");
    }
    None
}

fn is_bfg_jar(name: &str) -> bool {
    name.starts_with("bfg") && name.ends_with(".jar")
}

/// Summaries of the staged and branch state used by the `pr` tool and tests.
pub fn ahead_count(cwd: &Path, base: &str) -> Option<u32> {
    git_line(cwd, &["rev-list", "--count", &format!("{base}..HEAD")])?
        .parse()
        .ok()
}

/// Remotes by name.
pub fn remotes(cwd: &Path) -> BTreeMap<String, String> {
    git(cwd, &["remote", "-v"])
        .stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect()
}

/// Initialize a git repository at `dir` with a usable test identity.
#[cfg(test)]
pub(crate) fn init_repo(dir: &Path) {
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "user.name", "Test"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        assert!(git(dir, &args).ok);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::bash::test_context;

    macro_rules! require_git {
        () => {
            if !crate::platform::testkit::git_available() {
                eprintln!("SKIP: git is not installed");
                return;
            }
        };
    }

    fn repo(dir: &Path) {
        init_repo(dir);
    }

    fn commit_all(dir: &Path, subject: &str) {
        assert!(git(dir, &["add", "-A"]).ok);
        assert!(git(dir, &["commit", "-q", "--allow-empty", "-m", subject]).ok);
    }

    #[test]
    fn approved_commit_rechecks_staging_after_the_durable_claim() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        repo(cwd);
        commit_all(cwd, "Initial");
        let base = head(cwd);
        let file = cwd.join("notes.txt");
        std::fs::write(&file, "approved content\n").unwrap();
        assert!(git(cwd, &["add", "notes.txt"]).ok);
        let preview = commit_payload(cwd, "Update notes").unwrap();
        let result = commit_approved_payload(cwd, &preview, 72, || {
            std::fs::write(&file, "later edit\n").unwrap();
            assert!(git(cwd, &["add", "notes.txt"]).ok);
            Ok(())
        });
        assert!(
            result
                .err()
                .is_some_and(|why| why.contains("staged changes differ"))
        );
        assert_eq!(head(cwd), base, "nothing should have been committed");
        assert_eq!(
            git(cwd, &["show", ":notes.txt"]).stdout.trim_end(),
            "later edit"
        );
    }

    fn call(ctx: &ToolContext, config: &GitConfig, args: Value) -> ToolResult {
        dispatch(ctx, config, &args)
    }

    /// Every entry under `.git/objects`, so a test can prove nothing was
    /// written there.
    fn object_count(dir: &Path) -> usize {
        fn walk(path: &Path) -> usize {
            let Ok(entries) = std::fs::read_dir(path) else {
                return 0;
            };
            entries
                .flatten()
                .map(|entry| {
                    let path = entry.path();
                    if path.is_dir() { walk(&path) } else { 1 }
                })
                .sum()
        }
        walk(&dir.join(".git/objects"))
    }

    #[test]
    fn working_state_writes_no_objects_for_untracked_files() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
        commit_all(dir.path(), "one");
        // Big enough that a content hash would leave a visible loose object.
        std::fs::write(dir.path().join("untracked.bin"), vec![7u8; 256 * 1024]).unwrap();
        let before = object_count(dir.path());
        let state = working_state(dir.path()).expect("a repository has a state");
        assert!(!state.is_empty());
        let after = object_count(dir.path());
        // Git maintenance may pack or prune loose objects, which lowers the
        // count without writing anything. Only growth means the fingerprint
        // hashed content into the object store.
        assert!(
            after <= before,
            "the fingerprint must not add blobs to the object store ({after} after, {before} before)"
        );
    }

    #[test]
    fn working_state_sees_a_working_tree_change() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
        commit_all(dir.path(), "one");
        let first = working_state(dir.path()).expect("state");
        // Same status line, different size and mtime: only the stat sees it.
        std::fs::write(dir.path().join("tracked.txt"), "one\ntwo\n").unwrap();
        let second = working_state(dir.path()).expect("state");
        assert_ne!(first, second);
        // A new untracked file is a change too.
        std::fs::write(dir.path().join("new.txt"), "new\n").unwrap();
        let third = working_state(dir.path()).expect("state");
        assert_ne!(second, third);
    }

    #[test]
    fn working_state_is_scoped_to_the_working_directory() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("inside.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "one\n").unwrap();
        commit_all(dir.path(), "one");
        let first = working_state(&nested).expect("state");
        // A change beside the nested workspace is not part of its state.
        std::fs::write(dir.path().join("outside.txt"), "two, longer\n").unwrap();
        assert_eq!(first, working_state(&nested).expect("state"));
        std::fs::write(nested.join("inside.txt"), "two, longer\n").unwrap();
        assert_ne!(first, working_state(&nested).expect("state"));
    }

    #[test]
    fn working_state_is_none_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(working_state(dir.path()), None);
    }

    #[test]
    fn destructive_commands_are_refused() {
        for command in [
            "git reset --hard HEAD~1",
            r#"cmd /c "git reset --hard HEAD~1""#,
            r#"powershell -NoProfile -Command "git clean -fd""#,
            r#"C:\Program Files\Git\bin\bash.exe -c "git reset --hard""#,
            "cd x && git reset --hard",
            "git clean -fd",
            "git clean -xdf",
            "git push --force origin main",
            "git push -f",
            "git push --force-with-lease",
            "git push origin +main",
            "git push origin :old-branch",
            "git push --delete origin v1",
            "git rebase -i HEAD~3",
            "git -C repo rebase main",
            "git filter-branch --tree-filter x",
            "git tag -d v1.0",
            "bash -c \"git reset --hard\"",
            "git filter-repo --path a --invert-paths",
            "git-filter-repo --path assets/demo.mp4 --invert-paths --force",
            "~/.local/bin/git-filter-repo --path a",
            "FILTER_BRANCH_SQUELCH_WARNING=1 git-filter-branch --all",
            "bfg --delete-files demo.mp4",
            "java -jar /opt/bfg-1.14.0.jar --strip-blobs-bigger-than 1M",
            "python3 -m git_filter_repo --path a --invert-paths",
            "uvx git-filter-repo --path a",
            "pip install git-filter-repo && git-filter-repo --path a",
            "bash <<'EOF'\ngit filter-branch --index-filter 'git rm --cached a' -- --all\nEOF",
            "bash -c 'git-filter-repo --path a --invert-paths'",
            "sh -lc \"bfg --delete-files demo.mp4\"",
            "env bash -c \"python3 -m git_filter_repo --path a\"",
            "bash -c \"bash -c 'git-filter-repo --path a'\"",
            "sudo bash -c 'java -jar bfg-1.14.0.jar --delete-files a'",
            "bash -c $'git-filter-repo --path a'",
            "bash -c 'eval git-filter-repo --path a'",
            "eval 'git filter-branch -- --all'",
        ] {
            assert!(
                destructive_git(command).is_some(),
                "{command} must be refused"
            );
        }
        for command in [
            "git status",
            "git reset --soft HEAD~1",
            "git reset HEAD file",
            "git clean -n",
            "git clean -fdn",
            "git push origin main",
            "git push -u origin feature",
            "git rebase --abort",
            "git tag v1.0",
            "echo git reset --hard is bad > notes.txt",
            "grep -r 'reset' src",
            "pip install git-filter-repo",
            "ls tools/bfg",
            "python3 -m pytest tests/test_filter_repo.py",
            "rm -rf node_modules",
            "bash -c 'cargo test --quiet'",
            "bash -c 'pip install git-filter-repo'",
            "bash -c 'git status'",
        ] {
            let refused = destructive_git(command);
            if command.starts_with("echo") {
                // Best effort: echoing the words is refused too, which is safe.
                continue;
            }
            assert!(refused.is_none(), "{command} must be allowed: {refused:?}");
        }
    }

    #[test]
    fn a_shell_nested_past_the_limit_is_refused() {
        let mut command = "git status".to_string();
        for _ in 0..=MAX_SHELL_DEPTH {
            command = format!("bash -c '{command}'");
        }
        let message = destructive_git(&command).expect("refused");
        assert!(message.contains("nested more than"), "{message}");
    }

    #[test]
    fn history_rewrite_refusals_name_the_sanctioned_action() {
        for command in [
            "git filter-branch --tree-filter x",
            "git-filter-repo --path a --invert-paths",
            "bfg --delete-files a",
            "bash -c 'git-filter-repo --path a'",
        ] {
            let message = destructive_git(command).expect("refused");
            assert!(message.contains("rewrite_history"), "{command}: {message}");
            assert!(!message.contains("ask the user"), "{message}");
        }
        let reset = destructive_git("git reset --hard").expect("refused");
        assert!(!reset.contains("ask the user"), "{reset}");
    }

    #[test]
    fn style_detection_follows_the_history() {
        let conventional: Vec<String> = [
            "feat(tui): add picker",
            "fix: handle empty stream",
            "docs: explain profiles",
            "Merge pull request #3 from x/y",
            "chore(deps): bump regex",
            "Refresh the README",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let report = detect_style(&conventional);
        assert_eq!(report.style, Style::Conventional);
        assert_eq!((report.matching, report.sampled), (4, 5));

        let area: Vec<String> = ["tui: add picker", "provider: retry once", "fix the build"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(detect_style(&area).style, Style::Area);

        let sentence: Vec<String> = ["Keep the screen in sync", "Add image input", "fix typo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            detect_style(&sentence).style,
            Style::Sentence { lowercase: false }
        );
        assert_eq!(
            detect_style(&[]).style,
            Style::Sentence { lowercase: false }
        );
    }

    #[test]
    fn draft_subjects_take_the_style() {
        let files = vec![('A', "src/tools/git.rs".to_string())];
        let conventional = detect_style(&["feat: a".into(), "fix: b".into()]);
        assert_eq!(draft_subject(&conventional, &files, 72), "feat: add git.rs");
        let docs = vec![
            ('M', "docs/a.md".to_string()),
            ('M', "README.md".to_string()),
        ];
        assert!(draft_subject(&conventional, &docs, 72).starts_with("docs: update"));
        let area = detect_style(&["tui: a b".into(), "agent: c d".into()]);
        let two = vec![
            ('M', "src/tools/git.rs".to_string()),
            ('M', "src/tools/pr.rs".to_string()),
        ];
        assert_eq!(draft_subject(&area, &two, 72), "tools: update tools");
        let sentence = detect_style(&["Add a thing".into()]);
        assert_eq!(draft_subject(&sentence, &two, 72), "Update tools");
        assert!(draft_subject(&sentence, &two, 8).chars().count() <= 8);
    }

    #[test]
    fn messages_that_list_files_or_run_long_are_refused() {
        let staged = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        assert!(check_message("Fix the parser\n\nEmpty input panicked.", 72, &staged).is_ok());
        assert!(check_message("", 72, &staged).is_err());
        assert!(check_message(&"x".repeat(73), 72, &staged).is_err());
        assert!(check_message("Subject\nno blank line", 72, &staged).is_err());
        assert!(check_message("Update\n\n- src/a.rs\n- src/b.rs", 72, &staged).is_err());
        assert!(
            check_message(
                "Update parser\n\nThe tokenizer split on every byte.\nNow it splits on chars.\nsrc/a.rs",
                72,
                &staged
            )
            .is_ok()
        );
    }

    #[test]
    fn commit_waits_for_approval_and_confirms_only_the_previewed_stage() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        commit_all(dir.path(), "Add a");
        let ctx = test_context(dir.path());
        let config = GitConfig::default();

        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let staged = call(&ctx, &config, json!({"action":"stage","paths":["a.txt"]}));
        assert!(!staged.is_error, "{}", staged.content);
        assert!(
            staged.content.contains("$ git add -- a.txt"),
            "{}",
            staged.content
        );

        let message = call(&ctx, &config, json!({"action":"commit_message"}));
        assert!(
            message.content.contains("draft subject: Update a.txt"),
            "{}",
            message.content
        );

        let preview = call(
            &ctx,
            &config,
            json!({"action":"commit","message":"Change a\n\nThe value must be two."}),
        );
        assert!(!preview.is_error, "{}", preview.content);
        assert!(
            preview.content.contains("/commit confirm"),
            "{}",
            preview.content
        );
        assert_eq!(
            head(dir.path()),
            git_line(dir.path(), &["rev-parse", "HEAD"])
        );
        let before = head(dir.path());

        // The loop persists details.session; do the same here.
        let mut session = ctx.session.lock().unwrap();
        for entry in preview.details.unwrap()["session"].as_array().unwrap() {
            let mut payload = entry.as_object().unwrap().clone();
            let kind = payload.remove("kind").unwrap();
            append(&mut session, kind.as_str().unwrap(), Value::Object(payload)).unwrap();
        }
        assert_eq!(head(dir.path()), before, "nothing commits before approval");

        // Staging more after the preview invalidates it.
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        assert!(git(dir.path(), &["add", "b.txt"]).ok);
        let stale = confirm_commit(dir.path(), &mut session, 72);
        assert!(stale.unwrap_err().contains("differ from the preview"));
        assert!(git(dir.path(), &["restore", "--staged", "b.txt"]).ok);

        let done = confirm_commit(dir.path(), &mut session, 72).expect("commit");
        assert!(done.contains("git commit --file=-"), "{done}");
        assert_ne!(head(dir.path()), before);
        assert!(pending(&session, "commit").is_none());
        let subject = git_line(dir.path(), &["log", "-1", "--format=%s"]).unwrap();
        assert_eq!(subject, "Change a");
        drop(session);

        // undo returns to the previous commit and keeps the change staged.
        let undone = call(&ctx, &config, json!({"action":"undo"}));
        assert!(!undone.is_error, "{}", undone.content);
        assert_eq!(head(dir.path()), before);
        assert_eq!(staged_files(dir.path()), vec![('M', "a.txt".to_string())]);
    }

    #[test]
    fn allow_commits_at_once_and_secrets_refuse() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        let ctx = test_context(dir.path());
        let config = GitConfig {
            commit: GitApproval::Allow,
            ..GitConfig::default()
        };
        let empty = call(
            &ctx,
            &config,
            json!({"action":"commit","message":"Nothing"}),
        );
        assert!(
            empty.content.contains("GIT_NOTHING_STAGED"),
            "{}",
            empty.content
        );

        std::fs::write(
            dir.path().join("config.py"),
            "token = 'x'\nGITHUB = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789AB\"\n",
        )
        .unwrap();
        assert!(git(dir.path(), &["add", "config.py"]).ok);
        let secret = call(
            &ctx,
            &config,
            json!({"action":"commit","message":"Add config"}),
        );
        assert!(secret.content.contains("GIT_SECRET"), "{}", secret.content);
        assert!(secret.content.contains("config.py"), "{}", secret.content);

        std::fs::write(dir.path().join("config.py"), "name = 'demo'\n").unwrap();
        assert!(git(dir.path(), &["add", "config.py"]).ok);
        let done = call(
            &ctx,
            &config,
            json!({"action":"commit","message":"Add config"}),
        );
        assert!(!done.is_error, "{}", done.content);
        assert!(head(dir.path()).is_some());
    }

    #[test]
    fn stage_refuses_outside_paths_and_credential_files() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        repo(&workspace);
        std::fs::write(dir.path().join("outside.txt"), "x").unwrap();
        std::fs::write(workspace.join(".env"), "A=1").unwrap();
        let ctx = test_context(&workspace);
        let config = GitConfig::default();
        let outside = call(
            &ctx,
            &config,
            json!({"action":"stage","paths":["../outside.txt"]}),
        );
        assert!(
            outside.content.contains("GIT_OUTSIDE_WORKSPACE"),
            "{}",
            outside.content
        );
        let env = call(&ctx, &config, json!({"action":"stage","paths":[".env"]}));
        assert!(env.content.contains("GIT_SECRET_FILE"), "{}", env.content);
    }

    #[test]
    fn commit_commands_refuse_a_parent_repository() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let workspace = parent.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        repo(&parent);
        std::fs::write(workspace.join("a.txt"), "one\n").unwrap();
        let ctx = test_context(&workspace);
        let mut session = ctx.session.lock().unwrap();
        let errors = [
            show_or_draft_commit(&workspace, &mut session, 72).unwrap_err(),
            confirm_commit(&workspace, &mut session, 72).unwrap_err(),
            record_commit_preview(&workspace, &mut session, "Update\n\nWhy.", 72).unwrap_err(),
        ];
        for error in errors {
            assert!(error.contains("inside the git work tree"), "{error}");
        }
    }

    #[test]
    fn switching_with_dirty_files_needs_stash() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        commit_all(dir.path(), "Add a");
        let ctx = test_context(dir.path());
        let config = GitConfig::default();
        let created = call(
            &ctx,
            &config,
            json!({"action":"branch","op":"create","name":"topic"}),
        );
        assert!(!created.is_error, "{}", created.content);
        std::fs::write(dir.path().join("a.txt"), "dirty\n").unwrap();
        let refused = call(
            &ctx,
            &config,
            json!({"action":"branch","op":"switch","name":"main"}),
        );
        assert!(refused.content.contains("GIT_DIRTY"), "{}", refused.content);
        assert!(
            refused.content.contains("stash: true"),
            "{}",
            refused.content
        );
        let stashed = call(
            &ctx,
            &config,
            json!({"action":"branch","op":"switch","name":"main","stash":true}),
        );
        assert!(!stashed.is_error, "{}", stashed.content);
        assert_eq!(current_branch(dir.path()).as_deref(), Some("main"));
        assert!(dirty_tracked(dir.path()).is_empty());
    }

    #[test]
    fn worktrees_add_and_remove_without_orphans() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        repo(&main);
        std::fs::write(main.join("a.txt"), "one\n").unwrap();
        commit_all(&main, "Add a");
        let ctx = test_context(&main);
        let config = GitConfig::default();
        let tree = dir.path().join("tree");
        let added = call(
            &ctx,
            &config,
            json!({"action":"worktree","op":"add","branch":"task","path": tree.to_string_lossy()}),
        );
        assert!(!added.is_error, "{}", added.content);
        assert!(tree.join("a.txt").exists());

        // A failing add (bad start point) removes the directory it created.
        let broken = dir.path().join("broken");
        let failed = call(
            &ctx,
            &config,
            json!({"action":"worktree","op":"add","branch":"other","base":"no-such-ref","path": broken.to_string_lossy()}),
        );
        assert!(failed.is_error);
        assert!(!broken.exists(), "a failed add must not leave a directory");

        let main_refused = call(
            &ctx,
            &config,
            json!({"action":"worktree","op":"remove","path": main.to_string_lossy()}),
        );
        assert!(main_refused.content.contains("GIT_MAIN_WORKTREE"));
        let removed = call(
            &ctx,
            &config,
            json!({"action":"worktree","op":"remove","path": tree.to_string_lossy()}),
        );
        assert!(!removed.is_error, "{}", removed.content);
        assert!(!tree.exists());
        assert_eq!(worktree_paths(&main).len(), 1);
    }

    #[test]
    fn read_only_sandbox_keeps_git_read_only() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("x.txt"), "x\n").unwrap();
        assert!(git(dir.path(), &["add", "x.txt"]).ok);
        let mut ctx = test_context(dir.path());
        let Ok(sandbox) =
            crate::sandbox::Sandbox::new(SandboxMode::ReadOnly, dir.path().to_path_buf())
        else {
            return; // no sandbox backend on this machine
        };
        ctx.services.sandbox = Some(std::sync::Arc::new(sandbox));
        let config = GitConfig::default();
        let staged = call(&ctx, &config, json!({"action":"stage","paths":["x"]}));
        assert!(
            staged.content.contains("GIT_READ_ONLY"),
            "{}",
            staged.content
        );
        let commit_message = call(&ctx, &config, json!({"action":"commit_message"}));
        assert!(!commit_message.is_error, "{}", commit_message.content);
    }

    #[test]
    fn working_state_follows_a_rename_with_a_wide_character() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("abé.txt"), "one\ntwo\n").unwrap();
        assert!(git(dir.path(), &["add", "."]).ok);
        assert!(git(dir.path(), &["commit", "-qm", "x"]).ok);
        assert!(git(dir.path(), &["mv", "abé.txt", "new.txt"]).ok);
        let renamed = working_state(dir.path()).expect("state");
        // The source is hashed under its real name.
        std::fs::write(dir.path().join("abé.txt"), "back again\n").unwrap();
        assert_ne!(renamed, working_state(dir.path()).expect("state"));
    }
}
