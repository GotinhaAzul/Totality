//! Missions: one goal, a few criteria, and the checks that decide them.
//!
//! The model writes the goal and names a check for every criterion; it can
//! never mark a criterion met. Only a passing check can, and a check is read
//! from facts the session already holds or from the file system:
//!
//! - `command`: `bash` ran exactly this command after the last file change
//!   and it exited 0. The harness never runs the command itself, so a
//!   mission cannot get around the permission policy `bash` runs under.
//! - `file`: the file exists inside the working directory, is not empty, and
//!   contains `contains` when given.
//! - `verify`: the latest project verify passed.
//! - `no_open_todos` and `no_changes_since_verify`: added by the harness to
//!   every mission (the second only when verification is configured).
//!
//! A mission stays active across turns until a settle finds every check
//! passing, or the model abandons it with a reason the user can read.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::session::{EntryKind, Session};

/// Session entry kind for a mission and its state changes.
pub const MISSION_ENTRY: &str = "mission";
/// The most criteria the model may name; the built-in ones come on top.
pub const MAX_CRITERIA: usize = 8;

/// What decides a criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Check {
    Command {
        command: String,
    },
    File {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contains: Option<String>,
    },
    Verify,
    NoOpenTodos,
    NoChangesSinceVerify,
}

impl Check {
    /// Parse the check a criterion or plan task names: `{"command": ...}`,
    /// `{"file": ..., "contains": ...}`, or `{"verify": true}`. A nested
    /// `"check"` object is read the same way.
    pub fn from_value(value: &Value) -> Result<Option<Self>, String> {
        let Some(object) = value.as_object() else {
            return Ok(None);
        };
        if let Some(inner) = object.get("check") {
            return match inner {
                Value::Object(_) => Self::from_value(inner),
                Value::String(command) => Self::command(command).map(Some),
                Value::Null => Ok(None),
                _ => Err("\"check\" must be an object such as {\"command\":\"cargo test\"}".into()),
            };
        }
        if let Some(command) = object.get("command") {
            let command = command.as_str().ok_or("\"command\" must be a string")?;
            return Self::command(command).map(Some);
        }
        if let Some(path) = object.get("file") {
            let path = path.as_str().ok_or("\"file\" must be a string")?.trim();
            crate::workflows::engine::validate_artifact(path)?;
            let contains = object
                .get("contains")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|text| !text.is_empty());
            return Ok(Some(Check::File {
                path: path.to_string(),
                contains,
            }));
        }
        if object.get("verify").and_then(Value::as_bool) == Some(true) {
            return Ok(Some(Check::Verify));
        }
        Ok(None)
    }

    fn command(command: &str) -> Result<Self, String> {
        let command = command.trim();
        if command.is_empty() {
            return Err("a command check needs a non-empty command".into());
        }
        if has_unsafe_pipe(command) {
            return Err(format!(
                "{command:?} pipes into another command, so its exit code is the last command's and a failure can pass; drop the pipe or start with `set -o pipefail; `"
            ));
        }
        Ok(Check::Command {
            command: command.to_string(),
        })
    }

    /// One line naming the check, for the model and the user.
    pub fn label(&self) -> String {
        match self {
            Check::Command { command } => format!("bash `{}` exits 0", one_line(command)),
            Check::File {
                path,
                contains: Some(text),
            } => format!("{path} contains {:?}", one_line(text)),
            Check::File {
                path,
                contains: None,
            } => format!("{path} exists"),
            Check::Verify => "project verify passes".into(),
            Check::NoOpenTodos => "no open todos".into(),
            Check::NoChangesSinceVerify => "no file changed since the last verify".into(),
        }
    }
}

/// A `|` pipe outside quotes, in a command that does not set `pipefail`.
/// `||` is not a pipe.
pub fn has_unsafe_pipe(command: &str) -> bool {
    if command.contains("pipefail") {
        return false;
    }
    let chars: Vec<char> = command.chars().collect();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {
                if c == '\\' {
                    index += 1;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => index += 1,
                // `||` is "or"; `|` and `|&` are pipes.
                '|' if chars.get(index + 1) == Some(&'|') => index += 1,
                '|' => return true,
                _ => {}
            },
        }
        index += 1;
    }
    false
}

