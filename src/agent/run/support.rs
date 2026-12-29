//! Small helpers shared by the turn, stream, batch, and review modules:
//! session appends, error reporting, prompt assembly, and compaction.

use std::collections::HashSet;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context::compact::{
    FindingSummary, build_summary_keeping, recent_tail_start, summary_budget, tail_budget,
};
use crate::context::{self, StaticPrompt, TokenBudget, ToolSpecCost};
use crate::provider::{ChatMessage, ChatRequest, Usage};
use crate::session::{
    AssistantData, CompactionData, CustomData, EntryKind, ToolCall, ToolResultData, UserData,
};
use crate::tools::ToolResult;

use super::stream::stream_assistant;
use super::{AgentEvent, AgentState, Core, TurnOutcome, TurnStatus};
use crate::agent::calls::CallLedger;
use crate::agent::limits::{RunProgress, StopReason, call_read_only};

pub(super) fn append_user(session: &crate::tools::SessionHandle, text: &str) -> anyhow::Result<()> {
    session.lock().expect("session lock").append_tagged(
        EntryKind::User(UserData {
            attachments: Vec::new(),
            content: text.to_string(),
        }),
        Some(crate::provenance::CONTINUATION.to_string()),
    )?;
    Ok(())
}

pub(super) fn append_user_with(
    session: &crate::tools::SessionHandle,
    text: &str,
    attachments: Vec<crate::session::Attachment>,
) -> anyhow::Result<()> {
    session
        .lock()
        .expect("session lock")
        .append(EntryKind::User(UserData {
            attachments,
            content: text.to_string(),
        }))?;
    Ok(())
}

pub(super) fn append_assistant(
    session: &crate::tools::SessionHandle,
    assistant: AssistantData,
) -> anyhow::Result<()> {
    session
        .lock()
        .expect("session lock")
        .append(EntryKind::Assistant(assistant))?;
    Ok(())
}

/// A productive checkpoint renewed the allowance. This is bookkeeping for the
/// user, not a message to the model: the turn simply keeps going.
/// Record a checkpoint pivot and tell the model to change approach.
pub(super) fn request_pivot(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    progress: &RunProgress,
    reason: StopReason,
) -> anyhow::Result<()> {
    append_custom(
        &core.session,
        "budget-pivot",
        json!({
            "trigger": reason.code(),
            "tool_calls": progress.tool_calls,
            "model_calls": progress.model_calls,
            "elapsed_secs": progress.elapsed().as_secs(),
        }),
    );
    let message = progress.pivot_message(reason);
    append_user(&core.session, &message)?;
    let _ = tx.send(AgentEvent::Notice(format!(
        "no progress ({}): asked the model to change approach; one more allowance before the turn ends.",
        reason.code()
    )));
    Ok(())
}

pub(super) fn report_renewal(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    progress: &RunProgress,
    trigger: StopReason,
) {
    append_custom(
        &core.session,
        "budget-renewal",
        json!({
            "trigger": trigger.code(),
            "renewals": progress.renewals,
            "tool_calls": progress.tool_calls,
            "model_calls": progress.model_calls,
            "elapsed_secs": progress.elapsed().as_secs(),
        }),
    );
    let _ = tx.send(AgentEvent::Notice(progress.renewal_message(trigger)));
}

pub(super) fn append_custom(session: &crate::tools::SessionHandle, kind: &str, payload: Value) {
    if let Ok(mut session) = session.lock() {
        let mut data = CustomData::new(kind);
        if let Some(object) = payload.as_object() {
            for (key, value) in object {
                data.payload.insert(key.clone(), value.clone());
            }
        }
        let _ = session.append(EntryKind::Custom(data));
    }
}

/// Append an error entry and report it to the transcript, in that order.
pub(super) fn report_error(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    code: &str,
    message: &str,
    recoverable: bool,
) {
    append_error(&core.session, code, message, recoverable);
    let _ = tx.send(AgentEvent::Error {
        code: code.to_string(),
        message: message.to_string(),
        recoverable,
    });
}

pub(super) fn append_error(
    session: &crate::tools::SessionHandle,
    code: &str,
    message: &str,
    recoverable: bool,
) {
    if let Ok(mut session) = session.lock() {
        let _ = session.append_error(code, message, recoverable);
    }
}

/// Count a harness gate refusal for the turn's `--json` summary. Only codes
/// that mean "the harness spent a call stopping the model" count; a real tool
/// failure does not.
pub(super) fn note_gate_error(core: &Core, content: &str) {
    let Some(rest) = content.strip_prefix('[') else {
        return;
    };
    let Some((code, _)) = rest.split_once(']') else {
        return;
    };
    if matches!(
        code,
        "TODO_PLAN" | "NO_VERIFY" | "READ_FIRST" | "gate_block"
    ) {
        count_gate_error(core, code);
    }
}

pub(super) fn count_gate_error(core: &Core, code: &str) {
    if let Ok(mut counts) = core.gate_errors.lock() {
        *counts.entry(code.to_string()).or_default() += 1;
    }
}

pub(super) fn preview_block(text: &str) -> String {
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        if index == 40 {
            out.push('…');
            break;
        }
        if index > 0 {
            out.push('\n');
        }
        out.push_str(line.trim_end());
    }
    if out.chars().count() > 2000 {
        out = out.chars().take(1999).collect::<String>() + "…";
    }
    out
}

