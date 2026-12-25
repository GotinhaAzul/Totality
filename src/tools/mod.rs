//! Built-in tool surface: 26 static tools in three packs, plus the registry.
//! `patch` is the hash-anchored editor and is selected only when the model
//! profile sets `edit_mode = "hash"`.

pub(crate) mod attack_path;
pub(crate) mod bash;
pub(crate) mod bash_intent;
pub(crate) mod bg;
pub(crate) mod changes;
pub(crate) mod detect;
pub mod edit;
pub(crate) mod encoding;
pub(crate) mod evidence;
pub(crate) mod fetch;
pub(crate) mod finding;
pub(crate) mod format;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep;
pub mod hunk;
pub(crate) mod iocs;
pub(crate) mod live;
pub(crate) mod locations;
pub(crate) mod lsp;
pub(crate) mod patch;
pub mod pr;
pub(crate) mod procenv;
pub(crate) mod project;
pub mod read;
pub(crate) mod recall;
pub(crate) mod repo_map;
pub mod review;
pub(crate) mod skill;
pub(crate) mod surface;
pub(crate) mod symbol;
pub(crate) mod test;
pub(crate) mod thread;
pub(crate) mod todo;
pub mod undo;
pub(crate) mod verify;
pub mod write;

pub use bg::BgRegistry;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{EditMode, ProfileConfig, VerifyConfig};
use crate::paths::Paths;
use crate::provider::ToolSpec;
use crate::security::SecurityState;
use crate::session::{ArtifactStore, Session};

pub type SessionHandle = Arc<Mutex<Session>>;

/// A frontend's per-call approval gate (for example ACP). The harness runs its
/// own gates first; this can only deny, never widen policy or scope.
#[async_trait]
pub trait ToolApprover: Send + Sync {
    async fn approve(
        &self,
        call: &crate::session::ToolCall,
        args: &Value,
        read_only: bool,
    ) -> ToolApproval;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolApproval {
    Allow,
    Deny(String),
}

/// Which pack a tool belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPack {
    Core,
    Coding,
    Security,
}

impl ToolPack {
    /// Stable name used by profiles, skills, and diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            ToolPack::Core => "core",
            ToolPack::Coding => "coding",
            ToolPack::Security => "security",
        }
    }
}

/// Packs represented in a selected tool list. A profile can name packs or
/// explicit tools, so this is the truthful answer for what is active.
pub fn active_packs(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    let mut packs: Vec<String> = Vec::new();
    for tool in tools {
        let label = tool.pack().label().to_string();
        if !packs.contains(&label) {
            packs.push(label);
        }
    }
    packs
}

#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
    pub details: Option<Value>,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn err(code: &str, message: impl Into<String>) -> Self {
        Self {
            content: format!("[{code}] {}", message.into()),
            is_error: true,
            details: Some(json!({"code": code})),
        }
    }

    /// Gate language-server diagnostics for a successful mutation.
    ///
    /// `snapshot` is taken before the tool writes. A new error under
    /// `lsp.gate = "block"` restores the snapshot and returns
    /// `EDIT_REGRESSION`; under `warn` the new error is appended. A clean,
    /// cold, or non-project edit adds no text.
    pub async fn with_diagnostics(
        mut self,
        ctx: &ToolContext,
        path: &Path,
        snapshot: lsp::EditSnapshot,
    ) -> Self {
        // A reviewed mutation has not landed yet; diagnostics taken now would
        // describe the unchanged file.
        if self.is_error || crate::tools::hunk::capturing() {
            return self;
        }
        let Some(verdict) = ctx.services.lsp.check_edit(ctx, path, &snapshot).await else {
            return self;
        };
        if let Some(regression) = verdict.regression {
            let mut result = ToolResult::err("EDIT_REGRESSION", verdict.text);
            result.details = Some(regression.details());
            return result;
        }
        self.content.push_str("\n\n");
        self.content.push_str(&verdict.text);
        if let Some(details) = self.details.as_mut().and_then(Value::as_object_mut) {
            details.insert("diagnostics".to_string(), Value::Bool(true));
        }
        self
    }
}

/// Long-lived service handles shared by every tool call in a session.
#[derive(Clone, Default)]
pub struct Services {
    /// Shared language-server clients used by `lsp` and post-edit diagnostics.
    pub lsp: Arc<lsp::LspService>,
    pub bg: Arc<Mutex<bg::BgRegistry>>,
    /// OS sandbox for `bash` and `bg`. `None` means unsandboxed.
    pub sandbox: Option<Arc<crate::sandbox::Sandbox>>,
    /// How images reach the model; `read` uses it for image files.
    pub vision: Arc<crate::media::VisionSettings>,
    pub reads: Arc<Mutex<ReadTracker>>,
    pub security: Arc<Mutex<SecurityState>>,
}

/// Config-derived switches that shape how tools behave for a turn.
#[derive(Clone, Default)]
pub struct ToolPolicy {
    pub trust: bool,
    /// Literal session-relative paths for a harness-owned review. Explicit reviews have no filter.
    pub review_paths: Option<Vec<String>>,
    pub verify: VerifyConfig,
    /// The active model profile's edit format. `read` annotates and `patch`
    /// accepts anchors only in [`crate::config::EditMode::Hash`].
    pub edit_mode: crate::config::EditMode,
    /// Format edited content with the project's formatter (`[format] on_edit`).
    pub format_on_edit: bool,
    /// The `yolo` permission mode is active: `bash` and `bg` skip the
    /// destructive git guard.
    pub unrestricted: bool,
}

