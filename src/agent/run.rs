//! One turn: stream the model, run tool batches, enforce guards, settle.

use std::collections::HashSet;
use std::time::Duration;
use std::time::Instant;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context::compact::{
    FindingSummary, build_summary_keeping, recent_tail_start, summary_budget, tail_budget,
};
use crate::context::{self, StaticPrompt, TokenBudget, ToolSpecCost};
use crate::provider::{
    CallAccumulator, ChatMessage, ChatRequest, ErrorClass, ProviderError, StreamEvent, Usage,
};
use crate::session::{
    AssistantData, CompactionData, CustomData, EntryKind, ToolCall, ToolResultData, UserData,
};
use crate::tools::{ToolResult, display_path};

use super::calls::CallLedger;
use super::gates::{self, LoopDecision, LoopGuard, SettleDecision};
use super::limits::{
    BudgetCheck, ProgressEvent, RunProgress, StopReason, ToolOutcome, call_read_only, tool_family,
};
use super::{AgentEvent, AgentState, Core};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Done,
    Cancelled,
    Budget,
    Stalled,
    /// The server dropped part of the prompt or the rendered prompt cannot
    /// fit the effective window. The turn ended without replayable output.
    ContextTruncated,
    Error,
    Blocked,
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub status: TurnStatus,
    pub error: Option<(String, String)>,
    /// Harness gate errors in this turn, by code. Reported in the `--json`
    /// `done` event so harness overhead can be measured.
    pub gate_errors: std::collections::BTreeMap<String, u32>,
}

impl TurnOutcome {
    pub(crate) fn ok(status: TurnStatus) -> Self {
        Self {
            status,
            error: None,
            gate_errors: std::collections::BTreeMap::new(),
        }
    }

    fn error(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: TurnStatus::Error,
            error: Some((code.to_string(), message.into())),
            gate_errors: std::collections::BTreeMap::new(),
        }
    }

    /// A turn that never started because the budget cannot fit. The headless
    /// exit code is 2, like other budget stops, but the error code is exact.
    fn budget(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: TurnStatus::Budget,
            error: Some((code.to_string(), message.into())),
            gate_errors: std::collections::BTreeMap::new(),
        }
    }
}

/// Budget and static prompt for one turn. Resolved after endpoint bring-up so
/// a deferred `model.start_command` cannot leave the turn on a stale window.
struct TurnContext {
    budget: TokenBudget,
    static_prompt: StaticPrompt,
    tool_specs_cost: ToolSpecCost,
    tokenize: bool,
    /// A window or Ollama-default warning discovered by the refresh.
    notice: Option<String>,
    /// The window is a default or a trained maximum, not what the server
    /// reported or the config pinned.
    window_guessed: bool,
}

/// Run one turn to settlement. Appends everything to the session branch;
/// streams UI events. The `stop` hook and the terminal `State`/`TurnDone`
/// events run here for every outcome, including a turn stopped before the
/// loop by startup, budget, or a blocking hook.
pub async fn run_turn(
    core: std::sync::Arc<Core>,
    user_text: String,
    tx: UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
) -> TurnOutcome {
    if let Ok(mut counts) = core.gate_errors.lock() {
        counts.clear();
    }
    let mut outcome = run_turn_inner(core.clone(), user_text, tx.clone(), cancel).await;
    outcome.gate_errors = core
        .gate_errors
        .lock()
        .map(|counts| counts.clone())
        .unwrap_or_default();

    // Lifecycle hook: stop runs once for every turn ending, including budget,
    // stall, cancellation, and errors. It is advisory: a block is visible but
    // cannot rewrite what already happened.
    let status = match outcome.status {
        TurnStatus::Done => "done",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Budget => "budget",
        TurnStatus::Stalled => "stalled",
        TurnStatus::ContextTruncated => "context_truncated",
        TurnStatus::Error => "error",
        TurnStatus::Blocked => "blocked",
    };
    let stop_hooks = crate::hooks::stop(&hook_env(&core), status).await;
    hook_notices(&tx, &stop_hooks);
    if let Some(block) = stop_hooks.blocked {
        let _ = tx.send(AgentEvent::Notice(format!(
            "hook {:?} asked to block at turn end, but the turn already stopped: {}",
            block.hook, block.reason
        )));
    }
    if let Ok(mut session) = core.session.lock()
        && let Err(err) = session.fsync()
    {
        let _ = tx.send(AgentEvent::Notice(format!("session fsync failed: {err}")));
    }
    let _ = tx.send(AgentEvent::State(match outcome.status {
        TurnStatus::Done => AgentState::Done,
        TurnStatus::Cancelled => AgentState::Cancelled,
        TurnStatus::Error | TurnStatus::ContextTruncated => AgentState::Error,
        _ => AgentState::Done,
    }));
    let _ = tx.send(AgentEvent::TurnDone(outcome.clone()));
    outcome
}

/// The turn body. Every early return goes through the wrapper, which owns the
/// `stop` hook and the terminal events.
async fn run_turn_inner(
    core: std::sync::Arc<Core>,
    user_text: String,
    tx: UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
) -> TurnOutcome {
    // A background `model.start_command` may still be bringing the endpoint
    // up. Wait for it instead of racing the first request; cancellation wins.
    let startup_pending = core.startup.as_ref().is_some_and(|gate| gate.pending());
    if let Some(gate) = &core.startup {
        if gate.pending() {
            let _ = tx.send(AgentEvent::Notice(
                "waiting for the model endpoint (model.start_command)".into(),
            ));
        }
        if gate.ready(&cancel).await.is_none() {
            return TurnOutcome::ok(TurnStatus::Cancelled);
        }
    }

    let _ = tx.send(AgentEvent::TurnStarted {
        model: core.provider.model().to_string(),
        profile: core.config.profile_name().to_string(),
        tool_mode: core.tool_mode_label().unwrap_or_default(),
    });

    // Lifecycle hook: session_start runs once per session and may add context
    // or block. A failed hook is visible; it never silently approves.
    let session_hooks = crate::hooks::session_start(&hook_env(&core)).await;
    hook_notices(&tx, &session_hooks);
    if let Some(block) = session_hooks.blocked {
        let message = format!(
            "hook {:?} blocked session start: {}. Nothing ran.",
            block.hook, block.reason
        );
        append_error(&core.session, "hook_block", &message, false);
        let _ = tx.send(AgentEvent::Error {
            code: "hook_block".into(),
            message: message.clone(),
            recoverable: false,
        });
        return TurnOutcome::ok(TurnStatus::Blocked);
    }

    // Resolve the window and tokenizer after bring-up. A deferred startup
    // probe runs before the server exists, so the build-time values can be
    // fallbacks; this refresh is what keeps the first turn from budgeting
    // against the wrong window.
    let turn = prepare_turn_context(&core, startup_pending).await;

    if let Some(message) = static_prompt_warning(&turn.static_prompt, &turn.budget) {
        let _ = tx.send(AgentEvent::Notice(message));
    }
    if let Some(notice) = &turn.notice {
        let _ = tx.send(AgentEvent::Notice(notice.clone()));
    } else if let Some(notice) = &core.window_notice {
        let tx = tx.clone();
        core.window_notice_sent.call_once(|| {
            let _ = tx.send(AgentEvent::Notice(notice.clone()));
        });
    }
    if let Some((code, message)) =
        static_prompt_failure(&turn.static_prompt, &turn.budget, turn.window_guessed)
    {
        let _ = tx.send(AgentEvent::Error {
            code: code.clone(),
            message: message.clone(),
            recoverable: false,
        });
        return TurnOutcome::budget(&code, message);
    }

    // `@path` mentions attach file snapshots, within a quarter of the
    // usable prompt so one message cannot crowd out the conversation.
    let attachment_budget = turn.budget.chars_for(turn.budget.usable_prompt() / 4);
    let mentions = super::mentions::resolve_with(
        &core.tool_context(),
        &user_text,
        attachment_budget,
        core.config.prompt.attach_named_files,
    )
    .await;
    if !mentions.attachments.is_empty() {
        let _ = tx.send(AgentEvent::Notice(format!(
            "attached {}",
            attachment_names(&mentions.attachments).join(", ")
        )));
    }
    for skipped in &mentions.skipped {
        let _ = tx.send(AgentEvent::Notice(format!("not attached: {skipped}")));
    }

    if let Err(err) = append_user_with(&core.session, &user_text, mentions.attachments) {
        let message = format!("cannot append user message: {err}");
        let _ = tx.send(AgentEvent::Error {
            code: "session_write".into(),
            message: message.clone(),
            recoverable: false,
        });
        return TurnOutcome::error("session_write", message);
    }

    let turn_start = core.session.lock().expect("session lock").active_leaf_id();

    // Lifecycle hook: user_prompt may add context or block before the model
    // sees the prompt.
    let prompt_hooks = crate::hooks::user_prompt(&hook_env(&core), &user_text).await;
    hook_notices(&tx, &prompt_hooks);
    if let Some(block) = prompt_hooks.blocked {
        let message = format!(
            "hook {:?} blocked this prompt: {}. The model was not called.",
            block.hook, block.reason
        );
        append_error(&core.session, "hook_block", &message, false);
        let _ = tx.send(AgentEvent::Error {
            code: "hook_block".into(),
            message: message.clone(),
            recoverable: false,
        });
        return TurnOutcome::ok(TurnStatus::Blocked);
    }

    run_loop(&core, &tx, &cancel, turn_start, turn).await
}

/// A hook environment bound to this core's config, session, and artifacts.
pub(crate) fn hook_env(core: &Core) -> crate::hooks::HookEnv<'_> {
    let identity = crate::hooks::HookIdentity {
        session_id: core
            .session
            .lock()
            .map(|session| session.id.clone())
            .unwrap_or_default(),
        model: core.provider.model().to_string(),
        profile: core.config.profile_name().to_string(),
    };
    crate::hooks::HookEnv {
        config: &core.config.hooks,
        cwd: &core.paths.cwd,
        session: Some(&core.session),
        artifacts: Some(core.artifacts.as_ref()),
        identity,
    }
}

/// Make hook failures and added context visible in the transcript.
fn hook_notices(tx: &UnboundedSender<AgentEvent>, hooks: &crate::hooks::Outcome) {
    for warning in &hooks.warnings {
        let _ = tx.send(AgentEvent::Notice(format!("[hook] {warning}")));
    }
    for context in &hooks.contexts {
        let _ = tx.send(AgentEvent::Notice(format!(
            "[hook] {} added context ({} chars)",
            context.hook,
            context.text.chars().count()
        )));
    }
}

/// The configured window, if the model profile or `[model]` pins one.
fn configured_window(core: &Core) -> Option<u32> {
    let (_, profile) = core.config.model_profile();
    profile.context_window.or(core.config.model.context_window)
}

/// Resolve the budget and static prompt for this turn. When endpoint bring-up
/// was deferred or the window is still a guess, probe now, after the server is
/// up, and re-measure the static prompt with the calibrated tokenizer ratio.
async fn prepare_turn_context(core: &Core, startup_pending: bool) -> TurnContext {
    let mut budget = core.budget.clone();
    let (effective, source) = core.effective_window();
    if effective > 0 && effective != budget.context_window {
        budget = budget.resized_to(effective, core.budget.max_output_tokens);
    }
    let known_window = core
        .server_window
        .load(std::sync::atomic::Ordering::Relaxed);
    if known_window > 0 && known_window < budget.context_window {
        budget = budget.shrunk_to(known_window);
    }
    let refresh = startup_pending || !source.is_reliable();
    let mut window_guessed = !source.is_reliable();
    let mut static_prompt = core.static_prompt;
    let mut tool_specs_cost = core.tool_specs_cost;
    let mut tokenize = core.tokenize;
    let mut notice = None;
    if refresh {
        let configured = configured_window(core);
        let truth = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            crate::provider::probe::probe_context_truth(core.provider.as_ref()),
        )
        .await
        .ok()
        .flatten()
        .filter(|truth| truth.is_known());
        if let Some(truth) = truth {
            let window = configured
                .map(|configured| configured.min(truth.effective))
                .unwrap_or(truth.effective);
            if window > 0 {
                budget = budget.resized_to(window, core.budget.max_output_tokens);
                window_guessed = false;
                core.remember_window(window);
                if core.window_notice.is_none() {
                    notice = crate::app::window_notice(Some(&truth), configured);
                }
            }
        }
        let sampled = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::provider::probe::token_count(core.provider.as_ref(), &core.system_prompt),
        )
        .await
        .ok()
        .flatten();
        if let Some(tokens) = sampled {
            tokenize = true;
            if tokens > 0 {
                budget.calibrate(
                    core.system_prompt.chars().count(),
                    tokens.min(u32::MAX as usize) as u32,
                );
            }
            // A deferred startup may have learned `/tokenize` after the core
            // was built; measure the fixed tool cost once here.
            if !core.tool_specs_json.is_empty() {
                tool_specs_cost = crate::app::measure_tool_specs(
                    core.provider.as_ref(),
                    &core.tool_specs_json,
                    tool_specs_cost,
                )
                .await;
            }
        }
        static_prompt = crate::app::measure_static_prompt(
            &budget,
            &core.system_prompt,
            tool_specs_cost,
            Some(core.repo_brief.as_str()),
        );
    }
    TurnContext {
        budget,
        static_prompt,
        tool_specs_cost,
        tokenize,
        notice,
        window_guessed,
    }
}

/// One phase's verdict: keep going in this iteration, restart the loop, or
/// end the turn. `Restart` is the original `continue`; `Done` carries the
/// outcome the orchestrator returns.
enum Step<T = ()> {
    Next(T),
    Restart,
    Done(TurnOutcome),
}

/// One turn's threaded state: the budget and prompt resolved before the loop,
/// the progress ledgers, and the flags each phase reads and writes.
struct TurnState<'a> {
    core: &'a std::sync::Arc<Core>,
    tx: &'a UnboundedSender<AgentEvent>,
    cancel: &'a CancellationToken,
    turn_start: Option<String>,
    budget: TokenBudget,
    static_prompt: StaticPrompt,
    tool_specs_cost: ToolSpecCost,
    tokenize: bool,
    progress: RunProgress,
    loop_guard: LoopGuard,
    verify_configured: bool,
    gate_tools: gates::GateTools,
    read_available: bool,
    /// The next assembly must compact, even under the threshold: a provider
    /// rejected the prompt or the exact count did not fit.
    pending_compaction: bool,
    cache_watch: CacheWatch,
    call_ledger: CallLedger,
    compacted_since_model_call: bool,
    invalid_tool_calls: u32,
    one_call_reminded: bool,
    /// One request with the profile's thinking control merged in, after a
    /// length stop showed reasoning is eating the output budget. It is turned
    /// back off as soon as that request is sent.
    force_thinking_off: bool,
    /// Probe the served window once per turn while it is still a guess.
    window_probe_pending: bool,
    /// The prompt prefix of the request in flight, for the cache watch.
    request_prefix: Option<context::PromptPrefix>,
}

/// The names of attached files as the transcript notice shows them.
fn attachment_names(attachments: &[crate::session::Attachment]) -> Vec<String> {
    attachments
        .iter()
        .map(
            |attachment| match (&attachment.image, &attachment.described_by) {
                (Some(image), Some(model)) => format!(
                    "{} ({}, described by {model})",
                    attachment.path,
                    image.summary()
                ),
                (Some(image), None) => format!("{} ({})", attachment.path, image.summary()),
                _ => attachment.path.clone(),
            },
        )
        .collect()
}