pub(super) fn preview(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    flat.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
}

/// Whether a call only inspects: the tool's own read-only declaration, or the
/// loop guard's per-action table for a tool whose actions mix reads and writes
/// (`bg logs` against `bg start`, `git status` against `git commit`).
pub(super) fn reads_only(core: &Core, name: &str, arguments: &str) -> bool {
    core.surface
        .tools
        .iter()
        .find(|tool| tool.name() == name)
        .is_some_and(|tool| tool.read_only())
        || call_read_only(name, arguments)
}

/// Tools that change the workspace without reporting a `fs-change` of their
/// own: the batch synthesizes the change fact from the call's target.
pub(super) fn mutates_workspace(name: &str) -> bool {
    matches!(name, "write" | "edit" | "patch" | "undo")
}

/// Whether a write target belongs to the workspace. Absolute paths outside the
/// session directory — a temporary root, a scratch file in another tree — are
/// not progress: changing them does not advance the task, so they neither renew
/// the stall guard's counts nor clear the loop guard's.
pub(super) fn inside_workspace(cwd: &std::path::Path, target: &std::path::Path) -> bool {
    let root = cwd
        .canonicalize()
        .unwrap_or_else(|_| crate::tools::normalize(cwd));
    let path = target
        .canonicalize()
        .unwrap_or_else(|_| crate::tools::normalize(target));
    crate::platform::fs::contains(&root, &path)
}

/// Fingerprint the request prefix and record it on the session branch when it
/// changes. The base system prompt and the serialized tools array are the
/// bytes every request starts with; the volatile session facts sit at the tail
/// of the system block, and compaction reports its own cache boundary.
pub(super) fn record_prompt_prefix(core: &Core) -> context::PromptPrefix {
    let prefix = context::prompt_prefix(&core.system_prompt, &core.surface.tool_specs_json);
    let unchanged = core
        .session
        .lock()
        .ok()
        .and_then(|session| {
            session
                .latest_custom_on_path("prompt-prefix")
                .and_then(|entry| match &entry.kind {
                    EntryKind::Custom(data) => data
                        .payload
                        .get("hash")
                        .and_then(Value::as_str)
                        .map(|hash| hash == prefix.hash),
                    _ => None,
                })
        })
        .unwrap_or(false);
    if !unchanged {
        let stable = crate::agent::prompt::stable_prefix_chars(&core.system_prompt);
        let stable_chars = core.system_prompt[..stable].chars().count();
        append_custom(
            &core.session,
            "prompt-prefix",
            json!({
                "hash": prefix.hash,
                "chars": prefix.chars,
                "stable_chars": stable_chars,
                "tools_chars": core.surface.tool_specs_json.chars().count(),
            }),
        );
        tracing::info!(hash = %prefix.hash, "prompt prefix");
    }
    prefix
}

/// The leading system message, which is the prefix the conversation follows.
pub(super) fn leading_system(assembled: &crate::context::AssembledContext) -> &str {
    match assembled.messages.first() {
        Some(ChatMessage::System { content }) => content,
        _ => "",
    }
}

/// A cold prefix-cache streak worth reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CacheCold {
    pub(super) percent: u32,
    pub(super) invalidator: &'static str,
}

/// Tracks prefix-cache hits across consecutive model calls in a turn. Engines
/// that do not report `cached_tokens` are ignored rather than guessed at.
#[derive(Debug, Default)]
pub(super) struct CacheWatch {
    last_prefix: Option<String>,
    last_system: Option<String>,
    cold_calls: u32,
    warned: bool,
    /// The cause observed when the streak began (or a compaction reported on
    /// a later sample), so the delayed notice does not blame the rewrite the
    /// first cold observation already explained.
    cold_invalidator: Option<&'static str>,
}

impl CacheWatch {
    /// Observe one model call. Returns a report on the second consecutive call
    /// below 70% so a single noisy sample does not raise an alarm.
    pub(super) fn observe(
        &mut self,
        usage: Option<&Usage>,
        prefix: &context::PromptPrefix,
        compaction_reason: Option<&str>,
    ) -> Option<CacheCold> {
        let previous = self.last_prefix.replace(prefix.hash.clone());
        let previous_system = self.last_system.replace(prefix.system_hash.clone());
        let usage = usage?;
        let percent = usage.cache_percent()?;
        if percent >= 70 {
            self.cold_calls = 0;
            self.warned = false;
            self.cold_invalidator = None;
            return None;
        }
        self.cold_calls += 1;
        let prefix_changed = previous.is_some_and(|hash| hash != prefix.hash);
        let system_changed = previous_system.is_some_and(|hash| hash != prefix.system_hash);
        if compaction_reason.is_some() {
            self.cold_invalidator = Some("a compaction replaced the conversation");
        } else if prefix_changed
            && self.cold_invalidator != Some("a compaction replaced the conversation")
        {
            self.cold_invalidator = Some(if system_changed {
                "the harness rewrote the system message"
            } else {
                "the tool list changed"
            });
        } else if self.cold_invalidator.is_none() {
            self.cold_invalidator =
                Some("the server evicted the prefix or moved the request to another slot");
        }
        if self.cold_calls < 2 || self.warned {
            return None;
        }
        self.warned = true;
        let invalidator = self
            .cold_invalidator
            .unwrap_or("the server evicted the prefix or moved the request to another slot");
        Some(CacheCold {
            percent,
            invalidator,
        })
    }
}