/// Everything a tool may touch. Cloning is cheap; fields are shared.
#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub path_jail: bool,
    pub paths: Paths,
    pub session: SessionHandle,
    pub artifacts: Arc<ArtifactStore>,
    pub cancel: CancellationToken,
    /// Result caps for this turn. Tools that size their own output fit it
    /// within [`crate::context::ResultCaps::tool_budget`].
    pub caps: crate::context::ResultCaps,
    /// Packs active in this context; used to keep the skill index focused.
    pub packs: Vec<String>,
    pub services: Services,
    pub policy: ToolPolicy,
}

impl ToolContext {
    /// A test fixture context rooted at `cwd` that shares `session`.
    ///
    /// Defaults match the common test literals: the path jail is on, no packs
    /// or caps, and services and policy are fresh. Callers override the
    /// fields their fixture customizes.
    pub fn for_dir(cwd: PathBuf, session: SessionHandle) -> Self {
        let paths = Paths {
            config_dir: cwd.join(".tot-config"),
            data_dir: cwd.join(".tot-data"),
            cwd: cwd.clone(),
            project_id: "test".into(),
            sessions_dir_override: None,
            home_dir: None,
        };
        Self {
            cwd,
            path_jail: true,
            paths,
            session,
            artifacts: Arc::new(ArtifactStore::ephemeral()),
            cancel: CancellationToken::new(),
            caps: Default::default(),
            packs: Vec::new(),
            services: Services::default(),
            policy: ToolPolicy::default(),
        }
    }

