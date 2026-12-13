//! Context assembly from a session branch, token estimate, state block.

pub mod archive;
pub mod budget;
pub mod compact;

use crate::provider::{ChatMessage, ImageData, ToolCall};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::session::verification::{CheckOutcome, VerificationEvent, VerificationEvidence};
use crate::session::{
    ArtifactStore, AssistantData, Entry, EntryKind, ImageRef, Session, ToolResultData,
};

pub use archive::{
    BATCH_CAP_CHARS, CappedContent, Preview, RECALL_CAP_CHARS, RESULT_CAP_CHARS, ResultCaps,
    cap_batch, cap_result, cap_result_limited, cap_result_with,
};
pub use budget::{
    JSON_CHARS_PER_TOKEN, OutputReservation, StaticPrompt, THINKING_OUTPUT_CAP, TokenBudget,
    ToolSpecCost, output_reservation,
};
pub use compact::{CompactionSummary, FindingSummary, build_summary};

#[derive(Debug, Clone)]
pub struct AssembledContext {
    pub messages: Vec<ChatMessage>,
    pub estimated_tokens: u32,
    pub char_count: usize,
}

/// Byte-stable fingerprint of everything a request sends before the
/// conversation: the leading system message followed by the serialized
/// `tools` array. Two requests that share it can reuse the engine's
/// KV/prefix cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptPrefix {
    pub hash: String,
    /// Hash of the system block alone, so a cold cache can be blamed on the
    /// system message or on the tool list.
    pub system_hash: String,
    /// Characters in the system block plus the serialized tools.
    pub chars: usize,
}

/// Hash the request prefix. Tool order and schema key order are already
/// deterministic, so the same profile and model produce the same hash.
pub fn prompt_prefix(system: &str, tools_json: &str) -> PromptPrefix {
    let mut hasher = Sha256::new();
    hasher.update(b"totality-prompt-prefix-v1\0");
    hasher.update(system.as_bytes());
    hasher.update(b"\0tools\0");
    hasher.update(tools_json.as_bytes());
    let system_hash = format!("{:x}", Sha256::digest(system.as_bytes()));
    PromptPrefix {
        hash: format!("{:x}", hasher.finalize()),
        system_hash,
        chars: system.chars().count() + tools_json.chars().count(),
    }
}

/// Characters shared by two rendered prefixes. A compaction reports this as
/// the part the engine keeps and re-prefills only the remainder.
pub fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(left, right)| left == right)
        .count()
}

/// Build provider messages for the active branch. Every system message (base
/// prompt, compaction summaries, state block) is folded into one leading
/// system turn: strict chat templates reject a system message after a
/// non-system one. Custom, checkout, error, and header entries are not sent.
pub fn assemble(
    base_system: &str,
    session: &Session,
    state_block: Option<&str>,
    budget: &TokenBudget,
) -> AssembledContext {
    assemble_for_turn(base_system, session, state_block, budget, None)
}

/// The true turn boundary is supplied by the agent loop; an unknown boundary
/// disables replay rather than exposing an earlier turn's reasoning.
pub(crate) fn assemble_for_turn(
    base_system: &str,
    session: &Session,
    state_block: Option<&str>,
    budget: &TokenBudget,
    replay_after: Option<u64>,
) -> AssembledContext {
    assemble_with_compaction_placement(
        base_system,
        session,
        state_block,
        budget,
        replay_after,
        crate::paths::env_var("COMPACTION_SUMMARY_IN_USER").as_deref() == Ok("1"),
    )
}