/// The turn loop: prepare, stream, route the model output, execute or settle,
/// and finish. Every phase returns a [`Step`], so an early end is visible here
/// and nowhere buried inside a branch.
async fn run_loop(
    core: &std::sync::Arc<Core>,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    turn_start: Option<String>,
    turn: TurnContext,
) -> TurnOutcome {
    let mut state = match TurnState::begin(core, tx, cancel, turn_start, turn) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    loop {
        match state.check_guards().await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        let assembled = match state.assemble_prompt().await {
            Step::Next(assembled) => assembled,
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        };
        match state.check_prompt_fits(&assembled).await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        let request = match state.build_request(&assembled) {
            Step::Next(request) => request,
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        };

        let (result, partial) = state.stream_request(&request, &assembled).await;
        let mut assistant = match state.handle_stream_result(result, partial).await {
            Step::Next(assistant) => assistant,
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        };
        state.note_reasoning_and_window(&assistant).await;
        match state.check_truncation(&assistant, &assembled).await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        state.watch_cache(&assistant);
        match state.recover_and_retry(&mut assistant).await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }

        let has_calls = match state.record_assistant(&assistant) {
            Step::Next(has_calls) => has_calls,
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        };
        if !has_calls {
            // A settle either continues with one message or ends the turn.
            match state.settle().await {
                Step::Done(outcome) => return outcome,
                _ => continue,
            }
        }

        let calls = assistant.tool_calls.clone().unwrap_or_default();
        match state.tool_checkpoint(&calls).await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        let batch = state.execute_tools(&calls).await;
        match state.note_invalid_calls(&batch) {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        match state.finish_batch(&batch).await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        match state.apply_steering().await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
        match state.stall_step().await {
            Step::Next(()) => {}
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
    }
}

impl<'a> TurnState<'a> {
    /// Build the turn's state, applying the pre-loop window and budget checks.
    fn begin(
        core: &'a std::sync::Arc<Core>,
        tx: &'a UnboundedSender<AgentEvent>,
        cancel: &'a CancellationToken,
        turn_start: Option<String>,
        turn: TurnContext,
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
            .detected_window
            .load(std::sync::atomic::Ordering::Relaxed);
        if detected > 0 && detected != budget.context_window {
            budget = budget.resized_to(detected, core.budget.max_output_tokens);
        }
        // Probe the served window once per turn while it is still a guess.
        let window_probe_pending = !core.window_source.is_reliable() && detected == 0;
        let known_window = core
            .server_window
            .load(std::sync::atomic::Ordering::Relaxed);
        if known_window > 0 && known_window < budget.context_window {
            budget = budget.shrunk_to(known_window);
        }
        if let Some((code, message)) =
            static_prompt_failure(&static_prompt, &budget, window_guessed)
        {
            append_error(&core.session, &code, &message, false);
            let _ = tx.send(AgentEvent::Error {
                code: code.clone(),
                message: message.clone(),
                recoverable: false,
            });
            return Err(TurnOutcome::budget(&code, message));
        }
        record_prompt_prefix(core);
        Ok(Self {
            core,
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
            gate_tools: gates::GateTools::from_names(core.tools.iter().map(|tool| tool.name())),
            read_available: core.tools.iter().any(|tool| tool.name() == "read"),
            pending_compaction: false,
            cache_watch: CacheWatch::default(),
            call_ledger: CallLedger::from_session(&core.session.lock().expect("session lock")),
            compacted_since_model_call: false,
            invalid_tool_calls: 0,
            one_call_reminded: false,
            force_thinking_off: false,
            window_probe_pending,
            request_prefix: None,
        })
    }

    /// Cancellation, the model-call budget checkpoint, and the stall check.
    async fn check_guards(&mut self) -> Step {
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
                finish_with_summary(
                    core.as_ref(),
                    tx,
                    self.cancel,
                    &self.budget,
                    self.tool_specs_cost,
                    "the budget checkpoint found no progress",
                )
                .await;
                append_error(&core.session, reason.code(), &message, true);
                let _ = tx.send(AgentEvent::Error {
                    code: reason.code().into(),
                    message: message.clone(),
                    recoverable: true,
                });
                return Step::Done(TurnOutcome::ok(TurnStatus::Budget));
            }
        }
        self.stall_step().await
    }

    /// Pivot or end the turn when the run stopped making progress. The same
    /// check runs before a model call and after a tool batch.
    async fn stall_step(&mut self) -> Step {
        let core = self.core;
        let tx = self.tx;
        if self.progress.stalled() && self.progress.try_pivot() {
            if let Err(err) = request_pivot(core.as_ref(), tx, &self.progress, StopReason::Stalled)
            {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
        } else if self.progress.stalled() {
            let message = self.progress.stall_message();
            finish_with_summary(
                core.as_ref(),
                tx,
                self.cancel,
                &self.budget,
                self.tool_specs_cost,
                "the run stopped making progress",
            )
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
    async fn assemble_prompt(&mut self) -> Step<crate::context::AssembledContext> {
        let _ = self.tx.send(AgentEvent::State(AgentState::AssembleContext));
        let findings = self.core.findings_summary();
        let mut assembled = assemble_context(
            self.core.as_ref(),
            &self.budget,
            findings.as_ref(),
            self.tool_specs_cost,
        );

        let force_compact = self.pending_compaction;
        self.pending_compaction = false;
        if !force_compact
            && !self
                .budget
                .exceeds_compaction_threshold(assembled.estimated_tokens)
        {
            return Step::Next(assembled);
        }
        match self
            .compact_prompt(&mut assembled, findings.as_ref(), force_compact)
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
    async fn compact_prompt(
        &mut self,
        assembled: &mut crate::context::AssembledContext,
        findings: Option<&FindingSummary>,
        force_compact: bool,
    ) -> Step {
        let _ = self.tx.send(AgentEvent::State(AgentState::Compact));
        // A provider rejection or an exact over-count means the estimate was
        // wrong: keep no tail there, only on a routine compaction.
        let reason = if force_compact {
            "context_error"
        } else {
            "auto"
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
            append_error(&self.core.session, "hook_block", &message, true);
            let _ = self.tx.send(AgentEvent::Error {
                code: "hook_block".into(),
                message,
                recoverable: true,
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
        }
        let system_before_compaction = leading_system(assembled).to_string();
        let mut result = compact_session(
            &self.core.session,
            findings,
            reason,
            &self.budget,
            !force_compact,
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
            *assembled = assemble_context(
                self.core.as_ref(),
                &self.budget,
                findings,
                self.tool_specs_cost,
            );
            // The kept exchange is optional; drop it before declaring that
            // compaction cannot converge.
            if compacted.kept_tail
                && self
                    .budget
                    .exceeds_compaction_threshold(assembled.estimated_tokens)
            {
                result = compact_session(&self.core.session, findings, reason, &self.budget, false);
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
                    );
                }
            }
        }
        match result {
            Ok(compacted) => {
                self.compacted_since_model_call = true;
                let system_after_compaction = leading_system(assembled);
                let reuse = context::common_prefix_chars(
                    &system_before_compaction,
                    system_after_compaction,
                );
                let reprefill = system_after_compaction
                    .chars()
                    .count()
                    .saturating_sub(reuse);
                append_custom(
                    &self.core.session,
                    "cache-boundary",
                    json!({
                        "reason": reason,
                        "reuse_prefix_chars": reuse,
                        "reprefill_chars": reprefill,
                        "chars_before": system_before_compaction.chars().count(),
                        "chars_after": system_after_compaction.chars().count(),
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
                    && exact > self.budget.usable_prompt()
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
                append_error(&self.core.session, "compaction", &message, true);
                let _ = self.tx.send(AgentEvent::Error {
                    code: "compaction".into(),
                    message: message.clone(),
                    recoverable: true,
                });
            }
        }
        Step::Next(())
    }

    /// Every call must have exactly one result before history is replayed, and
    /// the exact tokenizer count is the hard pre-send gate.
    async fn check_prompt_fits(&mut self, assembled: &crate::context::AssembledContext) -> Step {
        let core = self.core;
        // A missing or duplicate pair would silently attach another call's
        // output; fail the turn before the request is sent instead.
        let pairs = context::validate_tool_pairs(&core.session.lock().expect("session lock"));
        if let Err(err) = pairs {
            let code = err.code().to_string();
            let message = err.message;
            append_error(&core.session, &code, &message, false);
            let _ = self.tx.send(AgentEvent::Error {
                code: code.clone(),
                message: message.clone(),
                recoverable: false,
            });
            return Step::Done(TurnOutcome::error(&code, message));
        }
        // The estimate is only a calibration guard; this is the hard gate that
        // keeps a fitting request from being cut.
        if self.tokenize
            && self
                .budget
                .exceeds_compaction_threshold(assembled.estimated_tokens)
        {
            let exact = exact_prompt_tokens(core.as_ref(), assembled).await;
            if let Some(exact) = exact
                && exact > self.budget.usable_prompt()
            {
                if !self.progress.presend_compaction_used && !self.compacted_since_model_call {
                    self.progress.presend_compaction_used = true;
                    self.pending_compaction = true;
                    let _ = self.tx.send(AgentEvent::Notice(format!(
                        "the exact tokenizer count is {exact} tokens, but only {} fit the {} token window; compacting before sending.",
                        self.budget.usable_prompt(),
                        self.budget.context_window
                    )));
                    return Step::Restart;
                }
                return Step::Done(end_context_truncated(
                    core.as_ref(),
                    self.tx,
                    &self.budget,
                    exact,
                ));
            }
        }
        Step::Next(())
    }

    /// Build the request: vision-stripped messages, thinking control, and the
    /// sampler settings. Records the prefix the cache watch compares.
    fn build_request(&mut self, assembled: &crate::context::AssembledContext) -> Step<ChatRequest> {
        let core = self.core;
        // Pixels go only to a model with vision input on an allowed endpoint;
        // anything else sees a placeholder (for example after a switch to a
        // text-only model mid-session).
        let mut messages = assembled.messages.clone();
        if !core.vision.native {
            ChatMessage::strip_images(&mut messages, "the current model has no vision input");
        } else if let Some(reason) = &core.vision.blocked {
            ChatMessage::strip_images(&mut messages, reason);
        }
        self.request_prefix = Some(context::prompt_prefix(
            leading_system(assembled),
            &core.tool_specs_json,
        ));
        let extra_body = if self.force_thinking_off {
            match core.model_profile.request_extra_body_thinking_off() {
                Some(body) => Some(body),
                None => match core
                    .model_profile
                    .request_extra_body(!core.tool_specs.is_empty())
                {
                    Ok(body) => body,
                    Err(message) => {
                        return Step::Done(thinking_policy_error(core.as_ref(), self.tx, message));
                    }
                },
            }
        } else {
            match core
                .model_profile
                .request_extra_body(!core.tool_specs.is_empty())
            {
                Ok(body) => body,
                Err(message) => {
                    return Step::Done(thinking_policy_error(core.as_ref(), self.tx, message));
                }
            }
        };
        let request = ChatRequest {
            model: core.provider.model().to_string(),
            messages,
            tools: core.tool_specs.clone(),
            tool_choice: core
                .model_profile
                .tool_choice
                .clone()
                .or(Some("auto".into())),
            parallel_tool_calls: core.model_profile.parallel_tool_calls,
            samplers: crate::provider::SamplerSettings::resolve(
                &core.config.model,
                &core.model_profile,
            ),
            engine: core.engine,
            response_schema: core.structured.clone(),
            // The budget's reservation, capped to the window: asking for more
            // than the window holds makes some servers reject the request.
            max_tokens: self.budget.max_output_tokens,
            stop: core.model_profile.stop.clone(),
            extra_body,
            include_usage: true,
            reasoning_field: core.model_profile.reasoning_field.clone(),
        };
        self.progress.model_call_started();
        let _ = self.tx.send(AgentEvent::State(AgentState::StreamModel));
        let _ = self.tx.send(AgentEvent::Context {
            used: assembled.estimated_tokens,
            window: self.budget.context_window,
        });
        Step::Next(request)
    }

    /// Stream one reply, retrying transient failures. Nothing from a failed
    /// reply is appended and none of its tools ran; the partial text is logged,
    /// not replayed to the model. Retries do not count as model calls.
    async fn stream_request(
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
    async fn handle_stream_result(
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
                self.pending_compaction = true;
                // llama.cpp names its real window in the rejection.
                if let Some(window) = crate::provider::probe::window_from_overflow(&err.message)
                    && window < self.budget.context_window
                {
                    core.remember_window(window);
                    core.server_window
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
                finish_with_summary(
                    core.as_ref(),
                    tx,
                    self.cancel,
                    &self.budget,
                    self.tool_specs_cost,
                    "repeated tool calls were cut off by the output limit",
                )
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
                append_error(&core.session, &code, &err.message, true);
                let _ = tx.send(AgentEvent::Error {
                    code: code.clone(),
                    message: err.message.clone(),
                    recoverable: true,
                });
                return Step::Done(TurnOutcome::error(&code, err.message));
            }
        };
        Step::Next(assistant)
    }

    /// A thinking model spends output tokens on reasoning before it emits
    /// anything: reserve the quarter-of-window cap once the engine reports
    /// reasoning. Then read the served window once per turn.
    async fn note_reasoning_and_window(&mut self, assistant: &AssistantData) {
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
                    .server_window
                    .load(std::sync::atomic::Ordering::Relaxed);
                let window = if known > 0 { window.min(known) } else { window };
                core.remember_window(window);
                self.budget = self
                    .budget
                    .resized_to(window, core.budget.max_output_tokens);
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
    async fn check_truncation(
        &mut self,
        assistant: &AssistantData,
        assembled: &crate::context::AssembledContext,
    ) -> Step {
        let core = self.core;
        let tx = self.tx;
        let signal =
            match detect_truncation(&mut self.budget, assistant, assembled.estimated_tokens) {
                Some(signal) => {
                    let exact = if signal.kind == SignalKind::Engine {
                        None
                    } else {
                        exact_prompt_tokens(core.as_ref(), assembled).await
                    };
                    let mut check = core.usage_check.lock().expect("usage check lock");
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
                                core.provider.as_ref(),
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
                    }
                }
                None => {
                    if let Ok(mut check) = core.usage_check.lock() {
                        check.shortfall_streak = 0;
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
            core.server_window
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
    fn watch_cache(&mut self, assistant: &AssistantData) {
        let Some(prefix) = &self.request_prefix else {
            return;
        };
        if let Some(cold) = self.cache_watch.observe(
            assistant.usage.as_ref(),
            prefix,
            self.compacted_since_model_call
                .then_some("system block rewritten"),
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
    async fn recover_and_retry(&mut self, assistant: &mut AssistantData) -> Step {
        let core = self.core;
        let tx = self.tx;
        // A successful reply means the current context fits. A later fill can
        // compact or retry on its own allowance instead of a per-turn budget.
        self.compacted_since_model_call = false;
        self.progress.recovered_context();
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
            append_error(&core.session, "structured_output", &message, true);
            let _ = tx.send(AgentEvent::Error {
                code: "structured_output".into(),
                message: message.clone(),
                recoverable: true,
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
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
            && !core.model_profile.thinking_off(!core.tool_specs.is_empty())
            && core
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
            append_error(&core.session, code, &message, false);
            let _ = tx.send(AgentEvent::Error {
                code: code.into(),
                message: message.clone(),
                recoverable: false,
            });
            return Step::Done(TurnOutcome::budget(code, message));
        }
        Step::Next(())
    }

    /// Report usage and append the assistant entry. The bool says whether the
    /// reply carried tool calls.
    fn record_assistant(&mut self, assistant: &AssistantData) -> Step<bool> {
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

    /// The turn facts since its opening message.
    fn turn_facts(&self) -> gates::TurnFacts {
        gates::analyze_turn_since(
            &self.core.session.lock().expect("session lock"),
            self.verify_configured,
            self.turn_start.as_deref(),
        )
    }

    /// Settle a reply that carried no tool calls: plan mode, bonk `fix` rules,
    /// the auto-settle checks, then the settle gates.
    async fn settle(&mut self) -> Step {
        let _ = self.tx.send(AgentEvent::State(AgentState::SettleGates));
        let facts = self.turn_facts();
        // Plan mode: the turn settles only once a todo plan exists, and the
        // plan is stored as a session entry the user can read.
        if self.core.permissions.mode() == crate::policy::PermissionMode::Plan {
            return self.plan_mode_settle(&facts);
        }
        if let Some(step) = self.bonk_settle_gate() {
            return step;
        }
        let mut facts = facts;
        if let Some(step) = self.auto_settle_gate(&mut facts).await {
            return step;
        }
        self.apply_settle_decision(&facts)
    }

    fn plan_mode_settle(&mut self, facts: &gates::TurnFacts) -> Step {
        let core = self.core;
        let tx = self.tx;
        if !facts.todo_plan_present && self.gate_tools.todo {
            if self.progress.can_continue_settle() {
                self.progress.settle_continuations += 1;
                let message = "[totality] plan mode: record your proposal now with the todo tool, action \"plan\", one task per step you propose. Nothing may change until the user runs /plan approve.";
                if let Err(err) = append_user(&core.session, message) {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                let _ = tx.send(AgentEvent::Notice(message.into()));
                return Step::Restart;
            }
            let message = "plan mode: the turn ended without a todo plan after reminders. Ask again for a plan; nothing was changed.".to_string();
            count_gate_error(core.as_ref(), "gate_block");
            append_error(&core.session, "gate_block", &message, true);
            let _ = tx.send(AgentEvent::Error {
                code: "gate_block".into(),
                message,
                recoverable: true,
            });
            return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
        }
        let entry = {
            let session = core.session.lock().expect("session lock");
            crate::tools::todo::plan_entry(&session, "proposed")
        };
        if let Ok(mut session) = core.session.lock()
            && let Err(err) = session.append(EntryKind::Custom(entry))
        {
            tracing::warn!(%err, "cannot record the plan in the session");
        }
        Step::Done(TurnOutcome::ok(TurnStatus::Done))
    }

    /// Bonk `fix` rules: a file change that tripped one landed; the turn does
    /// not settle while the flagged text is still there.
    fn bonk_settle_gate(&mut self) -> Option<Step> {
        let core = self.core;
        let tx = self.tx;
        let unfixed = {
            let session = core.session.lock().expect("session lock");
            crate::bonk::outstanding(&session, self.turn_start.as_deref(), &core.paths.cwd)
        };
        if unfixed.is_empty() {
            return None;
        }
        if self.progress.can_continue_settle() {
            self.progress.settle_continuations += 1;
            let message = crate::bonk::fix_gate_message(&unfixed);
            if let Err(err) = append_user(&core.session, &message) {
                return Some(Step::Done(TurnOutcome::error(
                    "session_write",
                    err.to_string(),
                )));
            }
            let _ = tx.send(AgentEvent::Notice(message));
            return Some(Step::Restart);
        }
        let rules: Vec<&str> = unfixed.iter().map(|item| item.rule.as_str()).collect();
        let message = format!(
            "settled with text the bonk rules flag still in place ({})",
            rules.join(", ")
        );
        append_custom(
            &core.session,
            "guard-trip",
            json!({"code": "bonk_unfixed", "message": message}),
        );
        let _ = tx.send(AgentEvent::Notice(format!("[bonk] {message}")));
        None
    }

    /// Auto-settle: run verify and review here instead of asking the model to
    /// relay them. Clean results settle on the answer the model already wrote;
    /// a failure or a flagged review continues with one message that carries
    /// both results.
    async fn auto_settle_gate(&mut self, facts: &mut gates::TurnFacts) -> Option<Step> {
        let core = self.core;
        let tx = self.tx;
        if !core.config.gates.auto_settle
            || core.permissions.mode() == crate::policy::PermissionMode::Plan
        {
            return None;
        }
        let checks = gates::auto_checks(facts, &self.progress, self.gate_tools);
        if !checks.verify && !checks.review {
            return None;
        }
        let caps = context::ResultCaps::for_usable_prompt(self.budget.usable_prompt())
            .with_overrides(
                core.config.budgets.result_cap_chars,
                core.config.budgets.batch_cap_chars,
            );
        let outcome = auto_settle(core, tx, self.cancel, &mut self.progress, checks, caps).await;
        if self.cancel.is_cancelled() {
            append_error(&core.session, "cancelled", "settle checks cancelled", true);
            return Some(Step::Done(TurnOutcome::ok(TurnStatus::Cancelled)));
        }
        if let Some(message) = outcome
            && self.progress.can_continue_settle()
        {
            self.progress.settle_continuations += 1;
            if let Err(err) = append_user(&core.session, &message) {
                return Some(Step::Done(TurnOutcome::error(
                    "session_write",
                    err.to_string(),
                )));
            }
            return Some(Step::Restart);
        }
        *facts = self.turn_facts();
        None
    }

    fn apply_settle_decision(&mut self, facts: &gates::TurnFacts) -> Step {
        let core = self.core;
        let tx = self.tx;
        match gates::settle(facts, &mut self.progress, self.gate_tools) {
            SettleDecision::Done => {
                if facts.todo_plan_derived {
                    let settled = gates::settled_derived_plan(
                        facts,
                        self.gate_tools.verify && self.verify_configured,
                    );
                    let mut session = core.session.lock().expect("session lock");
                    let current = session
                        .latest_custom_on_path("todo-state")
                        .and_then(|entry| match &entry.kind {
                            EntryKind::Custom(custom) => custom.payload.get("tasks").cloned(),
                            _ => None,
                        });
                    if current.as_ref() != settled.payload.get("tasks")
                        && let Err(error) = session.append(EntryKind::Custom(settled))
                    {
                        tracing::warn!(%error, "cannot record the settled plan");
                    }
                }
                if self.gate_tools.verify
                    && self.verify_configured
                    && facts.unverified_mutations
                    && self.progress.verify_attempts >= self.progress.limits.verify_attempts
                {
                    append_custom(
                        &core.session,
                        "guard-trip",
                        json!({
                            "code": "verify_unverified",
                            "message": "settled with changes newer than the last passing verification",
                        }),
                    );
                }
                Step::Done(TurnOutcome::ok(TurnStatus::Done))
            }
            SettleDecision::Continue { message, .. } => {
                if let Err(err) = append_user(&core.session, &message) {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                let _ = tx.send(AgentEvent::Notice(message));
                Step::Restart
            }
            SettleDecision::Block { message } => {
                count_gate_error(core.as_ref(), "gate_block");
                append_error(&core.session, "gate_block", &message, true);
                let _ = tx.send(AgentEvent::Error {
                    code: "gate_block".into(),
                    message: message.clone(),
                    recoverable: true,
                });
                Step::Done(TurnOutcome::ok(TurnStatus::Blocked))
            }
        }
    }

    /// The tool-call budget checkpoint. The batch is more of the approach that
    /// stopped working, so an exhausted checkpoint skips it.
    async fn tool_checkpoint(&mut self, calls: &[ToolCall]) -> Step {
        match self.progress.tool_checkpoint(calls.len() as u32) {
            BudgetCheck::Ok => {}
            BudgetCheck::Renewed(reason) => {
                report_renewal(self.core.as_ref(), self.tx, &self.progress, reason)
            }
            BudgetCheck::Exhausted(reason) if self.progress.try_pivot() => {
                for call in calls {
                    append_tool_result(
                        &self.core.session,
                        call,
                        &ToolResult::err(
                            "budget_tools",
                            "a no-progress checkpoint asked for a different approach; this call did not run",
                        ),
                        None,
                        Some(crate::provenance::tool_tag(&call.name)),
                    );
                }
                if let Err(err) = request_pivot(self.core.as_ref(), self.tx, &self.progress, reason)
                {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                return Step::Restart;
            }
            BudgetCheck::Exhausted(reason) => {
                for call in calls {
                    append_tool_result(
                        &self.core.session,
                        call,
                        &ToolResult::err(
                            "budget_tools",
                            "the turn stopped at a no-progress checkpoint; this call did not run",
                        ),
                        None,
                        Some(crate::provenance::tool_tag(&call.name)),
                    );
                }
                let message = self.progress.checkpoint_message(reason);
                finish_with_summary(
                    self.core.as_ref(),
                    self.tx,
                    self.cancel,
                    &self.budget,
                    self.tool_specs_cost,
                    "the tool-call checkpoint found no progress",
                )
                .await;
                append_error(&self.core.session, reason.code(), &message, true);
                let _ = self.tx.send(AgentEvent::Error {
                    code: reason.code().into(),
                    message,
                    recoverable: true,
                });
                return Step::Done(TurnOutcome::ok(TurnStatus::Budget));
            }
        }
        Step::Next(())
    }

    async fn execute_tools(&mut self, calls: &[ToolCall]) -> BatchOutcome {
        let _ = self.tx.send(AgentEvent::State(AgentState::ToolBatch));
        let batch = execute_batch(
            self.core,
            self.tx,
            self.cancel,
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
        batch
    }

    /// Count calls the one-call rule rejected; nudge once, then stop.
    fn note_invalid_calls(&mut self, batch: &BatchOutcome) -> Step {
        self.invalid_tool_calls += batch.invalid_calls;
        if self.invalid_tool_calls >= 3 {
            let message = "three tool calls were rejected by the one_call rule in this turn; stopping instead of looping. Start a new turn and send exactly one tool call per message.";
            append_error(&self.core.session, "tool_call_invalid", message, true);
            let _ = self.tx.send(AgentEvent::Error {
                code: "tool_call_invalid".into(),
                message: message.into(),
                recoverable: true,
            });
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
    async fn finish_batch(&mut self, batch: &BatchOutcome) -> Step {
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
        if let Some(request) = &batch.thread_split {
            let mut compacted = false;
            let findings = core.findings_summary();
            // A split exists to start fresh: keep no tail.
            match compact_session(
                &core.session,
                findings.as_ref(),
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
    async fn apply_steering(&mut self) -> Step {
        let core = self.core;
        let tx = self.tx;
        let steered = core.take_steering();
        if steered.is_empty() {
            return Step::Next(());
        }
        let attachment_budget = self.budget.chars_for(self.budget.usable_prompt() / 4);
        let mut pending = steered.into_iter();
        while let Some(text) = pending.next() {
            let mentions = super::mentions::resolve_with(
                &core.tool_context(),
                &text,
                attachment_budget,
                core.config.prompt.attach_named_files,
            )
            .await;
            if !mentions.attachments.is_empty() {
                let _ = tx.send(AgentEvent::Notice(format!(
                    "attached {}",
                    attachment_names(&mentions.attachments).join(", ")
                )));
            }
            for skipped in &mentions.skipped {
                let _ = tx.send(AgentEvent::Notice(format!("not attached: {skipped}")));
            }
            if let Err(err) = append_user_with(&core.session, &text, mentions.attachments) {
                return Step::Done(TurnOutcome::error("session_write", err.to_string()));
            }
            let prompt_hooks = crate::hooks::user_prompt(&hook_env(core.as_ref()), &text).await;
            hook_notices(tx, &prompt_hooks);
            if let Some(block) = prompt_hooks.blocked {
                let message = format!(
                    "hook {:?} blocked this steer: {}. The model was not called.",
                    block.hook, block.reason
                );
                append_error(&core.session, "hook_block", &message, false);
                let _ = tx.send(AgentEvent::Error {
                    code: "hook_block".into(),
                    message,
                    recoverable: false,
                });
                // Put it and anything behind it back for the prompt.
                core.steer(text);
                for rest in pending {
                    core.steer(rest);
                }
                return Step::Done(TurnOutcome::ok(TurnStatus::Blocked));
            }
            let _ = tx.send(AgentEvent::Steered(text));
        }
        self.progress.user_steered();
        Step::Next(())
    }
}

/// The served model's window, read right after it answered: a gateway has it
/// loaded then, so `/slots` and `/props` describe this model.
async fn detect_served_window(core: &Core) -> Option<u32> {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::provider::probe::served_window(core.provider.as_ref()),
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

/// A refused thinking policy is a configuration error, not a retryable one.
fn thinking_policy_error(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    message: String,
) -> TurnOutcome {
    append_error(&core.session, "thinking_policy", &message, false);
    let _ = tx.send(AgentEvent::Error {
        code: "thinking_policy".into(),
        message: message.clone(),
        recoverable: false,
    });
    TurnOutcome::error("thinking_policy", message)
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

/// Refuse a turn whose fixed prompt cannot fit the effective window. The
/// message names the three components and the exact server flag to raise.
fn static_prompt_failure(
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
fn end_budget_context(
    core: &Core,
    tx: &UnboundedSender<AgentEvent>,
    budget: &TokenBudget,
    assembled: &crate::context::AssembledContext,
    static_prompt: StaticPrompt,
) -> TurnOutcome {
    let static_prompt = if static_prompt.total == 0 {
        StaticPrompt::new(
            budget.estimate_text(&core.system_prompt),
            core.tool_specs_cost.tokens,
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
    append_error(&core.session, "budget_context", &message, false);
    let _ = tx.send(AgentEvent::Error {
        code: "budget_context".into(),
        message: message.clone(),
        recoverable: false,
    });
    TurnOutcome::budget("budget_context", message)
}

/// Warn once per turn when the static prompt consumes more than half of the
/// usable prompt. Not a failure: a 32k window is unchanged.
fn static_prompt_warning(static_prompt: &StaticPrompt, budget: &TokenBudget) -> Option<String> {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct TruncationSignal {
    source: String,
    limit: Option<u32>,
    prompt_tokens: Option<u32>,
    kind: SignalKind,
}

/// How much a truncation signal proves on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalKind {
    /// The engine said so (`truncated=true`, a context shift).
    Engine,
    /// More characters per reported token than any real text has.
    Ratio,
    /// The reported count is well under the harness estimate.
    Shortfall,
}

/// What the loop does with a truncation signal after looking for a second
/// witness.
#[derive(Debug, Clone, PartialEq)]
enum TruncationVerdict {
    /// End the turn: the prompt was cut.
    Confirmed(TruncationSignal),
    /// The usage report, not the prompt, is wrong: keep the reply, warn once
    /// and stop learning from usage on this endpoint.
    UsageUnreliable(String),
    /// Not confirmed yet: keep the reply, warn once naming both
    /// explanations.
    Suspected(String),
    /// Explained (uncached-only report, or the estimate was off).
    Dismissed,
}

/// Fewest prompt tokens a real truncation leaves. Engines cut at their
/// window (2048 at the smallest common default), not at a handful of tokens;
/// a lower report is a broken usage field.
const MIN_PLAUSIBLE_TRUNCATED_PROMPT: u32 = 512;

/// Usage-report health for one endpoint, shared across turns.
#[derive(Debug, Default)]
pub struct UsageCheck {
    /// The endpoint's `prompt_tokens` disagreed with its own tokenizer or was
    /// implausible: usage no longer calibrates or flags truncation.
    pub unreliable: bool,
    /// Consecutive calls with an unconfirmed shortfall.
    pub shortfall_streak: u32,
    /// The one-time notice was shown.
    pub warned: bool,
}

/// Look for a second witness before ending a turn on arithmetic.
///
/// The engine's own flags are proof. A ratio or shortfall is a suspicion: an
/// uncached-only report (`prompt_tokens + cached_tokens` covers the prompt)
/// explains it; `/tokenize` decides between a cut prompt (the exact count
/// exceeds the window) and a wrong report (it fits); a count no engine would
/// truncate to is a wrong report; a physically impossible text density with a
/// plausible count is a cut; a plain shortfall must repeat on the next call.
fn judge_truncation(
    signal: TruncationSignal,
    usage: Option<&Usage>,
    estimated_tokens: u32,
    exact_tokens: Option<u32>,
    budget: &TokenBudget,
    check: &mut UsageCheck,
) -> TruncationVerdict {
    if signal.kind == SignalKind::Engine {
        return TruncationVerdict::Confirmed(signal);
    }
    if check.unreliable {
        return TruncationVerdict::Dismissed;
    }
    let reported = usage.map(|usage| usage.prompt_tokens).unwrap_or(0);
    // Only when the sum lands on the estimate: where cached tokens are a
    // subset of `prompt_tokens`, a looser test would hide a real cut.
    if let Some(cached) = usage.and_then(|usage| usage.cached_tokens)
        && cached > 0
        && estimated_tokens.saturating_sub(reported.saturating_add(cached)) <= budget.safety_margin
        && reported.saturating_add(cached) <= estimated_tokens.saturating_add(budget.safety_margin)
    {
        return TruncationVerdict::Dismissed;
    }
    if let Some(exact) = exact_tokens {
        if exact > budget.context_window {
            return TruncationVerdict::Confirmed(signal);
        }
        let disagrees =
            exact.saturating_sub(reported) > budget.safety_margin && reported < exact * 3 / 4;
        if disagrees {
            check.unreliable = true;
            return TruncationVerdict::UsageUnreliable(format!(
                "the server reported {reported} prompt tokens, but its own tokenizer counts {exact} for this prompt, which fits the {}-token window. The usage report is wrong, not the prompt; the reply was kept and usage is no longer used to calibrate the estimate on this endpoint.",
                budget.context_window
            ));
        }
        return TruncationVerdict::Dismissed;
    }
    if reported < MIN_PLAUSIBLE_TRUNCATED_PROMPT {
        check.unreliable = true;
        return TruncationVerdict::UsageUnreliable(format!(
            "the server reported {reported} prompt tokens for a prompt the harness estimates at {estimated_tokens}. No engine truncates to that, so the usage report is unreliable; the reply was kept and usage is no longer used to calibrate the estimate on this endpoint. `tot doctor` compares the report with the tokenizer."
        ));
    }
    if signal.kind == SignalKind::Ratio {
        return TruncationVerdict::Confirmed(signal);
    }
    check.shortfall_streak += 1;
    if check.shortfall_streak >= 2 {
        return TruncationVerdict::Confirmed(signal);
    }
    TruncationVerdict::Suspected(format!(
        "the server counted {reported} prompt tokens for a prompt the harness estimates at {estimated_tokens}. Either the server truncated the prompt (raise the engine context) or its usage report is unreliable; run `tot doctor` to compare it with the tokenizer. The turn continues; a second shortfall in a row ends it."
    ))
}

impl TruncationSignal {
    fn message(&self, budget: &TokenBudget, estimated_tokens: u32) -> String {
        let mut out = format!(
            "the server truncated the prompt ({}): the harness estimated {} tokens, the server counted {}; effective window {} tokens.",
            self.source,
            estimated_tokens,
            self.prompt_tokens
                .map(|tokens| tokens.to_string())
                .unwrap_or_else(|| "an unknown number".into()),
            budget.context_window,
        );
        if let Some(limit) = self.limit {
            out.push_str(&format!(
                " The server appears to accept about {limit} prompt tokens."
            ));
        }
        let suggested = budget.context_window.max(8192);
        out.push_str(&format!(
            " The reply was discarded and the turn stopped; do not continue this branch. Raise the engine context (llama.cpp --ctx-size {suggested}; Ollama OLLAMA_CONTEXT_LENGTH={suggested}; vLLM --max-model-len {suggested}), then run /compact or /new."
        ));
        out
    }
}

/// A turn-ending truncation signal: the engine's own flag, a context shift,
/// the usage-ratio heuristic, or a prompt-token shortfall larger than the
/// safety margin. Returns `None` when the prompt was served whole.
fn detect_truncation(
    budget: &mut TokenBudget,
    assistant: &AssistantData,
    estimated_tokens: u32,
) -> Option<TruncationSignal> {
    if let Some(limit) = budget.truncated_at.take() {
        return Some(TruncationSignal {
            source: "usage ratio: the server counted far fewer tokens than the text contains"
                .into(),
            limit: Some(limit),
            prompt_tokens: assistant.usage.as_ref().map(|usage| usage.prompt_tokens),
            kind: SignalKind::Ratio,
        });
    }
    let usage = assistant.usage.as_ref()?;
    if usage.truncated == Some(true) {
        return Some(TruncationSignal {
            source: "the engine reported truncated=true".into(),
            limit: Some(usage.prompt_tokens).filter(|tokens| *tokens > 0),
            prompt_tokens: Some(usage.prompt_tokens),
            kind: SignalKind::Engine,
        });
    }
    if usage.context_shift.unwrap_or(0) > 0 {
        return Some(TruncationSignal {
            source: format!(
                "the engine reported {} context-shift event(s)",
                usage.context_shift.unwrap_or(0)
            ),
            limit: None,
            prompt_tokens: Some(usage.prompt_tokens),
            kind: SignalKind::Engine,
        });
    }
    if usage.prompt_tokens > 0 && estimated_tokens >= 2_048 {
        let shortfall = estimated_tokens.saturating_sub(usage.prompt_tokens);
        // A small tokenizer disagreement is normal; a shortfall larger than
        // the safety margin, and at least a quarter of the prompt, means the
        // server dropped messages or tools.
        if shortfall > budget.safety_margin && usage.prompt_tokens < estimated_tokens * 3 / 4 {
            return Some(TruncationSignal {
                source: format!(
                    "prompt-token shortfall: estimated {estimated_tokens}, server counted {}",
                    usage.prompt_tokens
                ),
                limit: None,
                prompt_tokens: Some(usage.prompt_tokens),
                kind: SignalKind::Shortfall,
            });
        }
    }
    None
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
        && core.model_profile.tool_mode != crate::config::ToolMode::Native
        && let Some(content) = assistant.content.as_deref()
    {
        let active: Vec<&str> = core.tools.iter().map(|tool| tool.name()).collect();
        if let Some(found) = super::output::extract_text_calls(content, &active) {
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
    if let Some(schema) = &core.structured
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
    if assistant.stop_reason.as_deref() == Some("length") {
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

struct StreamAccum {
    content: String,
    reasoning: String,
    calls: CallAccumulator,
    usage: Option<Usage>,
    finish: Option<String>,
    think: super::output::ThinkSplitter,
    content_loop: super::output::RepetitionGuard,
    reasoning_loop: super::output::RepetitionGuard,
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
            think: super::output::ThinkSplitter::default(),
            content_loop: super::output::RepetitionGuard::default(),
            reasoning_loop: super::output::RepetitionGuard::reasoning(),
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
        self.route(vec![super::output::Piece::Reasoning(delta)], tx);
    }

    fn route(&mut self, pieces: Vec<super::output::Piece>, tx: &UnboundedSender<AgentEvent>) {
        for piece in pieces {
            match piece {
                super::output::Piece::Text(text) => {
                    self.content.push_str(&text);
                    let _ = tx.send(AgentEvent::TextDelta(text));
                }
                super::output::Piece::Reasoning(text) => {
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
            && let Some((reasoning, content)) = super::output::split_unopened_think(&self.content)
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
            let internal_id = ledger.next_id();
            if let Some(engine_id) = &call.engine_id {
                ledger.map_engine_id(engine_id, &internal_id);
            }
            calls.push(ToolCall {
                id: internal_id,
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
async fn stream_assistant(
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
) -> Result<AssistantData, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::new(
            ErrorClass::Cancelled,
            "generation cancelled",
        ));
    }
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
    let child = cancel.child_token();
    let provider = core.provider.clone();
    let task = tokio::spawn(async move {
        provider.chat_stream(request, etx, child).await;
    });
    let mut accum = StreamAccum::new();
    accum.strip_reasoning = core.model_profile.strip_reasoning();
    let mut failure: Option<ProviderError> = None;
    // An endpoint whose usage report proved wrong teaches nothing.
    let calibrate = !core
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
    Ok(accum.finalize(ledger))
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

struct BatchOutcome {
    cancelled: bool,
    end_turn: bool,
    thread_split: Option<ThreadSplit>,
    /// Calls rejected by the active profile's one-call rule.
    invalid_calls: u32,
}

/// A reviewed mutation that ran against a capture buffer: the file has not
/// been touched yet, and its result text is provisional until the review
/// decision is applied.
struct BufferedCall {
    call: ToolCall,
    /// Repaired arguments, as the `post_tool` hook sees them.
    args: Value,
    result: ToolResult,
    writes: Vec<crate::tools::hunk::PendingWrite>,
    started: Instant,
    summary_args: String,
    /// Hook warnings and context from the pre-dispatch decision.
    notes: Vec<String>,
}

/// Native-tool notes on `bash` results per turn.
const BASH_NATIVE_NOTES: u32 = 2;

/// The note for a `bash` result whose command only did what active native
/// tools do (`details.native`, from [`crate::tools::bash_intent::classify`]).
fn bash_native_note(details: Option<&Value>, active: &[&str]) -> Option<String> {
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
fn credit_bash_reads(ctx: &crate::tools::ToolContext, details: Option<&Value>) {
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

fn is_file_mutation(name: &str) -> bool {
    matches!(name, "edit" | "patch" | "write")
}

/// The canonical tool name the executor will use for a raw call.
fn routed_tool_name(name: &str, active: &[&str]) -> String {
    match super::repair::resolve_tool_name(name, active) {
        super::repair::ToolName::Exact(name) => name.to_string(),
        super::repair::ToolName::Routed { to, .. } => to.to_string(),
        super::repair::ToolName::Unknown { .. } => name.to_string(),
    }
}

/// The file a mutating call targets, before or after argument repair. The
/// repair aliases turn `file_path` into `path`, but review runs first.
fn mutation_path(args: &Value) -> Option<&str> {
    args.get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
}

/// The text a mutating call proposes to add, when the arguments carry it.
/// `write` sends the full file, `edit` the replacement, and `patch` either a
/// replacement or hash-mode `ops` text; a secret in any of them is visible
/// before the file lands.
fn mutation_new_content(args: &Value) -> Option<String> {
    for key in ["content", "new", "replacement"] {
        if let Some(text) = args.get(key).and_then(Value::as_str) {
            return Some(text.to_string());
        }
    }
    let ops = args.get("ops")?.as_array()?;
    let text: Vec<&str> = ops
        .iter()
        .filter_map(|op| op.get("text").and_then(Value::as_str))
        .collect();
    (!text.is_empty()).then(|| text.join("\n"))
}

/// Calls that will hit the mutating-tool path, after name routing.
fn mutation_call_indexes(calls: &[ToolCall], active: &[&str]) -> Vec<usize> {
    calls
        .iter()
        .enumerate()
        .filter(|(_, call)| is_file_mutation(&routed_tool_name(&call.name, active)))
        .map(|(index, _)| index)
        .collect()
}

struct ThreadSplit {
    kickoff: Option<String>,
}

/// Run the settle checks the harness owns ([`gates::AutoChecks`]). Returns
/// `None` when everything that ran is clean, or the one continuation message
/// for the model when verify failed or review flagged a risk.
async fn auto_settle(
    core: &std::sync::Arc<Core>,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    progress: &mut RunProgress,
    checks: gates::AutoChecks,
    caps: context::ResultCaps,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut clean: Vec<&str> = Vec::new();
    let mut failed = false;
    if checks.verify {
        progress.verify_attempts += 1;
        let SettleCheck { result, executed } =
            run_settle_check(core, tx, cancel, "verify", caps).await?;
        let passed = !result.is_error
            && result
                .details
                .as_ref()
                .and_then(|details| details.pointer("/session/0/passed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if passed {
            clean.push("verify passed");
        } else if !executed {
            // Refused by a rule, a hook or the frontend: nothing for the model
            // to fix, and asking again would be refused again. Settle records
            // the run as unverified.
            progress.verify_attempts = progress.limits.verify_attempts;
            clean.push("verify skipped (not permitted)");
        } else {
            failed = true;
            parts.push(format!(
                "verify FAILED (run by the harness after your last change):\n{}",
                result.content
            ));
        }
    }
    if checks.review && !failed {
        progress.review_nudged = true;
        let SettleCheck { result, .. } = run_settle_check(core, tx, cancel, "review", caps).await?;
        let findings = result
            .details
            .as_ref()
            .and_then(|details| details.get("findings"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if result.is_error {
            // Not a repository, or a rule or hook refused it: nothing to
            // act on, and not a reason to hold the answer back.
            clean.push("review skipped");
        } else if findings > 0 {
            failed = true;
            parts.push(format!(
                "review flagged {findings} risk(s) (run by the harness):\n{}",
                result.content
            ));
        } else {
            clean.push("review clean");
        }
    }
    if !failed {
        if !clean.is_empty() {
            let _ = tx.send(AgentEvent::Notice(format!(
                "[harness] {}",
                clean.join(", ")
            )));
        }
        return None;
    }
    if !clean.is_empty() {
        parts.insert(0, clean.join(", "));
    }
    Some(format!(
        "[totality] settle checks: {}\n\nFix what failed, then finish; the checks run again when you do.",
        parts.join("\n\n")
    ))
}

/// Run one settle check (`verify` or `review`) as the harness: permission
/// rules and `pre_tool`/`post_tool` hooks apply exactly as for a model call,
/// its session entries (`verify-result`) are recorded the same way, and a
/// `review-result` entry marks the review as done. The result reaches the
/// model only inside a user-role message, so no orphan tool result enters the
/// context path. `None` when the tool is not active or the run was cancelled.
async fn run_settle_check(
    core: &std::sync::Arc<Core>,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    name: &str,
    caps: context::ResultCaps,
) -> Option<SettleCheck> {
    let tool = core.tools.iter().find(|tool| tool.name() == name)?.clone();
    let args = json!({});
    let call = ToolCall {
        id: format!("harness_{name}"),
        name: name.to_string(),
        arguments: args.clone(),
    };
    let _ = tx.send(AgentEvent::ToolStarted {
        call_id: call.id.clone(),
        name: name.to_string(),
        summary: "run by the harness at settle".into(),
    });
    let started = std::time::Instant::now();
    let verdict = super::authorize::decide(core, tool.as_ref(), &call, &args).await;
    for notice in &verdict.notices {
        let _ = tx.send(AgentEvent::Notice(notice.clone()));
    }
    let mut result = match verdict.decision {
        crate::policy::Decision::Deny { code, message } => ToolResult::err(&code, message),
        crate::policy::Decision::Ask(request) => {
            match super::authorize::confirm(core, request, cancel).await {
                Ok(()) => ToolResult::ok(""),
                Err(denied) => denied,
            }
        }
        crate::policy::Decision::Allow => ToolResult::ok(""),
    };
    let mut executed = false;
    // The frontend (ACP) may add its own approval gate; it can only deny.
    if !result.is_error
        && let Some(approver) = &core.approver
        && let crate::tools::ToolApproval::Deny(message) =
            approver.approve(&call, &args, tool.read_only()).await
    {
        super::authorize::log_decision(core, &call, tool.as_ref(), &args, false, "frontend");
        result = ToolResult::err("permission_denied", message);
    }
    if !result.is_error
        && let Some(required) = verdict.provenance
        && let Err(denied) =
            super::authorize::confirm_provenance(core, &call, tool.as_ref(), &args, required).await
    {
        result = denied;
    }
    if !result.is_error {
        let ctx = core.tool_context_with(cancel.clone());
        result = tokio::select! {
            _ = cancel.cancelled() => return None,
            result = tool.call(&ctx, args.clone()) => result,
        };
        executed = true;
    }
    if executed {
        let post = crate::hooks::post_tool(
            &hook_env(core),
            name,
            &args,
            &result.content,
            result.is_error,
            started.elapsed().as_millis() as u64,
        )
        .await;
        for warning in &post.warnings {
            let _ = tx.send(AgentEvent::Notice(format!("[hook] {warning}")));
            result.content = format!("[hook warning] {warning}\n\n{}", result.content);
        }
        for context in post.contexts {
            result.content.push_str(&format!(
                "\n\n[hook context from {}]\n{}",
                context.hook, context.text
            ));
        }
        if let Some(block) = post.blocked {
            result = ToolResult::err(
                "hook_block",
                format!(
                    "hook {:?} blocked the {name} result: {}",
                    block.hook, block.reason
                ),
            );
        }
    }
    for note in verdict.notes {
        result.content = format!("{note}\n\n{}", result.content);
    }
    // Record the same session facts a model-called run records.
    if !result.is_error
        && let Some(entries) = result
            .details
            .as_ref()
            .and_then(|details| details.get("session"))
            .and_then(Value::as_array)
    {
        for entry in entries {
            let Some(kind) = entry.get("kind").and_then(Value::as_str) else {
                continue;
            };
            let mut payload = entry.as_object().cloned().unwrap_or_default();
            payload.remove("kind");
            let custom = CustomData {
                kind: kind.to_string(),
                payload,
            };
            if let Ok(mut session) = core.session.lock()
                && let Err(error) = session.append(EntryKind::Custom(custom))
            {
                tracing::warn!(%error, "cannot record the settle check");
            }
        }
    }
    if name == "review" && executed {
        append_custom(
            &core.session,
            "review-result",
            json!({
                "findings": result.details.as_ref().and_then(|d| d.get("findings")).cloned(),
                "harness": true,
            }),
        );
    }
    // The content goes into a user message; cap it like a tool result.
    let capped = context::cap_result_limited(
        &core.artifacts,
        &result.content,
        context::Preview::HeadTail,
        caps,
    );
    result.content = capped.content;
    let _ = tx.send(AgentEvent::ToolFinished {
        call_id: call.id.clone(),
        name: name.to_string(),
        is_error: result.is_error,
        duration_ms: started.elapsed().as_millis() as u64,
        preview: preview_block(tool_body(&result.content)),
        artifact: capped.artifact,
    });
    Some(SettleCheck { result, executed })
}

/// One harness-run settle check: its result, and whether the tool ran (a
/// permission rule, a hook or the frontend may refuse it).
struct SettleCheck {
    result: ToolResult,
    executed: bool,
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

/// Arguments as the loop guard compares them: a `read` of the same path set
/// in a different order is the same call.
fn guard_args(name: &str, args: &Value) -> Value {
    let mut args = args.clone();
    if name == "read"
        && let Some(paths) = args.get_mut("paths").and_then(Value::as_array_mut)
    {
        paths.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    args
}

/// Tools that end their own work on cancel and return a partial result.
const CANCEL_AWARE_TOOLS: &[&str] = &["bash"];
/// How long a cancel-aware tool gets to stop and report (bash: SIGTERM, a
/// 2 s grace, SIGKILL, then draining its pipes).
const CANCEL_GRACE: Duration = Duration::from_secs(8);

/// Everything one tool batch accumulates while its calls run in order. The
/// loop below stays a few lines; each named step owns one part of the
/// pipeline: routing, the pre-dispatch decision and gates, execution, and the
/// post-processing that shapes what the model sees.
struct Batch<'a> {
    core: &'a std::sync::Arc<Core>,
    tx: &'a UnboundedSender<AgentEvent>,
    cancel: &'a CancellationToken,
    progress: &'a mut RunProgress,
    loop_guard: &'a mut LoopGuard,
    gate_tools: gates::GateTools,
    read_available: bool,
    turn_start: Option<&'a str>,
    plan_mode: crate::config::TodoPlanMode,
    plan_verify: bool,
    /// Session entries a tool asked for, flushed once the batch ends.
    deferred: Vec<CustomData>,
    inferred_mutations: usize,
    inferred_files: HashSet<String>,
    plan_present: bool,
    /// Files this batch changed, in order and in display form, so a derived
    /// plan lists them as they happened (`inferred_files` is a set).
    batch_files: Vec<String>,
    /// Whether the latest plan this batch recorded was derived by the harness
    /// (`None`: no plan recorded yet; the session's turn facts decide).
    batch_plan_derived: Option<bool>,
    guard_trip: Option<(String, String)>,
    loop_recorded: bool,
    cancelled: bool,
    batch_chars: usize,
    end_turn: bool,
    thread_split: Option<ThreadSplit>,
    invalid_calls: u32,
    review_mode: crate::config::ReviewMode,
    reviewer: Option<std::sync::Arc<dyn crate::tools::hunk::HunkReviewer>>,
    review_trigger: Option<String>,
    capture: Option<crate::tools::hunk::Capture>,
    last_reviewed: Option<usize>,
    buffered: Vec<BufferedCall>,
    review_done: bool,
}

/// One call's working state: the routed call, its tool, the repaired
/// arguments, and the result before it is shaped for the model.
struct CallRun {
    call: ToolCall,
    tool: Option<std::sync::Arc<dyn crate::tools::Tool>>,
    raw: String,
    summary_args: String,
    started: Instant,
    args_path: Option<String>,
    evidence_args: Option<Value>,
    result: ToolResult,
    repaired: Option<Value>,
    capture_start: Option<usize>,
    pre_notes: Vec<String>,
    executed: bool,
    routed_note: Option<String>,
    routed_from: Option<String>,
    unknown_suggestion: Option<String>,
}

/// A call after name routing, plus what routing wants to tell the model.
struct RoutedCall {
    call: ToolCall,
    note: Option<String>,
    from: Option<String>,
    suggestion: Option<String>,
}

/// Resolve the model's spelling of a tool name once, so every gate below
/// (read-first, todo, scope) sees the canonical tool.
fn route_call(active: &[&str], original: &ToolCall) -> RoutedCall {
    match super::repair::resolve_tool_name(&original.name, active) {
        super::repair::ToolName::Exact(name) if name != original.name => RoutedCall {
            call: ToolCall {
                name,
                ..original.clone()
            },
            note: None,
            from: None,
            suggestion: None,
        },
        super::repair::ToolName::Routed { from, to } => RoutedCall {
            call: ToolCall {
                name: to.clone(),
                ..original.clone()
            },
            note: Some(format!(
                "note: {from:?} is not a tool here; ran {to}. Call {to} directly next time."
            )),
            from: Some(from),
            suggestion: None,
        },
        super::repair::ToolName::Unknown { suggestion } => RoutedCall {
            call: original.clone(),
            note: None,
            from: None,
            suggestion,
        },
        super::repair::ToolName::Exact(_) => RoutedCall {
            call: original.clone(),
            note: None,
            from: None,
            suggestion: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_batch(
    core: &std::sync::Arc<Core>,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    progress: &mut RunProgress,
    loop_guard: &mut LoopGuard,
    calls: &[ToolCall],
    gate_tools: gates::GateTools,
    read_available: bool,
    turn_start: Option<&str>,
    caps: context::ResultCaps,
) -> BatchOutcome {
    // Caps follow this turn's budget, which window detection may have
    // resized since the core was built.
    let mut ctx = core.tool_context_with(cancel.clone());
    ctx.caps = caps;
    let active: Vec<&str> = core.tools.iter().map(|tool| tool.name()).collect();
    let mut batch = Batch::new(
        core,
        tx,
        cancel,
        progress,
        loop_guard,
        gate_tools,
        read_available,
        turn_start,
    );
    batch.plan_review(&ctx, &active, calls);
    batch.run(&ctx, &active, calls).await
}

impl<'a> Batch<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        core: &'a std::sync::Arc<Core>,
        tx: &'a UnboundedSender<AgentEvent>,
        cancel: &'a CancellationToken,
        progress: &'a mut RunProgress,
        loop_guard: &'a mut LoopGuard,
        gate_tools: gates::GateTools,
        read_available: bool,
        turn_start: Option<&'a str>,
    ) -> Self {
        Self {
            core,
            tx,
            cancel,
            progress,
            loop_guard,
            gate_tools,
            read_available,
            turn_start,
            plan_mode: core.config.gates.todo_plan,
            plan_verify: gate_tools.verify && !core.config.verify.steps.is_empty(),
            deferred: Vec::new(),
            inferred_mutations: 0,
            inferred_files: HashSet::new(),
            plan_present: false,
            batch_files: Vec::new(),
            batch_plan_derived: None,
            guard_trip: None,
            loop_recorded: false,
            cancelled: false,
            batch_chars: 0,
            end_turn: false,
            thread_split: None,
            invalid_calls: 0,
            review_mode: crate::config::ReviewMode::Off,
            reviewer: None,
            review_trigger: None,
            capture: None,
            last_reviewed: None,
            buffered: Vec::new(),
            review_done: false,
        }
    }

    /// Run every call in order, then flush the review, the deferred session
    /// entries, and the workspace recheck.
    async fn run(
        mut self,
        ctx: &crate::tools::ToolContext,
        active: &[&str],
        calls: &[ToolCall],
    ) -> BatchOutcome {
        for (position, original) in calls.iter().enumerate() {
            if self.core.model_profile.one_call && position > 0 {
                self.reject_one_call(calls, original);
                continue;
            }
            if self.cancel.is_cancelled() {
                self.cancelled = true;
                self.append_not_run(
                    &calls[position..],
                    "cancelled",
                    "cancelled; this call did not run",
                );
                break;
            }
            self.run_call(ctx, active, position, original).await;
            if self.guard_trip.is_some() {
                self.append_not_run(
                    &calls[position + 1..],
                    "loop_guard",
                    "not executed: the loop guard stopped this batch",
                );
                break;
            }
        }

        // A cancel, guard trip, or an early break can leave captured mutations
        // unreviewed. Review them now; a cancelled turn rejects every hunk, so
        // the tree is untouched and the model sees why.
        if !self.buffered.is_empty()
            && let Some(reviewer) = self.reviewer.clone()
        {
            self.review_buffered(ctx, &reviewer).await;
        }

        if let Ok(mut session) = self.core.session.lock() {
            for custom in std::mem::take(&mut self.deferred) {
                if let Err(err) = session.append(EntryKind::Custom(custom)) {
                    tracing::warn!(%err, "cannot append custom session entry");
                }
            }
        }

        // The batch may have changed the workspace after the ledger ran out of
        // idle calls (a `sed -i`, a script writing a file the harness never
        // saw). Only a stall that survives the whole batch pivots or ends the
        // turn.
        self.progress.recheck_workspace(&ctx.cwd);

        BatchOutcome {
            cancelled: self.cancelled,
            end_turn: self.end_turn,
            thread_split: self.thread_split,
            invalid_calls: self.invalid_calls,
        }
    }

    /// Decide whether this batch runs behind a hunk review, and set up the
    /// capture buffer when it does.
    ///
    /// Hunk review: from a risky single-file mutation or a turn's second file
    /// mutation (every mutation in `always`), run the mutating tools against a
    /// capture buffer, ask the frontend which hunks to keep, and write the
    /// accepted ones atomically. Without a reviewer (headless, ACP) the buffer
    /// is not used at all: the turn behaves exactly as before, which is the
    /// documented auto-accept.
    fn plan_review(
        &mut self,
        ctx: &crate::tools::ToolContext,
        active: &[&str],
        calls: &[ToolCall],
    ) {
        self.review_mode = self.core.config.review;
        self.reviewer = if self.review_mode == crate::config::ReviewMode::Off {
            None
        } else {
            self.core.reviewer()
        };
        let mutation_calls = mutation_call_indexes(calls, active);
        if self.reviewer.is_some() {
            let mut files: HashSet<String> = gates::analyze_turn_since(
                &self.core.session.lock().expect("session lock"),
                false,
                self.turn_start,
            )
            .files
            .into_iter()
            .collect();
            for index in &mutation_calls {
                if let Some(raw) = mutation_path(&calls[*index].arguments)
                    && let Ok(path) = ctx.resolve(raw)
                {
                    files.insert(display_path(&ctx.cwd, &path));
                }
            }
            self.review_trigger = match self.review_mode {
                crate::config::ReviewMode::Always => {
                    (!mutation_calls.is_empty()).then(|| "always".to_string())
                }
                crate::config::ReviewMode::MultiFile => {
                    (files.len() >= 2).then(|| "multi_file".to_string())
                }
                crate::config::ReviewMode::Auto => {
                    let risk = mutation_calls.iter().find_map(|index| {
                        // Judge the arguments the tool will run with: repair maps
                        // aliases such as `write.text` or `edit.new_string` onto
                        // `content` and `new`, so the scan reads the same text.
                        let call = &calls[*index];
                        let name = routed_tool_name(&call.name, active);
                        let repaired = self
                            .core
                            .tools
                            .iter()
                            .find(|tool| tool.name() == name)
                            .and_then(|tool| {
                                super::repair::repair(
                                    &name,
                                    &arguments_raw(&call.arguments),
                                    &tool.schema(),
                                )
                                .ok()
                            });
                        let arguments = repaired.as_ref().unwrap_or(&call.arguments);
                        // A hash-anchored patch carries `path#snapshot`.
                        let raw = mutation_path(arguments)?;
                        let raw = raw.split('#').next().unwrap_or(raw);
                        let path = ctx
                            .resolve(raw)
                            .map(|path| display_path(&ctx.cwd, &path))
                            .unwrap_or_else(|_| raw.to_string());
                        let content = mutation_new_content(arguments);
                        crate::tools::review::review_risk(&path, content.as_deref())
                            .map(|rule| format!("risk:{rule}"))
                    });
                    risk.or_else(|| (files.len() >= 2).then(|| "multi_file".to_string()))
                }
                crate::config::ReviewMode::Off => None,
            };
        }
        if self.review_trigger.is_some() {
            self.capture = Some(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
        }
        self.last_reviewed = mutation_calls.last().copied();
    }

    /// Calls beyond the first when the profile allows only one per message.
    fn reject_one_call(&mut self, calls: &[ToolCall], original: &ToolCall) {
        self.invalid_calls += 1;
        append_tool_result(
            &self.core.session,
            original,
            &ToolResult::err(
                "tool_call_invalid",
                format!(
                    "one_call is active for this profile: send exactly one tool call per assistant message, not {}. This call did not run; retry {} alone in the next message.",
                    calls.len(),
                    original.name
                ),
            ),
            None,
            Some(crate::provenance::tool_tag(&original.name)),
        );
    }

    /// Record that these calls did not run, so every call keeps one result.
    fn append_not_run(&mut self, remaining: &[ToolCall], code: &str, message: &str) {
        for call in remaining {
            append_tool_result(
                &self.core.session,
                call,
                &ToolResult::err(code, message),
                None,
                Some(crate::provenance::tool_tag(&call.name)),
            );
        }
    }

    /// One call: route its name, emit `ToolStarted`, decide, run, and shape
    /// the result.
    async fn run_call(
        &mut self,
        ctx: &crate::tools::ToolContext,
        active: &[&str],
        position: usize,
        original: &ToolCall,
    ) {
        let routed = route_call(active, original);
        let call = routed.call;
        let summary_args = summarize_args(&call.arguments);
        let started = Instant::now();
        let _ = self.tx.send(AgentEvent::ToolStarted {
            call_id: call.id.clone(),
            name: call.name.clone(),
            summary: summary_args.clone(),
        });
        let tool = self
            .core
            .tools
            .iter()
            .find(|tool| tool.name() == call.name)
            .cloned();
        let raw = arguments_raw(&call.arguments);
        let mut run = CallRun {
            call,
            tool,
            raw,
            summary_args,
            started,
            args_path: None,
            evidence_args: None,
            result: ToolResult::ok(""),
            repaired: None,
            capture_start: None,
            pre_notes: Vec::new(),
            executed: false,
            routed_note: routed.note,
            routed_from: routed.from,
            unknown_suggestion: routed.suggestion,
        };

        if run.tool.is_none() {
            self.reject_missing_tool(active, &mut run);
        } else if let Some(args) = self.repair_arguments(&mut run) {
            self.authorize(ctx, &args, &mut run).await;
            if self.prepare_capture(ctx, &mut run) {
                self.execute(ctx, &args, &mut run).await;
            }
        }
        self.post_process(ctx, active, position, &mut run).await;
    }

    fn reject_missing_tool(&mut self, active: &[&str], run: &mut CallRun) {
        if self.core.permissions.mode() == crate::policy::PermissionMode::Plan
            && self.core.registry.get(&run.call.name).is_some()
        {
            // Plan mode removed this tool; name the reason, not a typo.
            run.result = ToolResult::err(
                "plan_mode",
                format!(
                    "plan mode is active: {} is removed until the user runs /plan approve. Investigate with read-only tools and write the plan with todo action \"plan\".",
                    run.call.name
                ),
            );
        } else {
            let hint = run
                .unknown_suggestion
                .as_ref()
                .map(|name| format!("did you mean {name}? "))
                .unwrap_or_default();
            run.result = ToolResult::err(
                "unknown_tool",
                format!(
                    "unknown tool {:?}; {hint}active tools: {}",
                    run.call.name,
                    active.join(", ")
                ),
            );
        }
    }

    /// Repair the arguments against the tool's schema. Returns the arguments
    /// to run with, or `None` when the call is rejected before the gates.
    fn repair_arguments(&mut self, run: &mut CallRun) -> Option<Value> {
        let schema = run.tool.as_ref().unwrap().schema();
        let repaired_result = match run.routed_from.as_deref() {
            Some(from) => super::repair::repair_routed(from, &run.call.name, &run.raw, &schema),
            None => super::repair::repair_with_notes(&run.call.name, &run.raw, &schema),
        };
        let repaired_args = match repaired_result {
            Err(err) => {
                run.result = ToolResult::err(err.code, err.message);
                return None;
            }
            Ok(repaired_args) => repaired_args,
        };
        if let Some(note) = repaired_args.note(&run.call.name, &schema) {
            run.routed_note = Some(match run.routed_note.take() {
                Some(existing) => format!("{existing}\n{note}"),
                None => note,
            });
        }
        let args = repaired_args.args;
        run.args_path = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(|raw| super::authorize::target_path(self.core, &run.call.name, raw).to_string());
        run.evidence_args = Some(args.clone());
        run.repaired = Some(args.clone());
        run.result = ToolResult::ok("");
        Some(args)
    }

    /// The single pre-dispatch decision plus every harness gate, in order. An
    /// error in `run.result` skips the rest.
    async fn authorize(
        &mut self,
        ctx: &crate::tools::ToolContext,
        args: &Value,
        run: &mut CallRun,
    ) {
        let core = self.core;
        // The single pre-dispatch decision: permission policy, `pre_tool`
        // hooks, and provenance. A deny from any of them stops the call before
        // the harness gates. An ask or a provenance approval waits until the
        // gates pass.
        let verdict =
            super::authorize::decide(core, run.tool.as_deref().unwrap(), &run.call, args).await;
        for notice in verdict.notices {
            let _ = self.tx.send(AgentEvent::Notice(notice));
        }
        run.pre_notes.extend(verdict.notes);
        let mut pending_provenance = verdict.provenance;
        let mut pending_ask = None;
        match verdict.decision {
            crate::policy::Decision::Allow => {}
            crate::policy::Decision::Ask(request) => pending_ask = Some(request),
            crate::policy::Decision::Deny { code, message } => {
                run.result = ToolResult::err(&code, message);
            }
        }

        self.gate_read_first(ctx, run);
        self.gate_todo_plan(ctx, run);
        self.gate_bundled_script(ctx, args, run);
        self.gate_security_scope(args, run);
        if !run.result.is_error
            && let Some(request) = pending_ask.take()
            && let Err(denied) = super::authorize::confirm(core, request, self.cancel).await
        {
            run.result = denied;
        }
        self.gate_frontend(args, run).await;
        // Provenance approval decided above: spend `/permissions approve` or
        // ask the frontend only now that the call can run.
        if !run.result.is_error
            && let Some(required) = pending_provenance.take()
            && let Err(denied) = super::authorize::confirm_provenance(
                core,
                &run.call,
                run.tool.as_deref().unwrap(),
                args,
                required,
            )
            .await
        {
            let _ = self.tx.send(AgentEvent::Notice(denied.content.clone()));
            run.result = denied;
        }
    }

    /// A changing call must be preceded by a `read` of the current bytes.
    fn gate_read_first(&mut self, ctx: &crate::tools::ToolContext, run: &mut CallRun) {
        if run.result.is_error
            || !self.read_available
            || !matches!(run.call.name.as_str(), "edit" | "write" | "patch")
        {
            return;
        }
        let Some(path) = run.args_path.clone() else {
            return;
        };
        let resolved = match ctx.resolve(&path) {
            Ok(resolved) => resolved,
            Err(err) => {
                run.result = err;
                return;
            }
        };
        if resolved.exists()
            && !self
                .core
                .reads
                .lock()
                .expect("read tracker")
                .is_current(&resolved)
        {
            run.result = ToolResult::err(
                "READ_FIRST",
                format!(
                    "read {path} before changing it, then retry the {}. The file is new or changed since the last read.",
                    run.call.name
                ),
            );
        }
    }

    /// The todo plan gate: `require` blocks a change until a plan exists;
    /// `derive` records one from session facts and lets the change run.
    fn gate_todo_plan(&mut self, ctx: &crate::tools::ToolContext, run: &mut CallRun) {
        if run.result.is_error
            || !self.gate_tools.todo
            || self.plan_mode == crate::config::TodoPlanMode::Off
        {
            return;
        }
        let current = gates::analyze_turn_since(
            &self.core.session.lock().expect("session lock"),
            false,
            self.turn_start,
        );
        let mut changed_files: Vec<String> = current.files.clone();
        for file in &self.batch_files {
            if !changed_files.contains(file) {
                changed_files.push(file.clone());
            }
        }
        let target = run
            .args_path
            .as_ref()
            .and_then(|raw| ctx.resolve(raw).ok())
            .map(|path| display_path(&ctx.cwd, &path));
        let has_plan = self.plan_present || current.todo_plan_present;
        if self.plan_mode == crate::config::TodoPlanMode::Require {
            if let Some(block) =
                gates::todo_edit_gate(&run.call.name, target.as_deref(), &changed_files, has_plan)
            {
                run.result = block;
            }
        } else {
            // Derive: record the plan from session facts and let the edit run.
            // A derived plan keeps following the run to each new file; a
            // model-written plan is never replaced.
            let first =
                gates::plan_gate_fires(&run.call.name, target.as_deref(), &changed_files, has_plan);
            let derived = self.batch_plan_derived.unwrap_or(current.todo_plan_derived);
            let extend = has_plan
                && derived
                && matches!(run.call.name.as_str(), "edit" | "write" | "patch")
                && target
                    .as_ref()
                    .is_some_and(|target| !changed_files.contains(target));
            if first || extend {
                self.deferred.push(gates::derived_plan(
                    &changed_files,
                    target.as_deref(),
                    self.plan_verify,
                ));
                self.plan_present = true;
                self.batch_plan_derived = Some(true);
                if first {
                    run.pre_notes.push(gates::DERIVED_PLAN_NOTICE.to_string());
                }
            }
        }
    }

    /// A bundled skill script needs an approval channel; without one it is
    /// never run and the exact command is shown.
    fn gate_bundled_script(
        &mut self,
        ctx: &crate::tools::ToolContext,
        args: &Value,
        run: &mut CallRun,
    ) {
        if run.result.is_error || !matches!(run.call.name.as_str(), "bash" | "bg") {
            return;
        }
        let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(script) = crate::skills::bundled_script_in_command(
            &self.core.paths,
            self.core.config.trust,
            &ctx.cwd,
            command,
        ) else {
            return;
        };
        if self.core.approver.is_none() {
            run.result = ToolResult::err(
                "SKILL_SCRIPT_APPROVAL",
                crate::skills::approval_required(&script),
            );
        }
    }

    fn gate_security_scope(&mut self, args: &Value, run: &mut CallRun) {
        if run.result.is_error || !matches!(run.call.name.as_str(), "bash" | "bg") {
            return;
        }
        let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
            return;
        };
        let gate = self
            .core
            .security
            .lock()
            .expect("security state")
            .gate(command);
        if let Err(message) = gate {
            run.result = ToolResult::err("SEC_SCOPE", message);
        }
    }

    /// The frontend (ACP) may add its own approval gate. It runs after every
    /// harness gate and can only deny: an allow never restores a failed read,
    /// scope, or path check.
    async fn gate_frontend(&mut self, args: &Value, run: &mut CallRun) {
        if run.result.is_error {
            return;
        }
        let Some(approver) = &self.core.approver else {
            return;
        };
        if let crate::tools::ToolApproval::Deny(message) = approver
            .approve(
                &run.call,
                args,
                run.tool.as_ref().is_some_and(|tool| tool.read_only()),
            )
            .await
        {
            super::authorize::log_decision(
                self.core,
                &run.call,
                run.tool.as_deref().unwrap(),
                args,
                false,
                "frontend",
            );
            run.result = ToolResult::err("permission_denied", message);
        }
    }

    /// Hold a captured mutation for the review instead of executing it. Only
    /// one mutation per file can be pending at a time.
    fn prepare_capture(&mut self, ctx: &crate::tools::ToolContext, run: &mut CallRun) -> bool {
        if run.result.is_error {
            return false;
        }
        if let Some(capture) = &self.capture
            && is_file_mutation(&run.call.name)
            && let Some(path) = run.args_path.as_ref().and_then(|raw| ctx.resolve(raw).ok())
        {
            let duplicate = capture
                .lock()
                .map(|writes| writes.iter().any(|write| write.path == path))
                .unwrap_or(true);
            if duplicate {
                run.result = ToolResult::err(
                    "REVIEW_DUPLICATE",
                    format!(
                        "this batch already has a pending change to {}. Only one \
                         mutation per file can be reviewed at a time; this call did \
                         not run. Retry it in the next message after the review.",
                        display_path(&ctx.cwd, &path)
                    ),
                );
                return false;
            }
            run.capture_start = capture.lock().ok().map(|writes| writes.len());
        }
        !run.result.is_error
    }

    /// The loop guard, then the tool call itself under the timeout and the
    /// cancel token.
    async fn execute(&mut self, ctx: &crate::tools::ToolContext, args: &Value, run: &mut CallRun) {
        let core = self.core;
        let call_name = run.call.name.clone();
        let signature = format!(
            "{}:{}",
            call_name,
            super::repair::canonical_json(&guard_args(&call_name, args))
        );
        let read_only = reads_only(core, &call_name, &run.raw);
        match self.loop_guard.check_and_record(signature, read_only) {
            LoopDecision::Tripped { reason } => {
                run.result = ToolResult::err("loop_guard", reason.clone());
                self.guard_trip = Some(("loop_guard".into(), reason));
            }
            LoopDecision::Ok => {
                run.executed = true;
                let tool = run.tool.clone().unwrap();
                let capture = self.capture.clone();
                let capture_start = run.capture_start;
                let call_id = run.call.id.clone();
                let tx = self.tx.clone();
                let args = args.clone();
                let fut = async move {
                    match (&capture, capture_start) {
                        (Some(capture), Some(_)) => {
                            crate::tools::hunk::with_capture(
                                capture.clone(),
                                tool.call(ctx, args.clone()),
                            )
                            .await
                        }
                        _ => tool.call(ctx, args).await,
                    }
                };
                // The frontend gets a live tail of what the call prints.
                let fut = crate::tools::live::with_sink(
                    crate::tools::live::LiveSink { call_id, tx },
                    fut,
                );
                let timed = tokio::time::timeout(core.tool_timeout, fut);
                tokio::pin!(timed);
                let timeout_result = || {
                    ToolResult::err(
                        "timeout",
                        format!(
                            "{} exceeded {} s; narrow the call or use bg for long work",
                            call_name,
                            core.tool_timeout.as_secs()
                        ),
                    )
                };
                let cancel = self.cancel;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        // `bash` stops its process group itself and returns
                        // what it printed; give it that long.
                        let grace = if CANCEL_AWARE_TOOLS.contains(&call_name.as_str()) {
                            CANCEL_GRACE
                        } else {
                            Duration::ZERO
                        };
                        run.result = if grace.is_zero() {
                            // Do not poll the tool once more: timeout(0) would
                            // still poll it and could record a side effect
                            // after the cancel.
                            ToolResult::err("cancelled", "cancelled during execution")
                        } else {
                            match tokio::time::timeout(grace, &mut timed).await {
                                Ok(Ok(result)) => result,
                                _ => ToolResult::err("cancelled", "cancelled during execution"),
                            }
                        };
                    }
                    outcome = &mut timed => {
                        run.result = match outcome {
                            Ok(result) => result,
                            Err(_) => timeout_result(),
                        };
                    }
                }
            }
        }
    }

    /// Shape one call's result for the model: buffer a captured mutation for
    /// review, or run the post-processing pipeline and append the result.
    async fn post_process(
        &mut self,
        ctx: &crate::tools::ToolContext,
        active: &[&str],
        position: usize,
        run: &mut CallRun,
    ) {
        // A captured write did not touch the disk. Hold its result until the
        // review applies the accepted hunks, then report the real outcome.
        if let (Some(capture), Some(start)) = (&self.capture, run.capture_start) {
            let writes = capture
                .lock()
                .map(|writes| writes[start..].to_vec())
                .unwrap_or_default();
            if !writes.is_empty() {
                // The proposal counts as this batch's change for the plan
                // gate, as an unreviewed write would: review commits it or
                // reports the rejection.
                if let Some(path) = &run.args_path {
                    let display = ctx
                        .resolve(path)
                        .map(|resolved| display_path(&ctx.cwd, &resolved))
                        .unwrap_or_else(|_| path.clone());
                    if !self.batch_files.contains(&display) {
                        self.batch_files.push(display);
                    }
                }
                self.buffered.push(BufferedCall {
                    call: run.call.clone(),
                    args: run
                        .evidence_args
                        .clone()
                        .unwrap_or_else(|| run.call.arguments.clone()),
                    result: std::mem::take(&mut run.result),
                    writes,
                    started: run.started,
                    summary_args: run.summary_args.clone(),
                    notes: std::mem::take(&mut run.pre_notes),
                });
                if !self.review_done && self.last_reviewed == Some(position) {
                    self.review_done = true;
                    let reviewer = self
                        .reviewer
                        .clone()
                        .expect("review_active implies a reviewer");
                    self.review_buffered(ctx, &reviewer).await;
                }
                return;
            }
        }

        let duration_ms = run.started.elapsed().as_millis() as u64;
        // Scan the raw tool output, not text a hook later adds: hooks are
        // configured code and must not trip their own detector.
        let scan_output = run.result.content.clone();

        // Lifecycle hook: post_tool sees the raw result. Its context is added
        // to the result; a block turns the result into an error.
        if run.executed {
            let hook_args = run
                .evidence_args
                .as_ref()
                .unwrap_or(&run.call.arguments)
                .clone();
            self.post_tool_hook(&run.call, &hook_args, &mut run.result, duration_ms)
                .await;
        }

        // Instruction provenance: tag the result's source and warn on an
        // instruction-shaped phrase in untrusted output. The detector only
        // adds visible text and a pending approval gate; it never rewrites the
        // content and never changes the tool set, scope, or endpoint.
        let origin_tag = crate::provenance::origin_for(self.core, &run.call.name).tag();
        let mut provenance_warning = None;
        if run.executed
            && !run.result.is_error
            && crate::provenance::scans(&run.call.name)
            && let Some(detection) = crate::provenance::detect(&scan_output)
        {
            provenance_warning =
                Some(self.note_provenance(&origin_tag, &detection, &mut run.result));
        }
        {
            let pending = self
                .core
                .provenance
                .lock()
                .map(|state| state.pending().is_some())
                .unwrap_or(false);
            let _ = self.tx.send(AgentEvent::Provenance {
                call_id: run.call.id.clone(),
                origin: origin_tag.clone(),
                warning: provenance_warning,
                approval_required: pending,
            });
        }

        self.note_todo_advance(run);
        self.note_bash_native(active, run);

        let evidence_output = run.result.content.clone();
        if let Some(note) = run.routed_note.take() {
            run.result.content = format!("{note}\n{}", run.result.content);
        }
        for note in std::mem::take(&mut run.pre_notes) {
            run.result.content = format!("{note}\n\n{}", run.result.content);
        }
        run.result.content = format!(
            "[tool] {} - {}\n{}",
            run.call.name, run.summary_args, run.result.content
        );

        let cap_override = run.tool.as_deref().and_then(|tool| tool.result_cap());
        let capped = self.cap_result(ctx, run, cap_override, &scan_output);
        let tool_result =
            self.append_result(run, &evidence_output, duration_ms, &capped, &origin_tag);
        let (verified_ok, changed) = self.apply_details(ctx, run, &tool_result);
        self.record_progress(ctx, run, &tool_result, changed, verified_ok);
        let _ = self.tx.send(AgentEvent::ToolFinished {
            call_id: run.call.id.clone(),
            name: run.call.name.clone(),
            is_error: tool_result.is_error,
            duration_ms,
            preview: preview_block(tool_body(&tool_result.content)),
            artifact: capped.artifact,
        });
    }

    async fn post_tool_hook(
        &mut self,
        call: &ToolCall,
        args: &Value,
        result: &mut ToolResult,
        duration_ms: u64,
    ) {
        let post = crate::hooks::post_tool(
            &hook_env(self.core),
            &call.name,
            args,
            &result.content,
            result.is_error,
            duration_ms,
        )
        .await;
        for warning in &post.warnings {
            let _ = self
                .tx
                .send(AgentEvent::Notice(format!("[hook] {warning}")));
            result.content = format!("[hook warning] {warning}\n\n{}", result.content);
        }
        for context in post.contexts {
            result.content.push_str(&format!(
                "\n\n[hook context from {}]\n{}",
                context.hook, context.text
            ));
        }
        if let Some(block) = post.blocked {
            let message = format!(
                "hook {:?} blocked the {} result: {}. The change was not undone.",
                block.hook, call.name, block.reason
            );
            let _ = self.tx.send(AgentEvent::Notice(message.clone()));
            *result = ToolResult::err("hook_block", message);
        }
    }

    /// Record an untrusted-content warning and return the line added to the
    /// result.
    fn note_provenance(
        &self,
        tag: &str,
        detection: &crate::provenance::Detection,
        result: &mut ToolResult,
    ) -> String {
        let line = crate::provenance::warning_line(tag, detection);
        result.content = format!("{line}\n\n{}", result.content);
        if let Ok(mut state) = self.core.provenance.lock() {
            state.note(tag, detection);
        }
        if let Ok(mut session) = self.core.session.lock() {
            let data = CustomData::new("provenance-warning")
                .with("origin", tag)
                .with("patterns", json!(detection.patterns))
                .with("excerpt", detection.excerpt.clone())
                .with("approval", "required");
            if let Err(error) = session.append(EntryKind::Custom(data)) {
                tracing::warn!(%error, "cannot record the provenance warning");
            }
        }
        line
    }

    /// Advance notice for the todo gate: when this mutation leaves the run one
    /// step from it, say so on this result, so the next edit is not generated
    /// in full only to be rejected and generated again.
    fn note_todo_advance(&mut self, run: &mut CallRun) {
        if !run.executed
            || run.result.is_error
            || !self.gate_tools.todo
            || self.plan_mode != crate::config::TodoPlanMode::Require
            || self.progress.todo_notice_sent
            || !matches!(run.call.name.as_str(), "edit" | "write" | "patch")
        {
            return;
        }
        let Some(path) = run.args_path.clone() else {
            return;
        };
        let current = gates::analyze_turn_since(
            &self.core.session.lock().expect("session lock"),
            false,
            self.turn_start,
        );
        let mut files = self.inferred_files.clone();
        files.insert(path);
        if let Some(notice) = gates::todo_gate_notice(
            unique_file_count(&current.files, &files),
            self.plan_present || current.todo_plan_present,
        ) {
            self.progress.todo_notice_sent = true;
            run.result.content.push_str(&format!("\n\n{notice}"));
        }
    }

    /// A command that only did what a native tool does gets a short note
    /// naming it, twice a turn at most.
    fn note_bash_native(&mut self, active: &[&str], run: &mut CallRun) {
        if run.executed
            && run.call.name == "bash"
            && self.progress.bash_native_notes < BASH_NATIVE_NOTES
            && let Some(note) = bash_native_note(run.result.details.as_ref(), active)
        {
            self.progress.bash_native_notes += 1;
            run.result.content.push_str(&format!("\n\n{note}"));
        }
    }

    /// Cap the result for the model, archive an over-budget batch entry, and
    /// keep the read tracker and progress counters honest.
    fn cap_result(
        &mut self,
        ctx: &crate::tools::ToolContext,
        run: &CallRun,
        cap_override: Option<usize>,
        scan_output: &str,
    ) -> context::CappedContent {
        let content_chars = run.result.content.chars().count();
        // Text the harness added around the tool's own output (the header,
        // notes, hook warnings and context) gets room of its own: a tool that
        // sized its output to the cap must not be cut, losing its trailer and
        // the hook's context, because a hook appended a paragraph.
        let added = content_chars.saturating_sub(scan_output.chars().count());
        let result_caps = context::ResultCaps {
            result: ctx.caps.result + added.min(ctx.caps.result),
            ..ctx.caps
        };
        let mut capped = match cap_override {
            Some(limit) if content_chars <= limit => context::CappedContent {
                content: run.result.content.clone(),
                artifact: None,
                original_chars: content_chars,
                truncated: false,
            },
            _ => {
                let preview = if run.tool.as_deref().is_some_and(|tool| tool.preview_tail()) {
                    context::Preview::HeadTail
                } else {
                    context::Preview::Head
                };
                context::cap_result_limited(
                    &ctx.artifacts,
                    &run.result.content,
                    preview,
                    result_caps,
                )
            }
        };
        if cap_override.is_none()
            && self.batch_chars + capped.content.chars().count() > ctx.caps.batch
        {
            match ctx.artifacts.write(&run.result.content) {
                Ok(artifact) => {
                    capped.content = format!(
                        "(batch cap; full result archived as {} · {} bytes · recall {} 1-120)",
                        artifact.id, artifact.bytes, artifact.id
                    );
                    capped.artifact = Some(artifact.id);
                }
                Err(_) => {
                    capped.content = capped.content.chars().take(200).collect::<String>();
                }
            }
            capped.truncated = true;
        }
        // A read whose result was capped did not show the model the whole
        // file. Record that so `write` requires an explicit overwrite.
        if run.call.name == "read" && capped.truncated {
            let mut targets: Vec<String> = run.args_path.iter().cloned().collect();
            if let Some(list) = run
                .evidence_args
                .as_ref()
                .unwrap_or(&run.call.arguments)
                .get("paths")
                .and_then(Value::as_array)
            {
                targets.extend(
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(|entry| crate::tools::read::entry_path(entry).to_string()),
                );
            }
            for path in targets {
                if let Ok(resolved) = ctx.resolve(&path) {
                    crate::tools::write::lock_reads(ctx).mark_result_truncated(&resolved);
                }
            }
        }
        // A plain `cat`/`head`/`sed -n` through bash showed the model those
        // lines, like a `read`, when the whole output reached it.
        if run.call.name == "bash" && !capped.truncated {
            credit_bash_reads(ctx, run.result.details.as_ref());
        }
        self.batch_chars += capped.content.chars().count();
        capped
    }

    /// Append the capped result to the session and record its evidence entry.
    fn append_result(
        &mut self,
        run: &CallRun,
        evidence_output: &str,
        duration_ms: u64,
        capped: &context::CappedContent,
        origin_tag: &str,
    ) -> ToolResult {
        if run.result.is_error {
            note_gate_error(self.core, &run.result.content);
        }
        let tool_result = ToolResult {
            content: capped.content.clone(),
            is_error: run.result.is_error,
            details: run.result.details.clone(),
        };
        let entry_id = append_tool_result(
            &self.core.session,
            &run.call,
            &tool_result,
            capped.artifact.clone(),
            Some(origin_tag.to_string()),
        );
        if let (Some(tool), Some(args), Some(entry_id)) = (
            run.tool.as_deref(),
            run.evidence_args.as_ref(),
            entry_id.as_deref(),
        ) && tool.evidence_enabled()
            && let Err(error) = record_evidence(
                self.core,
                tool,
                &run.call,
                args,
                evidence_output,
                run.result.is_error,
                run.result.details.as_ref(),
                entry_id,
                duration_ms,
            )
        {
            tracing::warn!(%error, tool = run.call.name, "evidence entry was not recorded");
        }
        tool_result
    }

    /// Fold the entries and flags a tool put in `details` into the batch:
    /// session entries, end-turn, thread split, and change accounting.
    fn apply_details(
        &mut self,
        ctx: &crate::tools::ToolContext,
        run: &CallRun,
        tool_result: &ToolResult,
    ) -> (bool, bool) {
        let mut verified_ok = false;
        let mut changed = false;
        if let Some(details) = &tool_result.details {
            if let Some(entries) = details.get("session").and_then(|v| v.as_array()) {
                for entry in entries {
                    let kind = entry.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    if kind.is_empty() {
                        continue;
                    }
                    let mut payload = entry.as_object().cloned().unwrap_or_default();
                    payload.remove("kind");
                    let custom = CustomData {
                        kind: kind.to_string(),
                        payload,
                    };
                    if custom.kind == "verify-result"
                        && crate::session::Session::counts_as_project_verify(&custom.payload)
                        && custom.payload.get("passed").and_then(|v| v.as_bool()) == Some(true)
                    {
                        verified_ok = true;
                    }
                    if custom.kind == "todo-state"
                        && custom
                            .payload
                            .get("tasks")
                            .and_then(|v| v.as_array())
                            .is_some_and(|tasks| !tasks.is_empty())
                    {
                        self.plan_present = true;
                        self.batch_plan_derived = Some(
                            custom.payload.get("source").and_then(|v| v.as_str())
                                == Some(gates::DERIVED_PLAN_SOURCE),
                        );
                    }
                    if custom.kind == "fs-change" {
                        changed = true;
                        let from_bash =
                            custom.payload.get("bash").and_then(|value| value.as_bool())
                                == Some(true);
                        if let Some(path) = custom.payload.get("path").and_then(|v| v.as_str()) {
                            self.inferred_mutations += 1;
                            if !from_bash {
                                self.inferred_files.insert(path.to_string());
                                if !self.batch_files.iter().any(|file| file == path) {
                                    self.batch_files.push(path.to_string());
                                }
                            }
                        }
                    }
                    self.deferred.push(custom);
                }
            }
            if details.get("end_turn").and_then(|v| v.as_bool()) == Some(true) {
                self.end_turn = true;
            }
            if details.get("thread_split").and_then(|v| v.as_bool()) == Some(true) {
                self.thread_split = Some(ThreadSplit {
                    kickoff: details
                        .get("kickoff")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                });
                self.end_turn = true;
            }
        }
        if !tool_result.is_error
            && matches!(run.call.name.as_str(), "write" | "edit" | "patch" | "undo")
            && let Some(path) = &run.args_path
        {
            // A write to a path outside the session directory (including a
            // temporary root) is scratch: it neither counts as progress nor
            // clears the loop guard's counts.
            changed = ctx
                .resolve(path)
                .map(|resolved| inside_workspace(&ctx.cwd, &resolved))
                .unwrap_or(false);
            self.inferred_mutations += 1;
            self.inferred_files.insert(path.clone());
            let display = if run.repaired.is_some() {
                display_path(&ctx.cwd, &ctx.cwd.join(path))
            } else {
                path.clone()
            };
            let ordered = ctx
                .resolve(path)
                .map(|resolved| display_path(&ctx.cwd, &resolved))
                .unwrap_or_else(|_| display.clone());
            if !self.batch_files.contains(&ordered) {
                self.batch_files.push(ordered);
            }
            self.deferred.push(crate::tools::undo::fs_change_entry(
                display,
                tool_result.details.as_ref(),
            ));
        }
        (verified_ok, changed)
    }

    /// Record the outcome in the progress ledger and the loop guard.
    fn record_progress(
        &mut self,
        ctx: &crate::tools::ToolContext,
        run: &CallRun,
        tool_result: &ToolResult,
        changed: bool,
        verified_ok: bool,
    ) {
        let family = tool_family(&run.call.name, &run.raw);
        // The uncapped result: a capped preview names a fresh `out-N` artifact
        // each time, which would make a repeated read look new.
        let event = self.progress.record_tool_result(
            &ctx.cwd,
            ToolOutcome {
                family: &family,
                arguments: &run.raw,
                result: &run.result.content,
                is_error: tool_result.is_error,
                changed_file: changed,
                verified_ok,
            },
        );
        if let Some((_, reason)) = &self.guard_trip
            && !self.loop_recorded
        {
            // The loop guard is certain: it spends the idle budget at once, and
            // the ledger's one stop rule pivots or ends the turn.
            self.loop_recorded = true;
            self.progress.record_loop(format!(
                "{reason} The next step should use a different approach."
            ));
        }
        if matches!(event, ProgressEvent::Changed | ProgressEvent::Verified) {
            // A file change, a passing verification, or a workspace that moved
            // under an idle streak is real progress; the loop guard must not
            // count calls from before it.
            self.loop_guard.record_progress();
        }
    }
}

/// The committed outcome of one hunk review, shared by every call it covered.
struct ReviewedSet {
    total_hunks: usize,
    committed: Result<Vec<crate::tools::hunk::ProposalOutcome>, String>,
    files: Vec<String>,
    /// Per buffered call: the outcomes of that call's own writes.
    per_call: Vec<Vec<crate::tools::hunk::ProposalOutcome>>,
    applied: usize,
    rejected: usize,
    rejected_ranges: Vec<String>,
}

/// What one buffered call reports once its hunks were applied or rejected.
struct ReviewedCall {
    result: ToolResult,
    changed: bool,
    final_hashes: Vec<String>,
}

impl ReviewedSet {
    /// Turn the review decision into this call's result. A rejection is an
    /// error the model must not retry unchanged; a partial apply names the
    /// rejected ranges.
    fn apply_to(
        &mut self,
        ctx: &crate::tools::ToolContext,
        call: &BufferedCall,
        index: usize,
    ) -> ReviewedCall {
        let mut result = call.result.clone();
        let mut changed = false;
        let mut final_hashes: Vec<String> = Vec::new();
        match &self.committed {
            Err(error) => {
                result = ToolResult::err(
                    "REVIEW_FAILED",
                    format!(
                        "{error}\nThe change was not applied; nothing in this review was written."
                    ),
                );
            }
            Ok(_) => {
                let call_writes: Vec<&crate::tools::hunk::PendingWrite> =
                    call.writes.iter().collect();
                if self.per_call[index].len() != call_writes.len() {
                    result = ToolResult::err(
                        "REVIEW_FAILED",
                        "the review returned fewer outcomes than proposed writes; nothing was written",
                    );
                } else {
                    let mut texts = Vec::new();
                    let mut call_rejected_ranges = Vec::new();
                    let mut call_applied = 0usize;
                    for (write, outcome) in call_writes.iter().zip(&self.per_call[index]) {
                        let display = write
                            .path
                            .strip_prefix(&ctx.cwd)
                            .unwrap_or(&write.path)
                            .to_string_lossy()
                            .to_string();
                        call_applied += outcome.accepted;
                        if !outcome.rejected.is_empty() {
                            for (start, end) in &outcome.rejected {
                                self.rejected += 1;
                                let label = if end < start {
                                    format!("{display} after line {}", start.saturating_sub(1))
                                } else if start == end {
                                    format!("{display} line {start}")
                                } else {
                                    format!("{display} lines {start}-{end}")
                                };
                                call_rejected_ranges.push(label.clone());
                                self.rejected_ranges.push(label);
                            }
                        }
                        if outcome.changed {
                            // A write outside the workspace is scratch, not
                            // progress the guards should credit.
                            changed |= inside_workspace(&ctx.cwd, &write.path);
                            self.applied += outcome.accepted;
                        }
                        if let Some(final_content) = &outcome.final_content {
                            // Hash the bytes that land on disk, encoding
                            // included, so undo and rewind compare the file.
                            let bytes =
                                crate::tools::encoding::encode(final_content, write.encoding)
                                    .unwrap_or_else(|| final_content.as_bytes().to_vec());
                            final_hashes.push(crate::tools::undo::content_hash(&bytes));
                        }
                    }
                    if changed {
                        if call_rejected_ranges.is_empty() {
                            texts.push(result.content.clone());
                        } else {
                            let write = call_writes[0];
                            let before = write.before.as_deref().unwrap_or("");
                            let after = self.per_call[index][0]
                                .final_content
                                .as_deref()
                                .unwrap_or(&write.after);
                            let (diff, added, removed) =
                                crate::tools::edit::diff_report(before, after, 200);
                            texts.push(format!(
                                "[review] applied {call_applied} hunk(s); rejected {}. The file \
                                 differs from your proposal in the rejected ranges; read it before \
                                 retrying.\n{diff}",
                                call_rejected_ranges.join(", ")
                            ));
                            let mut details = result.details.clone().unwrap_or_else(|| json!({}));
                            if let Some(object) = details.as_object_mut() {
                                object.insert(
                                    "path".into(),
                                    json!(display_path(&ctx.cwd, &write.path)),
                                );
                                object.insert("added".into(), json!(added));
                                object.insert("removed".into(), json!(removed));
                                object.insert("review".into(), json!("partial"));
                                object.insert("accepted".into(), json!(call_applied));
                                object.insert("rejected".into(), json!(call_rejected_ranges));
                            }
                            result.details = Some(details);
                        }
                    } else if !call_rejected_ranges.is_empty() {
                        result = ToolResult::err(
                            "HUNK_REJECTED",
                            format!(
                                "the user rejected the proposed change to {}. The file is \
                                 unchanged. Do not retry the same change; ask what to change or \
                                 explain the trade-off.",
                                call_rejected_ranges.join(", ")
                            ),
                        );
                        result.details = Some(json!({
                            "review": "rejected",
                            "rejected": call_rejected_ranges,
                        }));
                    } else {
                        texts.push(result.content.clone());
                    }
                    if !texts.is_empty() {
                        result.content = texts.join("\n");
                    }
                }
            }
        }
        ReviewedCall {
            result,
            changed,
            final_hashes,
        }
    }
}

impl Batch<'_> {
    /// Apply a batch of captured mutations after the frontend's hunk review.
    /// Asks which hunks to keep, writes the accepted ones atomically, then
    /// appends the final tool results and events, records the decisions in the
    /// session, and reports rejected ranges in the tool result the model sees.
    async fn review_buffered(
        &mut self,
        ctx: &crate::tools::ToolContext,
        reviewer: &std::sync::Arc<dyn crate::tools::hunk::HunkReviewer>,
    ) {
        if self.buffered.is_empty() {
            return;
        }
        let calls = std::mem::take(&mut self.buffered);
        let mut reviewed = self.commit_review(ctx, reviewer, &calls).await;
        for (index, call) in calls.iter().enumerate() {
            self.deliver_reviewed_call(ctx, call, index, &mut reviewed)
                .await;
        }

        let mut entry = CustomData::new("hunk-review")
            .with("mode", self.review_mode.label())
            .with("hunks", reviewed.total_hunks)
            .with("applied", reviewed.applied)
            .with("rejected", reviewed.rejected)
            .with("files", reviewed.files.clone());
        if let Some(trigger) = self.review_trigger.as_deref() {
            entry = entry.with("trigger", trigger);
        }
        if !reviewed.rejected_ranges.is_empty() {
            entry = entry.with("rejected_ranges", reviewed.rejected_ranges.clone());
        }
        if let Err(error) = &reviewed.committed {
            entry = entry.with("error", error.to_string());
        }
        self.deferred.push(entry);
    }

    /// Ask the reviewer and commit the accepted hunks in one atomic write.
    async fn commit_review(
        &mut self,
        ctx: &crate::tools::ToolContext,
        reviewer: &std::sync::Arc<dyn crate::tools::hunk::HunkReviewer>,
        calls: &[BufferedCall],
    ) -> ReviewedSet {
        let mut writes = Vec::new();
        let mut owners = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            for write in &call.writes {
                writes.push(write.clone());
                owners.push(index);
            }
        }
        let set = crate::tools::hunk::HunkSet::new(writes, &ctx.cwd);
        let total_hunks = set.views().len();
        let decision = if total_hunks == 0 {
            crate::tools::hunk::HunkDecision::accept_all(0)
        } else {
            reviewer
                .review(crate::tools::hunk::HunkRequest {
                    hunks: set.views().to_vec(),
                    cancel: self.cancel.clone(),
                })
                .await
        };
        let committed = set.commit(&decision);

        let mut files = set.files();
        if files.is_empty() {
            files = calls
                .iter()
                .filter_map(|call| call.writes.first())
                .map(|write| {
                    write
                        .path
                        .strip_prefix(&ctx.cwd)
                        .unwrap_or(&write.path)
                        .to_string_lossy()
                        .to_string()
                })
                .collect();
        }

        // Per-call outcomes. Today each tool produces one write; keep the
        // mapping explicit so a future multi-file tool cannot silently
        // mismatch.
        let mut per_call: Vec<Vec<crate::tools::hunk::ProposalOutcome>> =
            vec![Vec::new(); calls.len()];
        if let Ok(outcomes) = &committed {
            for (index, outcome) in outcomes.iter().enumerate() {
                per_call[owners[index]].push(outcome.clone());
            }
        }
        ReviewedSet {
            total_hunks,
            committed,
            files,
            per_call,
            applied: 0,
            rejected: 0,
            rejected_ranges: Vec::new(),
        }
    }

    /// Report one reviewed call: its result, its cap, its session entry, and
    /// the progress and events the loop observes.
    async fn deliver_reviewed_call(
        &mut self,
        ctx: &crate::tools::ToolContext,
        call: &BufferedCall,
        index: usize,
        reviewed: &mut ReviewedSet,
    ) {
        let ReviewedCall {
            mut result,
            changed,
            final_hashes,
        } = reviewed.apply_to(ctx, call, index);

        // The call ran against the capture and its hunks have now landed (or
        // been rejected): run post_tool exactly as for an unreviewed call.
        let post = crate::hooks::post_tool(
            &hook_env(self.core),
            &call.call.name,
            &call.args,
            &result.content,
            result.is_error,
            call.started.elapsed().as_millis() as u64,
        )
        .await;
        for warning in &post.warnings {
            let _ = self
                .tx
                .send(AgentEvent::Notice(format!("[hook] {warning}")));
            result.content = format!("[hook warning] {warning}\n\n{}", result.content);
        }
        for context in post.contexts {
            result.content.push_str(&format!(
                "\n\n[hook context from {}]\n{}",
                context.hook, context.text
            ));
        }
        if let Some(block) = post.blocked {
            let message = format!(
                "hook {:?} blocked the {} result: {}. The change was not undone.",
                block.hook, call.call.name, block.reason
            );
            let _ = self.tx.send(AgentEvent::Notice(message.clone()));
            result = ToolResult::err("hook_block", message);
        }
        for note in &call.notes {
            result.content = format!("{note}\n\n{}", result.content);
        }

        let text = format!(
            "[tool] {} - {}\n{}",
            call.call.name, call.summary_args, result.content
        );
        let mut capped =
            context::cap_result_limited(&ctx.artifacts, &text, context::Preview::Head, ctx.caps);
        if self.batch_chars + capped.content.chars().count() > ctx.caps.batch {
            match ctx.artifacts.write(&text) {
                Ok(artifact) => {
                    capped.content = format!(
                        "(batch cap; full result archived as {} · {} bytes · recall {} 1-120)",
                        artifact.id, artifact.bytes, artifact.id
                    );
                    capped.artifact = Some(artifact.id);
                }
                Err(_) => {
                    capped.content = capped.content.chars().take(200).collect::<String>();
                }
            }
            capped.truncated = true;
        }
        self.batch_chars += capped.content.chars().count();
        let tool_result = ToolResult {
            content: capped.content.clone(),
            is_error: result.is_error,
            details: result.details.clone(),
        };
        let _ = append_tool_result(
            &self.core.session,
            &call.call,
            &tool_result,
            capped.artifact.clone(),
            Some(crate::provenance::tool_tag(&call.call.name)),
        );

        let write_path = call
            .writes
            .first()
            .map(|write| write.path.as_path())
            .unwrap_or(ctx.cwd.as_path());
        let display = display_path(&ctx.cwd, write_path);
        if changed {
            self.inferred_mutations += 1;
            self.inferred_files.insert(display.clone());
            let mut details = result.details.clone().unwrap_or_else(|| json!({}));
            if let Some(object) = details.as_object_mut() {
                if let Some(hash) = final_hashes.first() {
                    object.insert("after_sha256".into(), json!(hash));
                }
                object.insert("path".into(), json!(display));
            }
            self.deferred.push(crate::tools::undo::fs_change_entry(
                display.clone(),
                Some(&details),
            ));
            if let Some(write) = call.writes.first() {
                crate::tools::write::record_own_write(ctx, &write.path);
            }
        }
        let raw = arguments_raw(&call.call.arguments);
        let family = tool_family(&call.call.name, &raw);
        let event = self.progress.record_tool_result(
            &ctx.cwd,
            ToolOutcome {
                family: &family,
                arguments: &raw,
                result: &tool_result.content,
                is_error: tool_result.is_error,
                changed_file: changed,
                verified_ok: false,
            },
        );
        if matches!(event, ProgressEvent::Changed | ProgressEvent::Verified) {
            self.loop_guard.record_progress();
        }
        let _ = self.tx.send(AgentEvent::ToolFinished {
            call_id: call.call.id.clone(),
            name: call.call.name.clone(),
            is_error: tool_result.is_error,
            duration_ms: call.started.elapsed().as_millis() as u64,
            preview: preview_block(tool_body(&tool_result.content)),
            artifact: capped.artifact,
        });
    }
}

fn unique_file_count(existing: &[String], extra: &HashSet<String>) -> usize {
    let mut set: HashSet<&str> = existing.iter().map(String::as_str).collect();
    set.extend(extra.iter().map(String::as_str));
    set.len()
}

fn arguments_raw(value: &Value) -> String {
    match value {
        Value::String(raw) => raw.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
    }
}

fn summarize_args(args: &Value) -> String {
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

/// Drop the `[tool] name - summary` header line from a rendered preview.
fn tool_body(content: &str) -> &str {
    if content.starts_with("[tool] ") {
        content.split_once('\n').map(|(_, body)| body).unwrap_or("")
    } else {
        content
    }
}

/// A tool result's preview for the UI: line breaks kept (a diff or test
/// output is unreadable flattened), at most 40 lines and 2000 characters.
/// Give the model one tool-less request to say what it did and what is left,
/// before a stalled or exhausted turn ends. The turn keeps its status; the
/// summary is what the person sees instead of a mid-thought sentence.
/// Output cap for the tool-less summary when thinking can be turned off.
const SUMMARY_TOKENS: u32 = 1536;
/// Output cap when it cannot: room for the reasoning plus the summary.
const SUMMARY_TOKENS_THINKING: u32 = 6144;

async fn finish_with_summary(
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
    let assembled = assemble_context(core, budget, findings.as_ref(), tool_specs_cost);
    // Keep the profile's extra_body even when it has no thinking control: a
    // template flag or sampler there may be required by the engine.
    let thinking_off = core.model_profile.request_extra_body_thinking_off();
    // Without a way to turn thinking off, a thinking model reasons before it
    // answers; 1536 tokens can go entirely to reasoning and leave no summary.
    let summary_tokens = if thinking_off.is_some() {
        SUMMARY_TOKENS
    } else {
        SUMMARY_TOKENS_THINKING
    };
    let extra_body = thinking_off
        .or_else(|| core.model_profile.request_extra_body(false).ok().flatten())
        .or_else(|| {
            core.model_profile
                .extra_body
                .as_ref()
                .and_then(|value| serde_json::to_value(value).ok())
        });
    let request = ChatRequest {
        model: core.provider.model().to_string(),
        messages: assembled.messages,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        samplers: crate::provider::SamplerSettings::resolve(
            &core.config.model,
            &core.model_profile,
        ),
        engine: core.engine,
        response_schema: None,
        max_tokens: budget.max_output_tokens.min(summary_tokens),
        stop: core.model_profile.stop.clone(),
        extra_body,
        include_usage: true,
        reasoning_field: core.model_profile.reasoning_field.clone(),
    };
    // A clone: the summary's usage must not recalibrate the turn budget.
    let mut summary_budget = budget.clone();
    let mut ledger = CallLedger::from_session(&core.session.lock().expect("session lock"));
    let mut partial = None;
    let _ = tx.send(AgentEvent::State(AgentState::StreamModel));
    match stream_assistant(
        core,
        request,
        tx,
        cancel,
        &mut summary_budget,
        assembled.estimated_tokens,
        assembled.char_count,
        ToolSpecCost::default(),
        &mut partial,
        &mut ledger,
    )
    .await
    {
        Ok(mut assistant) => {
            // The summary request carries no tools; a provider that answers
            // with a call anyway must not leave an unpaired tool call in the
            // branch.
            assistant.tool_calls = None;
            let empty = assistant
                .content
                .as_deref()
                .is_none_or(|text| text.trim().is_empty());
            if let Err(error) = append_assistant(&core.session, assistant) {
                tracing::warn!(%error, "cannot append the final summary");
            }
            if empty {
                let _ = tx.send(AgentEvent::Notice(
                    "the final summary came back empty (the reply was reasoning only); check the workspace state directly".into(),
                ));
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

/// Count a harness gate refusal for the turn's `--json` summary. Only codes
/// that mean "the harness spent a call stopping the model" count; a real tool
/// failure does not.
fn note_gate_error(core: &Core, content: &str) {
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

fn count_gate_error(core: &Core, code: &str) {
    if let Ok(mut counts) = core.gate_errors.lock() {
        *counts.entry(code.to_string()).or_default() += 1;
    }
}

fn preview_block(text: &str) -> String {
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

fn preview(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    flat.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
}

/// Whether a call only inspects: the tool's own read-only declaration, or the
/// loop guard's per-action table for a tool whose actions mix reads and writes
/// (`bg logs` against `bg start`, `git status` against `git commit`).
fn reads_only(core: &Core, name: &str, arguments: &str) -> bool {
    core.tools
        .iter()
        .find(|tool| tool.name() == name)
        .is_some_and(|tool| tool.read_only())
        || call_read_only(name, arguments)
}

/// Whether a write target belongs to the workspace. Absolute paths outside the
/// session directory — a temporary root, a scratch file in another tree — are
/// not progress: changing them does not advance the task, so they neither renew
/// the stall guard's counts nor clear the loop guard's.
fn inside_workspace(cwd: &std::path::Path, target: &std::path::Path) -> bool {
    let root = cwd
        .canonicalize()
        .unwrap_or_else(|_| crate::tools::normalize(cwd));
    let path = target
        .canonicalize()
        .unwrap_or_else(|_| crate::tools::normalize(target));
    path.starts_with(&root)
}

fn append_user(session: &crate::tools::SessionHandle, text: &str) -> anyhow::Result<()> {
    session.lock().expect("session lock").append_tagged(
        EntryKind::User(UserData {
            attachments: Vec::new(),
            content: text.to_string(),
        }),
        Some(crate::provenance::CONTINUATION.to_string()),
    )?;
    Ok(())
}

fn append_user_with(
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

fn append_assistant(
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
fn request_pivot(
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

fn report_renewal(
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

fn append_custom(session: &crate::tools::SessionHandle, kind: &str, payload: Value) {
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

/// Fingerprint the request prefix and record it on the session branch when it
/// changes. The base system prompt and the serialized tools array are the
/// bytes every request starts with; the volatile session facts sit at the tail
/// of the system block, and compaction reports its own cache boundary.
fn record_prompt_prefix(core: &Core) -> context::PromptPrefix {
    let prefix = context::prompt_prefix(&core.system_prompt, &core.tool_specs_json);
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
        let stable = super::prompt::stable_prefix_chars(&core.system_prompt);
        let stable_chars = core.system_prompt[..stable].chars().count();
        append_custom(
            &core.session,
            "prompt-prefix",
            json!({
                "hash": prefix.hash,
                "chars": prefix.chars,
                "stable_chars": stable_chars,
                "tools_chars": core.tool_specs_json.chars().count(),
            }),
        );
        tracing::info!(hash = %prefix.hash, "prompt prefix");
    }
    prefix
}

/// The leading system message, which is the prefix the conversation follows.
fn leading_system(assembled: &crate::context::AssembledContext) -> &str {
    match assembled.messages.first() {
        Some(ChatMessage::System { content }) => content,
        _ => "",
    }
}

/// A cold prefix-cache streak worth reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheCold {
    percent: u32,
    invalidator: &'static str,
}

/// Tracks prefix-cache hits across consecutive model calls in a turn. Engines
/// that do not report `cached_tokens` are ignored rather than guessed at.
#[derive(Debug, Default)]
struct CacheWatch {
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
    fn observe(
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
            self.cold_invalidator = Some("the compaction rewrote the system block");
        } else if prefix_changed
            && self.cold_invalidator != Some("the compaction rewrote the system block")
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
async fn exact_prompt_tokens(
    core: &Core,
    assembled: &crate::context::AssembledContext,
) -> Option<u32> {
    let text = tokenize_text(&assembled.messages, &core.tool_specs_json);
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
        crate::provider::probe::token_count(core.provider.as_ref(), &text),
    )
    .await
    .ok()
    .flatten()
    .map(|tokens| (tokens + images).min(u32::MAX as usize) as u32)
}

/// Stop a turn whose rendered prompt cannot fit even after compaction.
fn end_context_truncated(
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
fn tokenize_text(messages: &[ChatMessage], tools_json: &str) -> String {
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
                tool_calls,
            } => {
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
/// schema cost, and the state block when the context starts at a compaction
/// summary. One assembly per call; the state block is sized from it.
fn assemble_context(
    core: &Core,
    budget: &TokenBudget,
    findings: Option<&FindingSummary>,
    tool_specs_cost: ToolSpecCost,
) -> crate::context::AssembledContext {
    let session = core.session.lock().expect("session lock");
    let mut assembled = context::assemble(&core.system_prompt, &session, None, budget);
    account_tools(tool_specs_cost, &mut assembled);
    if session
        .context_path()
        .first()
        .is_some_and(|entry| entry.is_compaction())
    {
        let state = context::state_block(
            &session,
            findings,
            budget.percent(assembled.estimated_tokens),
        );
        context::attach_state(&mut assembled, &state, budget);
    }
    assembled
}

fn account_tools(cost: ToolSpecCost, assembled: &mut crate::context::AssembledContext) {
    assembled.char_count += cost.chars;
    assembled.estimated_tokens = assembled.estimated_tokens.saturating_add(cost.tokens);
}

fn append_error(
    session: &crate::tools::SessionHandle,
    code: &str,
    message: &str,
    recoverable: bool,
) {
    if let Ok(mut session) = session.lock() {
        let _ = session.append_error(code, message, recoverable);
    }
}

fn append_tool_result(
    session: &crate::tools::SessionHandle,
    call: &ToolCall,
    result: &ToolResult,
    artifact: Option<String>,
    provenance: Option<String>,
) -> Option<String> {
    if let Ok(mut session) = session.lock() {
        match session.append_tagged(
            EntryKind::ToolResult(ToolResultData {
                call_id: call.id.clone(),
                content: result.content.clone(),
                is_error: result.is_error,
                details: result.details.clone(),
                artifact,
            }),
            provenance,
        ) {
            Ok(entry) => return Some(entry.id),
            Err(error) => tracing::warn!(%error, "tool result entry was not written"),
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn record_evidence(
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

fn evidence_targets(command: &str, args: &Value) -> String {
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

fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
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
struct Compacted {
    summary: String,
    tokens_before: u64,
    /// The recent exchange was kept verbatim after the summary.
    kept_tail: bool,
}

/// Write a deterministic compaction entry. With `keep_tail`, the most recent
/// exchange that fits [`tail_budget`] stays verbatim after the summary, so a
/// mid-run compaction does not erase what the model just read.
fn compact_session(
    session: &crate::tools::SessionHandle,
    findings: Option<&FindingSummary>,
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
    }))?;
    // No fsync here: compaction runs inside a turn and the turn end fsyncs
    // once, so a turn that compacts costs one fsync, not one per compaction.
    Ok(Compacted {
        summary: summary.summary,
        tokens_before: summary.tokens_before,
        kept_tail: keep_from.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_guard_treats_a_reordered_path_set_as_the_same_read() {
        let sig = |args: Value| crate::agent::repair::canonical_json(&guard_args("read", &args));
        assert_eq!(
            sig(json!({"paths": ["b.rs", "a.rs:1-9"]})),
            sig(json!({"paths": ["a.rs:1-9", "b.rs"]}))
        );
        assert_ne!(
            sig(json!({"paths": ["a.rs"]})),
            sig(json!({"paths": ["a.rs", "b.rs"]}))
        );
    }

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
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::sync::mpsc::UnboundedSender;

    use crate::agent::{RunLimits, WindowSource};
    use crate::config::{BudgetConfig, ModelProfile};
    use crate::context::budget::DEFAULT_CHARS_PER_TOKEN;
    use crate::paths::Paths;
    use crate::provider::{ChatRequest, Provider, StreamItem};
    use crate::security::SecurityState;
    use crate::session::{Session, SessionData};
    use crate::tools::{BgRegistry, ReadTracker, ToolRegistry};

    struct ProbeProvider {
        endpoint: String,
        client: reqwest::Client,
    }

    #[async_trait]
    impl Provider for ProbeProvider {
        async fn chat_stream(
            &self,
            _req: ChatRequest,
            _tx: UnboundedSender<StreamItem>,
            _cancel: CancellationToken,
        ) {
        }

        fn endpoint(&self) -> &str {
            &self.endpoint
        }

        fn model(&self) -> &str {
            "m"
        }

        fn client(&self) -> Option<&reqwest::Client> {
            Some(&self.client)
        }
    }

    async fn probe_server() -> String {
        use axum::routing::{get, post};
        let models = || async { axum::Json(json!({"data": [{"id": "m", "max_model_len": 4096}]})) };
        let tokenize = || async { axum::Json(json!({"tokens": vec![0u32; 100]})) };
        let app = axum::Router::new()
            .route("/v1/models", get(models))
            .route("/tokenize", post(tokenize));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    fn probe_core(dir: &std::path::Path, endpoint: String) -> Core {
        let mut paths = Paths::discover(dir).unwrap();
        paths.data_dir = dir.join("data");
        paths.config_dir = dir.join("config");
        let session = Session::create(
            &paths,
            SessionData {
                cwd: dir.display().to_string(),
                endpoint: endpoint.clone(),
                model: "m".into(),
                profile: "test".into(),
                app: "test".into(),
                redact: true,
                context: None,
                permissions: None,
            },
            true,
        )
        .unwrap();
        let artifacts = session.artifacts.clone();
        let session = Arc::new(Mutex::new(session));
        let mut config = crate::config::Config::builtin();
        config.model.endpoint = endpoint.clone();
        config.model.model = "m".into();
        config.model.context_window = Some(32_768);
        config.model.max_output_tokens = 1024;
        config.profile_name = "minimal".into();
        let registry = ToolRegistry::builtin();
        let tools = registry.select(config.profile(), &[]).unwrap();
        let tool_specs = ToolRegistry::specs(&tools);
        let system_prompt = "s".repeat(1000);
        let budget = TokenBudget::new(32_768, 1024);
        let tool_specs_json = crate::provider::tools_json(&tool_specs);
        let tool_specs_cost = ToolSpecCost::from_json(&tool_specs_json, &budget);
        let static_prompt =
            crate::app::measure_static_prompt(&budget, &system_prompt, tool_specs_cost, Some(""));
        Core {
            approver: None,
            reviewer: Default::default(),
            permissions: std::sync::Arc::new(crate::policy::Permissions::with_mode(
                crate::policy::PermissionMode::Yolo,
            )),
            gate_errors: Default::default(),
            steering: Default::default(),
            config,
            paths: paths.clone(),
            provider: Arc::new(ProbeProvider {
                endpoint,
                client: reqwest::Client::new(),
            }),
            registry,
            tools,
            tool_specs,
            tool_specs_json,
            tool_specs_cost,
            session,
            artifacts,
            reads: Arc::new(Mutex::new(ReadTracker::default())),
            bg: Arc::new(Mutex::new(BgRegistry::new())),
            security: Arc::new(Mutex::new(SecurityState::default())),
            provenance: Default::default(),
            sandbox: None,
            budget,
            static_prompt,
            tokenize: false,
            limits: RunLimits::from(&BudgetConfig::default()),
            system_prompt,
            repo_brief: String::new(),
            model_profile: ModelProfile::default(),
            vision: Default::default(),
            tool_probe: None,
            engine: crate::provider::Engine::Generic,
            structured: None,
            cancel: CancellationToken::new(),
            tool_timeout: std::time::Duration::from_secs(10),
            path_jail: false,
            server_window: Default::default(),
            usage_check: Default::default(),
            window_source: WindowSource::Default,
            window_truth: None,
            window_notice: None,
            window_notice_sent: std::sync::Once::new(),
            detected_window: Default::default(),
            window_cache: Default::default(),
            mcp: Default::default(),
            startup: None,
        }
    }

    #[tokio::test]
    async fn deferred_startup_refreshes_window_tokenizer_and_static_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = probe_server().await;
        let core = probe_core(dir.path(), endpoint);
        assert_eq!(core.budget.context_window, 32_768);
        assert!(!core.tokenize);
        assert_eq!(core.budget.chars_per_token, DEFAULT_CHARS_PER_TOKEN);

        let turn = prepare_turn_context(&core, true).await;
        assert_eq!(turn.budget.context_window, 4096);
        assert!(turn.tokenize);
        assert_eq!(
            turn.tool_specs_cost.tokens, 100,
            "the deferred refresh must measure the tools array with /tokenize"
        );
        assert!(
            turn.budget.chars_per_token > DEFAULT_CHARS_PER_TOKEN,
            "tokenizer calibration did not run"
        );
        assert_eq!(
            core.detected_window
                .load(std::sync::atomic::Ordering::Relaxed),
            4096
        );
        // The static prompt must be re-measured with the calibrated ratio.
        assert_eq!(
            turn.static_prompt,
            crate::app::measure_static_prompt(
                &turn.budget,
                &core.system_prompt,
                turn.tool_specs_cost,
                Some(core.repo_brief.as_str())
            )
        );
        assert_ne!(turn.static_prompt, core.static_prompt);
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
    fn review_preflight_uses_routed_names_and_alias_paths() {
        let active = ["write", "edit", "patch", "read"];
        let calls = vec![
            ToolCall {
                id: "call_0001".into(),
                name: "write_file".into(),
                arguments: json!({"file_path": "a.rs", "content": "x"}),
            },
            ToolCall {
                id: "call_0002".into(),
                name: "read".into(),
                arguments: json!({"path": "b.rs"}),
            },
        ];
        assert_eq!(mutation_call_indexes(&calls, &active), vec![0]);
        assert_eq!(mutation_path(&calls[0].arguments), Some("a.rs"));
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

    #[test]
    fn arguments_raw_roundtrips_objects_and_strings() {
        assert_eq!(arguments_raw(&json!({"a":1})), "{\"a\":1}");
        assert_eq!(arguments_raw(&json!("{}")), "{}");
    }

    #[test]
    fn truncation_is_detected_from_engine_flag_and_shortfall() {
        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 100,
                truncated: Some(true),
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        let signal = detect_truncation(&mut budget, &assistant, 4000).expect("engine flag");
        assert!(signal.source.contains("truncated=true"));

        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 1000,
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        let signal = detect_truncation(&mut budget, &assistant, 6000).expect("shortfall");
        assert!(signal.source.contains("shortfall"));

        // A small tokenizer disagreement is not truncation.
        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 3900,
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_none());
    }

    fn signal(kind: SignalKind) -> TruncationSignal {
        TruncationSignal {
            source: "test".into(),
            limit: None,
            prompt_tokens: None,
            kind,
        }
    }

    #[test]
    fn arithmetic_truncation_needs_a_second_witness() {
        let budget = TokenBudget::new(32_768, 4096);
        let usage = |prompt: u32, cached: Option<u32>| Usage {
            prompt_tokens: prompt,
            cached_tokens: cached,
            ..Usage::default()
        };
        let judge = |kind, usage: &Usage, exact, check: &mut UsageCheck| {
            judge_truncation(signal(kind), Some(usage), 6000, exact, &budget, check)
        };

        // Engine flags are proof, even on an endpoint marked unreliable.
        let mut check = UsageCheck {
            unreliable: true,
            ..UsageCheck::default()
        };
        assert!(matches!(
            judge(SignalKind::Engine, &usage(100, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));

        // An implausible count is a broken report, not a cut.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Ratio, &usage(10, None), None, &mut check),
            TruncationVerdict::UsageUnreliable(_)
        ));
        assert!(check.unreliable);
        assert_eq!(
            judge(SignalKind::Ratio, &usage(10, None), None, &mut check),
            TruncationVerdict::Dismissed
        );

        // Uncached-only reporting is explained by cached_tokens.
        let mut check = UsageCheck::default();
        assert_eq!(
            judge(
                SignalKind::Shortfall,
                &usage(900, Some(5000)),
                None,
                &mut check
            ),
            TruncationVerdict::Dismissed
        );

        // The tokenizer decides: fits the window -> wrong report; exceeds
        // it -> a real cut; agrees with the server -> the estimate was off.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(5900),
                &mut check
            ),
            TruncationVerdict::UsageUnreliable(_)
        ));
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(40_000),
                &mut check
            ),
            TruncationVerdict::Confirmed(_)
        ));
        let mut check = UsageCheck::default();
        assert_eq!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(1550),
                &mut check
            ),
            TruncationVerdict::Dismissed
        );

        // A plausible count with impossible text density is a cut.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Ratio, &usage(2000, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));

        // A plain shortfall must repeat.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Shortfall, &usage(2000, None), None, &mut check),
            TruncationVerdict::Suspected(_)
        ));
        assert!(matches!(
            judge(SignalKind::Shortfall, &usage(2000, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));
    }

    #[test]
    fn usage_ratio_truncation_signal_is_taken_once() {
        let mut budget = TokenBudget::new(8192, 1024);
        budget.truncated_at = Some(2048);
        let assistant = AssistantData::default();
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_some());
        assert!(budget.truncated_at.is_none());
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_none());
    }
}
