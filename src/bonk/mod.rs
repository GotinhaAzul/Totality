//! `/bonk` and `tot bonk`: turn the person's corrections into rules the
//! harness enforces.
//!
//! The loop has three steps, and only the middle one involves a model:
//!
//! 1. **Bonk.** When the agent does something the person does not want,
//!    `/bonk <complaint>` appends one line to the bonk log
//!    (`<data dir>/bonks.jsonl`). The harness attaches the evidence itself:
//!    the last prompt and the last few tool calls on the active branch, as
//!    the session stored them (already redacted). Nothing else happens; the
//!    current turn is not interrupted.
//! 2. **Distill.** Later, `/bonk distill` (or `tot bonk distill`) asks the
//!    model, on a fresh context with no tools, to turn the pending bonks
//!    into rules. The harness checks every rule (the regex compiles, does
//!    not match empty text, cites a real bonk) and replays it against the
//!    calls captured with its bonk, then proposes an append to the rule file
//!    for the person to apply. Any other agent can do this step instead:
//!    `tot bonk list --json` is the input, the rule file is plain TOML,
//!    `tot bonk check` validates it, and `tot bonk resolve` marks bonks done.
//! 3. **Enforce.** Before a tool call runs, [`rules::check`] matches the text
//!    the call would add (file content, an edit's replacement, a command)
//!    against every rule. A `fix` rule (the default) lets a file change land
//!    with the advice in front of its result, and the turn does not settle
//!    while the flagged text is still in the file ([`outstanding`]), so one
//!    bad line never throws away the rest of a write; a command is denied
//!    instead, since a rerun loses nothing. `block` denies any call
//!    outright; `warn` only adds the advice. Text the file already contained
//!    never trips a rule, so old code does not nag.

pub mod distill;
pub mod rules;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::Paths;
use crate::session::{EntryKind, Session};

/// Tool calls captured with a bonk.
const CONTEXT_CALLS: usize = 6;
/// Characters kept of one string inside captured arguments.
const ARG_STRING_CHARS: usize = 1_200;
/// Characters kept of a captured tool result.
const RESULT_CHARS: usize = 300;
/// Characters kept of the last prompt.
const PROMPT_CHARS: usize = 600;
/// Longest complaint accepted.
pub const COMPLAINT_CHARS: usize = 2_000;

/// The global bonk log.
pub fn log_path(paths: &Paths) -> PathBuf {
    paths.data_dir.join("bonks.jsonl")
}

/// Where a bonk is in its life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for a distill.
    #[default]
    Pending,
    /// Turned into one or more rules.
    Distilled,
    /// Looked at and not turned into a rule (with a note why).
    Dismissed,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Distilled => "distilled",
            Status::Dismissed => "dismissed",
        }
    }
}

/// One tool call as it was when the person bonked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallSnapshot {
    pub tool: String,
    /// The arguments, with long strings clipped.
    pub arguments: Value,
    #[serde(default)]
    pub error: bool,
    /// The start of the result.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
}

/// What the agent was doing when it was bonked.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BonkContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    /// Oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<CallSnapshot>,
}

/// One line of the bonk log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bonk {
    pub id: String,
    /// RFC 3339, UTC.
    pub at: String,
    pub complaint: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub context: BonkContext,
    #[serde(default)]
    pub status: Status,
    /// Rule ids made from this bonk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    /// Why it was dismissed, or who resolved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Bonk {
    /// A new pending bonk. `session` supplies the context when there is one.
    pub fn new(complaint: &str, cwd: &Path, session: Option<&Session>) -> Result<Self, String> {
        let complaint = complaint.trim();
        if complaint.is_empty() {
            return Err("say what went wrong: /bonk <complaint>".into());
        }
        if complaint.chars().count() > COMPLAINT_CHARS {
            return Err(format!(
                "a complaint is at most {COMPLAINT_CHARS} characters; say it shorter"
            ));
        }
        let now = chrono::Utc::now();
        let (session_id, model, context) = match session {
            Some(session) => (
                Some(session.id.clone()).filter(|id| !id.is_empty()),
                session
                    .header()
                    .map(|header| header.model.clone())
                    .filter(|model| !model.is_empty()),
                capture_context(session),
            ),
            None => (None, None, BonkContext::default()),
        };
        Ok(Self {
            id: new_id(&now, complaint),
            at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            complaint: complaint.to_string(),
            cwd: crate::platform::fs::display_path(cwd).display().to_string(),
            session: session_id,
            model,
            context,
            status: Status::Pending,
            rules: Vec::new(),
            note: None,
        })
    }
}