/// Exact rendered-prompt count when `/tokenize` answers.
pub(super) async fn exact_prompt_tokens(
    core: &Core,
    assembled: &crate::context::AssembledContext,
) -> Option<u32> {
    let text = tokenize_text(&assembled.messages, &core.surface.tool_specs_json);
    // `/tokenize` only sees text; images are added at their estimate.
    let images: usize = assembled
        .messages
        .iter()
        .map(|message| match message {
            ChatMessage::User { images, .. } => {
                images.iter().map(|image| image.estimated_tokens()).sum()
            }
            _ => 0,
        })
        .sum();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::provider::probe::token_count(core.model.provider.as_ref(), &text),
    )
    .await
    .ok()
    .flatten()
    .map(|tokens| (tokens + images).min(u32::MAX as usize) as u32)
}

/// Stop a turn whose rendered prompt cannot fit even after compaction.
pub(super) fn end_context_truncated(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    budget: &TokenBudget,
    exact: u32,
) -> TurnOutcome {
    let suggested = budget.context_window.max(8192);
    let message = format!(
        "the rendered prompt is {exact} tokens after compaction, but only {} fit the effective {} token window. The request was not sent. Raise the engine context (llama.cpp --ctx-size {suggested}; Ollama OLLAMA_CONTEXT_LENGTH={suggested}; vLLM --max-model-len {suggested}), lower [model] max_output_tokens, or run /new.",
        budget.usable_prompt(),
        budget.context_window
    );
    append_custom(
        &core.session,
        "context-truncated",
        json!({
            "signal": "exact tokenizer count exceeds the effective window",
            "estimated_tokens": exact,
            "context_window": budget.context_window,
        }),
    );
    append_error(&core.session, "context_truncated", &message, false);
    let _ = tx.send(AgentEvent::Guard {
        code: "context_truncated".into(),
        message,
    });
    TurnOutcome::ok(TurnStatus::ContextTruncated)
}

/// Render the prompt the way the model sees it closely enough for
/// `/tokenize`: role-tagged message text plus the pre-serialized `tools` array.
/// The chat template adds a small constant overhead, so a count at or below
/// the usable prompt is safe; the server's own error remains the final
/// backstop.
pub(super) fn tokenize_text(messages: &[ChatMessage], tools_json: &str) -> String {
    let mut out = String::new();
    for message in messages {
        out.push_str(message.role());
        out.push_str(": ");
        match message {
            ChatMessage::System { content } | ChatMessage::User { content, .. } => {
                out.push_str(content);
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                if let Some(reasoning) = reasoning {
                    out.push_str(reasoning);
                    out.push('\n');
                }
                if let Some(content) = content {
                    out.push_str(content);
                }
                for call in tool_calls {
                    out.push_str(&format!(
                        "\n{} {}",
                        call.name,
                        serde_json::to_string(&call.arguments).unwrap_or_default()
                    ));
                }
            }
            ChatMessage::Tool { content, .. } => out.push_str(content),
        }
        out.push('\n');
    }
    if !tools_json.is_empty() {
        out.push_str(tools_json);
        out.push('\n');
    }
    out
}

/// The provider context for the next request: the active branch, the tool
/// schema cost, and the state block at the end of the last message. One
/// assembly per call; the state block is sized from it. The block goes on
/// every request, not only after a compaction, so live work (jobs, todos, a
/// mission) is never only in history; the system prompt stays byte-stable.
pub(super) fn assemble_context(
    core: &Core,
    budget: &TokenBudget,
    findings: Option<&FindingSummary>,
    tool_specs_cost: ToolSpecCost,
    turn_start: Option<&str>,
) -> crate::context::AssembledContext {
    // Read the registry before the session: never hold both locks.
    let live = match core.services.bg.lock() {
        Ok(mut registry) => {
            registry.reap_all();
            context::LiveState {
                running_jobs: registry.running(),
            }
        }
        Err(_) => context::LiveState::default(),
    };
    let session = core.session.lock().expect("session lock");
    let replay_after = turn_start
        .filter(|_| !core.model.model_profile.strip_reasoning())
        .and_then(|id| session.tree.get(id))
        .map(|entry| entry.seq);
    let mut assembled =
        context::assemble_for_turn(&core.system_prompt, &session, None, budget, replay_after);
    account_tools(tool_specs_cost, &mut assembled);
    let wanted = match core.config.prompt.state_block {
        crate::config::StateBlockMode::Always => true,
        crate::config::StateBlockMode::AfterCompaction => session
            .context_path()
            .first()
            .is_some_and(|entry| entry.is_compaction()),
        crate::config::StateBlockMode::Off => false,
    };
    // A request that is only the system prompt has no message to carry it.
    if wanted && assembled.messages.len() > 1 {
        let state = context::state_block_with(
            &session,
            findings,
            budget.percent(assembled.estimated_tokens),
            &live,
        );
        // A snapshot belongs to the original user/tool turn. Only add one
        // when its rendered content changes (and the anchor survives).
        let path = session.context_path();
        let last = path.iter().rev().find_map(|entry| match &entry.kind {
            EntryKind::Custom(c) if c.kind == "prompt-state" => Some(c),
            _ => None,
        });
        let unchanged = last.is_some_and(|c| {
            c.payload["text"].as_str() == Some(state.as_str())
                && c.payload["anchor"]
                    .as_str()
                    .is_some_and(|id| path.iter().any(|entry| entry.id == id))
        });
        let anchor = path
            .iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::User(_) | EntryKind::ToolResult(_)))
            .or_else(|| path.first().filter(|e| e.is_compaction()))
            .map(|entry| entry.id.clone());
        if !unchanged
            && let Some(anchor) = anchor
            && matches!(
                assembled.messages.last(),
                Some(ChatMessage::User { .. } | ChatMessage::Tool { .. })
            )
        {
            let marker = CustomData::new("prompt-state")
                .with("anchor", anchor)
                .with("text", state.as_str());
            let mut writable = session;
            if let Err(error) = writable.append(EntryKind::Custom(marker)) {
                tracing::warn!(%error, "could not retain prompt-state anchor");
            }
            context::attach_state(&mut assembled, &state, budget);
        }
    }
    assembled
}

