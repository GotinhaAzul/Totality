//! Parent/child index over session entries: active leaf, branch paths, checkout
//! resolution.

use std::collections::HashMap;
use std::fmt;

use super::entry::{Entry, EntryKind, HookContext, ToolCall};

#[cfg(test)]
std::thread_local! {
    pub(crate) static ENTRY_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default)]
pub struct SessionTree {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    // One slot per entry: building /tree must not rescan the remaining
    // session for every assistant row. Links always point forward.
    batch_child: Vec<BatchChild>,
    // One word per entry: 1-based index of its nearest strict ancestor carrying
    // session-start context. Zero means none. Following these links skips all
    // ordinary entries, including history that a compaction dropped.
    previous_session_start: Vec<usize>,
}

#[derive(Debug)]
enum BatchChild {
    None,
    One(usize),
    Fork,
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
        let index = self.entries.len();
        let parent = entry
            .parent
            .as_ref()
            .and_then(|id| self.index.get(id))
            .copied();
        let previous = parent.map_or(0, |p| {
            if self.session_start_at(p).is_some() {
                p + 1
            } else {
                self.previous_session_start[p]
            }
        });
        self.previous_session_start.push(previous);
        if !entry.is_tree_label()
            && matches!(entry.kind, EntryKind::Custom(_) | EntryKind::ToolResult(_))
            && let Some(parent) = parent
        {
            self.batch_child[parent] = match self.batch_child[parent] {
                BatchChild::None => BatchChild::One(index),
                _ => BatchChild::Fork,
            };
        }
        self.batch_child.push(BatchChild::None);
        self.index.insert(entry.id.clone(), index);
        self.entries.push(entry);
    }

    fn session_start_at(&self, index: usize) -> Option<HookContext<'_>> {
        match &self.entries[index].kind {
            EntryKind::Custom(c) => c.hook_context().filter(|context| context.opens_session()),
            _ => None,
        }
    }

    /// Startup context on the active branch, in replay order. The derived
    /// index is rebuilt by `push` when opening old sessions; no ledger changes.
    pub(crate) fn session_start_contexts(&self) -> Vec<HookContext<'_>> {
        let mut cursor = self
            .active_leaf_id()
            .and_then(|id| self.index.get(&id).copied());
        let mut blocks = Vec::new();
        while let Some(index) = cursor {
            if let Some(context) = self.session_start_at(index) {
                blocks.push(context);
            }
            cursor = self.previous_session_start[index].checked_sub(1);
        }
        blocks.reverse();
        blocks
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
        #[cfg(test)]
        ENTRY_LOOKUPS.set(ENTRY_LOOKUPS.get() + 1);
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

    /// Most recent checkout marker in the session, even after further appends.
    pub fn last_checkout(&self) -> Option<&Entry> {
        self.entries.iter().rev().find(|entry| entry.is_checkout())
    }

    /// Last non-checkout entry in the file.
    pub fn last_entry(&self) -> Option<&Entry> {
        self.entries
            .iter()
            .rev()
            .find(|e| !e.is_checkout() && !e.is_tree_label())
    }

    /// The active leaf: the target of a trailing checkout, else the last
    /// non-checkout entry.
    pub fn active_leaf_id(&self) -> Option<String> {
        match self
            .entries
            .iter()
            .rev()
            .find(|entry| !entry.is_tree_label())
        {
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

    /// The current branch tip, following a trailing checkout to its target.
    pub fn active_leaf(&self) -> Option<&Entry> {
        self.active_leaf_id().and_then(|id| self.get(&id))
    }

    /// Walk the branch backwards without materializing the summarized prefix.
    fn ancestors(&self, id: &str) -> impl Iterator<Item = &Entry> + '_ {
        std::iter::successors(self.get(id), |entry| {
            entry.parent.as_deref().and_then(|parent| self.get(parent))
        })
        .take(self.entries.len().saturating_add(5))
    }

    /// Path from the root to `id` inclusive. Checkout markers never appear.
    pub fn path_to(&self, id: &str) -> Vec<&Entry> {
        let mut path: Vec<_> = self.ancestors(id).collect();
        path.reverse();
        path
    }

    /// Entries that form the provider context: the latest summary, its kept
    /// exchange (if still on this branch), then everything after the summary.
    /// A compacted prefix is never walked unless checking an invalid keep anchor.
    pub fn context_path(&self) -> Vec<&Entry> {
        let Some(leaf) = self.active_leaf_id() else {
            return Vec::new();
        };
        let mut ancestors = self.ancestors(&leaf);
        let mut suffix = Vec::new();
        while let Some(entry) = ancestors.next() {
            let EntryKind::Compaction(compaction) = &entry.kind else {
                suffix.push(entry);
                continue;
            };
            let mut context = vec![entry];
            if let Some(keep) = compaction.keep_from.as_deref() {
                let mut kept = Vec::new();
                for recent in ancestors {
                    if recent.is_compaction() {
                        break;
                    }
                    if recent.replay_in_compacted_tail() {
                        kept.push(recent);
                    }
                    if recent.id == keep {
                        context.extend(kept.into_iter().rev());
                        break;
                    }
                }
            }
            context.extend(suffix.into_iter().rev());
            return context;
        }
        suffix.reverse();
        suffix
    }

    /// Replay grows by a simple suffix only until checkout/fork or compaction
    /// changes the anchor. All entries on the prior path are immutable.
    pub(crate) fn replay_suffix_after(&self, anchor: &str) -> Option<Vec<&Entry>> {
        let leaf = self.active_leaf_id()?;
        let mut suffix = Vec::new();
        for entry in self.ancestors(&leaf) {
            if entry.id == anchor {
                suffix.reverse();
                return Some(suffix);
            }
            if entry.is_compaction() {
                return None;
            }
            suffix.push(entry);
        }
        None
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
        let mut cursor = start;
        loop {
            let next = match self.batch_child[cursor] {
                BatchChild::None => break,
                BatchChild::Fork if pending.is_empty() => break,
                BatchChild::Fork => return Vec::new(),
                BatchChild::One(index) => index,
            };
            if let Some(result) = self.entries[next].tool_result() {
                if !pending.remove(result.call_id.as_str()) {
                    return Vec::new();
                }
                results.push(&self.entries[next]);
            }
            cursor = next;
        }
        results
    }

    /// Change facts follow their result. Stopping on the receipt itself
    /// makes rewind undo the last write while retaining its successful result.
    fn change_boundary<'a>(&'a self, result: &'a Entry) -> Result<&'a Entry, CheckoutError> {
        let mut boundary = result;
        let mut cursor = self.index[&result.id];
        while let BatchChild::One(next) = self.batch_child[cursor] {
            let EntryKind::Custom(custom) = &self.entries[next].kind else {
                break;
            };
            if custom.kind == "fs-change" {
                boundary = &self.entries[next];
            }
            cursor = next;
        }
        // Older checkouts could fork at the receipt, before its change
        // facts. Do not silently roll back to the common ancestor. Only
        // inspect the suffix for this exceptional case, never per UI row.
        if matches!(self.batch_child[cursor], BatchChild::Fork) {
            let mut parents = std::collections::HashSet::from([self.entries[cursor].id.as_str()]);
            for entry in &self.entries[cursor + 1..] {
                if let EntryKind::Custom(custom) = &entry.kind
                    && entry
                        .parent
                        .as_deref()
                        .is_some_and(|id| parents.contains(id))
                {
                    if custom.kind == "fs-change" {
                        return Err(CheckoutError::AmbiguousChanges);
                    }
                    parents.insert(entry.id.as_str());
                }
            }
        }
        Ok(boundary)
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
        let owner = match &entry.kind {
            EntryKind::Session(_) => return Err(CheckoutError::SessionHeader),
            EntryKind::Checkout(_) => return Err(CheckoutError::Marker(target.to_string())),
            EntryKind::Assistant(_) => entry,
            EntryKind::ToolResult(_) | EntryKind::Custom(_) => {
                let Some(owner) = self.batch_owner(target) else {
                    return Ok(target.to_string());
                };
                owner
            }
            _ => return Ok(target.to_string()),
        };
        let Some(calls) = owner
            .assistant()
            .and_then(|a| a.tool_calls.as_deref())
            .filter(|calls| !calls.is_empty())
        else {
            return Ok(target.to_string());
        };
        let results = self.batch_results(&owner.id);
        let last = results.last().copied();
        // Independent metadata (e.g. a suggestion) remains a step of its own.
        // A dispatch or change fact is part of its batch, never a shortcut
        // around an incomplete batch.
        if matches!(&entry.kind, EntryKind::Custom(c) if !matches!(c.kind.as_str(), "tool-dispatch" | "fs-change"))
            && last.is_some_and(|result| entry.seq > result.seq)
        {
            return Ok(target.to_string());
        }
        if results.len() != calls.len() {
            return Err(CheckoutError::IncompleteBatch {
                have: results.len(),
                want: calls.len(),
            });
        }
        let last = last.expect("a complete batch has a result");
        Ok(self.change_boundary(last)?.id.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutError {
    NotFound(String),
    Marker(String),
    SessionHeader,
    AmbiguousChanges,
    IncompleteBatch { have: usize, want: usize },
}

impl fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckoutError::NotFound(id) => write!(f, "entry {id} does not exist"),
            CheckoutError::Marker(id) => write!(f, "entry {id} is a checkout marker, not a step"),
            CheckoutError::SessionHeader => write!(f, "the session header is not a step"),
            CheckoutError::AmbiguousChanges => write!(
                f,
                "ambiguous file changes after the last tool result; choose a completed step on the intended branch"
            ),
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

    /// Generate every cut of one to four mixed read/write calls. Before the
    /// last receipt no batch entry is selectable. Once complete, the latest
    /// persisted receipt or change must be a fixed point for every target.
    #[test]
    fn every_batch_prefix_preserves_ownership_and_checkout_boundaries() {
        for count in 1..=4 {
            for mask in 0..1 << count {
                let mut owner = assistant_with_calls(1, None, count);
                let EntryKind::Assistant(data) = &mut owner.kind else {
                    unreachable!()
                };
                for (i, call) in data.tool_calls.as_mut().unwrap().iter_mut().enumerate() {
                    if mask & (1 << i) != 0 {
                        call.name = "write".into();
                    }
                }
                let mut tree = SessionTree::new();
                tree.push(owner);
                let mut receipts = 0;
                for i in 0..count {
                    let write = mask & (1 << i) != 0;
                    let steps: &[_] = if write {
                        &["tool-dispatch", "result", "fs-change"]
                    } else {
                        &["result"]
                    };
                    for step in steps {
                        let seq = tree.len() as u64 + 1;
                        let parent = &tree.last().unwrap().id;
                        let next = if *step == "result" {
                            receipts += 1;
                            result(seq, parent, &format!("call_{i}"))
                        } else {
                            custom(seq, parent, step)
                        };
                        tree.push(next);
                        let last = tree.last().unwrap();
                        let expected = if receipts == count {
                            Ok(last.id.clone())
                        } else {
                            Err(CheckoutError::IncompleteBatch {
                                have: receipts,
                                want: count,
                            })
                        };
                        for target in tree.entries() {
                            assert_eq!(
                                tree.resolve_checkout(&target.id),
                                expected,
                                "calls={count} writes={mask:b} cut={seq} target={}",
                                target.id
                            );
                            if target.is_tool_result() {
                                assert_eq!(tree.owner_of_result(&target.id).as_deref(), Some("e1"));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dispatch_and_changes_cannot_split_an_interrupted_batch() {
        let (mut tree, _) = SessionTree::from_entries(vec![
            assistant_with_calls(1, None, 2),
            result(2, "e1", "call_0"),
            custom(3, "e2", "fs-change"),
            custom(4, "e3", "tool-dispatch"),
        ]);
        for target in ["e3", "e4"] {
            assert_eq!(
                tree.resolve_checkout(target),
                Err(CheckoutError::IncompleteBatch { have: 1, want: 2 })
            );
        }
        tree.push(result(5, "e4", "call_1"));
        tree.push(custom(6, "e5", "fs-change"));
        tree.push(custom(7, "e6", "fs-change"));
        tree.push(custom(8, "e7", "profile-change"));
        for target in ["e1", "e2", "e3", "e4", "e5", "e6", "e7"] {
            assert_eq!(tree.resolve_checkout(target).unwrap(), "e7");
        }
        assert_eq!(tree.resolve_checkout("e8").unwrap(), "e8");
    }

    #[test]
    fn a_fork_after_all_changes_does_not_hide_the_completed_step() {
        let (mut tree, _) = SessionTree::from_entries(vec![
            assistant_with_calls(1, None, 1),
            result(2, "e1", "call_0"),
            custom(3, "e2", "fs-change"),
            custom(4, "e3", "prompt-state"),
            custom(5, "e3", "rewind"),
        ]);
        assert_eq!(tree.resolve_checkout("e1").unwrap(), "e3");
        // A legacy branch before even one additional change is ambiguous.
        tree.push(custom(6, "e4", "fs-change"));
        assert_eq!(
            tree.resolve_checkout("e1"),
            Err(CheckoutError::AmbiguousChanges)
        );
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
                    note: None,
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
                note: None,
            }),
        )
    }

    #[test]
    fn startup_context_index_tracks_checkouts_and_rebuilds_from_the_ledger() {
        let hook = |seq, parent, event, text| {
            entry(
                seq,
                parent,
                EntryKind::Custom(
                    CustomData::new("hook-context")
                        .with("event", event)
                        .with("text", text),
                ),
            )
        };
        let mut tree = SessionTree::new();
        for entry in [
            hook(1, None, "session_start", "shared"),
            user(2, Some("e1"), "fork here"),
            hook(3, Some("e2"), "session_start", "left"),
            compaction(4, "e3", None),
            checkout(5, "e2"),
            hook(6, Some("e2"), "user_prompt", "not startup"),
            hook(7, Some("e6"), "session_start", "right"),
            compaction(8, "e7", None),
            compaction(9, "e8", None),
        ] {
            tree.push(entry);
        }
        let blocks = |tree: &SessionTree| {
            tree.session_start_contexts()
                .iter()
                .map(|context| context.block())
                .collect::<Vec<_>>()
        };
        let right = [
            "[hook context: hook]\nshared",
            "[hook context: hook]\nright",
        ];
        assert_eq!(blocks(&tree), right);
        let (mut reopened, warnings) = SessionTree::from_entries(tree.entries().to_vec());
        assert!(warnings.is_empty());
        assert_eq!(blocks(&reopened), right);
        reopened.push(checkout(10, "e4"));
        assert_eq!(
            blocks(&reopened),
            ["[hook context: hook]\nshared", "[hook context: hook]\nleft"]
        );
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
    fn context_path_ignores_a_keep_anchor_on_a_sibling_branch() {
        let (tree, warnings) = SessionTree::from_entries(vec![
            user(1, None, "root"),
            user(2, Some("e1"), "sibling"),
            user(3, Some("e1"), "active"),
            compaction(4, "e3", Some("e2")),
            user(5, Some("e4"), "after"),
        ]);
        assert!(warnings.is_empty());
        let ids: Vec<_> = tree.context_path().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["e4", "e5"]);
    }

    #[test]
    fn context_path_follows_checkout_to_the_right_compaction() {
        let (tree, warnings) = SessionTree::from_entries(vec![
            user(1, None, "root"),
            user(2, Some("e1"), "kept"),
            compaction(3, "e2", Some("e2")),
            user(4, Some("e3"), "after"),
            compaction(5, "e4", None),
            checkout(6, "e4"),
        ]);
        assert!(warnings.is_empty());
        let ids: Vec<_> = tree.context_path().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["e3", "e2", "e4"]);
        assert_eq!(tree.path_to("e4").len(), 4);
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
