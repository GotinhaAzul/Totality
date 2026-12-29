//! The turn loop's threaded state and its phases: prompt assembly,
//! compaction, the request, execution of tool batches, and steering.

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context::compact::FindingSummary;
use crate::context::{self, StaticPrompt, TokenBudget, ToolSpecCost};
use crate::provider::{ChatMessage, ChatRequest};
use crate::session::ToolCall;
use crate::tools::ToolResult;

use super::batch::{BatchOutcome, execute_batch};
use super::support::{
    CacheWatch, append_custom, append_error, append_tool_result, append_user, append_user_with,
    assemble_context, compact_session, end_budget_context, end_context_truncated,
    exact_prompt_tokens, finish_with_summary, leading_system, record_prompt_prefix, report_error,
    report_renewal, request_pivot, request_tools, static_prompt_failure, thinking_policy_error,
};
use super::{
    AgentEvent, AgentState, Core, Step, TurnContext, TurnOutcome, TurnStatus, attachment_names,
    hook_context_notices, hook_env, hook_notices, hook_warnings,
};
use crate::agent::calls::CallLedger;
use crate::agent::gates::{self, LoopGuard};
use crate::agent::limits::{BudgetCheck, RunProgress, StopReason};

/// Recovery compactions get their own small per-turn allowance, independent
/// of (and without resetting) the normal tool permissions and limits.
const MAX_KEEP_WORK_RECOVERIES: u8 = 2;
pub(super) const REPETITION_CAUSE: &str = "the model began repeating itself";
pub(super) const TRUNCATED_CAUSE: &str = "the provider truncated the prompt";

#[derive(Clone, Copy)]
pub(super) enum CompactionTrigger {
    ContextError,
    Resume(&'static str),
}

/// Characters in the request's messages, without the fixed tool schemas.
fn conversation_chars(assembled: &context::AssembledContext) -> usize {
    assembled.messages.iter().map(ChatMessage::char_len).sum()
}

/// A snapshot of the corrections waiting at the tool boundary. Only pop
/// after the user entry commits. On any early exit (including a dropped
/// future), put the uncommitted suffix ahead of messages queued meanwhile.
struct PendingSteers<'a> {
    core: &'a Core,
    messages: std::collections::VecDeque<String>,
}

impl Drop for PendingSteers<'_> {
    fn drop(&mut self) {
        if !self.messages.is_empty()
            && let Ok(mut queue) = self.core.steering.lock()
        {
            self.messages.append(&mut queue);
            *queue = std::mem::take(&mut self.messages);
        }
    }
}

/// One turn's threaded state: the budget and prompt resolved before the loop,
/// the progress ledgers, and the flags each phase reads and writes.
pub(super) struct TurnState<'a> {
    pub(super) core: &'a std::sync::Arc<Core>,
    /// Native realtime transport for this turn only.
    pub(super) omni: Option<std::sync::Arc<crate::agent::omni::OmniTurnProvider>>,
    pub(super) tx: &'a UnboundedSender<AgentEvent>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) turn_start: Option<String>,
    pub(super) budget: TokenBudget,
    pub(super) static_prompt: StaticPrompt,
    pub(super) tool_specs_cost: ToolSpecCost,
    pub(super) tokenize: bool,
    pub(super) progress: RunProgress,
    pub(super) loop_guard: LoopGuard,
    pub(super) verify_configured: bool,
    pub(super) gate_tools: gates::GateTools,
    pub(super) read_available: bool,
    /// Force a tail-less compaction on the next request.
    pub(super) pending_compaction: Option<CompactionTrigger>,
    keep_work_recoveries: u8,
    /// Findings notes that failed this turn.
    pub(super) note_failures: u8,
    pub(super) cache_watch: CacheWatch,
    pub(super) call_ledger: CallLedger,
    replay_pair_check: context::ReplayPairCheck,
    pub(super) compacted_since_model_call: bool,
    pub(super) invalid_tool_calls: u32,
    pub(super) one_call_reminded: bool,
    /// One request with the profile's thinking control merged in, after a
    /// length stop showed reasoning is eating the output budget. It is turned
    /// back off as soon as that request is sent.
    pub(super) force_thinking_off: bool,
    request_output: u32,
    /// Probe the served window once per turn while it is still a guess.
    pub(super) window_probe_pending: bool,
    /// The prompt prefix of the request in flight, for the cache watch.
    pub(super) request_prefix: Option<context::PromptPrefix>,
}

