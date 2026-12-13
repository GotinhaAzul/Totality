//! Parent/child index over session entries: active leaf, branch paths, checkout
//! resolution.

use std::collections::HashMap;
use std::fmt;

use super::entry::{Entry, EntryKind, ToolCall};

#[derive(Debug, Default)]
pub struct SessionTree {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
}

impl SessionTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a tree, dropping entries whose parent is missing and checkouts
    /// whose target is missing. Returns the tree and human-readable warnings.
    pub fn from_entries(entries: Vec<Entry>) -> (Self, Vec<String>) {
        let mut tree = SessionTree::new();
        let mut warnings = Vec::new();
        for entry in entries {
            if tree.index.contains_key(&entry.id) {
                warnings.push(format!("dropped duplicate entry id {}", entry.id));
                continue;
            }
            if let Some(parent) = &entry.parent
                && !tree.index.contains_key(parent)
            {
                warnings.push(format!(
                    "dropped orphan entry {} (parent {} missing)",
                    entry.id, parent
                ));
                continue;
            }
            if let EntryKind::Checkout(c) = &entry.kind
                && !tree.index.contains_key(&c.target)
            {
                warnings.push(format!(
                    "dropped checkout {} (target {} missing)",
                    entry.id, c.target
                ));
                continue;
            }
            tree.push(entry);
        }
        (tree, warnings)
    }

    pub fn push(&mut self, entry: Entry) {
        self.index.insert(entry.id.clone(), self.entries.len());
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(crate) fn entries_mut(&mut self) -> &mut [Entry] {
        &mut self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.index.get(id).map(|i| &self.entries[*i])
    }

    pub fn last(&self) -> Option<&Entry> {
        self.entries.last()
    }

    pub fn header(&self) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| matches!(e.kind, EntryKind::Session(_)))
    }

    /// Last checkout marker on the file, if any.
    pub fn last_checkout(&self) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| e.is_checkout())
    }

    /// Last non-checkout entry in the file.
    pub fn last_entry(&self) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| !e.is_checkout())
    }

    /// The active leaf: the target of a trailing checkout, else the last
    /// non-checkout entry.
    pub fn active_leaf_id(&self) -> Option<String> {
        match self.entries.last() {
            Some(entry) if entry.is_checkout() => {
                let mut cursor = entry;
                let mut guard = 0;
                while let EntryKind::Checkout(c) = &cursor.kind {
                    guard += 1;
                    if guard > 64 {
                        return self.last_entry().map(|e| e.id.clone());
                    }
                    cursor = self.get(&c.target)?;
                }
                Some(cursor.id.clone())
            }
            Some(entry) => Some(entry.id.clone()),
            None => None,
        }
    }

    pub fn active_leaf(&self) -> Option<&Entry> {
        self.active_leaf_id().and_then(|id| self.get(&id))
    }

    /// Path from the root to `id` inclusive. Checkout markers never appear.
    pub fn path_to(&self, id: &str) -> Vec<&Entry> {
        let mut path = Vec::new();
        let mut cursor = id;
        let mut guard = 0usize;
        while let Some(entry) = self.get(cursor) {
            path.push(entry);
            guard += 1;
            if guard > self.entries.len() + 4 {
                break;
            }
            match &entry.parent {
                Some(parent) => cursor = parent,
                None => break,
            }
        }
        path.reverse();
        path
    }

    /// Entries that form the provider context: the active branch after the
    /// latest compaction, compaction entry included.
    pub fn context_path(&self) -> Vec<&Entry> {
        let Some(leaf) = self.active_leaf_id() else {
            return Vec::new();
        };
        let path = self.path_to(&leaf);
        let Some(pos) = path.iter().rposition(|e| e.is_compaction()) else {
            return path;
        };
        // The summary comes first, then the recent exchange the compaction
        // kept verbatim (it precedes the compaction entry on the branch),
        // then everything after it. A kept range that crosses an older
        // compaction would replay that summary too, so it is ignored.
        let mut context = vec![path[pos]];
        if let EntryKind::Compaction(compaction) = &path[pos].kind
            && let Some(keep) = compaction.keep_from.as_deref()
            && let Some(start) = path[..pos].iter().position(|e| e.id == keep)
            && !path[start..pos].iter().any(|e| e.is_compaction())
        {
            context.extend(
                path[start..pos]
                    .iter()
                    .copied()
                    .filter(|e| e.replay_in_compacted_tail()),
            );
        }
        context.extend_from_slice(&path[pos + 1..]);
        context
    }

    /// Direct children in file order, excluding checkout markers.
    pub fn children(&self, id: &str) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| !e.is_checkout() && e.parent.as_deref() == Some(id))
            .collect()
    }

    /// Entries without a parent (normally just the first user entry and the
    /// header), excluding checkouts.
    pub fn roots(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| !e.is_checkout() && e.parent.is_none())
            .collect()
    }

    fn assistant_calls(&self, id: &str) -> Option<Vec<&ToolCall>> {
        let entry = self.get(id)?;
        match &entry.kind {
            EntryKind::Assistant(a) => Some(
                a.tool_calls
                    .as_ref()
                    .map(|calls| calls.iter().collect())
                    .unwrap_or_default(),
            ),
            _ => None,
        }
    }

    /// Follow one unambiguous batch, skipping non-message metadata such
    /// as dispatch intents, evidence and change facts. Do not join siblings.
    pub fn batch_results(&self, assistant_id: &str) -> Vec<&Entry> {
        let mut results = Vec::new();
        let Some(&start) = self.index.get(assistant_id) else {
            return results;
        };
        let calls = self.assistant_calls(assistant_id).unwrap_or_default();
        let mut pending: std::collections::HashSet<_> =
            calls.iter().map(|call| call.id.as_str()).collect();
        if pending.is_empty() || pending.len() != calls.len() {
            return results;
        }
        // Parents precede children. A second child on the in-flight path
        // makes checkout ambiguous, even if the first path looked complete.
        let mut cursor = assistant_id;
        let mut ancestors = std::collections::HashSet::new();
        for next in &self.entries[start + 1..] {
            if !matches!(next.kind, EntryKind::Custom(_) | EntryKind::ToolResult(_)) {
                continue;
            }
            let Some(parent) = next.parent.as_deref() else {
                continue;
            };
            if ancestors.contains(parent) {
                return Vec::new();
            }
            if parent != cursor {
                continue;
            }
            if let Some(result) = next.tool_result() {
                if !pending.remove(result.call_id.as_str()) {
                    return Vec::new();
                }
                results.push(next);
            }
            if !pending.is_empty() || next.is_tool_result() {
                ancestors.insert(cursor);
            }
            cursor = &next.id;
        }
        results
    }

    /// Assistant owning a result or interleaved metadata. The walk stops
    /// at a user message, compaction, error, or other non-batch boundary.
    fn batch_owner(&self, id: &str) -> Option<&Entry> {
        let mut entry = self.get(id)?;
        for _ in 0..self.len() {
            if !matches!(entry.kind, EntryKind::ToolResult(_) | EntryKind::Custom(_)) {
                return None;
            }
            entry = self.get(entry.parent.as_deref()?)?;
            if entry.is_assistant() {
                return Some(entry);
            }
        }
        None
    }

    pub fn owner_of_result(&self, id: &str) -> Option<String> {
        self.get(id)?.tool_result()?;
        self.batch_owner(id).map(|entry| entry.id.clone())
    }

    /// Whether the assistant's tool batch has all its results.
    pub fn complete_batch(&self, assistant_id: &str) -> Option<Vec<String>> {
        let calls = self.assistant_calls(assistant_id)?;
        if calls.is_empty() {
            return Some(Vec::new());
        }
        let results = self.batch_results(assistant_id);
        if results.len() != calls.len() {
            return None;
        }
        Some(results.iter().map(|e| e.id.clone()).collect())
    }

    /// Resolve a UI checkout target to a completed step boundary.
    pub fn resolve_checkout(&self, target: &str) -> Result<String, CheckoutError> {
        let entry = self
            .get(target)
            .ok_or_else(|| CheckoutError::NotFound(target.to_string()))?;
        match &entry.kind {
            EntryKind::Session(_) => Err(CheckoutError::SessionHeader),
            EntryKind::Checkout(_) => Err(CheckoutError::Marker(target.to_string())),
            EntryKind::Assistant(a) => {
                if a.tool_calls.as_ref().is_some_and(|c| !c.is_empty()) {
                    match self.complete_batch(target) {
                        Some(results) => Ok(results
                            .last()
                            .cloned()
                            .unwrap_or_else(|| target.to_string())),
                        None => Err(CheckoutError::IncompleteBatch {
                            have: self.batch_results(target).len(),
                            want: a.tool_calls.as_ref().map(|c| c.len()).unwrap_or(0),
                        }),
                    }
                } else {
                    Ok(target.to_string())
                }
            }
            EntryKind::ToolResult(_) | EntryKind::Custom(_) => {
                let Some(owner) = self.batch_owner(target).map(|e| e.id.clone()) else {
                    return Ok(target.to_string());
                };
                let calls = self.assistant_calls(&owner).unwrap_or_default();
                if calls.is_empty() {
                    return Ok(target.to_string());
                }
                let results = self.batch_results(&owner);
                let last = results.last().copied();
                // Metadata appended after the last persisted result is a
                // separate step boundary even while the batch is still in
                // flight: what never landed is the rest of the batch, not
                // this entry. Only metadata recorded inside the in-flight
                // span is ambiguous.
                if matches!(entry.kind, EntryKind::Custom(_))
                    && last.is_some_and(|last| entry.seq > last.seq)
                {
                    Ok(target.to_string())
                } else if results.len() == calls.len() {
                    Ok(last.expect("a complete batch has a result").id.clone())
                } else {
                    Err(CheckoutError::IncompleteBatch {
                        have: results.len(),
                        want: calls.len(),
                    })
                }
            }
            _ => Ok(target.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutError {
    NotFound(String),
    Marker(String),
    SessionHeader,
    IncompleteBatch { have: usize, want: usize },
}

impl fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckoutError::NotFound(id) => write!(f, "entry {id} does not exist"),
            CheckoutError::Marker(id) => write!(f, "entry {id} is a checkout marker, not a step"),
            CheckoutError::SessionHeader => write!(f, "the session header is not a step"),
            CheckoutError::IncompleteBatch { have, want } => write!(
                f,
                "step incomplete ({have} of {want} tool results); choose the last completed result"
            ),
        }
    }
}