/// The form two commands are compared in: whitespace collapsed, a leading
/// `cd <working dir> &&` and a trailing `2>&1` dropped. Neither changes the
/// exit code; anything else (another directory, extra flags) does.
pub fn normalize_command(command: &str, cwd: &Path) -> String {
    let mut text = command.split_whitespace().collect::<Vec<_>>().join(" ");
    while let Some(rest) = text.strip_prefix("cd ") {
        let Some((dir, after)) = rest.split_once(" && ") else {
            break;
        };
        let dir = dir.trim_matches(['"', '\'']);
        // A relative directory is relative to the working directory.
        let same = dir == "."
            || Path::new(dir) == cwd
            || cwd
                .canonicalize()
                .ok()
                .zip(cwd.join(dir).canonicalize().ok())
                .is_some_and(|(a, b)| a == b);
        if !same {
            break;
        }
        text = after.trim().to_string();
    }
    if let Some(stripped) = text.strip_suffix(" 2>&1") {
        text = stripped.trim_end().to_string();
    }
    text
}

fn one_line(text: &str) -> String {
    crate::text::one_line(text, 80)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    pub text: String,
    pub check: Check,
    /// Added by the harness, not by the model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builtin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionStatus {
    Active,
    Complete,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mission {
    pub goal: String,
    pub criteria: Vec<Criterion>,
    pub status: MissionStatus,
}

impl Mission {
    /// A new mission from the model's goal and criteria, with the built-in
    /// criteria appended.
    pub fn new(goal: &str, criteria: Vec<Criterion>, verify_configured: bool) -> Self {
        let mut all = criteria;
        if verify_configured {
            if !all.iter().any(|c| c.check == Check::Verify) {
                all.push(Criterion {
                    text: "verify passes".into(),
                    check: Check::Verify,
                    builtin: true,
                });
            }
            all.push(Criterion {
                text: "nothing changed since verify".into(),
                check: Check::NoChangesSinceVerify,
                builtin: true,
            });
        }
        all.push(Criterion {
            text: "todos closed".into(),
            check: Check::NoOpenTodos,
            builtin: true,
        });
        Self {
            goal: goal.trim().to_string(),
            criteria: all,
            status: MissionStatus::Active,
        }
    }

    /// The session entry payload for this mission.
    pub fn payload(&self) -> Map<String, Value> {
        let mut payload = Map::new();
        payload.insert("goal".into(), json!(self.goal));
        payload.insert(
            "criteria".into(),
            serde_json::to_value(&self.criteria).unwrap_or(Value::Array(Vec::new())),
        );
        payload.insert(
            "status".into(),
            serde_json::to_value(self.status).unwrap_or(json!("active")),
        );
        payload
    }

    fn from_payload(payload: &Map<String, Value>) -> Option<Self> {
        let goal = payload.get("goal")?.as_str()?.to_string();
        let criteria: Vec<Criterion> =
            serde_json::from_value(payload.get("criteria")?.clone()).ok()?;
        let status: MissionStatus = payload
            .get("status")
            .and_then(|status| serde_json::from_value(status.clone()).ok())
            .unwrap_or(MissionStatus::Active);
        Some(Self {
            goal,
            criteria,
            status,
        })
    }
}

/// The latest mission on the active branch, whatever its status.
pub fn latest(session: &Session) -> Option<Mission> {
    let entry = session.latest_custom_on_path(MISSION_ENTRY)?;
    let EntryKind::Custom(custom) = &entry.kind else {
        return None;
    };
    Mission::from_payload(&custom.payload)
}

/// The mission in force, if any.
pub fn active(session: &Session) -> Option<Mission> {
    latest(session).filter(|mission| mission.status == MissionStatus::Active)
}

/// One evaluated criterion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub criterion: String,
    pub check: String,
    pub passed: bool,
    /// What failed, and the next action that would make it pass.
    pub next: String,
}

/// Facts from the active branch that every check reads.
struct BranchFacts {
    /// Branch index of every file change, with the branch index of the bash
    /// result it came from when a bash command made it. A command's own
    /// changes are recorded right after its result and never invalidate it.
    changes: Vec<(usize, Option<usize>)>,
    /// Branch index and result of the latest project verify.
    last_verify: Option<(usize, bool)>,
    /// Latest result per exact bash command: branch index and exit code.
    commands: HashMap<String, (usize, Option<i64>)>,
    open_todos: Vec<String>,
}

impl BranchFacts {
    /// Any file changed after branch index `index`, not counting changes
    /// the command whose result is at `index` made itself.
    fn changed_after(&self, index: usize) -> bool {
        self.changes
            .iter()
            .any(|(at, owner)| *at > index && *owner != Some(index))
    }

    fn last_change(&self) -> Option<usize> {
        self.changes.iter().map(|(at, _)| *at).max()
    }
}