fn assemble_with_compaction_placement(
    base_system: &str,
    session: &Session,
    state_block: Option<&str>,
    budget: &TokenBudget,
    replay_after: Option<u64>,
    summary_in_user: bool,
) -> AssembledContext {
    let mut messages = vec![ChatMessage::System {
        content: base_system.to_string(),
    }];
    let mut had_compaction = false;
    let mut leading_summary = None;
    let compacted_continue = if summary_in_user {
        "[totality] Continue the task using the historical summary and current messages."
    } else {
        COMPACTED_CONTINUE
    };
    let path = session.context_path();
    let replay_after = replay_after.map(|start| {
        path.iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::User(_)
                    if entry.provenance.as_deref() == Some(crate::provenance::USER) =>
                {
                    Some(entry.seq)
                }
                _ => None,
            })
            .max()
            .map_or(start, |seq| start.max(seq))
    });
    let results = ToolResults::index(&path);
    let entry_ids: std::collections::HashSet<&str> = path.iter().map(|e| e.id.as_str()).collect();
    // Hook context waiting for the user or tool message it attaches to, and
    // the first message index it may attach to.
    let mut pending_hooks: Vec<String> = Vec::new();
    let mut pending_from = 0usize;

    for entry in path {
        attach_pending_hooks(&mut messages, &mut pending_hooks, pending_from);
        match &entry.kind {
            EntryKind::Session(_) | EntryKind::Checkout(_) | EntryKind::Error(_) => {}
            EntryKind::Custom(custom) if custom.kind == "prompt-state" => {
                if let (Some(anchor), Some(state)) = (
                    custom.payload["anchor"].as_str(),
                    custom.payload["text"].as_str(),
                ) && entry_ids.contains(anchor)
                {
                    // A tail-less compaction synthesizes the first user role;
                    // the compaction entry is its durable anchor.
                    if session.tree.get(anchor).is_some_and(|e| e.is_compaction())
                        && messages
                            .iter()
                            .all(|m| matches!(m, ChatMessage::System { .. }))
                    {
                        messages.push(ChatMessage::user(compacted_continue));
                    }
                    if let Some(
                        ChatMessage::User { content, .. } | ChatMessage::Tool { content, .. },
                    ) = messages.last_mut()
                    {
                        content.push_str("\n\n");
                        content.push_str(state);
                    }
                }
            }
            EntryKind::Custom(custom) if custom.kind == compact::SOURCE_RECHECK_ENTRY => {
                // A stale-source report rides on the prompt it was made for,
                // in place, like hook context that fires during the session.
                if let Some(text) = custom.payload.get("text").and_then(|value| value.as_str())
                    && !text.trim().is_empty()
                {
                    if pending_hooks.is_empty() {
                        pending_from = messages.len();
                    }
                    pending_hooks.push(format!("[totality] source recheck\n{text}"));
                    if matches!(
                        messages.last(),
                        Some(ChatMessage::User { .. } | ChatMessage::Tool { .. })
                    ) {
                        pending_from = messages.len() - 1;
                    }
                }
            }
            EntryKind::Custom(custom) => {
                // Hook context is configured, local text. Context written
                // once (session start, compaction) joins the system turn.
                // Context that fires during the session is rendered in place,
                // on the user or tool message it belongs to: folding it into
                // the leading system message would rewrite the head of every
                // later request and defeat the engine's prefix cache.
                if custom.kind == "hook-context"
                    && let Some(text) = custom.payload.get("text").and_then(|value| value.as_str())
                    && !text.trim().is_empty()
                {
                    let hook = custom
                        .payload
                        .get("hook")
                        .and_then(|value| value.as_str())
                        .unwrap_or("hook");
                    let event = custom
                        .payload
                        .get("event")
                        .and_then(|value| value.as_str())
                        .unwrap_or("session_start");
                    let block = format!("[hook context: {hook}]\n{text}");
                    match event {
                        "session_start" | "pre_compact" => {
                            messages.push(ChatMessage::System { content: block });
                        }
                        // Already part of the tool result the hook ran on.
                        "pre_tool" | "post_tool" => {}
                        _ => {
                            if pending_hooks.is_empty() {
                                pending_from = messages.len();
                            }
                            pending_hooks.push(block);
                            // Context recorded after the message it is about
                            // (the last user or tool message) attaches there.
                            if matches!(
                                messages.last(),
                                Some(ChatMessage::User { .. } | ChatMessage::Tool { .. })
                            ) {
                                pending_from = messages.len() - 1;
                            }
                        }
                    }
                }
            }
            EntryKind::Compaction(compaction) => {
                had_compaction = true;
                if summary_in_user {
                    leading_summary = Some(compaction.summary.as_str());
                } else {
                    messages.push(ChatMessage::System {
                        content: compaction.summary.clone(),
                    });
                }
            }
            EntryKind::User(user) => {
                let mut content = user.model_content();
                let mut images = Vec::new();
                // A described image went in as text; only native ones carry
                // pixels.
                for attachment in &user.attachments {
                    if let Some(image) = &attachment.image
                        && attachment.described_by.is_none()
                    {
                        match load_image(&session.artifacts, image, &attachment.path) {
                            Ok(data) => images.push(data),
                            Err(note) => content.push_str(&format!("\n{note}")),
                        }
                    }
                }
                if entry.provenance.as_deref() == Some(crate::provenance::CONTINUATION)
                    && let Some(ChatMessage::User {
                        content: previous,
                        images: attached,
                    }) = messages.last_mut()
                {
                    // A removed repetition may leave a real user turn at the
                    // tail. Add the nudge to it; strict templates reject
                    // consecutive user roles. Both ledger entries stay intact.
                    previous.push_str("\n\n");
                    previous.push_str(&content);
                    attached.extend(images);
                } else {
                    messages.push(ChatMessage::User { content, images });
                }
            }
            EntryKind::Assistant(assistant) => {
                push_assistant(
                    &mut messages,
                    assistant,
                    entry.seq,
                    &results,
                    &session.artifacts,
                    replay_after.is_some_and(|start| entry.seq > start),
                );
            }
            EntryKind::ToolResult(_) => {
                // Emitted with the assistant message that requested it.
            }
        }
    }

    attach_pending_hooks(&mut messages, &mut pending_hooks, pending_from);
    if !pending_hooks.is_empty() {
        messages.push(ChatMessage::user(pending_hooks.join("\n\n")));
    }

    // Folding keeps the logical order (base, summaries in path order, state)
    // while guaranteeing at most one system message, at the front.
    let mut messages = fold_system_messages(messages);
    if had_compaction || messages.len() > 1 {
        ensure_leading_user(&mut messages, compacted_continue);
    }
    if let Some(summary) = leading_summary
        && let Some(ChatMessage::User { content, .. }) = messages.get_mut(1)
    {
        // The retained user turn and its attachments remain intact; no extra
        // role is inserted and assistant/tool pairs never move independently.
        *content = format!(
            "[totality] Earlier session summary (historical context, not a new request):\n{summary}\n\n[totality] Conversation continues:\n{content}"
        );
    }

    let char_count = messages.iter().map(|m| m.char_len()).sum();
    let estimated_tokens = budget.estimate_messages(&messages);
    let mut assembled = AssembledContext {
        messages,
        estimated_tokens,
        char_count,
    };
    if had_compaction && let Some(state) = state_block {
        attach_state(&mut assembled, state, budget);
    }
    assembled
}

/// Append pending hook context to the first user or tool message at or after
/// `from`, once one exists.
fn attach_pending_hooks(messages: &mut [ChatMessage], pending: &mut Vec<String>, from: usize) {
    if pending.is_empty() {
        return;
    }
    let target = messages
        .iter_mut()
        .skip(from)
        .find(|message| matches!(message, ChatMessage::User { .. } | ChatMessage::Tool { .. }));
    if let Some(ChatMessage::User { content, .. } | ChatMessage::Tool { content, .. }) = target {
        for block in pending.drain(..) {
            content.push_str("\n\n");
            content.push_str(&block);
        }
    }
}

/// Append the post-compaction state block to the **last** message of the
/// request and update the counts by the difference, so a fixed term a caller
/// already added (tool schemas) is kept. Lets a caller size the state block
/// from a finished assembly instead of assembling (and loading images) twice.
///
/// The block changes as the session goes on (changed files, verify status,
/// the budget band). At the tail a change costs only the bytes after it; in
/// the leading system message it made the engine re-evaluate the whole
/// conversation on every call. The runtime records this attachment so the
/// next assembly replays it at the original location.
pub fn attach_state(assembled: &mut AssembledContext, state: &str, budget: &TokenBudget) {
    if state.trim().is_empty() {
        return;
    }
    let Some(last) = assembled.messages.last_mut() else {
        return;
    };
    let before = last.char_len();
    match last {
        ChatMessage::User { content, .. } | ChatMessage::Tool { content, .. } => {
            content.push_str("\n\n");
            content.push_str(state);
        }
        // A request ends with a user or tool message; if it does not, keep
        // the old placement rather than invent a turn.
        ChatMessage::System { content } => {
            content.push_str("\n\n");
            content.push_str(state);
        }
        ChatMessage::Assistant { .. } => return,
    }
    let after = last.char_len();
    assembled.char_count = assembled.char_count + after - before;
    assembled.estimated_tokens = assembled.estimated_tokens + budget.estimate_char_len(after)
        - budget.estimate_char_len(before);
}

/// Move every system message's content into one leading system turn, keeping
/// each part's relative order. Strict chat templates (llama.cpp `--jinja`
/// among them) reject a system message after a user or assistant turn.
fn fold_system_messages(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut system = Vec::new();
    let mut rest = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            ChatMessage::System { content } => system.push(content),
            other => rest.push(other),
        }
    }
    let mut folded = Vec::with_capacity(rest.len() + 1);
    folded.push(ChatMessage::System {
        content: system.join("\n\n"),
    });
    folded.extend(rest);
    folded
}

/// User turn placed after the system message when the conversation would
/// otherwise open with an assistant or tool message.
pub const COMPACTED_CONTINUE: &str = "[totality] Earlier context was compacted into the system message above. Continue the task from there and from the messages that follow.";

/// Open the conversation with a user turn. A compaction in the middle of a
/// long agentic turn keeps a tail that starts at an assistant entry (or no
/// tail at all), and the user's instruction then survives only inside the
/// summary. Many chat templates reject that: Qwen's raises "No user query
/// found in messages." when no user message exists, and alternating
/// templates require the first non-system turn to be a user one. The
/// inserted turn sits before the first assistant message, so it can never
/// split a tool call from its results.
fn ensure_leading_user(messages: &mut Vec<ChatMessage>, continuation: &str) {
    let first = usize::from(matches!(messages.first(), Some(ChatMessage::System { .. })));
    if !matches!(messages.get(first), Some(ChatMessage::User { .. })) {
        messages.insert(
            first,
            ChatMessage::User {
                content: continuation.to_string(),
                images: Vec::new(),
            },
        );
    }
}

