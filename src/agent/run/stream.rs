//! Streaming one model reply: retries, the accumulator, and the routing of a
//! failed or truncated stream.

use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context::{StaticPrompt, TokenBudget, ToolSpecCost};
use crate::provider::{
    CallAccumulator, ChatRequest, ErrorClass, ProviderError, StreamEvent, Usage,
};
use crate::session::{AssistantData, CustomData, EntryKind, ToolCall};

use super::support::{
    append_assistant, append_custom, append_error, append_user, exact_prompt_tokens, report_error,
};
use super::truncation::{
    SignalKind, TruncationVerdict, UsageCheck, detect_truncation, judge_truncation,
};
use super::turn::CompactionTrigger;
use super::{AgentEvent, Core, Step, TurnOutcome, TurnStatus};
use crate::agent::calls::CallLedger;
use crate::agent::limits::RunProgress;

impl super::turn::TurnState<'_> {
    /// Stream one reply, retrying transient failures. Nothing from a failed
    /// reply is appended and none of its tools ran; the partial text is logged,
    /// not replayed to the model. Retries do not count as model calls.
    pub(super) async fn stream_request(
        &mut self,
        request: &ChatRequest,
        assembled: &crate::context::AssembledContext,
    ) -> (Result<AssistantData, ProviderError>, Option<AssistantData>) {
        let mut retry = RetryState::new(&self.core.config.model);
        let (result, partial) = loop {
            let mut partial = None;
            let result = stream_assistant(
                self.core.as_ref(),
                request.clone(),
                self.tx,
                self.cancel,
                &mut self.budget,
                assembled.estimated_tokens,
                assembled.char_count,
                self.tool_specs_cost,
                &mut partial,
                &mut self.call_ledger,
                Some(&mut self.progress),
                self.omni
                    .clone()
                    .map(|provider| provider as std::sync::Arc<dyn crate::provider::Provider>),
            )
            .await;
            let err = match result {
                Err(err) if err.is_transient() => err,
                other => break (other, partial),
            };
            let Some(delay) = retry.next_delay(&err) else {
                break (Err(retry.exhausted(err)), partial);
            };
            let partial_chars = partial
                .as_ref()
                .and_then(|partial: &AssistantData| partial.content.as_ref())
                .map(|text| text.chars().count())
                .unwrap_or(0);
            if partial_chars > 0 {
                let _ = self.tx.send(AgentEvent::Discard {
                    chars: partial_chars,
                });
            }
            append_custom(
                &self.core.session,
                "model-retry",
                json!({
                    "attempt": retry.attempts,
                    "code": err.class.code(),
                    "status": err.status,
                    "message": err.message,
                    "delay_ms": delay.as_millis() as u64,
                    "discarded_chars": partial_chars,
                }),
            );
            let _ = self.tx.send(AgentEvent::Notice(format!(
                "[retry {}/{}] model call failed ({}): {}; retrying in {:.1}s",
                retry.attempts,
                retry.max,
                err.class.code(),
                crate::text::clip(&err.message, 200),
                delay.as_secs_f64()
            )));
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    break (
                        Err(ProviderError::new(ErrorClass::Cancelled, "generation cancelled")),
                        None,
                    );
                }
                _ = tokio::time::sleep(delay) => {}
            }
        };
        self.progress.model_call_finished();
        (result, partial)
    }

    /// Route a failed stream: cancellation, a too-small context window, a cut
    /// tool call, or a plain error.
    pub(super) async fn handle_stream_result(
        &mut self,
        result: Result<AssistantData, ProviderError>,
        mut partial: Option<AssistantData>,
    ) -> Step<AssistantData> {
        let core = self.core;
        let tx = self.tx;
        self.force_thinking_off = false;
        let assistant = match result {
            Ok(assistant) => assistant,
            Err(err) if err.class == ErrorClass::Cancelled => {
                if let Some(partial) = partial.take()
                    && let Err(error) = append_assistant(&core.session, partial)
                {
                    tracing::warn!(%error, "cannot persist partial assistant output");
                }
                append_error(&core.session, "cancelled", "generation cancelled", true);
                let _ = tx.send(AgentEvent::Guard {
                    code: "cancelled".into(),
                    message: "generation cancelled".into(),
                });
                return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
            }
            Err(err)
                if err.class == ErrorClass::ContextTooSmall
                    && !self.progress.context_retry_used =>
            {
                if let Some(partial) = partial.take()
                    && let Err(error) = append_assistant(&core.session, partial)
                {
                    tracing::warn!(%error, "cannot persist partial assistant output");
                }
                self.progress.context_retry_used = true;
                self.pending_compaction = Some(CompactionTrigger::ContextError);
                // llama.cpp names its real window in the rejection.
                if let Some(window) = crate::provider::probe::window_from_overflow(&err.message)
                    && window < self.budget.context_window
                {
                    core.remember_window(window);
                    core.window
                        .server_window
                        .store(window, std::sync::atomic::Ordering::Relaxed);
                    self.budget = self.budget.shrunk_to(window);
                    self.window_probe_pending = false;
                    let _ = tx.send(AgentEvent::WindowDetected {
                        window,
                        source: "the server's overflow error".into(),
                    });
                }
                let _ = tx.send(AgentEvent::Notice(format!(
                    "context window exceeded; compacting to fit {} tokens before retrying",
                    self.budget.context_window
                )));
                return Step::Restart;
            }
            // The output limit cut a tool call before its JSON closed, so the
            // call was dropped and nothing ran. It has no id to pair with a
            // result, so the recovery step is a user nudge that asks for
            // smaller calls; the allowance is shared with the other output
            // repairs.
            Err(err) if err.class == ErrorClass::ToolCallTruncated => {
                // Record the cut reply even when it carried no prose, so the
                // nudge below follows an assistant turn and roles keep
                // alternating for templates that require it.
                let cut = partial.take().unwrap_or_else(|| AssistantData {
                    content: None,
                    reasoning: None,
                    tool_calls: None,
                    usage: None,
                    stop_reason: Some("length".into()),
                });
                if let Err(error) = append_assistant(&core.session, cut) {
                    tracing::warn!(%error, "cannot persist partial assistant output");
                }
                let code = err.class.code().to_string();
                if self.progress.output_recoveries == 0 && !self.progress.output_raised {
                    // A cut tool call is the same signal as a cut answer: the
                    // reservation was small for this model.
                    let target = self.budget.max_output_tokens.saturating_mul(2);
                    apply_output_raise(
                        core.as_ref(),
                        &mut self.budget,
                        &mut self.progress,
                        &self.static_prompt,
                        target,
                        tx,
                    );
                }
                if self.progress.output_recoveries < MAX_OUTPUT_RECOVERIES {
                    self.progress.output_recoveries += 1;
                    append_error(&core.session, &code, &err.message, true);
                    let _ = tx.send(AgentEvent::RecordedNotice(format!(
                        "the model's tool call was cut off by the output token limit; asking it to split the call into smaller steps ({}/{MAX_OUTPUT_RECOVERIES})",
                        self.progress.output_recoveries
                    )));
                    if let Err(error) = append_user(&core.session, TRUNCATED_CALL_NUDGE) {
                        return Step::Done(TurnOutcome::error("session_write", error.to_string()));
                    }
                    return Step::Restart;
                }
                let message = "the model's tool call was cut off by the output token limit after the output-recovery allowance ran out; nothing was executed. Raise [model] max_output_tokens or split the task into smaller steps."
                    .to_string();
                append_error(&core.session, &code, &message, false);
                let _ = tx.send(AgentEvent::Guard { code, message });
                self.finish_model_summary("repeated tool calls were cut off by the output limit")
                    .await;
                return Step::Done(TurnOutcome::ok(TurnStatus::Stalled));
            }
            Err(err) => {
                if let Some(partial) = partial.take()
                    && let Err(error) = append_assistant(&core.session, partial)
                {
                    tracing::warn!(%error, "cannot persist partial assistant output");
                }
                let code = err.class.code().to_string();
                report_error(core.as_ref(), tx, &code, &err.message, true);
                return Step::Done(TurnOutcome::error(&code, err.message));
            }
        };
        Step::Next(assistant)
    }

    /// A thinking model spends output tokens on reasoning before it emits
    /// anything: reserve the quarter-of-window cap once the engine reports
    /// reasoning. Then read the served window once per turn.
    pub(super) async fn note_reasoning_and_window(&mut self, assistant: &AssistantData) {
        let core = self.core;
        raise_output_for_reasoning(
            core.as_ref(),
            &mut self.budget,
            &mut self.progress,
            &self.static_prompt,
            assistant,
            self.tx,
        );
        if self.window_probe_pending {
            self.window_probe_pending = false;
            if let Some(window) = detect_served_window(core.as_ref()).await {
                let known = core
                    .window
                    .server_window
                    .load(std::sync::atomic::Ordering::Relaxed);
                let window = if known > 0 { window.min(known) } else { window };
                core.remember_window(window);
                self.budget = self
                    .budget
                    .resized_to(window, core.model.budget.max_output_tokens);
                let _ = self.tx.send(AgentEvent::WindowDetected {
                    window,
                    source: "llama.cpp after the first reply".into(),
                });
                context_window_event(self.tx, &self.budget, assistant);
            }
        }
    }

    /// Judge the reply's usage for a prompt the server may have cut. A
    /// confirmed signal ends the turn: a reply written against a prompt the
    /// server cut is not trustworthy.
    pub(super) async fn check_truncation(
        &mut self,
        assistant: &AssistantData,
        assembled: &crate::context::AssembledContext,
    ) -> Step {
        let core = self.core;
        let tx = self.tx;
        let signal =
            match detect_truncation(&mut self.budget, assistant, assembled.estimated_tokens) {
                Some(signal) => {
                    let exact = if signal.kind == SignalKind::Engine || self.omni.is_some() {
                        None
                    } else {
                        exact_prompt_tokens(core.as_ref(), assembled).await
                    };
                    let mut check = core.window.usage_check.lock().expect("usage check lock");
                    let verdict = judge_truncation(
                        signal,
                        assistant.usage.as_ref(),
                        assembled.estimated_tokens,
                        exact,
                        &self.budget,
                        &mut check,
                    );
                    let warn = |check: &mut UsageCheck, code: &str, message: String| {
                        if !check.warned {
                            check.warned = true;
                            append_custom(&core.session, code, json!({"message": message}));
                            let _ = tx.send(AgentEvent::Notice(message));
                        }
                    };
                    match verdict {
                        TruncationVerdict::Confirmed(signal) => Some(signal),
                        TruncationVerdict::UsageUnreliable(message) => {
                            // `tot doctor` reports what the session observed.
                            let key = crate::provider::probe::tool_probe_key(
                                core.model.provider.as_ref(),
                                None,
                            );
                            if let Err(error) = crate::doctor::store_usage_mismatch(
                                &core
                                    .paths
                                    .data_dir
                                    .join(crate::doctor::USAGE_MISMATCH_CACHE),
                                &key,
                                &message,
                            ) {
                                tracing::warn!(%error, "cannot record the usage mismatch");
                            }
                            // Always worth one notice, even after a suspicion.
                            check.warned = false;
                            warn(&mut check, "usage-unreliable", message);
                            None
                        }
                        TruncationVerdict::Suspected(message) => {
                            warn(&mut check, "truncation-suspected", message);
                            None
                        }
                        TruncationVerdict::Dismissed => None,
                        TruncationVerdict::EstimateHigh { excess } => {
                            // Prose is calibrated from usage; the schemas are
                            // the fixed term that calibration cannot reach.
                            self.tool_specs_cost = self.tool_specs_cost.lowered_by(excess);
                            check.tools_tokens = Some(self.tool_specs_cost.tokens);
                            None
                        }
                    }
                }
                None => {
                    if let Ok(mut check) = core.window.usage_check.lock() {
                        check.shortfall = None;
                    }
                    None
                }
            };
        let Some(signal) = signal else {
            return Step::Next(());
        };
        if let Some(limit) = signal.limit
            && limit < self.budget.context_window
        {
            core.window
                .server_window
                .store(limit, std::sync::atomic::Ordering::Relaxed);
            core.remember_window(limit);
            self.budget = self.budget.shrunk_to(limit);
        }
        let message = signal.message(&self.budget, assembled.estimated_tokens);
        append_custom(
            &core.session,
            "context-truncated",
            json!({
                "signal": signal.source,
                "prompt_tokens": signal.prompt_tokens,
                "estimated_tokens": assembled.estimated_tokens,
                "context_window": self.budget.context_window,
                "limit": signal.limit,
            }),
        );
        if self.queue_work_recovery(super::turn::TRUNCATED_CAUSE) {
            return Step::Restart;
        }
        append_error(&core.session, "context_truncated", &message, false);
        let _ = tx.send(AgentEvent::Guard {
            code: "context_truncated".into(),
            message: message.clone(),
        });
        let _ = tx.send(AgentEvent::Notice(
            "the turn ended because the prompt was truncated. Run /compact to rebuild a fitting summary, or /new to start a fresh branch; do not continue this one.".into(),
        ));
        Step::Done(TurnOutcome::ok(TurnStatus::ContextTruncated))
    }

    /// Report a prefix-cache streak that stayed cold for two consecutive calls.
    pub(super) fn watch_cache(&mut self, assistant: &AssistantData) {
        let Some(prefix) = &self.request_prefix else {
            return;
        };
        if let Some(cold) = self.cache_watch.observe(
            assistant.usage.as_ref(),
            prefix,
            self.compacted_since_model_call
                .then_some("conversation compacted"),
        ) {
            let message = format!(
                "prompt cache hit {}% on two consecutive requests; likely invalidator: {}. Keep one session on one server slot and avoid changing the profile or tool list mid-session.",
                cold.percent, cold.invalidator
            );
            append_custom(
                &self.core.session,
                "cache-cold",
                json!({
                    "cache_percent": cold.percent,
                    "likely_invalidator": cold.invalidator,
                    "prompt_tokens": assistant.usage.as_ref().map(|usage| usage.prompt_tokens),
                    "cached_tokens": assistant.usage.as_ref().and_then(|usage| usage.cached_tokens),
                }),
            );
            let _ = self.tx.send(AgentEvent::Notice(message));
        }
    }

    /// Repair a reply the model wrote badly, and either retry with a nudge or
    /// end the turn when the recovery allowance is spent.
    pub(super) async fn recover_and_retry(&mut self, assistant: &mut AssistantData) -> Step {
        let core = self.core;
        let tx = self.tx;
        // A successful reply means the current context fits. A later fill can
        // compact or retry on its own allowance instead of a per-turn budget.
        self.compacted_since_model_call = false;
        self.progress.recovered_context();
        if let Some(omni) = &self.omni {
            // A native socket is stateful. The ordinary HTTP recovery sends
            // a rebuilt request, possibly repairing tool calls out of plain
            // prose or replaying a prompt. Neither is safe for a live
            // microphone turn. Never dispatch a text-repaired call.
            let bad_stop = matches!(
                assistant.stop_reason.as_deref(),
                Some(REPETITION_STOP | "length" | "max_tokens")
            );
            let empty = assistant
                .content
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
                && assistant
                    .tool_calls
                    .as_deref()
                    .is_none_or(|calls| calls.is_empty());
            if bad_stop || empty {
                assistant.tool_calls = None;
                if let Err(error) = append_assistant(&core.session, assistant.clone()) {
                    return Step::Done(TurnOutcome::error("session_write", error.to_string()));
                }
                omni.release().await;
                let message = "Realtime response was incomplete or empty; stopped without replaying media or running partial tools. Start a new turn.";
                report_error(core.as_ref(), tx, "omni_incomplete", message, true);
                return Step::Done(TurnOutcome::budget("omni_incomplete", message));
            }
            return Step::Next(());
        }
        let recovery = recover_output(
            core.as_ref(),
            assistant,
            &mut self.progress,
            &mut self.call_ledger,
            self.budget.max_output_tokens,
        );
        if let Some(notice) = recovery.notice {
            let _ = tx.send(AgentEvent::Notice(notice));
        }
        let Some(nudge) = recovery.nudge else {
            return Step::Next(());
        };
        if recovery.structured_invalid {
            if self.progress.output_recoveries < MAX_OUTPUT_RECOVERIES {
                self.progress.output_recoveries += 1;
                if let Err(err) = append_assistant(&core.session, assistant.clone())
                    .and_then(|()| append_user(&core.session, &nudge))
                {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                return Step::Restart;
            }
            if let Err(err) = append_assistant(&core.session, assistant.clone()) {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            let message = format!(
                "structured output did not match the requested schema after {} repairs; no invalid JSON was accepted",
                self.progress.output_recoveries
            );
            report_error(core.as_ref(), tx, "structured_output", &message, true);
            return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
        }
        // A length stop concerns the output reservation, not the input
        // context. Use the bounded raise/nudge path below before halting.
        if recovery.degenerate && self.queue_work_recovery(super::turn::REPETITION_CAUSE) {
            if let Err(err) = append_assistant(&core.session, assistant.clone()) {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            return Step::Restart;
        }
        // Before repeating the same nudge, change something. A cut reply
        // usually means the reservation was too small, so the first length
        // stop doubles it; if that is not possible and the model profile names
        // a thinking control, one retry runs with thinking off. Only then does
        // the unchanged nudge repeat.
        let mut retried = false;
        if recovery.length_stop && !self.progress.output_raised {
            let target = self.budget.max_output_tokens.saturating_mul(2);
            let (old, new) = apply_output_raise(
                core.as_ref(),
                &mut self.budget,
                &mut self.progress,
                &self.static_prompt,
                target,
                tx,
            );
            retried = new > old;
        }
        if !retried
            && recovery.length_stop
            && !self.progress.thinking_retry_used
            && !self.force_thinking_off
            && !core
                .model
                .model_profile
                .thinking_off(!core.surface.tool_specs.is_empty())
            && core
                .model
                .model_profile
                .request_extra_body_thinking_off()
                .is_some()
        {
            self.progress.thinking_retry_used = true;
            self.force_thinking_off = true;
            retried = true;
            let _ = tx.send(AgentEvent::Notice(
                "retrying once with thinking off through the profile's thinking_control: reasoning was using the whole output budget"
                    .into(),
            ));
        }
        if retried {
            self.progress.output_recoveries += 1;
            if let Err(err) = append_assistant(&core.session, assistant.clone())
                .and_then(|()| append_user(&core.session, &nudge))
            {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            return Step::Restart;
        }
        if self.progress.output_recoveries < MAX_OUTPUT_RECOVERIES {
            self.progress.output_recoveries += 1;
            if let Err(err) = append_assistant(&core.session, assistant.clone())
                .and_then(|()| append_user(&core.session, &nudge))
            {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            return Step::Restart;
        }
        if recovery.degenerate {
            let _ = append_assistant(&core.session, assistant.clone());
            let message = "the model kept repeating itself; stopped. Try again, lower the temperature, or raise the repetition penalty in the model profile's extra_body.";
            append_error(&core.session, "repetition", message, true);
            let _ = tx.send(AgentEvent::Guard {
                code: "repetition".into(),
                message: message.into(),
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Stalled));
        }
        // The recovery allowance is gone and the last reply was not an
        // answer. Ending `Done` here reported success for a turn that
        // produced nothing; a budget stop with the reason is the truth.
        if recovery.empty_reply || recovery.length_stop {
            let _ = append_assistant(&core.session, assistant.clone());
            let code = if recovery.empty_reply {
                "empty_reply"
            } else {
                "output_limit"
            };
            let message = format!(
                "the model returned no usable reply after {MAX_OUTPUT_RECOVERIES} output recoveries ({code}): {} The turn ended without a result; raise [model] max_output_tokens or [model] context_window, or turn thinking off with the profile's thinking_control.",
                if recovery.empty_reply {
                    "the last replies were empty"
                } else {
                    "the last replies were cut at the output limit"
                }
            );
            report_error(core.as_ref(), tx, code, &message, false);
            return Step::Done(TurnOutcome::budget(code, message));
        }
        Step::Next(())
    }

    /// Report usage and append the assistant entry. The bool says whether the
    /// reply carried tool calls.
    pub(super) fn record_assistant(&mut self, assistant: &AssistantData) -> Step<bool> {
        if let Some(usage) = &assistant.usage {
            let _ = self.tx.send(AgentEvent::Context {
                used: usage.prompt_tokens,
                window: self.budget.context_window,
            });
        }
        if let Err(err) = append_assistant(&self.core.session, assistant.clone()) {
            let message = format!("cannot append assistant entry: {err}");
            let _ = self.tx.send(AgentEvent::Error {
                code: "session_write".into(),
                message: message.clone(),
                recoverable: false,
            });
            return Step::Done(TurnOutcome::error("session_write", message));
        }
        Step::Next(
            assistant
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty()),
        )
    }
}

/// The served model's window, read right after it answered: a gateway has it
/// loaded then, so `/slots` and `/props` describe this model.
async fn detect_served_window(core: &Core) -> Option<u32> {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::provider::probe::served_window(core.model.provider.as_ref()),
    )
    .await
    .ok()
    .flatten()
}

fn context_window_event(
    tx: &UnboundedSender<AgentEvent>,
    budget: &TokenBudget,
    assistant: &AssistantData,
) {
    if let Some(usage) = &assistant.usage {
        let _ = tx.send(AgentEvent::Context {
            used: usage.prompt_tokens,
            window: budget.context_window,
        });
    }
}

/// Raise the output reservation for a thinking model once the engine proved it
/// reasons: `reasoning_tokens` in usage, or a length stop on reasoning alone.
/// Returns the old and new caps when the raise happened.
fn raise_output_for_reasoning(
    core: &Core,
    budget: &mut TokenBudget,
    progress: &mut RunProgress,
    static_prompt: &StaticPrompt,
    assistant: &AssistantData,
    tx: &UnboundedSender<AgentEvent>,
) -> Option<(u32, u32)> {
    if progress.output_raised {
        return None;
    }
    let reasoned = assistant
        .usage
        .as_ref()
        .and_then(|usage| usage.reasoning_tokens)
        .unwrap_or(0)
        > 0
        || (assistant.content.is_none()
            && assistant
                .stop_reason
                .as_deref()
                .is_some_and(|reason| matches!(reason, "length" | "max_tokens")));
    if !reasoned {
        return None;
    }
    let target =
        crate::context::output_reservation(budget.context_window, budget.max_output_tokens, true);
    let (old, new) = apply_output_raise(core, budget, progress, static_prompt, target.tokens, tx);
    (old != new).then_some((old, new))
}

/// Apply a larger output reservation when the prompt still fits. Returns the
/// old and new caps.
fn apply_output_raise(
    core: &Core,
    budget: &mut TokenBudget,
    progress: &mut RunProgress,
    static_prompt: &StaticPrompt,
    target: u32,
    tx: &UnboundedSender<AgentEvent>,
) -> (u32, u32) {
    let old = budget.max_output_tokens;
    let capped = target.min((budget.context_window / 4).max(1));
    if capped <= old {
        return (old, old);
    }
    let raised = budget.resized_to(budget.context_window, capped);
    if static_prompt.total > raised.usable_prompt() {
        // A bigger reservation would squeeze the fixed prompt out.
        return (old, old);
    }
    *budget = raised;
    progress.output_raised = true;
    let _ = tx.send(AgentEvent::Notice(format!(
        "raised the output limit from {old} to {capped} tokens (window {}); reasoning counts against the same budget",
        budget.context_window
    )));
    if let Ok(mut session) = core.session.lock() {
        let data = CustomData::new("output-limit")
            .with("from", old)
            .with("to", capped)
            .with("window", budget.context_window)
            .with("reason", "thinking model");
        if let Err(error) = session.append(EntryKind::Custom(data)) {
            tracing::warn!(%error, "cannot record the raised output limit");
        }
    }
    (old, capped)
}

struct StreamAccum {
    content: String,
    reasoning: String,
    calls: CallAccumulator,
    usage: Option<Usage>,
    finish: Option<String>,
    think: crate::agent::output::ThinkSplitter,
    content_loop: crate::agent::output::RepetitionGuard,
    reasoning_loop: crate::agent::output::RepetitionGuard,
    /// Set when the repetition guard stopped the stream.
    degenerate: bool,
    /// The model profile's `strip_reasoning`: reasoning is shown live but
    /// never persisted in the session entry.
    strip_reasoning: bool,
    /// When the request was sent, and when tokens first and last arrived.
    sent: Instant,
    first_token: Option<Instant>,
    last_token: Option<Instant>,
}

impl StreamAccum {
    /// Content streamed so far, without tool calls, for a cancelled or failed
    /// generation. Keeps the branch useful after an interruption.
    fn partial(&self, stop_reason: &str) -> Option<AssistantData> {
        let keep_reasoning = !self.strip_reasoning && !self.reasoning.is_empty();
        if self.content.trim().is_empty() && !keep_reasoning {
            return None;
        }
        Some(AssistantData {
            content: if self.content.is_empty() {
                None
            } else {
                Some(self.content.clone())
            },
            reasoning: keep_reasoning.then(|| self.reasoning.clone()),
            tool_calls: None,
            usage: self.usage.clone(),
            stop_reason: Some(stop_reason.to_string()),
        })
    }

    fn new() -> Self {
        Self {
            content: String::new(),
            reasoning: String::new(),
            calls: CallAccumulator::new(),
            usage: None,
            finish: None,
            think: crate::agent::output::ThinkSplitter::default(),
            content_loop: crate::agent::output::RepetitionGuard::default(),
            reasoning_loop: crate::agent::output::RepetitionGuard::reasoning(),
            degenerate: false,
            strip_reasoning: false,
            sent: Instant::now(),
            first_token: None,
            last_token: None,
        }
    }

    fn token_arrived(&mut self) {
        let now = Instant::now();
        self.first_token.get_or_insert(now);
        self.last_token = Some(now);
    }

    /// Add harness-side timing to the usage report: time to first token
    /// always, and generation speed when the server did not report one.
    fn measure(&mut self) {
        let (Some(usage), Some(first)) = (self.usage.as_mut(), self.first_token) else {
            return;
        };
        usage.first_token_ms = Some(
            first
                .duration_since(self.sent)
                .as_millis()
                .min(u128::from(u32::MAX)) as u32,
        );
        if usage.tokens_per_sec.is_none()
            && usage.completion_tokens > 1
            && let Some(last) = self.last_token
        {
            let secs = last.duration_since(first).as_secs_f64();
            // Shorter spans are dominated by network jitter.
            if secs >= 0.2 {
                usage.tokens_per_sec = Some((f64::from(usage.completion_tokens - 1) / secs) as f32);
            }
        }
    }

    /// A reply that only reasoned (no text, no tool call) is a parser or
    /// thinking-policy problem, not an answer: say so visibly. The loop's
    /// empty-response nudge then retries instead of completing the turn.
    fn warn_reasoning_only(&self, tx: &UnboundedSender<AgentEvent>) {
        let cut_short = matches!(self.finish.as_deref(), Some("length") | Some("max_tokens"));
        if self.content.trim().is_empty()
            && !self.calls.has_named_call()
            && !self.reasoning.trim().is_empty()
            && !cut_short
            && !self.degenerate
        {
            let _ = tx.send(AgentEvent::Guard {
                code: "reasoning_only".into(),
                message: "the model replied with reasoning only: no answer text and no tool call. Retrying with a nudge. If this repeats, the server's reasoning parser may be swallowing the answer or tool call (check reasoning_field and the engine's reasoning parser), or set thinking = \"off\" with a thinking_control in the model profile.".into(),
            });
        }
    }

    /// Count reasoning tokens from the text when the server reported usage
    /// without them, so the token meter shows them for every engine.
    fn estimate_reasoning_tokens(&mut self, budget: &TokenBudget) {
        if let Some(usage) = self.usage.as_mut()
            && usage.reasoning_tokens.is_none()
            && !self.reasoning.trim().is_empty()
        {
            usage.reasoning_tokens = Some(budget.estimate_text(&self.reasoning));
        }
    }

    /// Route streamed content through the think splitter, then watch both
    /// buffers for a degenerate loop.
    fn push_content(&mut self, delta: &str, tx: &UnboundedSender<AgentEvent>) {
        let pieces = self.think.push(delta);
        self.route(pieces, tx);
    }

    fn push_reasoning(&mut self, delta: String, tx: &UnboundedSender<AgentEvent>) {
        self.route(vec![crate::agent::output::Piece::Reasoning(delta)], tx);
    }

    fn route(
        &mut self,
        pieces: Vec<crate::agent::output::Piece>,
        tx: &UnboundedSender<AgentEvent>,
    ) {
        for piece in pieces {
            match piece {
                crate::agent::output::Piece::Text(text) => {
                    self.content.push_str(&text);
                    let _ = tx.send(AgentEvent::TextDelta(text));
                }
                crate::agent::output::Piece::Reasoning(text) => {
                    self.reasoning.push_str(&text);
                    let _ = tx.send(AgentEvent::ReasoningDelta(text));
                }
            }
        }
        if let Some(keep) = self.content_loop.check(&self.content) {
            self.content.truncate(keep);
            self.degenerate = true;
        }
        if let Some(keep) = self.reasoning_loop.check(&self.reasoning) {
            self.reasoning.truncate(keep);
            self.degenerate = true;
        }
    }

    /// Reject a call whose arguments did not close because the output limit cut
    /// the stream. A truncated call must never reach the batch: partial JSON
    /// used to become a string value and then ran with corrupted arguments.
    /// Other invalid JSON is left for the repair layer, which can fix common
    /// model mistakes.
    fn validate_calls(&self) -> Result<(), ProviderError> {
        if self.degenerate {
            return Ok(());
        }
        self.calls.check_truncation(self.finish.as_deref())
    }

    /// Emit anything the think splitter held back, and move reasoning that a
    /// template left as `...</think>` without an opening tag.
    fn settle_reasoning(&mut self, tx: &UnboundedSender<AgentEvent>) {
        let pieces = self.think.flush();
        self.route(pieces, tx);
        if !self.think.opened()
            && let Some((reasoning, content)) =
                crate::agent::output::split_unopened_think(&self.content)
        {
            if !reasoning.is_empty() {
                if !self.reasoning.is_empty() {
                    self.reasoning.push('\n');
                }
                self.reasoning.push_str(&reasoning);
            }
            self.content = content;
        }
        if self.think.opened() {
            self.content = self.content.trim_start().to_string();
        }
    }

    fn finalize(self, ledger: &mut CallLedger) -> AssistantData {
        let mut calls = Vec::new();
        // The engine id stops here: the session only ever sees the ledger's
        // internal id, assigned in arrival order.
        for call in self.calls.into_calls() {
            calls.push(ToolCall {
                id: ledger.next_id(),
                arguments: call.parsed_arguments(),
                name: call.name,
            });
        }
        AssistantData {
            content: if self.content.is_empty() {
                None
            } else {
                Some(self.content)
            },
            reasoning: if self.reasoning.is_empty() || self.strip_reasoning {
                None
            } else {
                Some(self.reasoning)
            },
            tool_calls: if calls.is_empty() { None } else { Some(calls) },
            usage: self.usage,
            stop_reason: if self.degenerate {
                Some(REPETITION_STOP.into())
            } else {
                self.finish.or_else(|| Some("stop".into()))
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_assistant(
    core: &Core,
    request: ChatRequest,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    budget: &mut TokenBudget,
    estimated_tokens: u32,
    char_count: usize,
    tool_specs_cost: ToolSpecCost,
    partial: &mut Option<AssistantData>,
    ledger: &mut CallLedger,
    progress: Option<&mut RunProgress>,
    provider_override: Option<std::sync::Arc<dyn crate::provider::Provider>>,
) -> Result<AssistantData, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::new(
            ErrorClass::Cancelled,
            "generation cancelled",
        ));
    }
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
    let child = cancel.child_token();
    let provider = provider_override.unwrap_or_else(|| core.model.provider.clone());
    let task = tokio::spawn(async move {
        provider.chat_stream(request, etx, child).await;
    });
    let mut accum = StreamAccum::new();
    accum.strip_reasoning = core.model.model_profile.strip_reasoning();
    let mut failure: Option<ProviderError> = None;
    // An endpoint whose usage report proved wrong teaches nothing.
    let calibrate = !core
        .window
        .usage_check
        .lock()
        .map(|check| check.unreliable)
        .unwrap_or(false);
    while let Some(item) = erx.recv().await {
        if let Some(err) = handle_stream_item(
            item,
            &mut accum,
            tx,
            budget,
            estimated_tokens,
            char_count,
            tool_specs_cost,
            calibrate,
            cancel,
        ) {
            failure = Some(err);
            break;
        }
        if accum.degenerate {
            // Stop paying for a loop; the provider task is aborted below.
            break;
        }
    }
    task.abort();
    let _ = task.await;
    accum.settle_reasoning(tx);
    accum.measure();
    accum.estimate_reasoning_tokens(budget);
    accum.warn_reasoning_only(tx);
    if let Some(usage) = &accum.usage {
        let _ = tx.send(AgentEvent::Usage(usage.clone()));
    }
    if let Err(err) = accum.validate_calls() {
        // A truncated call was cut by the output limit, not cancelled.
        *partial = accum.partial("length");
        return Err(err);
    }
    if let Some(err) = failure {
        *partial = accum.partial("cancelled");
        return Err(err);
    }
    if cancel.is_cancelled() {
        *partial = accum.partial("cancelled");
        return Err(ProviderError::new(
            ErrorClass::Cancelled,
            "generation cancelled",
        ));
    }
    // A plan restated in a later model call never fills the per-stream window.
    // The reasoning is checked before `finalize`, which drops it when the
    // profile strips reasoning from the session. The existing repetition
    // recovery path does the rest.
    let text_trip = if accum.degenerate {
        None
    } else {
        progress.and_then(|progress| progress.observe_reasoning(Some(&accum.reasoning)))
    };
    let reasoning_chars = accum.reasoning.chars().count();
    let mut assistant = accum.finalize(ledger);
    if let Some(trip) = text_trip {
        assistant.stop_reason = Some(REPETITION_STOP.into());
        append_custom(
            &core.session,
            "reasoning-repeat",
            json!({
                "blocks": trip.blocks,
                "reasoning_chars": reasoning_chars,
            }),
        );
    }
    Ok(assistant)
}

#[allow(clippy::too_many_arguments)]
fn handle_stream_item(
    item: Result<StreamEvent, ProviderError>,
    accum: &mut StreamAccum,
    tx: &UnboundedSender<AgentEvent>,
    budget: &mut TokenBudget,
    estimated_tokens: u32,
    char_count: usize,
    tool_specs_cost: ToolSpecCost,
    calibrate: bool,
    cancel: &CancellationToken,
) -> Option<ProviderError> {
    if cancel.is_cancelled() {
        return Some(ProviderError::new(
            ErrorClass::Cancelled,
            "generation cancelled",
        ));
    }
    match item {
        Err(err) => Some(err),
        Ok(StreamEvent::Delta(text)) => {
            accum.token_arrived();
            accum.push_content(&text, tx);
            None
        }
        Ok(StreamEvent::ReasoningDelta(text)) => {
            accum.token_arrived();
            accum.push_reasoning(text, tx);
            None
        }
        Ok(StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments,
        }) => {
            accum.token_arrived();
            accum
                .calls
                .push(index, id.as_deref(), name.as_deref(), arguments.as_deref());
            None
        }
        Ok(StreamEvent::Usage(usage)) => {
            if usage.prompt_tokens > 0 && calibrate {
                // The schemas have their own fixed price; learn the prose
                // ratio from the rest of the request only.
                budget.calibrate_with_fixed(char_count, usage.prompt_tokens, tool_specs_cost);
                budget.observe_usage(usage.prompt_tokens, estimated_tokens);
            }
            // Merge every report; the single `AgentEvent::Usage` is emitted
            // after the stream closes, so a server that repeats usage on each
            // chunk does not produce duplicate UI events.
            let merged = match accum.usage.as_mut() {
                Some(existing) => {
                    existing.merge(&usage);
                    existing.clone()
                }
                None => usage,
            };
            accum.usage = Some(merged);
            None
        }
        Ok(StreamEvent::Finish(reason)) => {
            accum.finish = Some(reason);
            None
        }
    }
}

/// Bounded retry of transient model-call failures within one turn.
struct RetryState {
    /// Retries already scheduled.
    attempts: u32,
    max: u32,
    waited: Duration,
    deadline: Duration,
    base: Duration,
}

impl RetryState {
    fn new(config: &crate::config::ModelConfig) -> Self {
        Self {
            attempts: 0,
            max: config.retries,
            waited: Duration::ZERO,
            deadline: Duration::from_secs(config.retry_deadline_secs),
            base: Duration::from_millis(config.retry_backoff_ms),
        }
    }

    /// The wait before the next attempt, or `None` when the retries or the
    /// deadline are spent. Backoff is 1x, 4x, 15x the base with +-20%
    /// jitter; a `Retry-After` is honored when it is longer.
    fn next_delay(&mut self, err: &ProviderError) -> Option<Duration> {
        if self.attempts >= self.max {
            return None;
        }
        let step = [1u32, 4, 15][(self.attempts as usize).min(2)];
        let backoff = self.base.mul_f64(f64::from(step) * jitter());
        let delay = err.retry_after.map_or(backoff, |after| after.max(backoff));
        if self.waited + delay > self.deadline {
            return None;
        }
        self.attempts += 1;
        self.waited += delay;
        Some(delay)
    }

    /// The final error, naming how many attempts were made.
    fn exhausted(&self, mut err: ProviderError) -> ProviderError {
        if self.attempts > 0 {
            err.message = format!(
                "{} (gave up after {} attempts)",
                err.message,
                self.attempts + 1
            );
        }
        err
    }
}

/// A factor in 0.8..1.2 from the clock, so concurrent clients do not retry
/// in lockstep. No randomness crate is needed for this.
fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    0.8 + f64::from(nanos % 1000) / 1000.0 * 0.4
}

/// `stop_reason` recorded when the repetition guard cut the stream.
const REPETITION_STOP: &str = "repetition";
/// Nudges for broken output (loops, cut-offs, empty replies) per turn.
const MAX_OUTPUT_RECOVERIES: u32 = 3;

/// Fed back as a user message when the output limit cut a tool call before
/// its JSON closed. The call is never dispatched, so no result can be paired
/// with it; the message is the recovery step.
const TRUNCATED_CALL_NUDGE: &str = "[totality] your tool call was cut off by the output token limit, so nothing ran. Send smaller calls: one short step per call instead of one long script or one large write, then continue.";

#[derive(Default)]
struct OutputRecovery {
    /// One line for the user.
    notice: Option<String>,
    /// A harness message for the model; the loop continues after it.
    nudge: Option<String>,
    degenerate: bool,
    /// The reply was not a valid instance of the requested schema. It must
    /// never settle as the final answer.
    structured_invalid: bool,
    /// The reply was cut by the output limit.
    length_stop: bool,
    /// The reply carried no text and no tool call.
    empty_reply: bool,
}

/// Repair what can be repaired in place (tool calls written as text) and name
/// a nudge for what cannot (a loop, an output-limit cut, an empty reply).
fn recover_output(
    core: &Core,
    assistant: &mut AssistantData,
    progress: &mut RunProgress,
    ledger: &mut CallLedger,
    output_limit: u32,
) -> OutputRecovery {
    let mut out = OutputRecovery::default();
    if assistant.stop_reason.as_deref() == Some(REPETITION_STOP) {
        // Calls streamed alongside a loop are not trustworthy.
        assistant.tool_calls = None;
        out.degenerate = true;
        out.notice = Some("repetition guard: the model started looping; generation stopped".into());
        out.nudge = Some("[totality] repetition guard: your output began repeating itself and was stopped. Do not restate it. Take one concrete next step: a single tool call, or a short final answer.".into());
        return out;
    }

    let has_native = assistant
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    if !has_native
        && core.model.model_profile.tool_mode != crate::config::ToolMode::Native
        && let Some(content) = assistant.content.as_deref()
    {
        let active: Vec<&str> = core.surface.tools.iter().map(|tool| tool.name()).collect();
        if let Some(found) = crate::agent::output::extract_text_calls(content, &active) {
            let calls: Vec<ToolCall> = found
                .calls
                .into_iter()
                .map(|call| ToolCall {
                    id: ledger.next_id(),
                    name: call.name,
                    arguments: call.arguments,
                })
                .collect();
            if !progress.text_calls_noticed {
                progress.text_calls_noticed = true;
                out.notice = Some(format!(
                    "recovered {} tool call(s) the model wrote as text ({}); if this repeats, enable native tool calling on the server (llama.cpp: --jinja)",
                    calls.len(),
                    found.format
                ));
            }
            assistant.content = (!found.prose.is_empty()).then_some(found.prose);
            assistant.tool_calls = Some(calls);
        }
    }

    // Schema validation applies to final answers only. A tool call recovered
    // from assistant text above is an intermediate step, not a finished reply.
    let has_native = assistant
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    if let Some(schema) = &core.model.structured
        && !has_native
    {
        let content = assistant.content.as_deref().unwrap_or("");
        if let Err(error) = schema.validate_response(content) {
            out.structured_invalid = true;
            out.notice = Some(format!(
                "structured output did not match {:?}: {error}; asking the model to repair it",
                schema.name
            ));
            out.nudge = Some(format!(
                "[totality] structured output rejected: {error}. Reply with exactly one JSON document that matches the schema {}. No prose and no Markdown fence.",
                serde_json::to_string(&schema.schema).unwrap_or_default()
            ));
            return out;
        }
    }

    let calls = assistant.tool_calls.as_deref().unwrap_or_default();
    let content_empty = assistant
        .content
        .as_deref()
        .is_none_or(|c| c.trim().is_empty());
    // A model that hit its output limit mid-call delivered invalid JSON; the
    // call is dropped, never dispatched.
    if matches!(
        assistant.stop_reason.as_deref(),
        Some("length" | "max_tokens")
    ) {
        out.length_stop = true;
        let limit = format!(" ({output_limit} tokens)");
        if calls.is_empty() {
            out.nudge = Some(if content_empty {
                "[totality] output limit: you used the whole output budget thinking. Stop deliberating and act now: make one tool call or give a concise answer.".to_string()
            } else {
                "[totality] output limit: your response was cut off by the output token limit. Continue exactly where it stopped, without repeating what you already wrote.".to_string()
            });
        }
        if out.nudge.is_some() {
            out.notice = Some(format!(
                "the model hit its output token limit{limit}; raise [model] max_output_tokens if this repeats"
            ));
        }
    } else if calls.is_empty() && content_empty {
        out.empty_reply = true;
        out.nudge = Some("[totality] empty response: you returned no text and no tool call (reasoning alone is not an answer). Make the next tool call, or give your final answer outside the reasoning block.".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn partial_call_finalizes_with_synthetic_id_and_bad_json() {
        let mut accum = StreamAccum::new();
        accum.calls.push(0, None, Some("read"), Some("{not json"));
        let mut ledger = CallLedger::default();
        let assistant = accum.finalize(&mut ledger);
        let calls = assistant.tool_calls.unwrap();
        assert_eq!(calls[0].id, "call_0001");
        assert!(matches!(&calls[0].arguments, Value::String(_)));
        // Ids must not repeat across messages, or replayed history pairs a
        // call with another call's result.
        let mut again = StreamAccum::new();
        again.calls.push(0, None, Some("read"), None);
        let second = again.finalize(&mut ledger).tool_calls.unwrap();
        assert_eq!(second[0].id, "call_0002");
        assert_ne!(calls[0].id, second[0].id);
    }

    #[test]
    fn a_length_cut_invalid_call_is_rejected_before_dispatch() {
        let mut accum = StreamAccum::new();
        accum.finish = Some("length".into());
        accum.calls.push(
            0,
            None,
            Some("write"),
            Some("{\"path\":\"big.rs\",\"content\":\"fn a"),
        );
        let err = accum.validate_calls().expect_err("truncated call");
        assert_eq!(err.class, ErrorClass::ToolCallTruncated);
        assert!(err.message.contains("incomplete"), "{}", err.message);
        assert!(err.message.contains("max_output_tokens"), "{}", err.message);
    }

    #[test]
    fn a_length_cut_call_without_arguments_is_rejected() {
        let mut accum = StreamAccum::new();
        accum.finish = Some("max_tokens".into());
        // The stream stopped after the name, before any argument text.
        accum.calls.push(0, None, Some("todo"), None);
        let err = accum.validate_calls().expect_err("truncated call");
        assert_eq!(err.class, ErrorClass::ToolCallTruncated);
        assert!(err.message.contains("incomplete"), "{}", err.message);
    }

    #[test]
    fn a_complete_call_is_not_rejected_at_the_output_limit() {
        let mut accum = StreamAccum::new();
        accum.finish = Some("length".into());
        accum
            .calls
            .push(0, None, Some("read"), Some("{\"path\":\"a.rs\"}"));
        assert!(accum.validate_calls().is_ok());
    }
}