pub(super) fn account_tools(cost: ToolSpecCost, assembled: &mut crate::context::AssembledContext) {
    assembled.char_count += cost.chars;
    assembled.estimated_tokens = assembled.estimated_tokens.saturating_add(cost.tokens);
}

pub(super) fn append_tool_result(
    session: &crate::tools::SessionHandle,
    call: &ToolCall,
    result: &ToolResult,
    artifact: Option<String>,
    provenance: Option<String>,
) -> anyhow::Result<String> {
    let mut session = session
        .lock()
        .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
    let entry = session.append_tagged(
        EntryKind::ToolResult(ToolResultData {
            call_id: call.id.clone(),
            content: result.content.clone(),
            is_error: result.is_error,
            details: result.details.clone(),
            artifact,
        }),
        provenance,
    )?;
    Ok(entry.id)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_evidence(
    core: &Core,
    tool: &dyn crate::tools::Tool,
    call: &ToolCall,
    args: &Value,
    output: &str,
    is_error: bool,
    details: Option<&Value>,
    entry_id: &str,
    duration_ms: u64,
) -> Result<(), String> {
    let session_id = core.session.lock().ok().map(|session| session.id.clone());
    let command = tool.evidence_command(args).unwrap_or_else(|| {
        format!(
            "{} {}",
            call.name,
            serde_json::to_string(args).unwrap_or_else(|_| "{}".into())
        )
    });
    let target = evidence_targets(&command, args);
    let exit_code = details
        .and_then(|details| details.get("exit_code"))
        .and_then(Value::as_i64);
    let timed_out = details
        .and_then(|details| details.get("timed_out"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancelled = details
        .and_then(|details| details.get("cancelled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let finished = Utc::now();
    let started = finished - ChronoDuration::milliseconds(duration_ms as i64);

    let mut state = core
        .services
        .security
        .lock()
        .map_err(|_| "security state is poisoned; restart tot".to_string())?;
    let scope = state.scope.clone();
    let Some(engagement) = state.engagement.as_mut() else {
        return Ok(());
    };
    let evidence = engagement
        .evidence
        .add(crate::security::evidence::NewEvidence {
            tool: call.name.clone(),
            session: session_id,
            entry: Some(entry_id.to_string()),
            target,
            command,
            started,
            finished,
            duration_ms,
            exit_code,
            timed_out,
            cancelled,
            is_error,
            output: output.to_string(),
            summary: None,
        })
        .map_err(|error| error.to_string())?;
    engagement
        .surface
        .ingest(&evidence.command, output, &scope, &evidence.id);
    Ok(())
}

pub(super) fn evidence_targets(command: &str, args: &Value) -> String {
    let mut targets = crate::security::extract_targets(command);
    if targets.is_empty() {
        let mut strings = Vec::new();
        collect_json_strings(args, &mut strings);
        for value in strings {
            for target in crate::security::extract_targets(&value) {
                if !targets
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&target))
                {
                    targets.push(target);
                }
            }
        }
    }
    targets.join(", ")
}

pub(super) fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(value) => out.push(value.clone()),
        Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_json_strings(item, out);
            }
        }
        _ => {}
    }
}

/// A compaction written to the session.
pub(super) struct Compacted {
    pub(super) summary: String,
    pub(super) tokens_before: u64,
    /// The recent exchange was kept verbatim after the summary.
    pub(super) kept_tail: bool,
}