fn branch_facts(session: &Session, cwd: &Path) -> BranchFacts {
    let branch = session.branch_entries();
    let mut calls: HashMap<&str, &str> = HashMap::new();
    let mut last_bash: Option<usize> = None;
    let mut facts = BranchFacts {
        changes: Vec::new(),
        last_verify: None,
        commands: HashMap::new(),
        open_todos: Vec::new(),
    };
    for (index, entry) in branch.iter().enumerate() {
        match &entry.kind {
            EntryKind::Assistant(assistant) => {
                for call in assistant.tool_calls.as_deref().unwrap_or_default() {
                    if call.name == "bash"
                        && let Some(command) = call.arguments.get("command").and_then(Value::as_str)
                    {
                        calls.insert(call.id.as_str(), command);
                    }
                }
            }
            EntryKind::ToolResult(result) => {
                if let Some(command) = calls.get(result.call_id.as_str()) {
                    let exit = result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("exit_code"))
                        .and_then(Value::as_i64);
                    facts
                        .commands
                        .insert(normalize_command(command, cwd), (index, exit));
                    last_bash = Some(index);
                }
            }
            EntryKind::Custom(custom) => match custom.kind.as_str() {
                "fs-change" => {
                    let from_bash =
                        custom.payload.get("bash").and_then(Value::as_bool) == Some(true);
                    facts
                        .changes
                        .push((index, if from_bash { last_bash } else { None }));
                }
                "verify-result" if Session::counts_as_project_verify(&custom.payload) => {
                    let passed =
                        custom.payload.get("passed").and_then(Value::as_bool) == Some(true);
                    facts.last_verify = Some((index, passed));
                }
                _ => {}
            },
            _ => {}
        }
    }
    facts.open_todos = crate::tools::todo::plan_snapshot(session)
        .into_iter()
        .filter(|(_, status)| *status != crate::tools::todo::PlanStatus::Completed)
        .map(|(content, _)| content)
        .collect();
    facts
}

/// Evaluate one check against the session and the working directory.
pub fn evaluate_check(session: &Session, cwd: &Path, check: &Check) -> (bool, String) {
    evaluate_with(&branch_facts(session, cwd), cwd, check)
}

fn evaluate_with(facts: &BranchFacts, cwd: &Path, check: &Check) -> (bool, String) {
    match check {
        Check::Command { command } => match facts.commands.get(&normalize_command(command, cwd)) {
            None => (
                false,
                format!("run bash {{\"command\":{command:?}}}; it has not run yet"),
            ),
            Some((_, exit)) if *exit != Some(0) => (
                false,
                format!(
                    "`{}` exited {}; fix the cause and run it again",
                    one_line(command),
                    exit.map_or("without a code".to_string(), |code| code.to_string())
                ),
            ),
            Some((index, _)) if facts.changed_after(*index) => (
                false,
                format!(
                    "files changed after `{}` last passed; run it again",
                    one_line(command)
                ),
            ),
            Some(_) => (true, String::new()),
        },
        Check::File { path, contains } => {
            if !crate::workflows::engine::artifact_ok(cwd, path) {
                return (false, format!("create {path}; it is missing or empty"));
            }
            match contains {
                Some(text) => {
                    let found = std::fs::read_to_string(cwd.join(path))
                        .map(|body| body.contains(text.as_str()))
                        .unwrap_or(false);
                    if found {
                        (true, String::new())
                    } else {
                        (
                            false,
                            format!("{path} does not contain {:?} yet", one_line(text)),
                        )
                    }
                }
                None => (true, String::new()),
            }
        }
        Check::Verify => match facts.last_verify {
            Some((_, true)) => (true, String::new()),
            Some((_, false)) => (
                false,
                "the last verify failed; fix it and run verify again".into(),
            ),
            None => (false, "run the verify tool".into()),
        },
        Check::NoChangesSinceVerify => match (facts.last_change(), facts.last_verify) {
            (None, _) => (true, String::new()),
            (Some(change), Some((verify, _))) if verify > change => (true, String::new()),
            _ => (
                false,
                "files changed after the last verify; run the verify tool".into(),
            ),
        },
        Check::NoOpenTodos => {
            if facts.open_todos.is_empty() {
                (true, String::new())
            } else {
                (
                    false,
                    format!(
                        "finish or replan the open todos: {}",
                        facts.open_todos.join("; ")
                    ),
                )
            }
        }
    }
}

