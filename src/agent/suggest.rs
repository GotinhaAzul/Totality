//! Settings suggestions: after a turn, look at what went wrong in it and, when
//! a setting would fix the pattern, tell the user once.
//!
//! Every suggestion is read from session facts of the finished turn, never
//! from the model. Each one fires at most once per session: a `suggestion`
//! entry records it, and a suggestion already on the branch is not repeated.
//! `[ui] suggestions = false` turns them off.
//!
//! A rule is a pattern in [`TurnSignals`] plus the setting that addresses
//! it. Add one only when a concrete setting fixes the pattern.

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
    compactions: usize,
}

fn signals(session: &Session, since: Option<&str>) -> TurnSignals {
    let branch = session.branch_entries();
    let start = since
        .and_then(|id| branch.iter().position(|entry| entry.id == id))
        .map_or(0, |index| index + 1);
    let mut found = TurnSignals::default();
    for entry in &branch[start..] {
        if let EntryKind::Compaction(_) = &entry.kind {
            found.compactions += 1;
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
    let mut out = Vec::new();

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
    use crate::session::{CompactionData, SessionData, UserData};

    fn session(dir: &std::path::Path) -> Session {
        let mut paths = crate::paths::Paths::discover(dir).unwrap();
        paths.data_dir = dir.join("data");
        Session::create(&paths, SessionData::default(), true).unwrap()
    }

    fn compact(session: &mut Session) {
        session
            .append(EntryKind::Compaction(CompactionData {
                summary: "s".into(),
                tokens_before: 1,
                reason: "auto".into(),
                thread_id: None,
                keep_from: None,
                sources: Vec::new(),
                note: None,
            }))
            .unwrap();
    }

    #[test]
    fn repeated_compactions_in_a_small_window_suggest_trimming_the_state_block_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let config = Config::builtin();
        let since = session.active_leaf_id();
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "go".into(),
            }))
            .unwrap();
        compact(&mut session);
        assert!(for_turn(&session, since.as_deref(), &config, 8192).is_empty());
        compact(&mut session);
        // A large window does not need it.
        assert!(for_turn(&session, since.as_deref(), &config, 131_072).is_empty());
        let found = for_turn(&session, since.as_deref(), &config, 8192);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "state-block");

        // Off means off.
        let mut quiet = Config::builtin();
        quiet.ui.suggestions = false;
        assert!(for_turn(&session, since.as_deref(), &quiet, 8192).is_empty());

        // Shown once per session.
        session.append(EntryKind::Custom(found[0].entry())).unwrap();
        assert!(for_turn(&session, since.as_deref(), &config, 8192).is_empty());
    }
}