/// Write a deterministic compaction entry. With `keep_tail`, the most recent
/// exchange that fits [`tail_budget`] stays verbatim after the summary, so a
/// mid-run compaction does not erase what the model just read.
pub(super) fn compact_session(
    session: &crate::tools::SessionHandle,
    findings: Option<&FindingSummary>,
    note: Option<&str>,
    reason: &str,
    budget: &TokenBudget,
    keep_tail: bool,
) -> anyhow::Result<Compacted> {
    let mut session = session.lock().expect("session lock");
    let keep_from = keep_tail
        .then(|| recent_tail_start(&session, tail_budget(budget)))
        .flatten();
    let summary = build_summary_keeping(
        &session,
        findings,
        note,
        summary_budget(budget),
        keep_from.as_deref(),
    );
    let thread_id = session
        .latest_custom_on_path("thread-state")
        .and_then(|entry| match &entry.kind {
            EntryKind::Custom(custom) => custom
                .payload
                .get("thread_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            _ => None,
        });
    session.append(EntryKind::Compaction(CompactionData {
        summary: summary.summary.clone(),
        tokens_before: summary.tokens_before,
        reason: reason.to_string(),
        thread_id,
        keep_from: keep_from.clone(),
        sources: summary.sources.clone(),
        note: summary.note.clone(),
    }))?;
    // No fsync here: compaction runs inside a turn and the turn end fsyncs
    // once, so a turn that compacts costs one fsync, not one per compaction.
    Ok(Compacted {
        summary: summary.summary,
        tokens_before: summary.tokens_before,
        kept_tail: keep_from.is_some(),
    })
}

/// The tool schemas and `tool_choice` a normal request for this core carries.
/// Shared with the findings note and the final summary so the rendered prefix
/// stays byte-identical to the previous request.
pub(super) fn request_tools(core: &Core) -> (Vec<crate::provider::ToolSpec>, Option<String>) {
    (
        core.surface.tool_specs.clone(),
        core.model
            .model_profile
            .tool_choice
            .clone()
            .or(Some("auto".into())),
    )
}

/// Whether a final summary request can carry the turn's tool schemas without
/// overflowing the window. When it cannot, the old tool-less request is used.
fn summary_with_tools_fits(estimated_tokens: u32, budget: &TokenBudget, max_tokens: u32) -> bool {
    estimated_tokens <= budget.prompt_limit()
        && budget.output_for_prompt(estimated_tokens) >= max_tokens
}

/// Output cap for the summary when thinking can be turned off.
const SUMMARY_TOKENS: u32 = 1536;
/// Output cap when it cannot: room for the reasoning plus the summary.
const SUMMARY_TOKENS_THINKING: u32 = 6144;

/// Ask the model once to say what it did and what is left, before a stalled or
/// exhausted turn ends. The turn keeps its status; the summary is what the
/// person sees instead of a mid-thought sentence.
pub(super) async fn finish_with_summary(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    budget: &TokenBudget,
    tool_specs_cost: ToolSpecCost,
    reason: &str,
) {
    if cancel.is_cancelled() {
        return;
    }
    let message = format!(
        "[totality] stop: the harness ended this turn ({reason}). Do not call tools and do not start new work. In a few short sentences, summarize what you changed, what works, and what is left, so the person can continue."
    );
    if let Err(error) = append_user(&core.session, &message) {
        tracing::warn!(%error, "cannot append the summary request");
        return;
    }
    let findings = core.findings_summary();
    let assembled = assemble_context(core, budget, findings.as_ref(), tool_specs_cost, None);
    // Keep the profile's extra_body even when it has no thinking control: a
    // template flag or sampler there may be required by the engine.
    let thinking_off = core.model.model_profile.request_extra_body_thinking_off();
    // Without a way to turn thinking off, a thinking model reasons before it
    // answers; 1536 tokens can go entirely to reasoning and leave no summary.
    let summary_tokens = if thinking_off.is_some() {
        SUMMARY_TOKENS
    } else {
        SUMMARY_TOKENS_THINKING
    };
    let extra_body = thinking_off
        .or_else(|| {
            core.model
                .model_profile
                .request_extra_body(false)
                .ok()
                .flatten()
        })
        .or_else(|| {
            core.model
                .model_profile
                .extra_body
                .as_ref()
                .and_then(|value| serde_json::to_value(value).ok())
        });
    let max_tokens = budget.max_output_tokens.min(summary_tokens);
    let (tools, _) = request_tools(core);
    // Tool schemas are at the head of every normal request's rendered prompt,
    // so leaving them out makes the engine re-read the whole conversation.
    // The reply's tool calls are dropped below and never executed; the
    // tool-less request remains the fallback when the endpoint rejects
    // `tool_choice: "none"` or the larger prompt no longer fits the window.
    let with_tools = !tools.is_empty()
        && summary_with_tools_fits(assembled.estimated_tokens, budget, max_tokens);
    let build =
        |messages, tools: Vec<crate::provider::ToolSpec>, tool_choice, max_tokens| ChatRequest {
            model: core.model.provider.model().to_string(),
            messages,
            tools,
            tool_choice,
            parallel_tool_calls: None,
            samplers: crate::provider::SamplerSettings::resolve(
                &core.config.model,
                &core.model.model_profile,
            ),
            engine: core.model.engine,
            response_schema: None,
            max_tokens,
            stop: core.model.model_profile.stop.clone(),
            extra_body: extra_body.clone(),
            include_usage: true,
            reasoning_field: core.model.model_profile.reasoning_field.clone(),
        };
    let messages = assembled.messages.clone();
    let request = if with_tools {
        build(messages.clone(), tools, Some("none".into()), max_tokens)
    } else {
        build(messages.clone(), Vec::new(), None, max_tokens)
    };
    let _ = tx.send(AgentEvent::State(AgentState::StreamModel));
    // A clone: the summary's usage must not recalibrate the turn budget.
    let mut summary_budget = budget.clone();
    let mut ledger = CallLedger::from_session(&core.session.lock().expect("session lock"));
    let mut partial = None;
    let mut result = stream_assistant(
        core,
        request,
        tx,
        cancel,
        &mut summary_budget,
        assembled.estimated_tokens,
        assembled.char_count,
        if with_tools {
            tool_specs_cost
        } else {
            ToolSpecCost::default()
        },
        &mut partial,
        &mut ledger,
        None,
        None,
    )
    .await;
    // An endpoint that rejects `tool_choice: "none"` (or the larger prompt)
    // must not lose a summary the old tool-less request produced.
    if with_tools
        && let Err(error) = &result
        && matches!(
            error.class,
            crate::provider::ErrorClass::BadRequest | crate::provider::ErrorClass::ContextTooSmall
        )
    {
        tracing::warn!(%error, "final summary with tools failed; retrying without tool schemas");
        summary_budget = budget.clone();
        ledger = CallLedger::from_session(&core.session.lock().expect("session lock"));
        partial = None;
        result = stream_assistant(
            core,
            build(messages, Vec::new(), None, max_tokens),
            tx,
            cancel,
            &mut summary_budget,
            assembled.estimated_tokens,
            assembled.char_count,
            ToolSpecCost::default(),
            &mut partial,
            &mut ledger,
            None,
            None,
        )
        .await;
    }
    match result {
        Ok(mut assistant) => {
            // The summary request asks for no tools; a provider that answers
            // with a call anyway must not leave an unpaired tool call in the
            // branch.
            assistant.tool_calls = None;
            let empty = assistant
                .content
                .as_deref()
                .is_none_or(|text| text.trim().is_empty());
            if empty {
                // In particular, a server that ignores tool_choice: none may
                // reply only with calls. After dropping them we still need a
                // valid assistant message for the next turn (null content
                // without calls is rejected by some chat endpoints).
                assistant.content = Some(
                    "[totality] No final summary was available; check the workspace state directly."
                        .into(),
                );
                let _ = tx.send(AgentEvent::Notice(
                    "the final summary came back empty (no usable answer text); check the workspace state directly".into(),
                ));
            }
            if let Err(error) = append_assistant(&core.session, assistant) {
                tracing::warn!(%error, "cannot append the final summary");
            }
        }
        Err(error) => {
            let _ = tx.send(AgentEvent::Notice(format!(
                "the final summary could not be generated: {}",
                crate::text::clip(&error.message, 200)
            )));
        }
    }
}

/// Refuse a turn whose fixed prompt cannot fit the effective window. The
/// message names the three components and the exact server flag to raise.
pub(super) fn static_prompt_failure(
    static_prompt: &StaticPrompt,
    budget: &TokenBudget,
    window_guessed: bool,
) -> Option<(String, String)> {
    let static_prompt = *static_prompt;
    let usable = budget.usable_prompt();
    if static_prompt.total <= usable {
        return None;
    }
    let (largest_name, largest) = static_prompt.largest();
    let mut message = format!(
        "the static prompt cannot fit the model window: system prompt ~{} tokens + tool schemas ~{} + repository brief ~{} = {} tokens, but only {} of the {} token window are usable for input ({} reserved for output, {} safety margin). The request would be cut before your first message. Largest contributor: {} ({} tokens). Use the minimal profile, raise the engine context (llama.cpp --ctx-size {}; Ollama OLLAMA_CONTEXT_LENGTH={}; vLLM --max-model-len {}), or lower [model] max_output_tokens.",
        static_prompt.system,
        static_prompt.tools,
        static_prompt.repo,
        static_prompt.total,
        usable,
        budget.context_window,
        budget.max_output_tokens,
        budget.safety_margin,
        largest_name,
        largest,
        budget.context_window.max(8192),
        budget.context_window.max(8192),
        budget.context_window.max(8192),
    );
    // When the server never reported its window, the likeliest fix is to
    // state it, not to shrink the prompt.
    if window_guessed {
        message.push_str(&format!(
            " The server did not report its context size, so {} tokens is a guess; if the model is served with more, set [model] context_window to that value.",
            budget.context_window
        ));
    }
    Some(("budget_static".to_string(), message))
}

/// End a turn that cannot converge after a compaction. The message names the
/// fixed overhead so the user can shrink the profile or window.
pub(super) fn end_budget_context(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    budget: &TokenBudget,
    assembled: &crate::context::AssembledContext,
    static_prompt: StaticPrompt,
) -> TurnOutcome {
    let static_prompt = if static_prompt.total == 0 {
        StaticPrompt::new(
            budget.estimate_text(&core.system_prompt),
            core.surface.tool_specs_cost.tokens,
            budget.estimate_text(&core.repo_brief),
        )
    } else {
        static_prompt
    };
    let (largest_name, largest) = static_prompt.largest();
    let suggested = budget.context_window.max(8192);
    let message = format!(
        "compaction did not bring the prompt under the {} token threshold: ~{} tokens remain ({:.0}% of the {} usable prompt). The remaining cost is static overhead: system prompt ~{} tokens, tool schemas ~{} tokens, repository brief ~{} tokens ({} total; largest: {} at {}), plus the compaction summary and state block. Compaction cannot remove it. Raise the engine context (llama.cpp --ctx-size {suggested}; Ollama OLLAMA_CONTEXT_LENGTH={suggested}; vLLM --max-model-len {suggested}), use a smaller profile, lower [model] max_output_tokens, or run /new.",
        budget.compaction_threshold(),
        assembled.estimated_tokens,
        budget.percent(assembled.estimated_tokens),
        budget.usable_prompt(),
        static_prompt.system,
        static_prompt.tools,
        static_prompt.repo,
        static_prompt.total,
        largest_name,
        largest,
    );
    append_custom(
        &core.session,
        "budget-context",
        json!({
            "estimated_tokens": assembled.estimated_tokens,
            "threshold": budget.compaction_threshold(),
            "usable_prompt": budget.usable_prompt(),
            "static_prompt": static_prompt.total,
            "largest": largest_name,
            "largest_tokens": largest,
        }),
    );
    report_error(core, tx, "budget_context", &message, false);
    TurnOutcome::budget("budget_context", message)
}

/// Warn once per turn when the static prompt consumes more than half of the
/// usable prompt. Not a failure: a 32k window is unchanged.
pub(super) fn static_prompt_warning(
    static_prompt: &StaticPrompt,
    budget: &TokenBudget,
) -> Option<String> {
    let static_prompt = *static_prompt;
    let usable = budget.usable_prompt();
    if static_prompt.total <= usable || u64::from(static_prompt.total) * 2 <= u64::from(usable) {
        return None;
    }
    let (largest_name, largest) = static_prompt.largest();
    Some(format!(
        "static prompt uses {:.0}% of the usable prompt ({} of {} tokens: system ~{}, tools ~{}, repo brief ~{}; largest: {} at {}). A small window leaves little room for the conversation; raise the engine context or use a smaller profile.",
        static_prompt.percent_of(usable),
        static_prompt.total,
        usable,
        static_prompt.system,
        static_prompt.tools,
        static_prompt.repo,
        largest_name,
        largest,
    ))
}

/// A refused thinking policy is a configuration error, not a retryable one.
pub(super) fn thinking_policy_error(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    message: String,
) -> TurnOutcome {
    report_error(core, tx, "thinking_policy", &message, false);
    TurnOutcome::error("thinking_policy", message)
}

/// Native-tool notes on `bash` results per turn.
pub(super) const BASH_NATIVE_NOTES: u32 = 2;

/// The note for a `bash` result whose command only did what active native
/// tools do (`details.native`, from [`crate::tools::bash_intent::classify`]).
pub(super) fn bash_native_note(details: Option<&Value>, active: &[&str]) -> Option<String> {
    use crate::tools::bash_intent::Native;
    let natives: Vec<Native> = details?
        .get("native")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|name| {
            [
                Native::Read,
                Native::Grep,
                Native::Glob,
                Native::Write,
                Native::Edit,
            ]
            .into_iter()
            .find(|native| native.tool() == name)
        })
        .filter(|native| active.contains(&native.tool()))
        .collect();
    if natives.is_empty() {
        return None;
    }
    let tools: Vec<&str> = natives.iter().map(|native| native.tool()).collect();
    let reasons: Vec<&str> = natives.iter().map(|native| native.reason()).collect();
    Some(format!(
        "note: this command only did what {} does; call it directly next time ({}). Keep bash for builds, tests, git, and scripts.",
        tools.join(" and "),
        reasons.join("; ")
    ))
}

