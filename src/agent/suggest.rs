//! Settings suggestions: after a turn, look at what went wrong in it and, when
//! a setting would fix the pattern, tell the user once.
//!
//! Every suggestion is read from session facts of the finished turn (gate
//! messages, tool errors, compactions), never from the model. Each one fires
//! at most once per session: a `suggestion` entry records it, and a
//! suggestion already on the branch is not repeated. `[ui] suggestions =
//! false` turns them off.

use serde_json::Value;

use crate::config::{Config, StateBlockMode};
use crate::session::{CustomData, EntryKind, Session};

/// Session entry kind recording a suggestion that was shown.
pub const SUGGESTION_ENTRY: &str = "suggestion";

/// Windows at or below this many tokens count as small.
const SMALL_WINDOW: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Stable id, used to show each suggestion once per session.
    pub id: &'static str,
    pub text: String,
}

impl Suggestion {
    pub fn entry(&self) -> CustomData {
        CustomData::new(SUGGESTION_ENTRY)
            .with("id", self.id)
            .with("text", self.text.as_str())
    }
}

/// What happened in the turn that began after `since`.
#[derive(Debug, Default)]
struct TurnSignals {
    mission_gate_messages: usize,
    mission_unmet: bool,
    /// Mission gate messages that said a command check has not run.
    command_not_run: usize,
    todo_errors: usize,
    compactions: usize,
}

fn signals(session: &Session, since: Option<&str>) -> TurnSignals {
    let branch = session.branch_entries();
    let start = since
        .and_then(|id| branch.iter().position(|entry| entry.id == id))
        .map_or(0, |index| index + 1);
    let turn = &branch[start..];
    let mut todo_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut found = TurnSignals::default();
    for entry in turn {
        match &entry.kind {
            EntryKind::User(user) if user.content.starts_with("[totality] mission gate") => {
                found.mission_gate_messages += 1;
                if user.content.contains("it has not run yet") {
                    found.command_not_run += 1;
                }
            }
            EntryKind::Error(error) if error.code == "mission_unmet" => found.mission_unmet = true,
            EntryKind::Compaction(_) => found.compactions += 1,
            EntryKind::Assistant(assistant) => {
                for call in assistant.tool_calls.as_deref().unwrap_or_default() {
                    if call.name == "todo" {
                        todo_calls.insert(call.id.as_str());
                    }
                }
            }
            EntryKind::ToolResult(result)
                if result.is_error && todo_calls.contains(result.call_id.as_str()) =>
            {
                // Argument mistakes, not legitimate refusals (a task whose
                // check fails is the gate working).
                let code = result
                    .content
                    .strip_prefix('[')
                    .and_then(|rest| rest.split_once(']'))
                    .map(|(code, _)| code)
                    .unwrap_or_default();
                if matches!(
                    code,
                    "invalid_args" | "bad_arguments" | "TODO_STATE" | "MISSION"
                ) {
                    found.todo_errors += 1;
                }
            }
            _ => {}
        }
    }
    found
}

fn already_shown(session: &Session) -> Vec<String> {
    session
        .customs_on_path(SUGGESTION_ENTRY)
        .into_iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Custom(custom) => custom
                .payload
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        })
        .collect()
}