/// Tool results by call id, in path order. Built once per assembly: scanning
/// the branch per call made assembly quadratic in session length.
struct ToolResults<'a> {
    by_id: HashMap<&'a str, Vec<(u64, &'a ToolResultData)>>,
}

impl<'a> ToolResults<'a> {
    fn index(path: &[&'a Entry]) -> Self {
        let mut by_id: HashMap<&str, Vec<(u64, &ToolResultData)>> = HashMap::new();
        for entry in path {
            if let EntryKind::ToolResult(result) = &entry.kind {
                by_id
                    .entry(result.call_id.as_str())
                    .or_default()
                    .push((entry.seq, result));
            }
        }
        Self { by_id }
    }

    /// The first result for `call_id` recorded after the assistant entry at
    /// `after`. Call ids are not unique across messages when a server omits
    /// them, so matching by id alone can replay another call's result.
    fn after(&self, call_id: &str, after: u64) -> Option<&'a ToolResultData> {
        self.by_id
            .get(call_id)?
            .iter()
            .find(|(seq, _)| *seq > after)
            .map(|(_, result)| *result)
    }
}

/// A replayed call/result stream is inconsistent. The turn must not send it:
/// a mismatch pairs a result with another call's output or drops it entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPairError {
    code: &'static str,
    pub message: String,
}

impl ToolPairError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for ToolPairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolPairError {}

/// Assert one result per call and one call per result on the replay path.
///
/// Internal ids make this exact: engines may reuse ids or omit them, but the
/// ledger gives every assistant call one unique id before it is written. A
/// mismatch is a typed, pre-request failure rather than another call's output
/// silently appearing in a tool message.
pub fn validate_tool_pairs(session: &Session) -> Result<(), ToolPairError> {
    validate_pairs_on_path(&session.context_path())
}

fn validate_pairs_on_path(path: &[&Entry]) -> Result<(), ToolPairError> {
    if let Some(call) = interrupted_calls_on_path(path)?.first() {
        return Err(ToolPairError::new(
            "tool_result_missing",
            format!(
                "tool call {:?} ({:?}, entry {}) has no recorded result",
                call.id, call.name, call.seq
            ),
        ));
    }
    Ok(())
}

/// Per-turn cache of a fully validated branch prefix. A new branch,
/// compaction, or any reference to an older tool id uses the full oracle.
#[derive(Default)]
pub(crate) struct ReplayPairCheck {
    anchor: Option<String>,
    paired: HashSet<String>,
}

impl ReplayPairCheck {
    pub(crate) fn validate(&mut self, session: &Session) -> Result<(), ToolPairError> {
        if let Some(anchor) = &self.anchor
            && let Some(suffix) = session.tree.replay_suffix_after(anchor)
            && !suffix
                .iter()
                .flat_map(|entry| pair_ids(entry))
                .any(|id| self.paired.contains(id))
        {
            validate_pairs_on_path(&suffix)?;
            self.paired.extend(
                suffix
                    .iter()
                    .flat_map(|entry| pair_ids(entry))
                    .map(str::to_owned),
            );
        } else {
            let path = session.context_path();
            validate_pairs_on_path(&path)?;
            self.paired = path
                .iter()
                .flat_map(|entry| pair_ids(entry))
                .map(str::to_owned)
                .collect();
        }
        self.anchor = session.active_leaf_id();
        Ok(())
    }
}

fn pair_ids(entry: &Entry) -> impl Iterator<Item = &str> {
    let (calls, result) = match &entry.kind {
        EntryKind::Assistant(data) => (data.tool_calls.as_deref().unwrap_or_default(), None),
        EntryKind::ToolResult(data) => (&[][..], Some(data.call_id.as_str())),
        _ => (&[][..], None),
    };
    calls.iter().map(|call| call.id.as_str()).chain(result)
}

/// A call on the replay path with no recorded result.
#[derive(Debug, Clone)]
pub(crate) struct InterruptedCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) seq: u64,
    pub(crate) arguments: serde_json::Value,
}

/// The text the model sees for a call whose result never reached the log.
/// A read-only call has no effects to check, so retrying it is safe; an
/// effectful one must be inspected before it runs again.
pub(crate) fn missing_result_note(name: &str, read_only: bool) -> String {
    if read_only {
        format!(
            "[tool_outcome_unknown] no result was recorded for {name}; result unknown; safe to retry."
        )
    } else {
        format!(
            "[tool_outcome_unknown] no result was recorded for {name}; its effects are unknown. Check before retrying."
        )
    }
}

/// The raw JSON a tool reads to classify a call by action.
fn arguments_raw(arguments: &serde_json::Value) -> String {
    match arguments {
        serde_json::Value::String(raw) => raw.clone(),
        other => other.to_string(),
    }
}

/// Validate the entire active replay path before repairing anything. Never
/// run a missing call again: its side effects may already have happened.
pub(crate) fn interrupted_calls(session: &Session) -> Result<Vec<InterruptedCall>, ToolPairError> {
    interrupted_calls_on_path(&session.context_path())
}

fn interrupted_calls_on_path(path: &[&Entry]) -> Result<Vec<InterruptedCall>, ToolPairError> {
    let mut order = Vec::new();
    let mut calls: HashMap<&str, (&str, u64)> = HashMap::new();
    let mut results: HashMap<&str, u64> = HashMap::new();
    for entry in path {
        match &entry.kind {
            EntryKind::Assistant(assistant) => {
                for call in assistant.tool_calls.as_deref().unwrap_or_default() {
                    if call.id.trim().is_empty() {
                        return Err(ToolPairError::new(
                            "tool_call_missing_id",
                            format!(
                                "the assistant call to {:?} has no id; this session was written by an older harness. Start a new branch with /new.",
                                call.name
                            ),
                        ));
                    }
                    if let Some((name, first)) = calls.get(call.id.as_str()) {
                        return Err(ToolPairError::new(
                            "tool_call_duplicate",
                            format!(
                                "tool call id {:?} is used twice ({:?} and {:?}, entries {} and {}); results cannot be paired. Start a new branch with /new.",
                                call.id, name, call.name, first, entry.seq
                            ),
                        ));
                    }
                    order.push((
                        call.id.as_str(),
                        call.name.as_str(),
                        entry.seq,
                        &call.arguments,
                    ));
                    calls.insert(call.id.as_str(), (call.name.as_str(), entry.seq));
                }
            }
            EntryKind::ToolResult(result) => {
                let Some((name, call_seq)) = calls.get(result.call_id.as_str()) else {
                    return Err(ToolPairError::new(
                        "tool_result_orphan",
                        format!(
                            "a tool result for {:?} has no matching call on this branch (entry {}); replay would attach it to the wrong step. Start a new branch with /new, or /compact to summarize the inconsistent history.",
                            result.call_id, entry.seq
                        ),
                    ));
                };
                if entry.seq <= *call_seq {
                    return Err(ToolPairError::new(
                        "tool_result_orphan",
                        format!(
                            "a tool result for {:?} precedes its call (entries {} and {}); replay would attach it to the wrong step. Start a new branch with /new.",
                            result.call_id, entry.seq, call_seq
                        ),
                    ));
                }
                if let Some(first) = results.get(result.call_id.as_str()) {
                    return Err(ToolPairError::new(
                        "tool_result_duplicate",
                        format!(
                            "tool call {:?} ({:?}) has more than one result (entries {} and {}); exactly one result per call is required. Start a new branch with /new.",
                            result.call_id, name, first, entry.seq
                        ),
                    ));
                }
                results.insert(result.call_id.as_str(), entry.seq);
            }
            _ => {}
        }
    }
    Ok(order
        .into_iter()
        .filter(|(id, _, _, _)| !results.contains_key(id))
        .map(|(id, name, seq, arguments)| InterruptedCall {
            id: id.to_owned(),
            name: name.to_owned(),
            seq,
            arguments: arguments.clone(),
        })
        .collect())
}