    /// Resolve a path against the working directory and enforce the jail.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, ToolResult> {
        if path.trim().is_empty() {
            return Err(ToolResult::err(
                "invalid_args",
                "path is empty; pass the file path, for example {\"path\":\"src/main.rs\"}",
            ));
        }
        let normalized = resolve_path(&self.cwd, std::path::Path::new(path));
        if self.path_jail && !resolved_inside_workspace(&self.cwd, &normalized) {
            let next = match self.workspace_match(&normalized) {
                Some(found) => format!(
                    "The working directory has {found}; if that is the file you mean, retry with path {found:?}."
                ),
                None => format!(
                    "Use a path under {} or restart without --path-jail.",
                    self.cwd.display()
                ),
            };
            return Err(ToolResult::err(
                "path_jail",
                format!(
                    "{} is outside the working directory; --path-jail is active. {next}",
                    normalized.display(),
                ),
            ));
        }
        Ok(normalized)
    }

    /// The one workspace file a wrong path most likely meant: a file whose
    /// path from the working directory is the tail of `path`, such as
    /// `app/server.py` for `/app/server.py`. `None` when no tail or more than
    /// one names a file, or when the file is a link out of the workspace.
    pub(crate) fn workspace_match(&self, path: &std::path::Path) -> Option<String> {
        let cwd = self.cwd.canonicalize().ok()?;
        let names: Vec<_> = path
            .components()
            .filter_map(|part| match part {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        let mut found = (0..names.len())
            .map(|skip| self.cwd.join(names[skip..].iter().collect::<PathBuf>()))
            .filter(|candidate| {
                candidate
                    .canonicalize()
                    .is_ok_and(|real| real.is_file() && crate::platform::fs::contains(&cwd, &real))
            });
        let only = found.next()?;
        found
            .next()
            .is_none()
            .then(|| display_path(&self.cwd, &only))
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Lexically normalize `.` and `..` without touching the filesystem.
/// Lock the security state, or report the prescriptive error.
pub(crate) fn lock_security(
    ctx: &ToolContext,
) -> Result<std::sync::MutexGuard<'_, crate::security::SecurityState>, ToolResult> {
    ctx.services
        .security
        .lock()
        .map_err(|_| ToolResult::err("SECURITY_IO", "security state is poisoned; restart tot"))
}

/// Why the policy gate in the security state refuses `command`, if it does.
pub(crate) fn security_gate(
    ctx: &ToolContext,
    command: &str,
) -> Result<Result<(), String>, ToolResult> {
    let security = ctx.services.security.lock().map_err(|_| {
        ToolResult::err(
            "internal",
            "security state lock is poisoned; restart the session",
        )
    })?;
    Ok(security.gate(command))
}

/// Lock the session, or return the prescriptive error when the lock was
/// poisoned by a panicking holder.
pub(crate) fn lock_session(
    ctx: &ToolContext,
) -> Result<std::sync::MutexGuard<'_, crate::session::Session>, ToolResult> {
    ctx.session.lock().map_err(|_| {
        ToolResult::err(
            "session_lock",
            "session lock is poisoned; restart the harness",
        )
    })
}

/// Run an editing tool's body and attach the LSP diagnostics its before-edit
/// snapshot asked for.
pub(crate) async fn run_edit(
    ctx: &ToolContext,
    args: &Value,
    raw: Option<String>,
    run: fn(&ToolContext, &Value) -> Result<ToolResult, ToolResult>,
) -> ToolResult {
    let resolved = raw.as_deref().and_then(|raw| ctx.resolve(raw).ok());
    let snapshot = match &resolved {
        Some(path) => ctx.services.lsp.snapshot_before_edit(ctx, path).await,
        None => crate::tools::lsp::EditSnapshot::default(),
    };
    let result = match run(ctx, args) {
        Ok(result) => result,
        Err(err) => return err,
    };
    match resolved {
        Some(path) => result.with_diagnostics(ctx, &path, snapshot).await,
        None => result,
    }
}

/// The next walked entry that is a file, skipping walk errors and
/// directories.
pub(crate) fn file_entry(
    entry: std::result::Result<ignore::DirEntry, ignore::Error>,
) -> Option<ignore::DirEntry> {
    let entry = entry.ok()?;
    entry.file_type().filter(|kind| kind.is_file())?;
    Some(entry)
}

/// The parenthetical notes an edit reports: how the anchor was located and
/// which formatter touched the file.
pub(crate) fn edit_notes(located: Option<&str>, formatted_by: Option<&str>) -> String {
    located.map(|how| format!("; {how}")).unwrap_or_default()
        + &formatted_by
            .map(|by| format!("; formatted by {by}"))
            .unwrap_or_default()
}

/// Resolve paths the same way regardless of the active permission or provenance gate.
/// `join` replaces the base for absolute paths and retains the workspace drive
/// for rooted Windows paths without a drive prefix.
pub(crate) fn resolve_path(cwd: &std::path::Path, path: &std::path::Path) -> PathBuf {
    normalize(&cwd.join(path))
}

/// Containment for a resolved path, using the same nearest existing parent
/// for a write to a missing file/directory as for a read. Symlinks in that
/// parent must not make the jail or provenance classifier disagree.
pub(crate) fn resolved_inside_workspace(cwd: &std::path::Path, path: &std::path::Path) -> bool {
    let mut parent = path;
    let mut suffix = Vec::new();
    let real = loop {
        if let Ok(mut real) = parent.canonicalize() {
            for part in suffix.iter().rev() {
                real.push(part);
            }
            break real;
        }
        let Some(name) = parent.file_name() else {
            break path.to_path_buf();
        };
        suffix.push(name);
        let Some(next) = parent.parent() else {
            break path.to_path_buf();
        };
        parent = next;
    };
    crate::platform::fs::contains(cwd, &real)
}

pub fn normalize(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// The session header the tool test fixtures share.
#[cfg(test)]
pub(crate) fn test_header(cwd: &std::path::Path) -> crate::session::SessionData {
    crate::session::SessionData {
        cwd: cwd.display().to_string(),
        endpoint: "test".into(),
        model: "test".into(),
        profile: "test".into(),
        app: "test".into(),
        redact: true,
        context: None,
        permissions: None,
    }
}

/// A test fixture context rooted at `cwd` with an in-memory session and a
/// `Paths` layout under `.config`/`.data`. Callers adjust the policy fields
/// their fixture customizes.
#[cfg(test)]
pub(crate) fn test_session_context(cwd: PathBuf) -> ToolContext {
    use std::sync::{Arc, Mutex};

    use crate::session::Session;

    let paths = Paths {
        config_dir: cwd.join(".config"),
        data_dir: cwd.join(".data"),
        cwd: cwd.clone(),
        project_id: "test".into(),
        sessions_dir_override: None,
        home_dir: None,
    };
    let session = Session::create(&paths, test_header(&cwd), true).expect("session");
    let mut ctx = ToolContext::for_dir(cwd, Arc::new(Mutex::new(session)));
    ctx.paths = paths;
    ctx
}

/// A test fixture context with a loaded security engagement, used by the
/// security-facing tool tests.
#[cfg(test)]
pub(crate) fn security_test_context(dir: &std::path::Path) -> ToolContext {
    use std::sync::{Arc, Mutex};

    use crate::security::SecurityState;
    use crate::session::Session;

    let mut paths = Paths::discover(dir).unwrap();
    paths.data_dir = dir.join("data");
    paths.config_dir = dir.join("config");
    paths.ensure_dirs().unwrap();
    let session = Session::create(&paths, test_header(&paths.cwd), true).unwrap();
    let artifacts = session.artifacts.clone();
    let security = SecurityState::load(&paths, Some("eng".into())).unwrap();
    let mut ctx = ToolContext::for_dir(paths.cwd.clone(), Arc::new(Mutex::new(session)));
    ctx.path_jail = false;
    ctx.artifacts = artifacts;
    ctx.paths = paths;
    ctx.services.security = Arc::new(Mutex::new(security));
    ctx
}

/// Feed one scanner report for `example.com` into the engagement's surface
/// inventory.
#[cfg(test)]
pub(crate) fn ingest_scan(ctx: &ToolContext, command: &str, report: &str) {
    use crate::security::scope::Scope;

    let mut state = ctx.services.security.lock().unwrap();
    let engagement = state.ensure_engagement(&ctx.paths).unwrap();
    let mut scope = Scope::default();
    scope.add("example.com").unwrap();
    engagement.surface.ingest(command, report, &scope, "e1");
}

/// An inclusive 1-based line span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

/// What one path's last read actually delivered. `write` replaces whole files,
/// so it needs to know every line was seen, not merely that the file was read.
#[derive(Debug, Clone, Default)]
pub struct ReadCoverage {
    pub stamp: Option<FileStamp>,
    pub total_lines: usize,
    pub seen: Vec<LineRange>,
    /// A read result was shortened by the harness result cap, so some lines
    /// never reached the model even though the read covered them.
    pub result_truncated: bool,
}

impl ReadCoverage {
    /// True when `1..=total_lines` is entirely inside `seen`. A zero-line file
    /// is trivially covered.
    fn covers_all(&self) -> bool {
        if self.total_lines == 0 {
            return true;
        }
        let mut next = 1;
        for range in &self.seen {
            if range.start > next {
                return false;
            }
            next = next.max(range.end.saturating_add(1));
            if next > self.total_lines {
                return true;
            }
        }
        false
    }
}

/// Stat stamps and line coverage captured by `read`, checked by the
/// `edit`/`write` guards.
#[derive(Debug, Default, Clone)]
pub struct ReadTracker {
    entries: HashMap<PathBuf, ReadCoverage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub mtime: SystemTime,
    pub len: u64,
}

impl FileStamp {
    /// Stat a path, returning `None` when it does not exist.
    pub fn stamp_for(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            mtime: meta.modified().ok()?,
            len: meta.len(),
        })
    }
}