impl std::error::Error for CheckoutError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::entry::*;
    use chrono::Utc;

    fn entry(seq: u64, parent: Option<&str>, kind: EntryKind) -> Entry {
        Entry {
            v: 1,
            seq,
            id: format!("e{seq}"),
            parent: parent.map(str::to_string),
            ts: Utc::now(),
            provenance: None,
            kind,
        }
    }

    fn user(seq: u64, parent: Option<&str>, text: &str) -> Entry {
        entry(
            seq,
            parent,
            EntryKind::User(UserData {
                attachments: Vec::new(),
                content: text.into(),
            }),
        )
    }

    fn assistant_with_calls(seq: u64, parent: Option<&str>, calls: usize) -> Entry {
        let calls = (0..calls)
            .map(|i| ToolCall {
                id: format!("call_{i}"),
                name: "read".into(),
                arguments: serde_json::json!({"path":"x"}),
            })
            .collect();
        entry(
            seq,
            parent,
            EntryKind::Assistant(AssistantData {
                content: None,
                reasoning: None,
                tool_calls: Some(calls),
                usage: None,
                stop_reason: None,
            }),
        )
    }

    fn result(seq: u64, parent: &str, call_id: &str) -> Entry {
        entry(
            seq,
            Some(parent),
            EntryKind::ToolResult(ToolResultData {
                call_id: call_id.into(),
                content: "ok".into(),
                is_error: false,
                details: None,
                artifact: None,
            }),
        )
    }

    fn checkout(seq: u64, target: &str) -> Entry {
        Entry {
            v: 1,
            seq,
            id: format!("c{seq}"),
            parent: None,
            ts: Utc::now(),
            provenance: None,
            kind: EntryKind::Checkout(CheckoutData {
                target: target.into(),
                reason: "fork".into(),
            }),
        }
    }

    fn custom(seq: u64, parent: &str, kind: &str) -> Entry {
        entry(
            seq,
            Some(parent),
            EntryKind::Custom(CustomData::new(kind.to_string())),
        )
    }

    #[test]
    fn path_and_active_leaf_after_checkout() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 1),
            result(3, "e2", "call_0"),
            user(4, Some("e3"), "answer"),
            checkout(5, "e3"),
        ];
        let (tree, warnings) = SessionTree::from_entries(entries);
        assert!(warnings.is_empty());
        assert_eq!(tree.active_leaf_id().as_deref(), Some("e3"));
        let path = tree.path_to("e3");
        assert_eq!(
            path.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["e1", "e2", "e3"]
        );
    }

    #[test]
    fn checkout_resolves_batch_to_last_result() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 2),
            result(3, "e2", "call_0"),
            result(4, "e3", "call_1"),
            user(5, Some("e4"), "next"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        assert_eq!(tree.resolve_checkout("e2").unwrap(), "e4");
        assert_eq!(tree.resolve_checkout("e3").unwrap(), "e4");
        assert_eq!(tree.resolve_checkout("e4").unwrap(), "e4");
    }

    #[test]
    fn ambiguous_or_mismatched_receipts_cannot_complete_a_batch() {
        let mut tree = SessionTree::new();
        tree.push(assistant_with_calls(1, None, 2));
        tree.push(result(2, "e1", "call_0"));
        let (mut mismatched, _) = SessionTree::from_entries(tree.entries().to_vec());
        mismatched.push(result(3, "e2", "other"));
        assert!(mismatched.resolve_checkout("e1").is_err());
        tree.push(result(3, "e2", "call_1"));
        assert!(tree.resolve_checkout("e1").is_ok());
        tree.push(result(4, "e2", "call_1"));
        assert!(tree.resolve_checkout("e1").is_err());
        assert!(tree.resolve_checkout("e4").is_err());
    }

    #[test]
    fn incomplete_batch_is_not_a_target() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 2),
            result(3, "e2", "call_0"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        assert!(matches!(
            tree.resolve_checkout("e3"),
            Err(CheckoutError::IncompleteBatch { have: 1, want: 2 })
        ));
    }

    #[test]
    fn metadata_after_the_last_result_stays_a_target_in_an_incomplete_batch() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 2),
            result(3, "e2", "call_0"),
            custom(4, "e3", "suggestion"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        // The suggestion came after the only persisted result: it is a valid
        // step boundary, and the missing call belongs to the batch, not it.
        assert_eq!(tree.resolve_checkout("e4").unwrap(), "e4");
        // The result itself is still inside the in-flight batch.
        assert!(matches!(
            tree.resolve_checkout("e3"),
            Err(CheckoutError::IncompleteBatch { have: 1, want: 2 })
        ));
    }

    #[test]
    fn metadata_inside_the_in_flight_span_is_not_a_target() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 2),
            custom(3, "e2", "tool-dispatch"),
            result(4, "e3", "call_0"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        assert!(matches!(
            tree.resolve_checkout("e3"),
            Err(CheckoutError::IncompleteBatch { have: 1, want: 2 })
        ));
    }

    #[test]
    fn metadata_after_a_complete_batch_keeps_its_own_target() {
        let entries = vec![
            user(1, None, "hi"),
            assistant_with_calls(2, Some("e1"), 2),
            result(3, "e2", "call_0"),
            result(4, "e3", "call_1"),
            custom(5, "e4", "profile-change"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        assert_eq!(tree.resolve_checkout("e5").unwrap(), "e5");
        assert_eq!(tree.resolve_checkout("e2").unwrap(), "e4");
        assert_eq!(tree.resolve_checkout("e3").unwrap(), "e4");
        assert_eq!(tree.resolve_checkout("e4").unwrap(), "e4");
    }

    #[test]
    fn context_path_starts_at_latest_compaction() {
        let entries = vec![
            user(1, None, "old"),
            entry(
                2,
                Some("e1"),
                EntryKind::Compaction(CompactionData {
                    summary: "s".into(),
                    tokens_before: 10,
                    reason: "auto".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: Vec::new(),
                }),
            ),
            user(3, Some("e2"), "new"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        let ctx = tree.context_path();
        assert_eq!(ctx.len(), 2);
        assert!(ctx[0].is_compaction());
    }

    fn compaction(seq: u64, parent: &str, keep_from: Option<&str>) -> Entry {
        entry(
            seq,
            Some(parent),
            EntryKind::Compaction(CompactionData {
                summary: "s".into(),
                tokens_before: 10,
                reason: "auto".into(),
                thread_id: None,
                keep_from: keep_from.map(str::to_string),
                sources: Vec::new(),
            }),
        )
    }

    #[test]
    fn context_path_replays_the_kept_tail_after_the_summary() {
        let entries = vec![
            user(1, None, "old"),
            user(2, Some("e1"), "recent"),
            assistant_with_calls(3, Some("e2"), 1),
            result(4, "e3", "call_0"),
            compaction(5, "e4", Some("e2")),
            user(6, Some("e5"), "after"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        let ids: Vec<&str> = tree.context_path().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["e5", "e2", "e3", "e4", "e6"]);
    }

    #[test]
    fn a_kept_tail_never_crosses_an_older_compaction() {
        let entries = vec![
            user(1, None, "old"),
            compaction(2, "e1", None),
            user(3, Some("e2"), "mid"),
            compaction(4, "e3", Some("e1")),
            user(5, Some("e4"), "after"),
        ];
        let (tree, _) = SessionTree::from_entries(entries);
        let ids: Vec<&str> = tree.context_path().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["e4", "e5"]);
    }
}