/// Evaluate every criterion of `mission`.
pub fn evaluate(session: &Session, cwd: &Path, mission: &Mission) -> Vec<Outcome> {
    let facts = branch_facts(session, cwd);
    mission
        .criteria
        .iter()
        .map(|criterion| {
            let (passed, next) = evaluate_with(&facts, cwd, &criterion.check);
            Outcome {
                criterion: criterion.text.clone(),
                check: criterion.check.label(),
                passed,
                next,
            }
        })
        .collect()
}

/// `mission` entry that closes `mission` with `status`, keeping the
/// outcomes that decided it.
pub fn closing_entry(
    mission: &Mission,
    status: MissionStatus,
    outcomes: &[Outcome],
    reason: Option<&str>,
) -> crate::session::CustomData {
    let mut closed = mission.clone();
    closed.status = status;
    let mut data = crate::session::CustomData::new(MISSION_ENTRY);
    data.payload = closed.payload();
    data.payload.insert(
        "results".into(),
        Value::Array(
            outcomes
                .iter()
                .map(|outcome| json!({"criterion": outcome.criterion, "passed": outcome.passed}))
                .collect(),
        ),
    );
    if let Some(reason) = reason {
        data.payload.insert("reason".into(), json!(reason));
    }
    data
}

/// Lines for a report: `✓ text (check)` or `✗ text (check): next`.
pub fn render(outcomes: &[Outcome]) -> String {
    outcomes
        .iter()
        .map(|outcome| {
            if outcome.passed {
                format!("✓ {} ({})", outcome.criterion, outcome.check)
            } else {
                format!(
                    "✗ {} ({}): {}",
                    outcome.criterion, outcome.check, outcome.next
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse the criteria the model passed to `todo mission`.
pub fn parse_criteria(value: Option<&Value>) -> Result<Vec<Criterion>, String> {
    let Some(values) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if values.len() > MAX_CRITERIA {
        return Err(format!(
            "{} criteria given; the limit is {MAX_CRITERIA}. Merge them.",
            values.len()
        ));
    }
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let number = index + 1;
        let Some(object) = value.as_object() else {
            return Err(format!(
                "criterion {number} is not an object; pass {{\"text\":\"tests pass\",\"command\":\"cargo test\"}}"
            ));
        };
        let text = object
            .get("text")
            .or_else(|| object.get("content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let check = Check::from_value(value)
            .map_err(|error| format!("criterion {number}: {error}"))?
            .ok_or_else(|| {
                format!(
                    "criterion {number} names no check; add \"command\", \"file\", or \"verify\":true. Only a passing check can complete a criterion."
                )
            })?;
        let text = if text.is_empty() {
            check.label()
        } else {
            text.to_string()
        };
        out.push(Criterion {
            text,
            check,
            builtin: false,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AssistantData, CustomData, SessionData, ToolCall, ToolResultData};

    fn session(dir: &Path) -> Session {
        let mut paths = crate::paths::Paths::discover(dir).unwrap();
        paths.data_dir = dir.join("data");
        Session::create(
            &paths,
            SessionData {
                cwd: dir.display().to_string(),
                ..SessionData::default()
            },
            true,
        )
        .unwrap()
    }

    fn bash(session: &mut Session, id: &str, command: &str, exit: i64) {
        session
            .append(EntryKind::Assistant(AssistantData {
                tool_calls: Some(vec![ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: json!({"command": command}),
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: id.into(),
                content: String::new(),
                is_error: exit != 0,
                details: Some(json!({"exit_code": exit})),
                artifact: None,
            }))
            .unwrap();
    }

    fn change(session: &mut Session) {
        session
            .append(EntryKind::Custom(
                CustomData::new("fs-change").with("path", "a.rs"),
            ))
            .unwrap();
    }

    fn bash_change(session: &mut Session) {
        session
            .append(EntryKind::Custom(
                CustomData::new("fs-change")
                    .with("path", "snap.txt")
                    .with("bash", true),
            ))
            .unwrap();
    }

    #[test]
    fn pipes_are_refused_unless_pipefail() {
        assert!(has_unsafe_pipe("cargo test | tail"));
        assert!(has_unsafe_pipe("cargo test |& tee log"));
        assert!(!has_unsafe_pipe("cargo test || true"));
        assert!(!has_unsafe_pipe("grep 'a|b' file"));
        assert!(!has_unsafe_pipe("set -o pipefail; cargo test | tail"));
        let error =
            parse_criteria(Some(&json!([{"command": "cargo test | tail -5"}]))).unwrap_err();
        assert!(error.contains("pipefail"), "{error}");
    }

    #[test]
    fn equivalent_spellings_of_a_command_match() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let check = Check::Command {
            command: "cargo  test".into(),
        };
        let mut session = session(cwd);
        bash(
            &mut session,
            "c1",
            &format!("cd {} && cargo test 2>&1", cwd.display()),
            0,
        );
        assert!(evaluate_check(&session, cwd, &check).0);
        // Another directory is another command.
        let mut other = self::session(cwd);
        bash(&mut other, "c2", "cd sub && cargo test", 0);
        assert!(!evaluate_check(&other, cwd, &check).0);
    }

    #[test]
    fn a_command_is_not_invalidated_by_its_own_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let check = Check::Command {
            command: "cargo test".into(),
        };
        bash(&mut session, "c1", "cargo test", 0);
        bash_change(&mut session);
        assert!(evaluate_check(&session, dir.path(), &check).0);
        // A later command that changes files does invalidate it.
        bash(&mut session, "c2", "cargo fmt", 0);
        bash_change(&mut session);
        let (passed, next) = evaluate_check(&session, dir.path(), &check);
        assert!(!passed && next.contains("run it again"), "{next}");
    }

    #[test]
    fn a_criterion_needs_a_check() {
        let error = parse_criteria(Some(&json!([{"text": "it works"}]))).unwrap_err();
        assert!(error.contains("names no check"), "{error}");
        let parsed = parse_criteria(Some(&json!([
            {"text": "tests", "command": "cargo test"},
            {"file": "docs/x.md", "contains": "## Usage"},
            {"text": "green", "verify": true},
        ])))
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].text, "docs/x.md contains \"## Usage\"");
        assert!(parse_criteria(Some(&json!([{"file": "../etc/passwd"}]))).is_err());
    }

    #[test]
    fn a_command_check_passes_only_after_the_last_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let check = Check::Command {
            command: "cargo test".into(),
        };
        assert!(!evaluate_check(&session, dir.path(), &check).0);
        bash(&mut session, "c1", "cargo test", 1);
        let (passed, next) = evaluate_check(&session, dir.path(), &check);
        assert!(!passed && next.contains("exited 1"), "{next}");
        bash(&mut session, "c2", "cargo test", 0);
        assert!(evaluate_check(&session, dir.path(), &check).0);
        change(&mut session);
        let (passed, next) = evaluate_check(&session, dir.path(), &check);
        assert!(!passed && next.contains("run it again"), "{next}");
    }

    #[test]
    fn builtins_read_verify_and_todos() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let mission = Mission::new("ship it", Vec::new(), true);
        assert_eq!(mission.criteria.len(), 3);
        change(&mut session);
        let outcomes = evaluate(&session, dir.path(), &mission);
        assert_eq!(
            outcomes.iter().map(|o| o.passed).collect::<Vec<_>>(),
            vec![false, false, true]
        );
        session
            .append(EntryKind::Custom(
                CustomData::new("verify-result").with("passed", true),
            ))
            .unwrap();
        assert!(
            evaluate(&session, dir.path(), &mission)
                .iter()
                .all(|o| o.passed)
        );
        session
            .append(EntryKind::Custom(CustomData::new("todo-state").with(
                "tasks",
                json!([{"content": "docs", "status": "pending"}]),
            )))
            .unwrap();
        let outcomes = evaluate(&session, dir.path(), &mission);
        assert!(!outcomes[2].passed && outcomes[2].next.contains("docs"));
    }

    #[test]
    fn a_file_check_reads_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        let check = Check::File {
            path: "notes.md".into(),
            contains: Some("done".into()),
        };
        assert!(!evaluate_check(&session, dir.path(), &check).0);
        std::fs::write(dir.path().join("notes.md"), "not yet").unwrap();
        assert!(!evaluate_check(&session, dir.path(), &check).0);
        std::fs::write(dir.path().join("notes.md"), "all done").unwrap();
        assert!(evaluate_check(&session, dir.path(), &check).0);
    }

    #[test]
    fn the_latest_mission_entry_decides_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        assert!(active(&session).is_none());
        let mission = Mission::new("goal", Vec::new(), false);
        let mut data = CustomData::new(MISSION_ENTRY);
        data.payload = mission.payload();
        session.append(EntryKind::Custom(data)).unwrap();
        assert_eq!(active(&session).unwrap().goal, "goal");
        let outcomes = evaluate(&session, dir.path(), &mission);
        session
            .append(EntryKind::Custom(closing_entry(
                &mission,
                MissionStatus::Complete,
                &outcomes,
                None,
            )))
            .unwrap();
        assert!(active(&session).is_none());
        assert_eq!(latest(&session).unwrap().status, MissionStatus::Complete);
    }
}