impl ReadTracker {
    /// A fresh entry for `stamp`; coverage from an older snapshot is dropped.
    fn entry(
        &mut self,
        path: &std::path::Path,
        stamp: FileStamp,
        total_lines: usize,
    ) -> &mut ReadCoverage {
        let entry = self.entries.entry(path.to_path_buf()).or_default();
        if entry.stamp != Some(stamp) {
            entry.seen.clear();
            entry.result_truncated = false;
        }
        entry.stamp = Some(stamp);
        entry.total_lines = total_lines;
        entry
    }

    /// Record that `start..=end` (1-based inclusive) was delivered to the model.
    pub fn record_range(
        &mut self,
        path: &std::path::Path,
        stamp: FileStamp,
        total_lines: usize,
        start: usize,
        end: usize,
    ) {
        let entry = self.entry(path, stamp, total_lines);
        // Only a read that redelivers the whole file clears an earlier
        // truncation; the result cap may set it again after this call.
        if start == 1 && end >= total_lines {
            entry.result_truncated = false;
        }
        if start == 0 || end < start || start > total_lines {
            return;
        }
        let range = LineRange {
            start,
            end: end.min(total_lines),
        };
        push_range(&mut entry.seen, range);
    }

    /// Record a read that returned no lines: an empty file, or `start` past
    /// EOF. Prior coverage for the same snapshot is retained.
    pub fn record_empty(&mut self, path: &std::path::Path, stamp: FileStamp, total_lines: usize) {
        let entry = self.entry(path, stamp, total_lines);
        // An empty file is fully known. A past-EOF read delivers nothing, so
        // it cannot clear an earlier truncation.
        if total_lines == 0 {
            entry.result_truncated = false;
        }
    }

    /// Record that the harness result cap shortened a read of `path`, so its
    /// content never fully reached the model.
    pub fn mark_result_truncated(&mut self, path: &std::path::Path) {
        if let Some(entry) = self.entries.get_mut(path) {
            entry.result_truncated = true;
        }
    }

    /// Record a full read, or content the harness itself just wrote.
    pub fn record_full(&mut self, path: &std::path::Path, stamp: FileStamp, total_lines: usize) {
        let entry = self.entry(path, stamp, total_lines);
        entry.result_truncated = false;
        entry.seen.clear();
        if total_lines > 0 {
            entry.seen.push(LineRange {
                start: 1,
                end: total_lines,
            });
        }
    }

    pub fn stamp_for(path: &std::path::Path) -> Option<FileStamp> {
        let meta = std::fs::metadata(path).ok()?;
        Some(FileStamp {
            mtime: meta.modified().ok()?,
            len: meta.len(),
        })
    }

    /// The last read's coverage for `path`, if any.
    pub fn coverage(&self, path: &std::path::Path) -> Option<&ReadCoverage> {
        self.entries.get(path)
    }

    /// The stamp exists and still matches the file on disk.
    pub fn is_current(&self, path: &std::path::Path) -> bool {
        let known = self.entries.get(path).and_then(|entry| entry.stamp);
        match (known, Self::stamp_for(path)) {
            (Some(known), Some(actual)) => known == actual,
            _ => false,
        }
    }

    /// `write` may replace the file: the snapshot is current and every line
    /// was both seen and delivered whole.
    pub fn is_fully_read(&self, path: &std::path::Path) -> bool {
        let Some(entry) = self.entries.get(path) else {
            return false;
        };
        !entry.result_truncated
            && entry.covers_all()
            && match (entry.stamp, Self::stamp_for(path)) {
                (Some(known), Some(actual)) => known == actual,
                _ => false,
            }
    }