impl<'a> TurnState<'a> {
    pub(super) fn begin(
        core: &'a std::sync::Arc<Core>,
        tx: &'a UnboundedSender<AgentEvent>,
        cancel: &'a CancellationToken,
        turn_start: Option<String>,
        turn: TurnContext,
        omni: Option<std::sync::Arc<crate::agent::omni::OmniTurnProvider>>,
    ) -> Result<Self, TurnOutcome> {
        let TurnContext {
            mut budget,
            static_prompt,
            tool_specs_cost,
            tokenize,
            notice: _,
            window_guessed,
        } = turn;
        let detected = core
            .window
            .detected_window
            .load(std::sync::atomic::Ordering::Relaxed);
        if detected > 0 && detected != budget.context_window {
            budget = budget.resized_to(detected, core.model.budget.max_output_tokens);
        }
        // Probe the served window once per turn while it is still a guess.
        let window_probe_pending = (omni.is_none() || crate::agent::omni::same_chat_endpoint(core))
            && !core.window.window_source.is_reliable()
            && detected == 0;
        let known_window = core
            .window
            .server_window
            .load(std::sync::atomic::Ordering::Relaxed);
        if known_window > 0 && known_window < budget.context_window {
            budget = budget.shrunk_to(known_window);
        }
        if let Some((code, message)) =
            static_prompt_failure(&static_prompt, &budget, window_guessed)
        {
            report_error(core, tx, &code, &message, false);
            return Err(TurnOutcome::budget(&code, message));
        }
        record_prompt_prefix(core);
        Ok(Self {
            core,
            omni,
            tx,
            cancel,
            turn_start,
            budget,
            static_prompt,
            tool_specs_cost,
            tokenize,
            progress: RunProgress::new(core.limits.clone()),
            loop_guard: LoopGuard::new(),
            verify_configured: !core.config.verify.steps.is_empty(),
            gate_tools: gates::GateTools::from_names(
                core.surface.tools.iter().map(|tool| tool.name()),
            ),
            read_available: core.surface.tools.iter().any(|tool| tool.name() == "read"),
            pending_compaction: None,
            keep_work_recoveries: 0,
            note_failures: 0,
            cache_watch: CacheWatch::default(),
            call_ledger: CallLedger::from_session(&core.session.lock().expect("session lock")),
            replay_pair_check: context::ReplayPairCheck::default(),
            compacted_since_model_call: false,
            invalid_tool_calls: 0,
            one_call_reminded: false,
            force_thinking_off: false,
            request_output: 0,
            window_probe_pending,
            request_prefix: None,
        })
    }

    /// Ask the normal prompt assembly path to compact rather than bypassing
    /// pre-compaction hooks, context limits, or the turn's cancel token.
    pub(super) fn queue_work_recovery(&mut self, cause: &'static str) -> bool {
        if !self.core.config.budgets.keep_work_going
            || self.keep_work_recoveries >= MAX_KEEP_WORK_RECOVERIES
            || self.cancel.is_cancelled()
        {
            return false;
        }
        self.keep_work_recoveries += 1;
        self.pending_compaction = Some(CompactionTrigger::Resume(cause));
        let _ = self.tx.send(AgentEvent::Notice(format!(
            "Keep work going: {cause}; compacting before resuming ({}/{MAX_KEEP_WORK_RECOVERIES}).",
            self.keep_work_recoveries
        )));
        true
    }