/// Credit the read-before-edit guard with the lines a plain bash read
/// printed (`details.read_credit`, from the bash tool).
pub(super) fn credit_bash_reads(ctx: &crate::tools::ToolContext, details: Option<&Value>) {
    let Some(credits) = details
        .and_then(|details| details.get("read_credit"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let mut reads = crate::tools::write::lock_reads(ctx);
    for credit in credits {
        let Some(path) = credit.get("path").and_then(Value::as_str) else {
            continue;
        };
        let path = std::path::Path::new(path);
        let number = |key: &str| {
            credit
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0)
        };
        let Some(stamp) = crate::tools::FileStamp::stamp_for(path) else {
            continue;
        };
        let (start, end, total) = (number("start"), number("end"), number("total"));
        if start == 0 {
            reads.record_empty(path, stamp, total);
        } else {
            reads.record_range(path, stamp, total, start, end);
        }
    }
}

pub(super) fn unique_file_count(existing: &[String], extra: &HashSet<String>) -> usize {
    let mut set: HashSet<&str> = existing.iter().map(String::as_str).collect();
    set.extend(extra.iter().map(String::as_str));
    set.len()
}

pub(super) fn arguments_raw(value: &Value) -> String {
    match value {
        Value::String(raw) => raw.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
    }
}

pub(super) fn summarize_args(args: &Value) -> String {
    if let Some(name) = args.get("name").and_then(|v| v.as_str())
        && args
            .as_object()
            .is_some_and(|map| map.keys().all(|key| key == "name" || key == "reference"))
    {
        return match args.get("reference").and_then(|v| v.as_str()) {
            Some(reference) => preview(&format!("{name} › {reference}"), 80),
            None => preview(name, 80),
        };
    }
    for key in [
        "path", "command", "pattern", "action", "step", "artifact", "text",
    ] {
        if let Some(value) = args.get(key).and_then(|v| v.as_str()) {
            return preview(value, 80);
        }
    }
    preview(&args.to_string(), 80)
}

/// Arguments as the loop guard compares them: a `read` of the same path set
/// in a different order is the same call.
pub(super) fn guard_args(name: &str, args: &Value) -> Value {
    let mut args = args.clone();
    if name == "read"
        && let Some(paths) = args.get_mut("paths").and_then(Value::as_array_mut)
    {
        paths.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_refusal_names_a_guessed_window() {
        let prompt = crate::context::budget::StaticPrompt::new(2000, 1000, 100);
        let budget = TokenBudget::new(4096, 4096);
        let (code, guessed) = static_prompt_failure(&prompt, &budget, true).expect("refused");
        assert_eq!(code, "budget_static");
        assert!(guessed.contains("1024 reserved for output"), "{guessed}");
        assert!(guessed.contains("set [model] context_window"), "{guessed}");
        let (_, measured) = static_prompt_failure(&prompt, &budget, false).expect("refused");
        assert!(!measured.contains("context_window"), "{measured}");
        // A prompt that fits the capped reservation is not refused.
        let small = crate::context::budget::StaticPrompt::new(1000, 400, 40);
        assert!(static_prompt_failure(&small, &budget, true).is_none());
    }

    #[test]
    fn account_tools_adds_the_precomputed_fixed_term() {
        let mut assembled = crate::context::AssembledContext {
            messages: Vec::new(),
            estimated_tokens: 10,
            char_count: 20,
        };
        let cost = ToolSpecCost {
            chars: 2_600,
            tokens: 1_000,
        };
        account_tools(cost, &mut assembled);
        assert_eq!(assembled.char_count, 2_620);
        assert_eq!(assembled.estimated_tokens, 1_010);
    }

    #[test]
    fn the_summary_falls_back_to_no_tools_when_the_larger_prompt_does_not_fit() {
        let mut budget = TokenBudget::new(12_288, 4096);
        // Four short answers teach the 512-token completion floor.
        budget.learn_completion_reserve([10; 4].into_iter());
        let cap = budget.max_output_tokens.min(SUMMARY_TOKENS_THINKING);
        assert_eq!(cap, 3072);
        // The old tool-less request fits this near-full prompt; the request
        // carrying tool schemas would need more than the window has left.
        assert!(summary_with_tools_fits(8_602, &budget, cap));
        assert!(!summary_with_tools_fits(9_000, &budget, cap));
        assert!(!summary_with_tools_fits(
            budget.usable_prompt() + 1,
            &TokenBudget::new(12_288, 4096),
            cap
        ));
        // With thinking turned off the output cap is smaller, so it fits.
        assert!(summary_with_tools_fits(9_000, &budget, SUMMARY_TOKENS));
    }

    #[test]
    fn cold_cache_alarm_needs_two_consecutive_calls() {
        let prefix = crate::context::prompt_prefix("system", "[]");
        let cold = Usage {
            prompt_tokens: 100,
            cached_tokens: Some(10),
            ..Usage::default()
        };
        let warm = Usage {
            prompt_tokens: 100,
            cached_tokens: Some(90),
            ..Usage::default()
        };
        let mut watch = CacheWatch::default();
        assert!(watch.observe(Some(&cold), &prefix, None).is_none());
        let report = watch
            .observe(Some(&cold), &prefix, None)
            .expect("second cold call alarms");
        assert_eq!(report.percent, 10);
        assert!(report.invalidator.contains("server evicted"));
        assert!(
            watch.observe(Some(&cold), &prefix, None).is_none(),
            "one alarm per cold streak"
        );
        watch.observe(Some(&warm), &prefix, None);
        assert!(watch.observe(Some(&cold), &prefix, None).is_none());
    }

    #[test]
    fn cold_cache_alarm_names_a_changed_prefix_or_compaction() {
        let first = crate::context::prompt_prefix("system", "[]");
        let second = crate::context::prompt_prefix("system changed", "[]");
        let cold = Usage {
            prompt_tokens: 100,
            cached_tokens: Some(0),
            ..Usage::default()
        };
        let mut watch = CacheWatch::default();
        watch.observe(Some(&cold), &first, None);
        let report = watch
            .observe(Some(&cold), &second, None)
            .expect("changed prefix alarm");
        assert_eq!(report.invalidator, "the harness rewrote the system message");
        let mut watch = CacheWatch::default();
        watch.observe(Some(&cold), &first, None);
        let tools = crate::context::prompt_prefix("system", r#"[{"name":"x"}]"#);
        let report = watch
            .observe(Some(&cold), &tools, None)
            .expect("changed tools alarm");
        assert_eq!(report.invalidator, "the tool list changed");
        let mut watch = CacheWatch::default();
        watch.observe(Some(&cold), &first, None);
        let report = watch
            .observe(Some(&cold), &first, Some("auto"))
            .expect("compaction alarm");
        assert!(report.invalidator.contains("compaction"));
        // The compaction was reported on the first cold sample; the delayed
        // notice must keep it even though the second sample no longer sees the
        // rewritten prefix as a change.
        let mut watch = CacheWatch::default();
        let rewritten = crate::context::prompt_prefix("system after compaction", "[]");
        watch.observe(Some(&cold), &first, Some("auto"));
        let report = watch
            .observe(Some(&cold), &rewritten, None)
            .expect("delayed compaction alarm");
        assert!(report.invalidator.contains("compaction"), "{report:?}");
        // An engine that does not report cached tokens never guesses.
        let mut watch = CacheWatch::default();
        let unknown = Usage::new(100, 1);
        watch.observe(Some(&unknown), &first, None);
        assert!(watch.observe(Some(&unknown), &first, None).is_none());
    }
}