    /// Line spans inside `1..=total_lines` that no read delivered, merged.
    pub fn unseen_ranges(&self, path: &std::path::Path) -> Vec<LineRange> {
        let Some(entry) = self.entries.get(path) else {
            return Vec::new();
        };
        let mut unseen = Vec::new();
        let mut next = 1;
        for range in &entry.seen {
            if range.start > next {
                unseen.push(LineRange {
                    start: next,
                    end: range.start - 1,
                });
            }
            next = next.max(range.end.saturating_add(1));
        }
        if next <= entry.total_lines {
            unseen.push(LineRange {
                start: next,
                end: entry.total_lines,
            });
        }
        unseen
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Insert `range` into sorted, non-overlapping `seen`, merging overlaps and
/// adjacency.
fn push_range(seen: &mut Vec<LineRange>, range: LineRange) {
    seen.push(range);
    seen.sort_by_key(|range| range.start);
    let mut merged: Vec<LineRange> = Vec::with_capacity(seen.len());
    for range in seen.drain(..) {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end.saturating_add(1)
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    *seen = merged;
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON Schema for the arguments object.
    fn schema(&self) -> Value;
    fn pack(&self) -> ToolPack;
    /// Read-only tools never need the read-before-edit stamp.
    fn read_only(&self) -> bool {
        false
    }
    /// Character limit before this tool's result is archived instead of kept
    /// inline. `None` uses the harness default; instructions the model asked
    /// for (skills) must arrive whole.
    fn result_cap(&self) -> Option<usize> {
        None
    }
    /// Whether an oversized result keeps its end as well as its start in the
    /// inline preview. True for command output, where the error or summary
    /// comes last.
    fn preview_tail(&self) -> bool {
        false
    }
    /// An opt-in tool joins a profile only by name, never through its pack
    /// (`fetch` reaches the network and is off unless enabled).
    fn opt_in(&self) -> bool {
        false
    }
    /// Whether runs of this tool append an engagement evidence entry.
    fn evidence_enabled(&self) -> bool {
        false
    }
    /// The command or invocation recorded with the evidence entry.
    fn evidence_command(&self, args: &Value) -> Option<String> {
        args.get("command")
            .and_then(Value::as_str)
            .map(str::to_string)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    lsp: Arc<lsp::LspService>,
    repo: Arc<repo_map::RepoIndex>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The shared language-server service also used by post-edit diagnostics.
    pub fn lsp(&self) -> Arc<lsp::LspService> {
        self.lsp.clone()
    }

    /// The cached repository index used by `repo_map` and the prompt brief.
    pub fn repo(&self) -> Arc<repo_map::RepoIndex> {
        self.repo.clone()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == tool.name()) {
            *slot = tool;
        } else {
            self.tools.push(tool);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name).cloned()
    }

    pub fn all(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    /// All built-in tools in canonical order.
    pub fn builtin() -> Self {
        let mut registry = Self::new();
        let lsp = registry.lsp.clone();
        let repo = registry.repo.clone();
        for tool in [
            Arc::new(read::ReadTool) as Arc<dyn Tool>,
            Arc::new(write::WriteTool),
            Arc::new(edit::EditTool),
            Arc::new(patch::PatchTool),
            Arc::new(undo::UndoTool),
            Arc::new(bash::BashTool),
            Arc::new(grep::GrepTool),
            Arc::new(glob::GlobTool),
            Arc::new(todo::TodoTool),
            Arc::new(skill::SkillTool),
            Arc::new(verify::VerifyTool),
            Arc::new(recall::RecallTool),
            Arc::new(thread::ThreadTool),
            Arc::new(bg::BgTool),
            Arc::new(repo_map::RepoMapTool::new(repo)),
            Arc::new(lsp::LspTool::with_service(lsp)),
            Arc::new(review::ReviewTool),
            Arc::new(git::GitTool::default()),
            Arc::new(pr::PrTool::default()),
            Arc::new(surface::SurfaceTool),
            Arc::new(evidence::EvidenceTool),
            Arc::new(detect::DetectTool),
            Arc::new(attack_path::AttackPathTool),
            Arc::new(finding::FindingTool),
            Arc::new(iocs::IocsTool),
            Arc::new(fetch::FetchTool::default()),
        ] {
            registry.register(tool);
        }
        registry
    }

    /// Apply `[git]` approval settings to the `git` and `pr` tools.
    pub fn configure_fetch(&mut self, config: &crate::config::FetchConfig) {
        self.register(Arc::new(fetch::FetchTool::new(config.clone())));
    }

    pub fn configure_git(&mut self, config: &crate::config::GitConfig) {
        self.register(Arc::new(git::GitTool::new(config.clone())));
        self.register(Arc::new(pr::PrTool::new(config.clone())));
    }

    /// Resolve packs plus explicit tool names for the default text edit mode.
    pub fn select(
        &self,
        profile: &ProfileConfig,
        external: &[Arc<dyn Tool>],
    ) -> Result<Vec<Arc<dyn Tool>>, String> {
        self.select_for(profile, EditMode::Text, external)
    }

    /// Resolve packs plus explicit tool names. Unknown names are errors that
    /// name the available tools. `edit_mode` decides whether `patch` (the
    /// hash-anchored editor) joins through its pack; naming it always does.
    pub fn select_for(
        &self,
        profile: &ProfileConfig,
        edit_mode: EditMode,
        external: &[Arc<dyn Tool>],
    ) -> Result<Vec<Arc<dyn Tool>>, String> {
        let mut packs = Vec::new();
        for pack in &profile.packs {
            let pack = match pack.as_str() {
                "core" => ToolPack::Core,
                "coding" => ToolPack::Coding,
                "security" => ToolPack::Security,
                other => {
                    return Err(format!(
                        "unknown pack {other:?}; packs are core, coding, security"
                    ));
                }
            };
            packs.push(pack);
        }
        let mut selected: Vec<Arc<dyn Tool>> = Vec::new();
        for pack in packs {
            for tool in &self.tools {
                if tool.pack() == pack
                    && !tool.opt_in()
                    && (tool.name() != "patch" || edit_mode == EditMode::Hash)
                    && !selected.iter().any(|t| t.name() == tool.name())
                {
                    selected.push(tool.clone());
                }
            }
        }
        for name in &profile.tools {
            let found = self
                .get(name)
                .or_else(|| external.iter().find(|tool| tool.name() == name).cloned());
            match found {
                Some(tool) => {
                    if !selected.iter().any(|t| t.name() == tool.name()) {
                        selected.push(tool);
                    }
                }
                None => {
                    let mut available = self.names();
                    available.extend(external.iter().map(|tool| tool.name()));
                    return Err(format!(
                        "unknown tool {name:?}; available tools: {}",
                        available.join(", ")
                    ));
                }
            }
        }
        Ok(selected)
    }

    pub fn specs(tools: &[Arc<dyn Tool>]) -> Vec<ToolSpec> {
        Self::specs_with(tools, false)
    }

    /// Tool specs for one model profile. `short` strips most property
    /// descriptions and truncates each tool description, which keeps prompt cost low for
    /// weak models and small windows.
    pub fn specs_with(tools: &[Arc<dyn Tool>], short: bool) -> Vec<ToolSpec> {
        tools
            .iter()
            .map(|tool| ToolSpec {
                name: tool.name().to_string(),
                description: if short {
                    short_description(tool.description())
                } else {
                    tool.description().to_string()
                },
                parameters: if short {
                    compact_schema(tool.schema())
                } else {
                    tool.schema()
                },
            })
            .collect()
    }
}

/// Serialized `tools` array size in characters, in the full and the short
/// form.
pub fn schema_sizes(tools: &[Arc<dyn Tool>]) -> (usize, usize) {
    let size = |short| {
        let specs = ToolRegistry::specs_with(tools, short);
        if specs.is_empty() {
            0
        } else {
            crate::provider::tools_json(&specs).chars().count()
        }
    };
    (size(false), size(true))
}

/// The outcome of `short_tool_schemas = "auto"`.
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaChoice {
    pub short: bool,
    /// Static prompt share of the usable prompt with the full schemas.
    pub full_share: f64,
    pub full_chars: usize,
    pub short_chars: usize,
}

impl SchemaChoice {
    pub fn line(&self) -> String {
        if self.short {
            format!(
                "tool schemas: short (auto; the static prompt would take {:.0}% of the usable prompt with full schemas; saves {} chars)",
                self.full_share * 100.0,
                self.full_chars.saturating_sub(self.short_chars)
            )
        } else {
            format!(
                "tool schemas: full (auto; the static prompt takes {:.0}% of the usable prompt)",
                self.full_share * 100.0
            )
        }
    }
}

/// Decide `short_tool_schemas = "auto"` once for a session and model: the
/// short form when the system prompt plus the full schemas would exceed
/// [`crate::config::AUTO_SHORT_SCHEMA_SHARE`] of the usable prompt. Rewrites
/// `specs` in place when it picks the short form; an empty `specs` (no native
/// tool calls) is left alone.
pub fn choose_schemas(
    tools: &[Arc<dyn Tool>],
    specs: &mut Vec<crate::provider::ToolSpec>,
    system_prompt: &str,
    budget: &crate::context::TokenBudget,
) -> Option<SchemaChoice> {
    if specs.is_empty() {
        return None;
    }
    let (full_chars, short_chars) = schema_sizes(tools);
    let full_json = crate::provider::tools_json(specs);
    let cost = crate::context::ToolSpecCost::from_json(&full_json, budget);
    let total = budget
        .estimate_text(system_prompt)
        .saturating_add(cost.tokens);
    let full_share = f64::from(total) / f64::from(budget.usable_prompt().max(1));
    let short = full_share > crate::config::AUTO_SHORT_SCHEMA_SHARE;
    if short {
        *specs = ToolRegistry::specs_with(tools, true);
    }
    Some(SchemaChoice {
        short,
        full_share,
        full_chars,
        short_chars,
    })
}

/// First sentence of a tool description, capped for schemas sent to weak models.
fn short_description(description: &str) -> String {
    let first = description.split(". ").next().unwrap_or(description).trim();
    let mut text: String = first.chars().take(90).collect();
    if first.chars().count() > 90 {
        text.push('…');
        return text;
    }
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

/// Marks a property description that shows a value's format.
const FORMAT_EXAMPLE: &str = "e.g.";

/// Marks a property description that says what a path is relative to.
const PATH_BASE: &str = "relative to the working directory";

/// Drop annotation descriptions at every depth, except those the type cannot
/// replace: an example value (`b.rs:10-40` cannot be guessed from "array of
/// strings"), and what a path is relative to (without it a small model asks
/// for `/app/server.py` when it means `app/server.py`).
/// Types, enums, required keys, and bounds remain, so the model still sees a
/// valid JSON schema. A property whose own name is `description` is a schema
/// object, not an annotation, and is kept.
fn compact_schema(schema: Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(key, value)| {
                    key != "description"
                        || match value.as_str() {
                            Some(text) => text.contains(FORMAT_EXAMPLE) || text.contains(PATH_BASE),
                            None => true,
                        }
                })
                .map(|(key, value)| (key, compact_schema(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(compact_schema).collect()),
        other => other,
    }
}

/// JSON Schema helper for a flat object.
pub fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// Read a required string argument.
pub fn required_str(args: &Value, key: &str) -> Result<String, ToolResult> {
    match args.get(key).and_then(|v| v.as_str()) {
        Some(value) if !value.is_empty() => Ok(value.to_string()),
        Some(_) => Err(ToolResult::err(
            "invalid_args",
            format!("\"{key}\" is empty; pass a non-empty string"),
        )),
        None => Err(ToolResult::err(
            "invalid_args",
            format!("missing required argument \"{key}\""),
        )),
    }
}

pub fn optional_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

pub fn optional_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

pub fn optional_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

/// True when a glob names a hidden path segment (`.github/**`, `**/.env*`),
/// so a walker that skips dotfiles by default should include them. `.` and
/// `..` are navigation, not hidden names.
pub fn glob_names_hidden(pattern: &str) -> bool {
    pattern
        .split('/')
        .any(|segment| segment.starts_with('.') && segment != "." && segment != "..")
}

/// Configure a gitignore-aware walker. Hidden entries are skipped unless
/// `include_hidden`; `.git` internals are always skipped.
pub fn configure_walker(walker: &mut ignore::WalkBuilder, include_hidden: bool) {
    walker
        .hidden(!include_hidden)
        .parents(true)
        .git_ignore(true)
        .git_global(true)
        .ignore(true)
        .follow_links(false);
    if include_hidden {
        walker.filter_entry(|entry| entry.file_name() != ".git");
    }
}

/// Format a path relative to the working directory for display. Model-facing
/// output uses `/` on every platform; filesystem calls keep native paths.
pub fn display_path(cwd: &std::path::Path, path: &std::path::Path) -> String {
    let display = path.strip_prefix(cwd).unwrap_or(path).to_string_lossy();
    #[cfg(windows)]
    {
        display.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        display.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ranges_merge_and_leave_gaps() {
        let mut seen = Vec::new();
        push_range(&mut seen, LineRange { start: 1, end: 150 });
        push_range(
            &mut seen,
            LineRange {
                start: 300,
                end: 400,
            },
        );
        push_range(
            &mut seen,
            LineRange {
                start: 151,
                end: 250,
            },
        );
        push_range(
            &mut seen,
            LineRange {
                start: 251,
                end: 299,
            },
        );
        assert_eq!(seen, vec![LineRange { start: 1, end: 400 }]);
    }

    #[test]
    fn coverage_reports_unseen_ranges_and_truncation() {
        let mut tracker = ReadTracker::default();
        let stamp = FileStamp {
            mtime: std::time::SystemTime::UNIX_EPOCH,
            len: 0,
        };
        let path = std::path::Path::new("/totality/coverage-test");
        tracker.record_range(path, stamp, 400, 1, 150);
        tracker.record_range(path, stamp, 400, 300, 400);
        assert_eq!(
            tracker.unseen_ranges(path),
            vec![LineRange {
                start: 151,
                end: 299
            }]
        );
        assert_eq!(
            tracker.coverage(path).unwrap().seen,
            vec![
                LineRange { start: 1, end: 150 },
                LineRange {
                    start: 300,
                    end: 400
                }
            ]
        );
        assert!(!tracker.is_fully_read(path), "the file does not exist");

        tracker.mark_result_truncated(path);
        assert!(tracker.coverage(path).unwrap().result_truncated);
        tracker.record_range(path, stamp, 400, 151, 299);
        assert!(tracker.unseen_ranges(path).is_empty());
        assert!(
            tracker.coverage(path).unwrap().result_truncated,
            "a partial read cannot clear an earlier truncation"
        );
        tracker.record_range(path, stamp, 400, 1, 400);
        assert!(!tracker.coverage(path).unwrap().result_truncated);
    }

    #[test]
    fn hidden_segments_are_detected_in_globs() {
        assert!(glob_names_hidden(".github/**/*.yml"));
        assert!(glob_names_hidden("**/.env*"));
        assert!(!glob_names_hidden("./src/**/*.rs"));
        assert!(!glob_names_hidden("../**/*.rs"));
        assert!(!glob_names_hidden("**/*.rs"));
    }

    #[test]
    fn normalize_collapses_dot_and_parent() {
        assert_eq!(
            normalize(std::path::Path::new("/a/b/../c/./d")),
            std::path::PathBuf::from("/a/c/d")
        );
    }

    #[test]
    fn path_jail_blocks_parent_escape() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::tools::write::test_context(dir.path());
        ctx.path_jail = true;
        let error = ctx.resolve("../outside.txt").unwrap_err();
        assert!(error.content.contains("path_jail"), "{}", error.content);
    }

    #[cfg(windows)]
    #[test]
    fn path_jail_is_case_insensitive_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let mut ctx = crate::tools::write::test_context(dir.path());
        ctx.path_jail = true;
        let upper = dir.path().to_string_lossy().to_uppercase();
        let path = format!(r"{upper}\a.txt");
        assert!(
            ctx.resolve(&path).is_ok(),
            "a case variant inside the jail is allowed"
        );
        let outside = dir.path().parent().unwrap().join("outside.txt");
        let error = ctx.resolve(&outside.to_string_lossy()).unwrap_err();
        assert!(error.content.contains("path_jail"), "{}", error.content);
    }

    #[cfg(windows)]
    #[test]
    fn path_jail_blocks_junction_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        let link = dir.path().join("link");
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            && link.exists();
        if !made {
            eprintln!("SKIP: this host cannot create a junction");
            return;
        }
        let mut ctx = crate::tools::write::test_context(dir.path());
        ctx.path_jail = true;
        let error = ctx.resolve("link/secret.txt").unwrap_err();
        assert!(error.content.contains("path_jail"), "{}", error.content);
        ctx.path_jail = false;
        assert!(ctx.resolve("link/secret.txt").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn path_jail_blocks_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let mut ctx = crate::tools::write::test_context(dir.path());
        ctx.path_jail = true;
        let error = ctx.resolve("link/secret.txt").unwrap_err();
        assert!(error.content.contains("path_jail"), "{}", error.content);
        ctx.path_jail = false;
        assert!(ctx.resolve("link/secret.txt").is_ok());
    }

    #[test]
    fn repo_map_is_a_read_only_coding_tool() {
        let registry = ToolRegistry::builtin();
        let tool = registry.get("repo_map").expect("repo_map is registered");
        assert_eq!(tool.pack(), ToolPack::Coding);
        assert!(tool.read_only());
    }

    #[test]
    fn short_specs_trim_description_text_and_schema_noise() {
        let registry = ToolRegistry::builtin();
        let tools = vec![registry.get("edit").expect("edit tool")];
        let full = ToolRegistry::specs(&tools);
        let short = ToolRegistry::specs_with(&tools, true);
        assert_eq!(full[0].name, short[0].name);
        assert!(short[0].description.chars().count() <= 92);
        assert!(
            full[0].parameters["properties"]["path"]["description"]
                .as_str()
                .is_some()
        );
        assert!(
            short[0].parameters["properties"]["old"]
                .get("description")
                .is_none(),
            "{}",
            short[0].parameters
        );
        assert_eq!(
            short[0].parameters["required"],
            full[0].parameters["required"]
        );
    }

    #[test]
    fn short_specs_keep_a_required_argument_named_description() {
        let compacted = compact_schema(json!({
            "type": "object",
            "properties": {
                "description": {"type": "string", "description": "the note to store"},
                "path": {"type": "string", "description": "file, e.g. b.rs:10-40"}
            },
            "required": ["description"]
        }));
        assert_eq!(compacted["properties"]["description"]["type"], "string");
        assert!(
            compacted["properties"]["description"]
                .get("description")
                .is_none()
        );
        assert_eq!(
            compacted["properties"]["path"]["description"],
            "file, e.g. b.rs:10-40"
        );
    }

    #[test]
    fn short_specs_say_what_a_path_is_relative_to() {
        let registry = ToolRegistry::builtin();
        for name in ["read", "write", "edit"] {
            let tools = vec![registry.get(name).expect("file tool")];
            let short = ToolRegistry::specs_with(&tools, true);
            let path = &short[0].parameters["properties"]["path"];
            assert!(
                path["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("relative to the working directory")),
                "{name}: {path}"
            );
        }
    }

    #[test]
    fn a_refused_path_names_the_workspace_file_it_ends_with() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("app")).unwrap();
        std::fs::write(dir.path().join("app/server.py"), "x").unwrap();
        let ctx = crate::tools::write::test_context(dir.path());

        let error = ctx.resolve("/app/server.py").unwrap_err().content;
        assert!(error.contains("[path_jail]"), "{error}");
        assert!(error.contains("\"app/server.py\""), "{error}");

        // Nothing in the workspace matches: the general advice stays.
        let error = ctx.resolve("/etc/no-such-file").unwrap_err().content;
        assert!(error.contains("Use a path under"), "{error}");

        // A directory is not the file the model asked for.
        let error = ctx.resolve("/srv/app").unwrap_err().content;
        assert!(error.contains("Use a path under"), "{error}");

        // Two files fit, so neither is named.
        std::fs::write(dir.path().join("server.py"), "y").unwrap();
        let error = ctx.resolve("/app/server.py").unwrap_err().content;
        assert!(error.contains("Use a path under"), "{error}");
    }

    #[test]
    fn a_missing_path_names_the_workspace_file_it_ends_with() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("app")).unwrap();
        std::fs::write(dir.path().join("app/server.py"), "x").unwrap();
        let mut ctx = crate::tools::write::test_context(dir.path());
        ctx.path_jail = false;
        let registry = ToolRegistry::builtin();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (name, args) in [
            ("read", json!({"path": "/app/server.py"})),
            (
                "edit",
                json!({"path": "/app/server.py", "old": "x", "new": "y"}),
            ),
        ] {
            let tool = registry.get(name).expect("file tool");
            let result = runtime.block_on(tool.call(&ctx, args));
            assert!(result.is_error, "{name}");
            assert!(
                result.content.contains("\"app/server.py\""),
                "{name}: {}",
                result.content
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_hint_never_names_a_link_out_of_the_workspace() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("secret.txt"),
        )
        .unwrap();
        let ctx = crate::tools::write::test_context(dir.path());
        assert_eq!(
            ctx.workspace_match(std::path::Path::new("/data/secret.txt")),
            None
        );
    }

    #[test]
    fn short_specs_keep_descriptions_that_show_a_format() {
        let registry = ToolRegistry::builtin();
        let tools = vec![registry.get("read").expect("read tool")];
        let short = ToolRegistry::specs_with(&tools, true);
        let properties = &short[0].parameters["properties"];
        assert!(
            properties["paths"]["description"]
                .as_str()
                .is_some_and(|text| text.contains("b.rs:10-40")),
            "{properties}"
        );
        assert!(properties["start"].get("description").is_none());
        assert!(
            short[0].description.ends_with('…'),
            "{}",
            short[0].description
        );
    }

    #[test]
    fn security_tools_are_registered() {
        let registry = ToolRegistry::builtin();
        assert_eq!(
            registry.names().len(),
            26,
            "update docs when the built-in surface changes: {:?}",
            registry.names()
        );
        for name in [
            "surface",
            "evidence",
            "detect",
            "attack_path",
            "finding",
            "iocs",
        ] {
            let tool = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name} is registered"));
            assert_eq!(tool.pack(), ToolPack::Security, "{name}");
        }
        assert!(registry.get("surface").unwrap().read_only());
        assert!(registry.get("evidence").unwrap().read_only());
        assert!(registry.get("attack_path").unwrap().read_only());
        assert!(!registry.get("detect").unwrap().read_only());
    }

    #[test]
    fn text_mode_selects_one_edit_tool_and_hash_mode_selects_patch() {
        let registry = ToolRegistry::builtin();
        let mut profile = ProfileConfig {
            packs: vec!["core".into(), "coding".into()],
            ..ProfileConfig::default()
        };
        let text = registry
            .select_for(&profile, EditMode::Text, &[])
            .expect("text selection");
        let names: Vec<&str> = text.iter().map(|tool| tool.name()).collect();
        assert!(names.contains(&"edit"));
        assert!(!names.contains(&"patch"), "{names:?}");
        assert!(!names.contains(&"test"), "{names:?}");

        let hash = registry
            .select_for(&profile, EditMode::Hash, &[])
            .expect("hash selection");
        let names: Vec<&str> = hash.iter().map(|tool| tool.name()).collect();
        assert!(names.contains(&"patch"), "{names:?}");
        assert!(names.contains(&"edit"), "{names:?}");
        assert!(!names.contains(&"test"), "{names:?}");

        // A retired name is an unknown tool, not a silent alias.
        profile.tools = vec!["test".into()];
        let error = registry
            .select_for(&profile, EditMode::Text, &[])
            .err()
            .expect("`test` is not a tool");
        assert!(error.contains("unknown tool \"test\""), "{error}");
    }

    /// The loop guard keeps its own name-and-action table; a tool that declares
    /// itself read-only must be in it, so a new read-only tool is never counted
    /// as an unproductive success by accident.
    #[test]
    fn the_loop_guard_knows_every_read_only_tool() {
        let registry = ToolRegistry::builtin();
        for tool in registry.all() {
            if tool.read_only() {
                assert!(
                    crate::agent::limits::call_read_only(tool.name(), "{}"),
                    "{} declares itself read-only but the loop guard counts it",
                    tool.name()
                );
            }
        }
    }
}