    /// Cancellation, the model-call budget checkpoint, and the stall check.
    pub(super) async fn check_guards(&mut self) -> Step {
        let core = self.core;
        let tx = self.tx;
        if self.cancel.is_cancelled() {
            append_error(
                &core.session,
                StopReason::Cancelled.code(),
                StopReason::Cancelled.message(),
                true,
            );
            let _ = tx.send(AgentEvent::Guard {
                code: "cancelled".into(),
                message: StopReason::Cancelled.message().into(),
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
        }
        match self.progress.model_checkpoint() {
            BudgetCheck::Ok => {}
            BudgetCheck::Renewed(reason) => {
                report_renewal(core.as_ref(), tx, &self.progress, reason)
            }
            BudgetCheck::Exhausted(reason) if self.progress.try_pivot() => {
                if let Err(err) = request_pivot(core.as_ref(), tx, &self.progress, reason) {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
            }
            BudgetCheck::Exhausted(reason) => {
                let message = self.progress.checkpoint_message(reason);
                self.finish_model_summary("the budget checkpoint found no progress")
                    .await;
                report_error(core, tx, reason.code(), &message, true);
                return Step::Done(TurnOutcome::ok(TurnStatus::Budget));
            }
        }
        self.stall_step().await
    }

    /// A user who selected a separate realtime gateway did not select the
    /// chat backend for automatic summaries, findings notes or tokenization
    /// of this conversation. Explicit later chat turns keep normal behavior.
    pub(super) fn allow_chat_aux(&self) -> bool {
        self.omni.is_none() || crate::agent::omni::same_chat_endpoint(self.core)
    }

    pub(super) async fn finish_model_summary(&self, reason: &str) {
        if let Some(omni) = &self.omni {
            omni.release().await;
        }
        if self.allow_chat_aux() {
            finish_with_summary(
                self.core.as_ref(),
                self.tx,
                self.cancel,
                &self.budget,
                self.tool_specs_cost,
                reason,
            )
            .await;
        } else {
            let _ = self.tx.send(AgentEvent::Notice(
                "No model summary was requested: this conversation uses a different endpoint from chat. Tool receipts remain in the session.".into(),
            ));
        }
    }

    /// Pivot or end the turn when the run stopped making progress. The same
    /// check runs before a model call and after a tool batch.
    pub(super) async fn stall_step(&mut self) -> Step {
        let core = self.core;
        let tx = self.tx;
        if self.progress.stalled() && self.progress.try_pivot() {
            // Keep the existing one-pivot allowance and the tool loop guard's
            // call history. A repeated call stays blocked after compaction.
            if self.queue_work_recovery("the agent stopped making progress") {
                return Step::Restart;
            }
            if let Err(err) = request_pivot(core.as_ref(), tx, &self.progress, StopReason::Stalled)
            {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
        } else if self.progress.stalled() {
            let message = self.progress.stall_message();
            self.finish_model_summary("the run stopped making progress")
                .await;
            append_error(&core.session, StopReason::Stalled.code(), &message, true);
            let _ = tx.send(AgentEvent::Guard {
                code: "stalled".into(),
                message,
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Stalled));
        }
        Step::Next(())
    }

    /// Assemble the context and compact deterministically at 80% of the usable
    /// prompt (or after a provider context error).
    pub(super) async fn assemble_prompt(&mut self) -> Step<crate::context::AssembledContext> {
        let _ = self.tx.send(AgentEvent::State(AgentState::AssembleContext));
        {
            let session = self.core.session.lock().expect("session lock");
            let branch = session.branch_entries();
            self.budget
                .learn_completion_reserve(branch.iter().rev().filter_map(|entry| {
                    let a = entry.assistant()?;
                    // A length stop is censored: the demand was at least the
                    // requested cap, even if partial usage was underreported.
                    if matches!(a.stop_reason.as_deref(), Some("length" | "max_tokens")) {
                        return Some(u32::MAX);
                    }
                    a.usage.as_ref().map(|usage| usage.completion_tokens)
                }));
        }
        let findings = self.core.findings_summary();
        let mut assembled = assemble_context(
            self.core.as_ref(),
            &self.budget,
            findings.as_ref(),
            self.tool_specs_cost,
            self.turn_start.as_deref(),
        );

        let trigger = self.pending_compaction.take();
        if trigger.is_none()
            && !self
                .budget
                .exceeds_compaction_threshold(assembled.estimated_tokens)
        {
            return Step::Next(assembled);
        }
        match self
            .compact_prompt(&mut assembled, findings.as_ref(), trigger)
            .await
        {
            Step::Next(()) => Step::Next(assembled),
            Step::Restart => Step::Restart,
            Step::Done(outcome) => Step::Done(outcome),
        }
    }

    /// Compact the assembled prompt in place: the `pre_compact` hook, the
    /// summary entry, and the two convergence gates. Returns the prompt in
    /// `assembled` when it may still be sent.
    pub(super) async fn compact_prompt(
        &mut self,
        assembled: &mut crate::context::AssembledContext,
        findings: Option<&FindingSummary>,
        trigger: Option<CompactionTrigger>,
    ) -> Step {
        if let Some(omni) = &self.omni
            && omni.connected().await
        {
            let message = "Realtime context needs compaction; ending the native turn without replaying microphone audio. Continue in a new turn or compact in chat mode.";
            omni.release().await;
            report_error(self.core.as_ref(), self.tx, "omni_context", message, true);
            return Step::Done(TurnOutcome::budget("omni_context", message));
        }
        let _ = self.tx.send(AgentEvent::State(AgentState::Compact));
        // A failed or looping exchange should not be replayed verbatim.
        let reason = match trigger {
            Some(CompactionTrigger::ContextError) => "context_error",
            Some(CompactionTrigger::Resume(_)) => "keep_work_going",
            None => "auto",
        };
        // Lifecycle hook: pre_compact may add context or veto the compaction.
        // It cannot change the budget.
        let compact_hooks =
            crate::hooks::pre_compact(&hook_env(self.core), reason, assembled.estimated_tokens)
                .await;
        hook_notices(self.tx, &compact_hooks);
        if let Some(block) = compact_hooks.blocked {
            let message = format!(
                "hook {:?} blocked compaction: {}. The prompt was not compacted.",
                block.hook, block.reason
            );
            report_error(self.core.as_ref(), self.tx, "hook_block", &message, true);
            return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
        }
        if trigger.is_some() && self.cancel.is_cancelled() {
            return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
        }
        let note = self.findings_note(assembled, trigger).await;
        if self.cancel.is_cancelled() {
            return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
        }
        let system_before_compaction = leading_system(assembled).to_string();
        let chars_before = conversation_chars(assembled);
        let mut result = compact_session(
            &self.core.session,
            findings,
            note.as_deref(),
            reason,
            &self.budget,
            trigger.is_none()
                || matches!(trigger, Some(CompactionTrigger::Resume(REPETITION_CAUSE))),
        );
        if let Ok(compacted) = &result {
            // A tail-less compaction starts the context path at the new
            // compaction entry. Re-record the hook's context after it so the
            // promise that hook context reaches the model still holds.
            if !compacted.kept_tail {
                crate::hooks::record_contexts(
                    &hook_env(self.core),
                    crate::config::HookEvent::PreCompact,
                    &compact_hooks,
                );
            }
            if let Some(CompactionTrigger::Resume(cause)) = trigger {
                let nudge = format!(
                    "[totality] the previous attempt stopped because {cause}. The transcript was compacted. Continue the user's original task from the saved state. Do not repeat the stalled approach or redo completed work. Take a concrete next step, or give a complete answer if the task is done. If genuinely blocked, say what is missing."
                );
                if let Err(err) = append_user(&self.core.session, &nudge) {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
            }
            *assembled = assemble_context(
                self.core.as_ref(),
                &self.budget,
                findings,
                self.tool_specs_cost,
                self.turn_start.as_deref(),
            );
            // The kept exchange is optional; drop it before declaring that
            // compaction cannot converge.
            if compacted.kept_tail
                && self
                    .budget
                    .exceeds_compaction_threshold(assembled.estimated_tokens)
            {
                result = compact_session(
                    &self.core.session,
                    findings,
                    note.as_deref(),
                    reason,
                    &self.budget,
                    false,
                );
                if result.is_ok() {
                    crate::hooks::record_contexts(
                        &hook_env(self.core),
                        crate::config::HookEvent::PreCompact,
                        &compact_hooks,
                    );
                    *assembled = assemble_context(
                        self.core.as_ref(),
                        &self.budget,
                        findings,
                        self.tool_specs_cost,
                        self.turn_start.as_deref(),
                    );
                }
            }
        }
        match result {
            Ok(compacted) => {
                self.compacted_since_model_call = true;
                // The summary opens the conversation, so the system block is
                // the reusable part and every later message is evaluated anew.
                let reuse = context::common_prefix_chars(
                    &system_before_compaction,
                    leading_system(assembled),
                );
                let chars_after = conversation_chars(assembled);
                append_custom(
                    &self.core.session,
                    "cache-boundary",
                    json!({
                        "reason": reason,
                        "reuse_prefix_chars": reuse,
                        "reprefill_chars": chars_after.saturating_sub(reuse),
                        "chars_before": chars_before,
                        "chars_after": chars_after,
                    }),
                );
                let _ = self.tx.send(AgentEvent::Compacted {
                    summary: compacted.summary,
                    tokens_before: compacted.tokens_before,
                });
                // The exact count is the hard gate; check it before declaring
                // the compaction unable to converge.
                if self.tokenize
                    && let Some(exact) = exact_prompt_tokens(self.core.as_ref(), assembled).await
                    && exact > self.budget.prompt_limit()
                {
                    return Step::Done(end_context_truncated(
                        self.core.as_ref(),
                        self.tx,
                        &self.budget,
                        exact,
                    ));
                }
                // A compaction that still leaves the fixed prompt and the
                // trimmed summary over the threshold cannot converge by
                // rewriting the same bytes. Running out of room again later,
                // after new work, is allowed to compact again.
                if self
                    .budget
                    .exceeds_compaction_threshold(assembled.estimated_tokens)
                {
                    return Step::Done(end_budget_context(
                        self.core.as_ref(),
                        self.tx,
                        &self.budget,
                        assembled,
                        self.static_prompt,
                    ));
                }
            }
            Err(err) => {
                let message = format!("compaction failed: {err}");
                report_error(self.core.as_ref(), self.tx, "compaction", &message, true);
                if matches!(trigger, Some(CompactionTrigger::Resume(_))) {
                    return Step::Done(TurnOutcome::error("compaction", message));
                }
            }
        }
        Step::Next(())
    }

    /// Every call must have exactly one result before history is replayed, and
    /// the exact tokenizer count is the hard pre-send gate.
    pub(super) async fn check_prompt_fits(
        &mut self,
        assembled: &crate::context::AssembledContext,
    ) -> Step {
        let core = self.core;
        // A missing or duplicate pair would silently attach another call's
        // output; fail the turn before the request is sent instead.
        let pairs = self
            .replay_pair_check
            .validate(&core.session.lock().expect("session lock"));
        if let Err(err) = pairs {
            let code = err.code().to_string();
            let message = err.message;
            report_error(core.as_ref(), self.tx, &code, &message, false);
            return Step::Done(TurnOutcome::error(&code, message));
        }
        let estimated = assembled.estimated_tokens;
        let count = if self.tokenize
            && (estimated >= self.budget.usable_prompt()
                || self.budget.exceeds_compaction_threshold(estimated))
        {
            exact_prompt_tokens(core.as_ref(), assembled)
                .await
                .unwrap_or(estimated)
        } else {
            estimated
        };
        self.request_output = self.budget.output_for_prompt(count);
        if count > self.budget.prompt_limit() || self.request_output == 0 {
            if !self.progress.presend_compaction_used && !self.compacted_since_model_call {
                self.progress.presend_compaction_used = true;
                self.pending_compaction = Some(CompactionTrigger::ContextError);
                let _ = self.tx.send(AgentEvent::Notice(format!(
                    "pre-send prompt count {count} exceeds the available window; compacting before sending."
                )));
                return Step::Restart;
            }
            return Step::Done(end_budget_context(
                core.as_ref(),
                self.tx,
                &self.budget,
                assembled,
                self.static_prompt,
            ));
        }
        Step::Next(())
    }

    /// Build the request: vision-stripped messages, thinking control, and the
    /// sampler settings. Records the prefix the cache watch compares.
    pub(super) fn build_request(
        &mut self,
        assembled: &crate::context::AssembledContext,
    ) -> Step<ChatRequest> {
        let core = self.core;
        self.request_prefix = Some(context::prompt_prefix(
            leading_system(assembled),
            &core.surface.tool_specs_json,
        ));
        let request = match self.chat_request(assembled.messages.clone(), self.force_thinking_off) {
            Step::Next(request) => request,
            Step::Restart => return Step::Restart,
            Step::Done(outcome) => return Step::Done(outcome),
        };
        self.progress.model_call_started();
        let _ = self.tx.send(AgentEvent::State(AgentState::StreamModel));
        let _ = self.tx.send(AgentEvent::Context {
            used: assembled.estimated_tokens,
            window: self.budget.context_window,
        });
        Step::Next(request)
    }

    /// A request for `messages` with the turn's tools, samplers and profile.
    /// `thinking_off` merges in the profile's thinking control, if it has one.
    pub(super) fn chat_request(
        &self,
        mut messages: Vec<ChatMessage>,
        thinking_off: bool,
    ) -> Step<ChatRequest> {
        let core = self.core;
        // Pixels go only to a model with vision input on an allowed endpoint;
        // anything else sees a placeholder (for example after a switch to a
        // text-only model mid-session).
        if !core.services.vision.native {
            ChatMessage::strip_images(&mut messages, "the current model has no vision input");
        } else if let Some(reason) = &core.services.vision.blocked {
            ChatMessage::strip_images(&mut messages, reason);
        }
        let extra_body = if self.omni.is_some() {
            // Realtime negotiation defines its own provider-side sampling
            // and response controls. No HTTP-only overrides on the socket.
            None
        } else if thinking_off {
            match core.model.model_profile.request_extra_body_thinking_off() {
                Some(body) => Some(body),
                None => match core
                    .model
                    .model_profile
                    .request_extra_body(!core.surface.tool_specs.is_empty())
                {
                    Ok(body) => body,
                    Err(message) => {
                        return Step::Done(thinking_policy_error(core.as_ref(), self.tx, message));
                    }
                },
            }
        } else {
            match core
                .model
                .model_profile
                .request_extra_body(!core.surface.tool_specs.is_empty())
            {
                Ok(body) => body,
                Err(message) => {
                    return Step::Done(thinking_policy_error(core.as_ref(), self.tx, message));
                }
            }
        };
        let (tools, tool_choice) = if self.omni.is_some() {
            (
                crate::agent::omni::native_tool_specs(core),
                core.model
                    .model_profile
                    .tool_choice
                    .clone()
                    .or(Some("auto".into())),
            )
        } else {
            request_tools(core)
        };
        Step::Next(ChatRequest {
            model: core.model.provider.model().to_string(),
            messages,
            tools,
            tool_choice,
            parallel_tool_calls: core.model.model_profile.parallel_tool_calls,
            samplers: crate::provider::SamplerSettings::resolve(
                &core.config.model,
                &core.model.model_profile,
            ),
            engine: core.model.engine,
            response_schema: core.model.structured.clone(),
            // The budget's reservation, capped to the window: asking for more
            // than the window holds makes some servers reject the request.
            max_tokens: self.request_output,
            stop: core.model.model_profile.stop.clone(),
            extra_body,
            include_usage: true,
            reasoning_field: core.model.model_profile.reasoning_field.clone(),
        })
    }

    /// The turn facts since its opening message.
    pub(super) fn turn_facts(&self) -> gates::TurnFacts {
        gates::analyze_turn_since(
            &self.core.session.lock().expect("session lock"),
            self.verify_configured,
            self.turn_start.as_deref(),
        )
    }

    /// The tool-call budget checkpoint. The batch is more of the approach that
    /// stopped working, so an exhausted checkpoint skips it.
    pub(super) async fn tool_checkpoint(&mut self, calls: &[ToolCall]) -> Step {
        match self.progress.tool_checkpoint(calls.len() as u32) {
            BudgetCheck::Ok => {}
            BudgetCheck::Renewed(reason) => {
                report_renewal(self.core.as_ref(), self.tx, &self.progress, reason)
            }
            BudgetCheck::Exhausted(reason) if self.progress.try_pivot() => {
                for call in calls {
                    if let Err(err) = append_tool_result(
                        &self.core.session,
                        call,
                        &ToolResult::err(
                            "budget_tools",
                            "a no-progress checkpoint asked for a different approach; this call did not run",
                        ),
                        None,
                        Some(crate::provenance::tool_tag(&call.name)),
                    ) {
                        return self.tool_write_error(err);
                    }
                }
                if let Err(err) = request_pivot(self.core.as_ref(), self.tx, &self.progress, reason)
                {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                return Step::Restart;
            }
            BudgetCheck::Exhausted(reason) => {
                for call in calls {
                    if let Err(err) = append_tool_result(
                        &self.core.session,
                        call,
                        &ToolResult::err(
                            "budget_tools",
                            "the turn stopped at a no-progress checkpoint; this call did not run",
                        ),
                        None,
                        Some(crate::provenance::tool_tag(&call.name)),
                    ) {
                        return self.tool_write_error(err);
                    }
                }
                let message = self.progress.checkpoint_message(reason);
                if let Some(omni) = &self.omni {
                    omni.release().await;
                }
                finish_with_summary(
                    self.core.as_ref(),
                    self.tx,
                    self.cancel,
                    &self.budget,
                    self.tool_specs_cost,
                    "the tool-call checkpoint found no progress",
                )
                .await;
                report_error(self.core.as_ref(), self.tx, reason.code(), &message, true);
                return Step::Done(TurnOutcome::ok(TurnStatus::Budget));
            }
        }
        Step::Next(())
    }

    fn tool_write_error<T>(&self, error: anyhow::Error) -> Step<T> {
        let message = format!(
            "cannot persist tool batch: {error:#}. Check for partial effects before retrying."
        );
        let _ = self.tx.send(AgentEvent::Error {
            code: "session_write".into(),
            message: message.clone(),
            recoverable: false,
        });
        Step::Done(TurnOutcome::error("session_write", message))
    }

    pub(super) async fn execute_tools(&mut self, calls: &[ToolCall]) -> Step<BatchOutcome> {
        if let Some(omni) = &self.omni
            && let Err(error) = omni.dispatch_ready().await
        {
            // The calls were recorded but never dispatched; give them real
            // denial receipts rather than leaving an ambiguous missing
            // result or executing after the live connection failed.
            for call in calls {
                if let Err(write) = append_tool_result(
                    &self.core.session,
                    call,
                    &ToolResult::err(
                        "omni_disconnected",
                        "live session ended before dispatch; this call did not run",
                    ),
                    None,
                    Some(crate::provenance::tool_tag(&call.name)),
                ) {
                    return self.tool_write_error(write);
                }
            }
            report_error(
                self.core.as_ref(),
                self.tx,
                "omni_disconnected",
                &error.message,
                true,
            );
            return Step::Done(TurnOutcome::error("omni_disconnected", error.message));
        }
        let _ = self.tx.send(AgentEvent::State(AgentState::ToolBatch));
        // Approval and hunk review must stop even if the FC peer disappears
        // while the user is deciding. Already dispatched work uses the
        // ordinary turn token so its effect and durable receipt stay paired.
        let admission = if let Some(omni) = &self.omni {
            omni.admission_token(self.cancel).await
        } else {
            self.cancel.clone()
        };
        let batch = execute_batch(
            self.core,
            self.tx,
            self.cancel,
            &admission,
            &mut self.progress,
            &mut self.loop_guard,
            calls,
            self.gate_tools,
            self.read_available,
            self.turn_start.as_deref(),
            context::ResultCaps::for_usable_prompt(self.budget.usable_prompt()).with_overrides(
                self.core.config.budgets.result_cap_chars,
                self.core.config.budgets.batch_cap_chars,
            ),
        )
        .await;
        let _ = self.tx.send(AgentEvent::State(AgentState::PostTool));
        // Every recorded call now has a durable receipt. Surface a failed
        // transport as such rather than labelling it a human cancellation.
        if batch.is_ok()
            && !self.cancel.is_cancelled()
            && let Some(omni) = &self.omni
            && let Err(error) = omni.dispatch_ready().await
        {
            report_error(
                self.core.as_ref(),
                self.tx,
                "omni_disconnected",
                &error.message,
                true,
            );
            return Step::Done(TurnOutcome::error("omni_disconnected", error.message));
        }
        match batch {
            Ok(batch) => Step::Next(batch),
            Err(error) => self.tool_write_error(error),
        }
    }

    /// Count calls the one-call rule rejected; nudge once, then stop.
    pub(super) fn note_invalid_calls(&mut self, batch: &BatchOutcome) -> Step {
        self.invalid_tool_calls += batch.invalid_calls;
        if self.invalid_tool_calls >= 3 {
            let message = "three tool calls were rejected by the one_call rule in this turn; stopping instead of looping. Start a new turn and send exactly one tool call per message.";
            report_error(
                self.core.as_ref(),
                self.tx,
                "tool_call_invalid",
                message,
                true,
            );
            return Step::Done(TurnOutcome::error("tool_call_invalid", message));
        }
        if self.invalid_tool_calls >= 2 && !self.one_call_reminded {
            self.one_call_reminded = true;
            let reminder = "[totality] one_call: one JSON object, one tool per assistant message. Extra calls were rejected and did not run; send a single tool call now.";
            if let Err(err) = append_user(&self.core.session, reminder) {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            let _ = self.tx.send(AgentEvent::RecordedNotice(reminder.into()));
        }
        Step::Next(())
    }

    /// Finish a batch: cancellation, an explicit end-of-turn, or a thread
    /// split that compacts before the new branch.
    pub(super) async fn finish_batch(&mut self, batch: &BatchOutcome) -> Step {
        let core = self.core;
        let tx = self.tx;
        // A cancel can arrive while the tool runs without setting
        // `batch.cancelled` (the batch only checks at call boundaries). Stop
        // before taking steering, so a queued message is not consumed by a
        // turn that is already ending; the TUI restores it to the prompt.
        if batch.cancelled || self.cancel.is_cancelled() {
            append_error(
                &core.session,
                "cancelled",
                "turn cancelled during a tool batch",
                true,
            );
            return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
        }
        if !batch.end_turn {
            return Step::Next(());
        }
        // An explicit thread split must not bypass pending verification.
        let facts = self.turn_facts();
        if gates::verification_pending(&facts) {
            match self.settle().await {
                Step::Done(outcome) if outcome.status == TurnStatus::Done => {}
                other => return other,
            }
        }
        if let Some(request) = &batch.thread_split {
            let mut compacted = false;
            let findings = core.findings_summary();
            // A split exists to start fresh: keep no tail.
            match compact_session(
                &core.session,
                findings.as_ref(),
                None,
                "thread_split",
                &self.budget,
                false,
            ) {
                Ok(compacted_entry) => {
                    compacted = true;
                    let _ = tx.send(AgentEvent::Compacted {
                        summary: compacted_entry.summary,
                        tokens_before: compacted_entry.tokens_before,
                    });
                }
                Err(err) => {
                    let _ = tx.send(AgentEvent::Notice(format!(
                        "thread compaction failed: {err}"
                    )));
                }
            }
            if let Some(kickoff) = &request.kickoff {
                let _ = append_user(&core.session, kickoff);
            }
            let _ = tx.send(AgentEvent::Notice(if compacted {
                "thread split: context compacted; the old branch remains in /tree".into()
            } else {
                "thread split: context compaction failed; the old branch remains in /tree".into()
            }));
        }
        Step::Done(TurnOutcome::ok(TurnStatus::Done))
    }

    /// Messages the user sent while the batch ran steer the next request.
    /// They are real user messages: resolve `@path` attachments and run the
    /// `user_prompt` hook just like the turn's opening message.
    pub(super) async fn apply_steering(&mut self) -> Step {
        let core = self.core;
        let tx = self.tx;
        let steered = core.take_steering();
        if steered.is_empty() {
            return Step::Next(());
        }
        let attachment_budget = self.budget.chars_for(self.budget.usable_prompt() / 4);
        let mut pending = PendingSteers {
            core,
            messages: steered.into(),
        };
        while let Some(text) = pending.messages.front() {
            if self.cancel.is_cancelled() {
                return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
            }
            let env = hook_env(core);
            let prompt_hooks = crate::hooks::pending_steer(&env, text).await;
            // A hook that failed is visible even if this correction is
            // rejected; its added context becomes visible only if accepted.
            hook_warnings(tx, &prompt_hooks);
            if self.cancel.is_cancelled() {
                return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
            }
            if let Some(block) = &prompt_hooks.blocked {
                let message = format!(
                    "hook {:?} blocked this steer: {}. The model was not called.",
                    block.hook, block.reason
                );
                report_error(core.as_ref(), tx, "hook_block", &message, false);
                return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
            }
            let mentions = crate::agent::mentions::resolve_with(
                &core.tool_context(),
                text,
                attachment_budget,
                core.config.prompt.attach_named_files,
            )
            .await;
            if self.cancel.is_cancelled() {
                return Step::Done(TurnOutcome::ok(TurnStatus::Cancelled));
            }
            let attached = attachment_names(&mentions.attachments);
            if let Err(err) = append_user_with(&core.session, text, mentions.attachments) {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            let text = pending.messages.pop_front().expect("committed front steer");
            crate::hooks::record_contexts(
                &env,
                crate::config::HookEvent::UserPrompt,
                &prompt_hooks,
            );
            hook_context_notices(tx, &prompt_hooks);
            if !attached.is_empty() {
                let _ = tx.send(AgentEvent::Notice(format!(
                    "attached {}",
                    attached.join(", ")
                )));
            }
            for skipped in &mentions.skipped {
                let _ = tx.send(AgentEvent::Notice(format!("not attached: {skipped}")));
            }
            let _ = tx.send(AgentEvent::Steered(text));
        }
        self.progress.user_steered();
        Step::Next(())
    }
}