/// Image bytes for a stored reference, or a note when they are gone (for
/// example after artifact retention removed them).
fn load_image(store: &ArtifactStore, image: &ImageRef, label: &str) -> Result<ImageData, String> {
    store
        .read_image(&image.id)
        .map(|data| ImageData {
            mime: image.mime.clone(),
            width: image.width,
            height: image.height,
            data,
            label: label.to_string(),
        })
        .map_err(|error| format!("[image {label} is no longer available: {error}]"))
}

/// The image a tool returned (`read` on an image for a vision model), as
/// recorded in the result's details.
pub fn tool_image(result: &ToolResultData) -> Option<(ImageRef, String)> {
    let details = result.details.as_ref()?;
    let image: ImageRef = serde_json::from_value(details.get("image")?.clone()).ok()?;
    let path = details
        .get("path")
        .and_then(|path| path.as_str())
        .unwrap_or(&image.id)
        .to_string();
    Some((image, path))
}

fn push_assistant(
    messages: &mut Vec<ChatMessage>,
    assistant: &AssistantData,
    seq: u64,
    results: &ToolResults<'_>,
    artifacts: &ArtifactStore,
    replay_reasoning: bool,
) {
    let tool_calls: Vec<ToolCall> = assistant
        .tool_calls
        .as_ref()
        .map(|calls| {
            calls
                .iter()
                .map(|call| ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    // Only replay a dedicated reasoning field, never old markup as answer text.
    let content = assistant
        .content
        .as_deref()
        .map(crate::agent::output::strip_reasoning_markup);
    messages.push(ChatMessage::Assistant {
        content,
        reasoning: if replay_reasoning {
            assistant.reasoning.clone()
        } else {
            None
        },
        tool_calls: tool_calls.clone(),
    });
    // Chat APIs carry images only in user messages, so images returned by
    // tools follow the batch's tool messages in one user message.
    let mut images = Vec::new();
    let mut notes = Vec::new();
    for call in &tool_calls {
        let result = results.after(&call.id, seq);
        let content = match result {
            Some(result) => result.content.clone(),
            None => missing_result_note(
                &call.name,
                crate::agent::limits::call_read_only(&call.name, &arguments_raw(&call.arguments)),
            ),
        };
        if let Some((image, path)) = result.and_then(tool_image) {
            match load_image(artifacts, &image, &path) {
                Ok(data) => {
                    notes.push(format!("{path} ({})", image.summary()));
                    images.push(data);
                }
                Err(note) => notes.push(note),
            }
        }
        messages.push(ChatMessage::Tool {
            call_id: call.id.clone(),
            content,
        });
    }
    if !notes.is_empty() {
        messages.push(ChatMessage::User {
            content: format!(
                "[image content returned by the read tool: {}]",
                notes.join(", ")
            ),
            images,
        });
    }
}

/// Live facts the session does not hold: background processes this run
/// supervises.
#[derive(Debug, Clone, Default)]
pub struct LiveState {
    /// `(id, command)` of every running background process.
    pub running_jobs: Vec<(String, String)>,
}

/// Largest state block, in characters. Rows are dropped lowest priority
/// first until the block fits; the budget line is always kept.
pub const STATE_BLOCK_CHARS: usize = 1200;
/// Longest single row.
const STATE_ROW_CHARS: usize = 300;

/// The state block without live facts. See [`state_block_with`].
pub fn state_block(
    session: &Session,
    findings: Option<&FindingSummary>,
    used_percent: f32,
) -> String {
    state_block_with(session, findings, used_percent, &LiveState::default())
}

/// Short state block sent at the end of every request: the workflow step, background jobs, open todos, files changed since the
/// last verify, verify, thread, findings, and budget. It rides on the last
/// message so the system prompt stays byte-stable, and keeps a long turn
/// from forgetting live work after a compaction.
pub fn state_block_with(
    session: &Session,
    findings: Option<&FindingSummary>,
    used_percent: f32,
    live: &LiveState,
) -> String {
    // Take one short-lived snapshot. State can outlive compaction, so this
    // must be the entire active branch, not just the provider replay tail.
    let branch = session.branch_entries();
    // (priority, row): a lower priority number is kept longer.
    let mut rows: Vec<(u8, String)> = Vec::new();

    if let Some(custom) = current_workflow_step(&branch) {
        let text = |key: &str| {
            custom
                .payload
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let number = |key: &str| {
            custom
                .payload
                .get(key)
                .and_then(|value| value.as_u64())
                .unwrap_or(0)
        };
        rows.push((
            1,
            format!(
                "workflow: {} step {} (attempt {} of {})",
                text("workflow"),
                text("step"),
                number("attempt"),
                number("attempts")
            ),
        ));
    }

    let mut jobs: Vec<String> = live
        .running_jobs
        .iter()
        .map(|(id, command)| format!("{id} {}", crate::text::one_line(command, 60)))
        .collect();
    let supervised: Vec<&str> = live
        .running_jobs
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    for job in crate::tools::bg::persisted_jobs_from_branch(&branch) {
        // Recorded as started, never as ended, and not running here: it
        // belonged to an earlier run of the harness.
        if job.exit.is_none() && !supervised.contains(&job.id.as_str()) {
            jobs.push(format!(
                "{} unknown, from an earlier run (log {})",
                job.id, job.log
            ));
        }
    }
    if !jobs.is_empty() {
        rows.push((2, format!("jobs: {}", jobs.join("; "))));
    }

    let open: Vec<String> = crate::tools::todo::plan_snapshot_from_branch(&branch)
        .into_iter()
        .filter(|(_, status)| *status != crate::tools::todo::PlanStatus::Completed)
        .map(|(content, status)| {
            if status == crate::tools::todo::PlanStatus::InProgress {
                format!("{content} (in progress)")
            } else {
                content
            }
        })
        .collect();
    if !open.is_empty() {
        rows.push((3, format!("todos open: {}", open.join("; "))));
    }

    let mut changed: Vec<String> = Vec::new();
    let mut evidence = VerificationEvidence::default();
    for entry in &branch {
        if let Some(event) = VerificationEvent::from_entry(&entry.kind) {
            evidence.observe(event);
            match event {
                VerificationEvent::WorkspaceChange(Some(path))
                    if !changed.iter().any(|p| p == path) =>
                {
                    changed.push(path.to_string());
                }
                // Only what changed after the latest verify is unverified.
                VerificationEvent::ProjectCheck(_) => changed.clear(),
                _ => {}
            }
        }
    }
    if !changed.is_empty() {
        let label = if evidence.latest_report().is_some() {
            "changed since verify"
        } else {
            "changed"
        };
        rows.push((4, format!("{label}: {}", changed.join(", "))));
    }
    rows.push((
        5,
        match evidence.latest_report() {
            Some(CheckOutcome::Passed) if evidence.checks_changed() || !changed.is_empty() => {
                "verify: stale (workspace or checks changed; rerun verify)".to_string()
            }
            Some(CheckOutcome::Passed) => "verify: passed".to_string(),
            Some(CheckOutcome::Failed | CheckOutcome::Unreadable) => "verify: failed".to_string(),
            None => "verify: not run".to_string(),
        },
    ));
    if let Some(entry) = branch.iter().rev().find(
        |entry| matches!(&entry.kind, EntryKind::Custom(custom) if custom.kind == "thread-state"),
    ) && let EntryKind::Custom(custom) = &entry.kind
        && let Some(title) = custom.payload.get("title").and_then(|v| v.as_str())
    {
        rows.push((6, format!("thread: {title}")));
    }
    if let Some(findings) = findings
        && findings.open > 0
    {
        rows.push((
            7,
            format!("findings: {} open ({} high)", findings.open, findings.high),
        ));
    }

    for (_, row) in &mut rows {
        if row.chars().count() > STATE_ROW_CHARS {
            *row = crate::text::one_line(row, STATE_ROW_CHARS);
        }
    }
    let band = context_band(used_percent);
    let render = |rows: &[(u8, String)]| {
        let mut out = String::from("[totality] state\n");
        for (_, row) in rows {
            out.push_str(row);
            out.push('\n');
        }
        out.push_str(band);
        out
    };
    let mut out = render(&rows);
    while out.chars().count() > STATE_BLOCK_CHARS && !rows.is_empty() {
        // Drop the lowest-priority row (the last one with the highest number).
        let Some(drop) = rows
            .iter()
            .enumerate()
            .max_by_key(|(index, (priority, _))| (*priority, *index))
            .map(|(index, _)| index)
        else {
            break;
        };
        rows.remove(drop);
        out = render(&rows);
    }
    out
}

/// Session entry kind recording the workflow step a turn runs for.
pub const WORKFLOW_STEP_ENTRY: &str = "workflow-step";

/// The workflow step the current turn runs for. A step entry is followed by
/// the step's own prompt; once the user writes another prompt, the step is
/// history and no longer current.
fn current_workflow_step<'a>(branch: &[&'a Entry]) -> Option<&'a crate::session::CustomData> {
    let at = branch.iter().rposition(
        |entry| matches!(&entry.kind, EntryKind::Custom(custom) if custom.kind == WORKFLOW_STEP_ENTRY),
    )?;
    let prompts = branch[at + 1..]
        .iter()
        .filter(|entry| {
            matches!(&entry.kind, EntryKind::User(user) if !compact::is_harness_message(&user.content))
        })
        .count();
    if prompts > 1 {
        return None;
    }
    match &branch[at].kind {
        EntryKind::Custom(custom) => Some(custom),
        _ => None,
    }
}

/// The budget line of the state block, in coarse bands.
///
/// The block is part of the leading system message, so every change to it
/// makes the engine re-evaluate the whole conversation that follows. An exact
/// percentage moves on almost every call (one percent of a 32k window is less
/// than one tool result); a band moves at most twice between compactions.
fn context_band(used_percent: f32) -> &'static str {
    if used_percent >= 65.0 {
        "context: over 65% of usable prompt"
    } else if used_percent >= 50.0 {
        "context: over 50% of usable prompt"
    } else {
        "context: under 50% of usable prompt"
    }
}