/// Suggestions for the turn that began after `since`, not yet shown in this
/// session. `window` is the context window in tokens.
pub fn for_turn(
    session: &Session,
    since: Option<&str>,
    config: &Config,
    window: u32,
) -> Vec<Suggestion> {
    if !config.ui.suggestions {
        return Vec::new();
    }
    let found = signals(session, since);
    let verify_configured = !config.verify.steps.is_empty();
    let mut out = Vec::new();

    if config.gates.missions && (found.mission_unmet || found.mission_gate_messages >= 2) {
        let text = if found.command_not_run > 0 {
            "the mission gate kept failing because a command check never matched a bash run. \
             Ask for checks the model runs exactly as written, or set `[gates] missions = false` \
             if this model keeps fighting the gate."
                .to_string()
        } else if !verify_configured {
            "the mission gate kept failing this turn and verify is not configured, so missions \
             only have the checks the model wrote. Run `tot verify accept` (or add `[verify]` \
             steps) for a check the model cannot write itself, or set `[gates] missions = false`."
                .to_string()
        } else {
            format!(
                "the mission gate sent this turn back {} time(s). If the model cannot meet its own \
                 checks, lower `[gates] mission_retries` (now {}) or set `[gates] missions = false`.",
                found.mission_gate_messages, config.gates.mission_retries
            )
        };
        out.push(Suggestion {
            id: "mission-gate",
            text,
        });
    }

    if config.gates.missions && found.todo_errors >= 2 {
        out.push(Suggestion {
            id: "todo-schema",
            text: format!(
                "the model sent {} malformed todo calls this turn. `[gates] missions = false` gives \
                 todo a smaller, strings-only schema that weaker models and grammar-constrained \
                 engines handle better.",
                found.todo_errors
            ),
        });
    }

    if config.prompt.state_block == StateBlockMode::Always
        && window > 0
        && window <= SMALL_WINDOW
        && found.compactions >= 2
    {
        out.push(Suggestion {
            id: "state-block",
            text: format!(
                "this turn compacted {} times in a {window}-token window. \
                 `[prompt] state_block = \"after_compaction\"` saves up to ~300 tokens on every \
                 request until the first compaction.",
                found.compactions
            ),
        });
    }

    let shown = already_shown(session);
    out.retain(|suggestion| !shown.iter().any(|id| id == suggestion.id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AssistantData, ErrorData, SessionData, ToolCall, ToolResultData, UserData,
    };

    fn session(dir: &std::path::Path) -> Session {
        let mut paths = crate::paths::Paths::discover(dir).unwrap();
        paths.data_dir = dir.join("data");
        Session::create(&paths, SessionData::default(), true).unwrap()
    }

    fn user(session: &mut Session, text: &str) {
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: text.into(),
            }))
            .unwrap();
    }

    fn todo_error(session: &mut Session, id: &str) {
        session
            .append(EntryKind::Assistant(AssistantData {
                tool_calls: Some(vec![ToolCall {
                    id: id.into(),
                    name: "todo".into(),
                    arguments: serde_json::json!({"action": "plan"}),
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: id.into(),
                content: "[TODO_STATE] plan needs \"tasks\"".into(),
                is_error: true,
                details: None,
                artifact: None,
            }))
            .unwrap();
    }

    #[test]
    fn a_failing_mission_suggests_a_setting_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let config = Config::builtin();
        let since = session.active_leaf_id();
        user(&mut session, "do it");
        user(
            &mut session,
            "[totality] mission gate: \"x\" is not done. These checks fail:\n- tests: run bash {\"command\":\"cargo test\"}; it has not run yet",
        );
        session
            .append(EntryKind::Error(ErrorData {
                code: "mission_unmet".into(),
                message: "x".into(),
                recoverable: true,
            }))
            .unwrap();
        let found = for_turn(&session, since.as_deref(), &config, 32_768);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "mission-gate");
        assert!(found[0].text.contains("never matched"), "{}", found[0].text);

        // Shown once per session.
        session.append(EntryKind::Custom(found[0].entry())).unwrap();
        assert!(for_turn(&session, since.as_deref(), &config, 32_768).is_empty());

        // Off means off.
        let mut quiet = Config::builtin();
        quiet.ui.suggestions = false;
        let fresh_dir = tempfile::tempdir().unwrap();
        let mut fresh = self::session(fresh_dir.path());
        user(&mut fresh, "go");
        fresh
            .append(EntryKind::Error(ErrorData {
                code: "mission_unmet".into(),
                message: "x".into(),
                recoverable: true,
            }))
            .unwrap();
        assert!(for_turn(&fresh, None, &quiet, 32_768).is_empty());
    }

    #[test]
    fn malformed_todo_calls_and_small_windows_have_their_own_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let config = Config::builtin();
        user(&mut session, "plan");
        todo_error(&mut session, "c1");
        assert!(for_turn(&session, None, &config, 8192).is_empty());
        todo_error(&mut session, "c2");
        for _ in 0..2 {
            session
                .append(EntryKind::Compaction(crate::session::CompactionData {
                    summary: "s".into(),
                    tokens_before: 1,
                    reason: "auto".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: Vec::new(),
                }))
                .unwrap();
        }
        let ids: Vec<&str> = for_turn(&session, None, &config, 8192)
            .iter()
            .map(|suggestion| suggestion.id)
            .collect();
        assert_eq!(ids, vec!["todo-schema", "state-block"]);
        // A large window does not need the state block trimmed.
        let ids: Vec<&str> = for_turn(&session, None, &config, 131_072)
            .iter()
            .map(|suggestion| suggestion.id)
            .collect();
        assert_eq!(ids, vec!["todo-schema"]);
    }
}