/// `b` + `YYMMDD-HHMMSS` + 4 hex digits from the complaint and the clock, so
/// two bonks in the same second still differ.
fn new_id(now: &chrono::DateTime<chrono::Utc>, complaint: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(complaint.as_bytes());
    hasher.update(now.timestamp_nanos_opt().unwrap_or_default().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    format!(
        "b{}-{:02x}{:02x}",
        now.format("%y%m%d-%H%M%S"),
        digest[0],
        digest[1]
    )
}

/// The last prompt and the last few tool calls (with the start of their
/// results) on the session's active branch.
pub fn capture_context(session: &Session) -> BonkContext {
    let entries = session.branch_entries();
    let mut last_prompt = None;
    let mut calls: Vec<CallSnapshot> = Vec::new();
    let mut results: std::collections::HashMap<&str, (&str, bool)> =
        std::collections::HashMap::new();
    for entry in &entries {
        if let EntryKind::ToolResult(data) = &entry.kind {
            results.insert(
                data.call_id.as_str(),
                (data.content.as_str(), data.is_error),
            );
        }
    }
    for entry in entries.iter().rev() {
        match &entry.kind {
            EntryKind::User(user) if last_prompt.is_none() => {
                last_prompt = Some(crate::text::clip(user.content.trim(), PROMPT_CHARS));
            }
            EntryKind::Assistant(assistant) if calls.len() < CONTEXT_CALLS => {
                for call in assistant.tool_calls.iter().flatten().rev() {
                    if calls.len() >= CONTEXT_CALLS {
                        break;
                    }
                    let (result, error) = results
                        .get(call.id.as_str())
                        .copied()
                        .unwrap_or(("", false));
                    calls.push(CallSnapshot {
                        tool: call.name.clone(),
                        arguments: clip_strings(&call.arguments, ARG_STRING_CHARS),
                        error,
                        result: crate::text::clip(result.trim(), RESULT_CHARS),
                    });
                }
            }
            _ => {}
        }
        if last_prompt.is_some() && calls.len() >= CONTEXT_CALLS {
            break;
        }
    }
    calls.reverse();
    BonkContext { last_prompt, calls }
}

/// `value` with every string longer than `max` characters clipped.
fn clip_strings(value: &Value, max: usize) -> Value {
    match value {
        Value::String(text) => Value::String(crate::text::clip(text, max)),
        Value::Array(items) => Value::Array(items.iter().map(|v| clip_strings(v, max)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, v)| (key.clone(), clip_strings(v, max)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Every bonk in the log, oldest first. A line that does not parse is
/// skipped, so one bad hand edit cannot hide the rest.
pub fn load(path: &Path) -> Vec<Bonk> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Pending bonks only.
pub fn pending(path: &Path) -> Vec<Bonk> {
    load(path)
        .into_iter()
        .filter(|bonk| bonk.status == Status::Pending)
        .collect()
}

/// Append one bonk. Returns the number now pending.
pub fn append(path: &Path, bonk: &Bonk) -> Result<usize, String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let line = serde_json::to_string(bonk).map_err(|error| error.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    writeln!(file, "{line}")
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(pending(path).len())
}

/// A change to one bonk's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub id: String,
    pub status: Status,
    pub rules: Vec<String>,
    pub note: Option<String>,
}

/// Apply `resolutions` to the log and rewrite it atomically. Returns the
/// ids that were not found.
pub fn resolve(path: &Path, resolutions: &[Resolution]) -> Result<Vec<String>, String> {
    let mut bonks = load(path);
    let mut missing = Vec::new();
    for resolution in resolutions {
        match bonks.iter_mut().find(|bonk| bonk.id == resolution.id) {
            Some(bonk) => {
                bonk.status = resolution.status;
                for rule in &resolution.rules {
                    if !bonk.rules.contains(rule) {
                        bonk.rules.push(rule.clone());
                    }
                }
                if resolution.note.is_some() {
                    bonk.note = resolution.note.clone();
                }
            }
            None => missing.push(resolution.id.clone()),
        }
    }
    let mut text = String::new();
    for bonk in &bonks {
        text.push_str(&serde_json::to_string(bonk).map_err(|error| error.to_string())?);
        text.push('\n');
    }
    write_atomic(path, &text)?;
    Ok(missing)
}

/// Write `text` to `path` through a temporary file and a rename.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, text)
        .and_then(|_| std::fs::rename(&temporary, path))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// A `fix` rule hit whose flagged text is still in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outstanding {
    pub rule: String,
    pub message: String,
    pub path: String,
    /// 1-based line where the text is now.
    pub line: usize,
    pub matched: String,
}

/// `fix` hits recorded since `since` (this turn) whose matched text is still
/// in the file. A file that was changed back, deleted, or never written
/// (another gate refused the call) has nothing outstanding.
pub fn outstanding(session: &Session, since: Option<&str>, cwd: &Path) -> Vec<Outstanding> {
    let branch = session.branch_entries();
    let start = match since.and_then(|id| branch.iter().position(|entry| entry.id == id)) {
        Some(index) => index + 1,
        None => branch
            .iter()
            .rposition(|entry| matches!(entry.kind, EntryKind::User(_)))
            .map(|index| index + 1)
            .unwrap_or(0),
    };
    let mut out: Vec<Outstanding> = Vec::new();
    for entry in &branch[start..] {
        let EntryKind::Custom(custom) = &entry.kind else {
            continue;
        };
        if custom.kind != "bonk-hit"
            || custom.payload.get("pending_fix").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let field = |key: &str| {
            custom
                .payload
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (rule, path, matched) = (field("rule"), field("path"), field("matched"));
        if path.is_empty()
            || matched.is_empty()
            || out
                .iter()
                .any(|o| o.rule == rule && o.path == path && o.matched == matched)
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(cwd.join(&path)) else {
            continue;
        };
        let Some(at) = text.find(&matched) else {
            continue;
        };
        out.push(Outstanding {
            rule,
            message: field("message"),
            line: text[..at].matches('\n').count() + 1,
            path,
            matched,
        });
    }
    out
}

/// The settle message that sends the model back to fix what is outstanding.
pub fn fix_gate_message(outstanding: &[Outstanding]) -> String {
    let mut out = String::from(
        "[totality] bonk rules: your changes landed, but they still contain text the user's rules flag. Fix each one with a small edit (keep the rest of the file), then finish:\n",
    );
    for item in outstanding {
        out.push_str(&format!(
            "- {}:{} rule {:?}: {} (flagged: `{}`)\n",
            item.path,
            item.line,
            item.rule,
            item.message,
            crate::text::clip(&item.matched, 120)
        ));
    }
    out
}

/// One line per bonk, for `/bonk list` and `tot bonk list`.
pub fn render_list(bonks: &[Bonk]) -> String {
    let mut out = String::new();
    for bonk in bonks {
        out.push_str(&format!(
            "{} [{}] {}\n",
            bonk.id,
            bonk.status.label(),
            crate::text::clip(&bonk.complaint.replace('\n', " "), 160)
        ));
        let mut detail = Vec::new();
        if !bonk.context.calls.is_empty() {
            let tools: Vec<&str> = bonk.context.calls.iter().map(|c| c.tool.as_str()).collect();
            detail.push(format!("context: {}", tools.join(", ")));
        }
        if !bonk.rules.is_empty() {
            detail.push(format!("rules: {}", bonk.rules.join(", ")));
        }
        if let Some(note) = &bonk.note {
            detail.push(format!("note: {}", crate::text::clip(note, 120)));
        }
        if !detail.is_empty() {
            out.push_str(&format!("    {}\n", detail.join(" · ")));
        }
    }
    out
}

#[cfg(test)]
mod tests;