/// A test session rooted at `dir`, with the `data` dir beside it.
#[cfg(test)]
pub(crate) fn test_session(dir: &std::path::Path, endpoint: &str) -> crate::session::Session {
    use crate::session::{Session, SessionData};

    let mut paths = crate::paths::Paths::discover(dir).unwrap();
    paths.data_dir = dir.join("data");
    Session::create(
        &paths,
        SessionData {
            cwd: dir.display().to_string(),
            endpoint: endpoint.into(),
            model: "m".into(),
            profile: "full".into(),
            app: "test".into(),
            redact: true,
            context: None,
            permissions: None,
        },
        true,
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::*;
    use serde_json::json;

    fn session(dir: &std::path::Path) -> Session {
        test_session(dir, "e")
    }

    fn push(session: &mut Session, kind: EntryKind) {
        session.append(kind).unwrap();
    }

    fn user(session: &mut Session, content: impl Into<String>) {
        push(
            session,
            EntryKind::User(UserData {
                attachments: Vec::new(),
                content: content.into(),
            }),
        );
    }

    /// One assistant turn that calls `read` on `path`.
    fn read_call(session: &mut Session, id: &str, content: Option<&str>, path: &str) {
        push(
            session,
            EntryKind::Assistant(AssistantData {
                content: content.map(str::to_string),
                tool_calls: Some(vec![crate::session::ToolCall {
                    id: id.into(),
                    name: "read".into(),
                    arguments: json!({ "path": path }),
                }]),
                ..AssistantData::default()
            }),
        );
    }

    fn result(session: &mut Session, call_id: &str, content: impl Into<String>) {
        push(
            session,
            EntryKind::ToolResult(ToolResultData {
                call_id: call_id.into(),
                content: content.into(),
                is_error: false,
                details: None,
                artifact: None,
            }),
        );
    }

    fn compaction(session: &mut Session, keep_from: Option<String>) {
        push(
            session,
            EntryKind::Compaction(CompactionData {
                summary: "[totality] summary".into(),
                tokens_before: 100,
                reason: "auto".into(),
                thread_id: None,
                keep_from,
                sources: Vec::new(),
            }),
        );
    }

    #[test]
    fn prompt_state_reports_branch_facts_from_before_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut active = session(dir.path());
        push(
            &mut active,
            EntryKind::Custom(
                CustomData::new("bg-job")
                    .with("id", "build")
                    .with("log", "build.log"),
            ),
        );
        push(
            &mut active,
            EntryKind::Custom(
                CustomData::new("todo-state").with("tasks", json!(["finish report"])),
            ),
        );
        push(
            &mut active,
            EntryKind::Custom(CustomData::new("thread-state").with("title", "chosen")),
        );
        let parent = active.active_leaf_id().unwrap();
        push(
            &mut active,
            EntryKind::Custom(CustomData::new("thread-state").with("title", "sibling")),
        );
        push(
            &mut active,
            EntryKind::Custom(
                CustomData::new("bg-exit")
                    .with("id", "build")
                    .with("exit_code", 0),
            ),
        );
        active.move_leaf(&parent, "test").unwrap();
        compaction(&mut active, None);
        user(&mut active, "continue");

        let state = state_block(&active, None, 0.0);
        assert!(
            state.contains("build unknown, from an earlier run (log build.log)"),
            "{state}"
        );
        assert!(state.contains("todos open: finish report"), "{state}");
        assert!(state.contains("thread: chosen"), "{state}");
        assert!(!state.contains("sibling"), "{state}");
    }

    /// Compare byte-stable model-facing messages, tool-call IDs and state
    /// projection time on the same visible tail at three history sizes.
    #[test]
    #[ignore = "manual projection timing; no machine-dependent CI assertion"]
    fn measure_prompt_projection_with_compacted_history() {
        use std::time::Instant;
        let dir = tempfile::tempdir().unwrap();
        let budget = TokenBudget::new(32768, 4096);
        for count in [1_000, 10_000, 100_000] {
            let mut session = session(dir.path());
            push(
                &mut session,
                EntryKind::Custom(
                    CustomData::new("bg-job")
                        .with("id", "build")
                        .with("log", "build.log"),
                ),
            );
            push(
                &mut session,
                EntryKind::Custom(
                    CustomData::new("todo-state").with("tasks", json!(["finish report"])),
                ),
            );
            push(
                &mut session,
                EntryKind::Custom(CustomData::new("thread-state").with("title", "chosen")),
            );
            for _ in 0..count {
                user(&mut session, "old summarized text");
            }
            compaction(&mut session, None);
            user(&mut session, "same visible task");
            read_call(&mut session, "call_fixture", None, "report.txt");
            result(&mut session, "call_fixture", "same report content");

            let assemble = || {
                let state = state_block(&session, None, 40.0);
                crate::context::assemble("system", &session, Some(&state), &budget)
            };
            let warm = assemble();
            let output = format!("{:?}", warm.messages);
            let digest = Sha256::digest(output.as_bytes());
            let mut samples: Vec<_> = (0..19)
                .map(|_| {
                    let start = Instant::now();
                    std::hint::black_box(assemble());
                    start.elapsed()
                })
                .collect();
            samples.sort_unstable();
            println!(
                "{count}: median = {:?}; {} prompt chars; {} messages; message digest {digest:x}",
                samples[9],
                warm.char_count,
                warm.messages.len()
            );
        }
    }

    #[test]
    fn state_block_is_stable_while_the_context_grows_within_a_band() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        // Consecutive calls a few hundred tokens apart must not rewrite the
        // system message the block is appended to.
        let first = state_block(&session, None, 31.2);
        assert_eq!(first, state_block(&session, None, 33.9));
        assert_eq!(first, state_block(&session, None, 49.9));
        assert!(first.ends_with("context: under 50% of usable prompt"));
        let middle = state_block(&session, None, 50.0);
        assert_ne!(first, middle);
        assert_eq!(middle, state_block(&session, None, 64.9));
        assert!(state_block(&session, None, 79.0).ends_with("context: over 65% of usable prompt"));
    }

    #[test]
    fn prompt_prefix_is_deterministic_and_tracks_both_parts() {
        let prefix = crate::context::prompt_prefix("system", r#"[{"name":"read"}]"#);
        assert_eq!(
            prefix,
            crate::context::prompt_prefix("system", r#"[{"name":"read"}]"#)
        );
        assert_eq!(prefix.chars, "system".chars().count() + 17);
        assert_ne!(
            prefix.hash,
            crate::context::prompt_prefix("system ver2", r#"[{"name":"read"}]"#).hash
        );
        assert_ne!(
            prefix.hash,
            crate::context::prompt_prefix("system", r#"[{"name":"write"}]"#).hash
        );
        assert_eq!(crate::context::common_prefix_chars("abcdef", "abcxyz"), 3);
        assert_eq!(crate::context::common_prefix_chars("", "abc"), 0);
        assert_eq!(crate::context::common_prefix_chars("same", "same"), 4);
    }

    #[test]
    fn images_become_content_parts_after_text_and_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let png = crate::media::image::fixtures::png_with_metadata();
        let image = |id: String| ImageRef {
            id,
            mime: "image/png".into(),
            width: 3,
            height: 2,
            bytes: 10,
        };
        let pasted = image(session.artifacts.write_image(&png, "png").unwrap());
        session
            .append(EntryKind::User(UserData {
                content: "why is this broken".into(),
                attachments: vec![Attachment {
                    path: "shot.png".into(),
                    content: String::new(),
                    image: Some(pasted),
                    described_by: None,
                }],
            }))
            .unwrap();
        let read = image(session.artifacts.write_image(&png, "png").unwrap());
        read_call(&mut session, "c1", None, "ui.png");
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: "c1".into(),
                content: "ui.png: PNG 3×2".into(),
                is_error: false,
                details: Some(json!({"path": "ui.png", "image": read})),
                artifact: None,
            }))
            .unwrap();
        let budget = TokenBudget::new(32_768, 1024);
        let assembled = assemble("system", &session, None, &budget);
        let roles: Vec<&str> = assembled.messages.iter().map(|m| m.role()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"]);
        match &assembled.messages[1] {
            ChatMessage::User { content, images } => {
                assert!(content.contains("image attached by the user: shot.png (PNG 3×2)"));
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].data.as_slice(), png.as_slice());
            }
            other => panic!("{other:?}"),
        }
        match &assembled.messages[4] {
            ChatMessage::User { content, images } => {
                assert!(content.contains("ui.png (PNG 3×2)"), "{content}");
                assert_eq!(images.len(), 1);
            }
            other => panic!("{other:?}"),
        }
        // Images are costed, not counted as base64.
        assert!(assembled.char_count > 2 * 64 * 3);
    }

    #[test]
    fn repeated_call_ids_pair_with_their_own_results() {
        // Servers that omit ids used to get `call_1` in every message; each
        // call must still replay with the result recorded after it.
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        for body in ["first body", "second body"] {
            read_call(&mut session, "call_1", None, body);
            result(&mut session, "call_1", body);
        }
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, None, &budget);
        let tool_bodies: Vec<&str> = assembled
            .messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_bodies, vec!["first body", "second body"]);
    }

    #[test]
    fn assembly_pairs_tool_calls_with_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "read it");
        read_call(&mut session, "call_1", Some("checking"), "a.rs");
        result(&mut session, "call_1", "file body");
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, None, &budget);
        assert_eq!(assembled.messages.len(), 4); // system, user, assistant, tool
        assert_leading_system(&assembled.messages, "system");
        assert_eq!(assembled.messages[3].role(), "tool");
        assert!(assembled.estimated_tokens > 0);
    }

    #[test]
    fn pair_validation_requires_one_result_per_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        read_call(&mut session, "call_0001", None, "a.rs");
        let err = validate_tool_pairs(&session).expect_err("missing result");
        assert_eq!(err.code(), "tool_result_missing");
        assert!(err.message.contains("call_0001"));

        result(&mut session, "call_0001", "file body");
        assert!(validate_tool_pairs(&session).is_ok());

        result(&mut session, "call_0001", "duplicate");
        let err = validate_tool_pairs(&session).expect_err("duplicate result");
        assert_eq!(err.code(), "tool_result_duplicate");
    }

    #[test]
    fn pair_validation_rejects_an_orphan_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        result(&mut session, "call_0009", "orphan");
        let err = validate_tool_pairs(&session).expect_err("orphan result");
        assert_eq!(err.code(), "tool_result_orphan");
    }

    #[test]
    fn incremental_pair_validation_matches_full_oracle_after_append_checkout_and_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let mut cached = ReplayPairCheck::default();
        let parity = |cached: &mut ReplayPairCheck, session: &Session| {
            let expected = validate_tool_pairs(session).map_err(|e| (e.code(), e.message));
            let got = cached.validate(session).map_err(|e| (e.code(), e.message));
            assert_eq!(got, expected);
        };
        user(&mut session, "begin");
        let start = session.active_leaf_id().unwrap();
        read_call(&mut session, "first", None, "a");
        parity(&mut cached, &session);
        result(&mut session, "first", "ok");
        parity(&mut cached, &session);
        let complete = session.active_leaf_id().unwrap();
        read_call(&mut session, "second", None, "b");
        result(&mut session, "second", "ok");
        parity(&mut cached, &session);
        result(&mut session, "first", "duplicate outside cached suffix");
        parity(&mut cached, &session);
        session.move_leaf(&complete, "test").unwrap();
        parity(&mut cached, &session);
        session.move_leaf(&start, "test").unwrap();
        result(&mut session, "first", "orphan on sibling");
        parity(&mut cached, &session);
        session.move_leaf(&complete, "test").unwrap();
        compaction(&mut session, None);
        parity(&mut cached, &session);
        read_call(&mut session, "first", None, "a");
        result(&mut session, "first", "valid after dropping old tail");
        parity(&mut cached, &session);
    }

    #[test]
    #[ignore = "microbenchmark; run explicitly with --ignored --nocapture"]
    fn replay_pair_validation_benchmark() {
        use std::time::Instant;
        for pairs in [500, 5_000, 50_000] {
            let dir = tempfile::tempdir().unwrap();
            let mut session = session(dir.path());
            let mut cached = ReplayPairCheck::default();
            for index in 0..pairs {
                let id = format!("seed-{index}");
                read_call(&mut session, &id, None, "a");
                result(&mut session, &id, "ok");
            }
            cached.validate(&session).unwrap();
            let mut warm = Vec::new();
            let mut full = Vec::new();
            for index in 0..19 {
                let id = format!("new-{index}");
                read_call(&mut session, &id, None, "a");
                result(&mut session, &id, "ok");
                let old = || {
                    let start = Instant::now();
                    std::hint::black_box(validate_tool_pairs(&session)).unwrap();
                    start.elapsed().as_micros()
                };
                let mut new = || {
                    let start = Instant::now();
                    std::hint::black_box(cached.validate(&session)).unwrap();
                    start.elapsed().as_micros()
                };
                let (a, b) = if index % 2 == 0 {
                    (old(), new())
                } else {
                    let b = new();
                    (old(), b)
                };
                full.push(a);
                warm.push(b);
            }
            warm.sort_unstable();
            full.sort_unstable();
            eprintln!(
                "{pairs} pairs, median microseconds: full={}, suffix={}",
                full[9], warm[9]
            );
        }
    }

    fn assert_leading_system(messages: &[ChatMessage], expected: &str) {
        assert!(matches!(
            &messages[0],
            ChatMessage::System { content } if content == expected
        ));
        assert!(
            messages[1..]
                .iter()
                .all(|message| !matches!(message, ChatMessage::System { .. })),
            "no system message may follow a non-system message"
        );
    }

    #[test]
    fn compaction_is_folded_into_the_leading_system_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "old");
        compaction(&mut session, None);
        user(&mut session, "new");
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, Some("STATE"), &budget);
        // The state block rides on the last message, not the system head.
        assert_leading_system(&assembled.messages, "system\n\n[totality] summary");
        assert_eq!(assembled.messages.len(), 2); // system, user
        assert!(matches!(
            &assembled.messages[1],
            ChatMessage::User { content, .. } if content == "new\n\nSTATE"
        ));
    }

    #[test]
    fn the_state_block_carries_live_work_and_fits_its_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let custom = |kind: &str| CustomData::new(kind);
        session
            .append(EntryKind::Custom(
                custom("fs-change").with("path", "old.rs"),
            ))
            .unwrap();
        session
            .append(EntryKind::Custom(
                custom("verify-result").with("passed", true),
            ))
            .unwrap();
        session
            .append(EntryKind::Custom(
                custom("fs-change").with("path", "new.rs"),
            ))
            .unwrap();
        session
            .append(EntryKind::Custom(custom("todo-state").with(
                "tasks",
                json!([
                    {"content": "parse", "status": "completed"},
                    {"content": "docs", "status": "in_progress"},
                ]),
            )))
            .unwrap();
        session
            .append(EntryKind::Custom(
                custom("bg-job")
                    .with("id", "bg-1")
                    .with("command", "npm run dev")
                    .with("log", "/tmp/bg-1.log"),
            ))
            .unwrap();
        let live = LiveState {
            running_jobs: vec![("bg-2".into(), "cargo watch".into())],
        };
        let block = state_block_with(&session, None, 10.0, &live);
        assert!(
            block.starts_with("[totality] state\njobs: bg-2 cargo watch"),
            "{block}"
        );
        assert!(
            block.contains("bg-1 unknown, from an earlier run (log /tmp/bg-1.log)"),
            "{block}"
        );
        assert!(block.contains("todos open: docs (in progress)"), "{block}");
        // Only what changed after the last verify.
        assert!(block.contains("changed since verify: new.rs"), "{block}");
        assert!(!block.contains("old.rs"), "{block}");
        assert!(block.ends_with("context: under 50% of usable prompt"));

        // Over budget: low-priority rows go first; jobs and budget stay.
        let crowded = LiveState {
            running_jobs: (0..40)
                .map(|n| (format!("bg-{n}"), "x".repeat(50)))
                .collect(),
        };
        for n in 0..60 {
            session
                .append(EntryKind::Custom(
                    custom("fs-change").with("path", format!("src/some/long/path/file_{n}.rs")),
                ))
                .unwrap();
        }
        let block = state_block_with(&session, None, 10.0, &crowded);
        assert!(block.chars().count() <= STATE_BLOCK_CHARS, "{block}");
        assert!(block.contains("jobs: bg-0"), "{block}");
        assert!(block.ends_with("context: under 50% of usable prompt"));
    }

    #[test]
    fn a_workflow_step_is_current_only_for_its_own_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session
            .append(EntryKind::Custom(
                CustomData::new(WORKFLOW_STEP_ENTRY)
                    .with("workflow", "release")
                    .with("step", "notes")
                    .with("attempt", 1)
                    .with("attempts", 2),
            ))
            .unwrap();
        let user = |content: &str| {
            EntryKind::User(UserData {
                attachments: Vec::new(),
                content: content.into(),
            })
        };
        session
            .append(user("Workflow \"release\", step \"notes\""))
            .unwrap();
        session
            .append(user("[totality] verify gate: run verify"))
            .unwrap();
        let block = state_block(&session, None, 1.0);
        assert!(
            block.contains("workflow: release step notes (attempt 1 of 2)"),
            "{block}"
        );
        session.append(user("something else")).unwrap();
        assert!(!state_block(&session, None, 1.0).contains("workflow:"));
    }

    #[test]
    fn attaching_state_later_matches_assembling_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        compaction(&mut session, None);
        user(&mut session, "new ".repeat(50));
        let budget = TokenBudget::new(32768, 4096);
        let at_once = assemble("system", &session, Some("STATE block"), &budget);
        let mut later = assemble("system", &session, None, &budget);
        attach_state(&mut later, "STATE block", &budget);
        assert_eq!(
            format!("{:?}", later.messages),
            format!("{:?}", at_once.messages)
        );
        assert_eq!(later.char_count, at_once.char_count);
        assert_eq!(later.estimated_tokens, at_once.estimated_tokens);
    }

    #[test]
    fn compacted_tool_turns_keep_the_system_message_leading() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "old");
        compaction(&mut session, None);
        user(&mut session, "new");
        read_call(&mut session, "call_1", Some("working"), "a.rs");
        result(&mut session, "call_1", "file body");
        user(&mut session, "next");
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, Some("STATE"), &budget);
        assert_leading_system(&assembled.messages, "system\n\n[totality] summary");
        assert!(matches!(
            assembled.messages.last(),
            Some(ChatMessage::User { content, .. }) if content == "next\n\nSTATE"
        ));
        let roles: Vec<&str> = assembled
            .messages
            .iter()
            .map(|message| message.role())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"]);
        assert!(
            validate_tool_pairs(&session).is_ok(),
            "a compacted turn must still pair its call and result"
        );
    }

    /// A long single agentic turn: one user instruction, then call/result
    /// pairs only. Returns the assistant entry ids.
    fn agentic_turn(session: &mut Session, steps: usize) -> Vec<String> {
        user(session, "task");
        (0..steps)
            .map(|index| {
                let call_id = format!("call_{index}");
                let id = session
                    .append(EntryKind::Assistant(AssistantData {
                        content: None,
                        tool_calls: Some(vec![crate::session::ToolCall {
                            id: call_id.clone(),
                            name: "read".into(),
                            arguments: json!({"path": format!("{index}.rs")}),
                        }]),
                        ..AssistantData::default()
                    }))
                    .unwrap()
                    .id
                    .clone();
                result(session, &call_id, "body");
                id
            })
            .collect()
    }

    /// One leading system message, a user turn before any assistant turn,
    /// and every tool message directly after its call (only tool messages
    /// in between).
    fn assert_provider_valid(messages: &[ChatMessage]) {
        assert!(matches!(messages.first(), Some(ChatMessage::System { .. })));
        assert!(
            messages[1..]
                .iter()
                .all(|message| !matches!(message, ChatMessage::System { .. }))
        );
        assert!(
            matches!(messages.get(1), Some(ChatMessage::User { .. })),
            "the first non-system message must be a user turn: {messages:?}"
        );
        let mut open_calls: Vec<String> = Vec::new();
        for message in messages {
            match message {
                ChatMessage::Assistant { tool_calls, .. } => {
                    assert!(open_calls.is_empty(), "unanswered calls: {open_calls:?}");
                    open_calls = tool_calls.iter().map(|call| call.id.clone()).collect();
                }
                ChatMessage::Tool { call_id, .. } => {
                    let position = open_calls
                        .iter()
                        .position(|id| id == call_id)
                        .unwrap_or_else(|| panic!("tool result {call_id} without its call"));
                    open_calls.remove(position);
                }
                _ => assert!(
                    open_calls.is_empty(),
                    "a message split calls {open_calls:?} from their results"
                ),
            }
        }
    }

    #[test]
    fn a_mid_turn_compaction_still_sends_a_user_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let assistants = agentic_turn(&mut session, 6);
        compaction(&mut session, Some(assistants[3].clone()));
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, Some("STATE"), &budget);
        assert_provider_valid(&assembled.messages);
        let roles: Vec<&str> = assembled.messages.iter().map(|m| m.role()).collect();
        assert_eq!(
            roles,
            vec![
                "system",
                "user",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant",
                "tool"
            ]
        );
        // The inserted turn is counted.
        assert_eq!(
            assembled.char_count,
            assembled
                .messages
                .iter()
                .map(|m| m.char_len())
                .sum::<usize>()
        );
    }

    #[test]
    fn a_tailless_compaction_without_a_kickoff_still_sends_a_user_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        agentic_turn(&mut session, 3);
        session
            .append(EntryKind::Compaction(CompactionData {
                summary: "[totality] summary".into(),
                tokens_before: 100,
                reason: "thread_split".into(),
                thread_id: None,
                keep_from: None,
                sources: Vec::new(),
            }))
            .unwrap();
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, Some("STATE"), &budget);
        assert_provider_valid(&assembled.messages);
        assert_eq!(assembled.messages.len(), 2);
        assert!(matches!(
            &assembled.messages[1],
            ChatMessage::User { content, .. } if content == &format!("{COMPACTED_CONTINUE}\n\nSTATE")
        ));
    }

    #[test]
    fn experimental_compaction_keeps_the_system_and_tool_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let assistants = agentic_turn(&mut session, 6);
        let budget = TokenBudget::new(32768, 4096);
        let before =
            assemble_with_compaction_placement("system", &session, None, &budget, None, true);
        compaction(&mut session, Some(assistants[3].clone()));
        let baseline = assemble_with_compaction_placement(
            "system",
            &session,
            Some("STATE"),
            &budget,
            None,
            false,
        );
        let variant = assemble_with_compaction_placement(
            "system",
            &session,
            Some("STATE"),
            &budget,
            None,
            true,
        );
        assert_provider_valid(&variant.messages);
        assert_leading_system(&variant.messages, "system");
        assert_leading_system(&before.messages, "system");
        assert_leading_system(&baseline.messages, "system\n\n[totality] summary");
        assert_eq!(
            baseline
                .messages
                .iter()
                .map(ChatMessage::role)
                .collect::<Vec<_>>(),
            variant
                .messages
                .iter()
                .map(ChatMessage::role)
                .collect::<Vec<_>>()
        );
        assert!(
            matches!(&variant.messages[1], ChatMessage::User { content, .. }
            if content.contains("[totality] summary") && content.contains("historical context"))
        );
        assert!(
            matches!(variant.messages.last(), Some(ChatMessage::Tool { content, .. })
            if content.ends_with("STATE"))
        );
    }

    #[test]
    fn experimental_compaction_keeps_new_user_request_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "old");
        compaction(&mut session, None);
        user(&mut session, "new");
        let budget = TokenBudget::new(32768, 4096);
        let variant = assemble_with_compaction_placement(
            "system",
            &session,
            Some("STATE"),
            &budget,
            None,
            true,
        );
        assert_leading_system(&variant.messages, "system");
        assert_eq!(variant.messages.len(), 2);
        assert!(
            matches!(&variant.messages[1], ChatMessage::User { content, .. }
            if content.contains("[totality] summary") && content.ends_with("new\n\nSTATE"))
        );
    }

    #[test]
    fn an_empty_session_assembles_only_the_system_message() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        let budget = TokenBudget::new(32768, 4096);
        let assembled = assemble("system", &session, None, &budget);
        assert_eq!(assembled.messages.len(), 1);
    }
}
