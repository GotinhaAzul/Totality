//! One turn: stream the model, run tool batches, enforce guards, settle.

mod batch;
mod notes;
mod results;
mod review;
mod settle;
mod stream;
mod support;
mod truncation;
mod turn;

use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context::{StaticPrompt, TokenBudget, ToolSpecCost};

use super::{AgentEvent, AgentState, Core};

pub use truncation::UsageCheck;

use support::{append_user_with, report_error, static_prompt_failure, static_prompt_warning};
use turn::TurnState;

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
    pub verification: super::gates::VerificationStatus,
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
            verification: Default::default(),
            gate_errors: std::collections::BTreeMap::new(),
        }
    }

    pub(super) fn error(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: TurnStatus::Error,
            error: Some((code.to_string(), message.into())),
            verification: Default::default(),
            gate_errors: std::collections::BTreeMap::new(),
        }
    }

    /// A turn that never started because the budget cannot fit. The headless
    /// exit code is 2, like other budget stops, but the error code is exact.
    pub(super) fn budget(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: TurnStatus::Budget,
            error: Some((code.to_string(), message.into())),
            verification: Default::default(),
            gate_errors: std::collections::BTreeMap::new(),
        }
    }
}

/// Budget and static prompt for one turn. Resolved after endpoint bring-up so
/// a deferred `model.start_command` cannot leave the turn on a stale window.
pub(super) struct TurnContext {
    pub(super) budget: TokenBudget,
    pub(super) static_prompt: StaticPrompt,
    pub(super) tool_specs_cost: ToolSpecCost,
    pub(super) tokenize: bool,
    /// A window or Ollama-default warning discovered by the refresh.
    pub(super) notice: Option<String>,
    /// The window is a default or a trained maximum, not what the server
    /// reported or the config pinned.
    pub(super) window_guessed: bool,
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
    run_turn_with_omni(core, user_text, tx, cancel, None).await
}

/// Share the exact turn lifecycle and gates with native realtime transport.
/// The override is scoped to this turn and never changes Core's chat provider.
pub(super) async fn run_turn_with_omni(
    core: std::sync::Arc<Core>,
    user_text: String,
    tx: UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
    omni: Option<std::sync::Arc<super::omni::OmniTurnProvider>>,
) -> TurnOutcome {
    if let Ok(mut counts) = core.gate_errors.lock() {
        counts.clear();
    }
    let before = core
        .session
        .lock()
        .ok()
        .and_then(|session| session.active_leaf_id());
    let mut outcome =
        run_turn_inner(core.clone(), user_text, tx.clone(), cancel, omni.clone()).await;
    if let Some(omni) = omni {
        omni.release().await;
    }
    // Settings suggestions: read the finished turn, tell the user once.
    if let Ok(mut session) = core.session.lock() {
        // Use the same branch boundary as the turn, not the last user-role
        // continuation. Never count targeted checks or a previous turn's pass.
        outcome.verification = if core.config.verify.steps.is_empty() {
            super::gates::VerificationStatus::NotConfigured
        } else {
            let available = core
                .surface
                .tools
                .iter()
                .any(|tool| tool.name() == "verify");
            super::gates::analyze_turn_since(&session, true, before.as_deref())
                .verification_status(available)
        };
        let suggestions = crate::agent::suggest::for_turn(
            &session,
            before.as_deref(),
            &core.config,
            core.model.budget.context_window,
        );
        for suggestion in suggestions {
            let _ = tx.send(AgentEvent::Notice(format!(
                "[suggestion] {}",
                suggestion.text
            )));
            if let Err(error) =
                session.append(crate::session::EntryKind::Custom(suggestion.entry()))
            {
                tracing::warn!(%error, "cannot record the suggestion");
            }
        }
    }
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
        TurnStatus::Error | TurnStatus::ContextTruncated | TurnStatus::Blocked => AgentState::Error,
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
    omni: Option<std::sync::Arc<super::omni::OmniTurnProvider>>,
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
        model: core.model.provider.model().to_string(),
        profile: core.config.profile_name().to_string(),
        tool_mode: if omni.is_some() {
            "native realtime".into()
        } else {
            core.tool_mode_label().unwrap_or_default()
        },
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
        report_error(&core, &tx, "hook_block", &message, false);
        return TurnOutcome::ok(TurnStatus::Blocked);
    }

    // Resolve the window and tokenizer after bring-up. A deferred startup
    // probe runs before the server exists, so the build-time values can be
    // fallbacks; this refresh is what keeps the first turn from budgeting
    // against the wrong window.
    let turn = prepare_turn_context(&core, startup_pending, omni.is_some()).await;

    if let Some(message) = static_prompt_warning(&turn.static_prompt, &turn.budget) {
        let _ = tx.send(AgentEvent::Notice(message));
    }
    if let Some(notice) = &turn.notice {
        let _ = tx.send(AgentEvent::Notice(notice.clone()));
    } else if let Some(notice) = &core.window.window_notice {
        let tx = tx.clone();
        core.window.window_notice_sent.call_once(|| {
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

    // Keep attachment snapshots in ordinary chat within a quarter of the
    // usable prompt so one message cannot crowd out the conversation.
    let attachment_budget = turn.budget.chars_for(turn.budget.usable_prompt() / 4);
    let mentions =
        resolve_user_mentions(&core, &user_text, attachment_budget, omni.is_some()).await;
    if !mentions.attachments.is_empty() {
        let _ = tx.send(AgentEvent::Notice(format!(
            "attached {}",
            attachment_names(&mentions.attachments).join(", ")
        )));
    }
    for skipped in &mentions.skipped {
        let _ = tx.send(AgentEvent::Notice(format!("not attached: {skipped}")));
    }

    // Recover interrupted batches before appending this turn's user message.
    // Record a real error result; a write/command with no receipt is not safe
    // to re-execute. Structural corruption remains a hard pre-request error.
    {
        let mut session = core.session.lock().expect("session lock");
        let missing = match crate::context::interrupted_calls(&session) {
            Ok(missing) => missing,
            Err(error) => {
                let _ = tx.send(AgentEvent::Error {
                    code: error.code().into(),
                    message: error.message.clone(),
                    recoverable: false,
                });
                return TurnOutcome::error(error.code(), error.message.clone());
            }
        };
        // Old logs and read-only calls have no dispatch marker. Absence
        // is not evidence that a call was cancelled or never ran. Scan the
        // active path only on recovery, once even for a large broken batch.
        let mut dispatches = std::collections::HashMap::new();
        if !missing.is_empty() {
            for entry in session.context_path() {
                if let crate::session::EntryKind::Custom(c) = &entry.kind
                    && c.kind == "tool-dispatch"
                    && let Some(id) = c.payload.get("call_id").and_then(|v| v.as_str())
                {
                    // Use the dispatched tool, not a provider alias that was routed to it.
                    let name = c
                        .payload
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    dispatches.insert(id.to_owned(), (entry.seq, name));
                }
            }
        }
        let verify_configured = !core.config.verify.steps.is_empty();
        for call in missing {
            let dispatch = dispatches.get(&call.id).filter(|(seq, _)| *seq > call.seq);
            let name = dispatch
                .and_then(|(_, name)| name.as_deref())
                .unwrap_or(&call.name);
            let read_only =
                support::reads_only(&core, name, &support::arguments_raw(&call.arguments));
            let content = crate::context::missing_result_note(name, read_only);
            let mut details = serde_json::json!({
                "code": "tool_outcome_unknown",
                "dispatch_recorded": dispatch.is_some(),
            });
            // A dispatched mutation may have reached the workspace without a
            // change fact to record it. Keep the verification obligation on
            // the result so the next turn does not treat it as settled.
            // Without the result, no details.session exist to tell us what a
            // shell command or git operation changed. Exempt known reads.
            if dispatch.is_some()
                && verify_configured
                && (support::mutates_workspace(name)
                    || (matches!(name, "bash" | "git") && !read_only))
            {
                details["verify_required"] = serde_json::json!(true);
            }
            if let Err(error) = session.append(crate::session::EntryKind::ToolResult(
                crate::session::ToolResultData {
                    call_id: call.id,
                    content: content.clone(),
                    is_error: true,
                    details: Some(details),
                    artifact: None,
                },
            )) {
                let _ = tx.send(AgentEvent::Error {
                    code: "session_write".into(),
                    message: error.to_string(),
                    recoverable: false,
                });
                return TurnOutcome::error("session_write", error.to_string());
            }
            let _ = tx.send(AgentEvent::Notice(content));
        }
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
    if let Some(omni) = &omni
        && let Some(anchor) = &turn_start
        && let Err(error) =
            core.session
                .lock()
                .expect("session lock")
                .append(crate::session::EntryKind::Custom(
                    omni.input_metadata(anchor),
                ))
    {
        let message = format!("cannot record omni input: {error}");
        let _ = tx.send(AgentEvent::Error {
            code: "session_write".into(),
            message: message.clone(),
            recoverable: false,
        });
        return TurnOutcome::error("session_write", message);
    }

    // Do not carry a green result across out-of-band edits, changed checks
    // or older sessions without a workspace fingerprint. Never rerun commands
    // merely to refresh the prompt.
    let previous_proof = {
        use crate::session::{EntryKind, Session};
        let session = core.session.lock().expect("session lock");
        let branch = session.branch_entries();
        branch
            .iter()
            .rev()
            .find_map(|entry| {
                let EntryKind::Custom(c) = &entry.kind else {
                    return None;
                };
                match c.kind.as_str() {
                    "fs-change" | "verify-stale" => Some(None),
                    "verify-result" if Session::counts_as_project_verify(&c.payload) => {
                        Some(c.payload.get("passed")?.as_bool()?.then(|| {
                            c.payload
                                .get("proof_state")
                                .and_then(|v| v.as_str())
                                .map(str::to_owned)
                        }))
                    }
                    _ => None,
                }
            })
            .flatten()
    };
    if let Some(expected) = previous_proof
        && (expected.is_none()
            || expected
                != crate::tools::verify::proof_state(&core.paths.cwd, &core.config.verify).await)
    {
        support::append_custom(&core.session, "verify-stale", serde_json::json!({}));
        let _ = tx.send(AgentEvent::Notice(
            "Previous verification is stale. Run verify to refresh it.".into(),
        ));
    }

    // Recheck what the compaction summary cites before the model relies on
    // it: a cited file that changed since is reported once, on this prompt.
    {
        let mut session = core.session.lock().expect("session lock");
        if let Some(recheck) = crate::context::compact::recheck_sources(&session, &core.paths.cwd) {
            if let Some(text) = recheck
                .payload
                .get("text")
                .and_then(serde_json::Value::as_str)
            {
                let _ = tx.send(AgentEvent::Notice(format!(
                    "[totality] stale source: {text}"
                )));
            }
            if let Err(error) = session.append(crate::session::EntryKind::Custom(recheck)) {
                tracing::warn!(%error, "cannot record the source recheck");
            }
        }
    }

    // Lifecycle hook: user_prompt may add context or block before the model
    // sees the prompt.
    let prompt_hooks = crate::hooks::user_prompt(&hook_env(&core), &user_text).await;
    hook_notices(&tx, &prompt_hooks);
    if let Some(block) = prompt_hooks.blocked {
        let message = format!(
            "hook {:?} blocked this prompt: {}. The model was not called.",
            block.hook, block.reason
        );
        report_error(&core, &tx, "hook_block", &message, false);
        return TurnOutcome::ok(TurnStatus::Blocked);
    }

    run_loop(&core, &tx, &cancel, turn_start, turn, omni).await
}

/// A hook environment bound to this core's config, session, and artifacts.
pub(crate) fn hook_env(core: &Core) -> crate::hooks::HookEnv<'_> {
    let identity = crate::hooks::HookIdentity {
        session_id: core
            .session
            .lock()
            .map(|session| session.id.clone())
            .unwrap_or_default(),
        model: core.model.provider.model().to_string(),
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

/// Make hook failures visible even when the action they describe is rejected:
/// a guardrail that never ran must not look like approval.
pub(super) fn hook_warnings(tx: &UnboundedSender<AgentEvent>, hooks: &crate::hooks::Outcome) {
    for warning in &hooks.warnings {
        let _ = tx.send(AgentEvent::Notice(format!("[hook] {warning}")));
    }
}

/// Make added context visible. Call it only once the message that carries the
/// context is committed, so a rejected action does not claim it was added.
pub(super) fn hook_context_notices(
    tx: &UnboundedSender<AgentEvent>,
    hooks: &crate::hooks::Outcome,
) {
    for context in &hooks.contexts {
        let _ = tx.send(AgentEvent::Notice(format!(
            "[hook] {} added context ({} chars)",
            context.hook,
            context.text.chars().count()
        )));
    }
}

/// Make hook failures and added context visible in the transcript.
pub(super) fn hook_notices(tx: &UnboundedSender<AgentEvent>, hooks: &crate::hooks::Outcome) {
    hook_warnings(tx, hooks);
    hook_context_notices(tx, hooks);
}

/// The configured window, if the model profile or `[model]` pins one.
fn configured_window(core: &Core) -> Option<u32> {
    let (_, profile) = core.config.model_profile();
    profile.context_window.or(core.config.model.context_window)
}

/// Resolve the budget and static prompt for this turn. When endpoint bring-up
/// was deferred or the window is still a guess, probe now, after the server is
/// up, and re-measure the static prompt with the calibrated tokenizer ratio.
async fn prepare_turn_context(core: &Core, startup_pending: bool, omni: bool) -> TurnContext {
    let mut budget = core.model.budget.clone();
    let (effective, source) = core.effective_window();
    if effective > 0 && effective != budget.context_window {
        budget = budget.resized_to(effective, core.model.budget.max_output_tokens);
    }
    let known_window = core
        .window
        .server_window
        .load(std::sync::atomic::Ordering::Relaxed);
    if known_window > 0 && known_window < budget.context_window {
        budget = budget.shrunk_to(known_window);
    }
    let refresh = startup_pending || !source.is_reliable();
    let mut window_guessed = !source.is_reliable();
    let mut static_prompt = core.model.static_prompt;
    let mut tool_specs_cost = core.surface.tool_specs_cost;
    // An earlier turn may have learned that the schema estimate is high.
    if let Some(tokens) = core
        .window
        .usage_check
        .lock()
        .ok()
        .and_then(|check| check.tools_tokens)
    {
        tool_specs_cost = tool_specs_cost.with_tokens(tokens);
    }
    let mut tokenize = core.model.tokenize;
    let mut notice = None;
    if refresh && (!omni || crate::agent::omni::same_chat_endpoint(core)) {
        let configured = configured_window(core);
        let provider = core.model.provider.as_ref();
        let (truth, sampled) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                crate::provider::probe::probe_context_truth(provider),
            ),
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::provider::probe::token_count(provider, &core.system_prompt),
            ),
        );
        let truth = truth.ok().flatten().filter(|truth| truth.is_known());
        if let Some(truth) = truth {
            let window = configured
                .map(|configured| configured.min(truth.effective))
                .unwrap_or(truth.effective);
            if window > 0 {
                budget = budget.resized_to(window, core.model.budget.max_output_tokens);
                window_guessed = false;
                core.remember_window(window);
                if core.window.window_notice.is_none() {
                    notice = crate::app::window_notice(Some(&truth), configured);
                }
            }
        }
        if let Ok(Some(tokens)) = sampled {
            tokenize = true;
            if tokens > 0 {
                budget.calibrate(
                    core.system_prompt.chars().count(),
                    tokens.min(u32::MAX as usize) as u32,
                );
            }
            // A deferred startup may have learned `/tokenize` after the core
            // was built; measure the fixed tool cost once here.
            if !core.surface.tool_specs_json.is_empty() {
                tool_specs_cost = crate::app::measure_tool_specs(
                    core.model.provider.as_ref(),
                    &core.surface.tool_specs_json,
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
    if omni {
        // The normal HTTP probe may disable tool definitions or measure a
        // different wire template. Realtime sends the permission-filtered
        // native specs, and does not use HTTP's exact renderer/tokenizer
        // estimate as if it included streaming audio or FC slots.
        let specs = crate::agent::omni::native_tool_specs(core);
        tool_specs_cost = if specs.is_empty() {
            ToolSpecCost::default()
        } else {
            ToolSpecCost::from_json(&crate::provider::tools_json(&specs), &budget)
        };
        static_prompt = crate::app::measure_static_prompt(
            &budget,
            &core.system_prompt,
            tool_specs_cost,
            Some(core.repo_brief.as_str()),
        );
        tokenize = false;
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
pub(super) enum Step<T = ()> {
    Next(T),
    Restart,
    Done(TurnOutcome),
}

/// Run one phase inside the turn loop: yield its value, `continue` the loop
/// on `Restart`, or return the outcome on `Done`.
macro_rules! step {
    ($phase:expr) => {
        match $phase {
            Step::Next(value) => value,
            Step::Restart => continue,
            Step::Done(outcome) => return outcome,
        }
    };
}

/// Opening prompts and queued steering must use the same attachment boundary.
async fn resolve_user_mentions(
    core: &Core,
    text: &str,
    char_budget: usize,
    native: bool,
) -> crate::agent::mentions::Resolved {
    if native {
        // Native turns do not use chat's attachment contract. Keep file names
        // as text: neither a typed prompt nor selected media authorizes
        // automatic file snapshots or a separate vision describer here.
        return crate::agent::mentions::Resolved::default();
    }
    crate::agent::mentions::resolve_with(
        &core.tool_context(),
        text,
        char_budget,
        core.config.prompt.attach_named_files,
    )
    .await
}

/// The names of attached files as the transcript notice shows them.
pub(super) fn attachment_names(attachments: &[crate::session::Attachment]) -> Vec<String> {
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
    omni: Option<std::sync::Arc<super::omni::OmniTurnProvider>>,
) -> TurnOutcome {
    let mut state = match TurnState::begin(core, tx, cancel, turn_start, turn, omni) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    loop {
        step!(state.check_guards().await);
        let assembled = step!(state.assemble_prompt().await);
        step!(state.check_prompt_fits(&assembled).await);
        let request = step!(state.build_request(&assembled));

        let (result, partial) = state.stream_request(&request, &assembled).await;
        let mut assistant = step!(state.handle_stream_result(result, partial).await);
        state.note_reasoning_and_window(&assistant).await;
        step!(state.check_truncation(&assistant, &assembled).await);
        state.watch_cache(&assistant);
        step!(state.recover_and_retry(&mut assistant).await);

        if let Some(omni) = &state.omni {
            // Keep only server-supplied transcripts as labeled external
            // metadata, subject to the ordinary session redaction. They are
            // not user authorization or promoted to replay instructions.
            let transcripts = omni.take_transcripts().await;
            if let Some(anchor) = &state.turn_start {
                for text in transcripts {
                    let entry = crate::session::CustomData::new("omni-input-transcript")
                        .with("anchor", anchor.as_str())
                        .with("text", text)
                        .with("source", "realtime_backend");
                    let written = {
                        core.session.lock().expect("session lock").append_tagged(
                            crate::session::EntryKind::Custom(entry),
                            Some(crate::provenance::EXTERNAL.into()),
                        )
                    };
                    if let Err(error) = written {
                        let message = format!("cannot record realtime transcript: {error}");
                        report_error(core, tx, "session_write", &message, false);
                        return TurnOutcome::error("session_write", message);
                    }
                }
            }
        }
        if let Some(omni) = &state.omni
            && let Err(error) = omni.accept_assistant(&assistant).await
        {
            report_error(core, tx, "omni_call_identity", &error.message, false);
            return TurnOutcome::error("omni_call_identity", error.message);
        }
        let has_calls = step!(state.record_assistant(&assistant));
        if !has_calls {
            // A settle either continues with one message or ends the turn.
            match state.settle().await {
                Step::Done(outcome) => return outcome,
                _ => continue,
            }
        }

        let calls = assistant.tool_calls.clone().unwrap_or_default();
        step!(state.tool_checkpoint(&calls).await);
        let batch = step!(state.execute_tools(&calls).await);
        step!(state.note_invalid_calls(&batch));
        step!(state.finish_batch(&batch).await);
        step!(state.apply_steering().await);
        step!(state.stall_step().await);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::sync::mpsc::UnboundedSender;

    use serde_json::json;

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
        let services = crate::tools::Services {
            lsp: registry.lsp(),
            bg: Arc::new(Mutex::new(BgRegistry::new())),
            sandbox: None,
            vision: Default::default(),
            reads: Arc::new(Mutex::new(ReadTracker::default())),
            security: Arc::new(Mutex::new(SecurityState::default())),
        };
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
            surface: crate::agent::ToolSurface {
                registry,
                tools,
                tool_specs,
                tool_specs_json,
                tool_specs_cost,
            },
            session,
            artifacts,
            services,
            provenance: Default::default(),
            model: crate::agent::Model {
                provider: Arc::new(ProbeProvider {
                    endpoint,
                    client: reqwest::Client::new(),
                }),
                model_profile: ModelProfile::default(),
                engine: crate::provider::Engine::Generic,
                structured: None,
                tool_probe: None,
                tokenize: false,
                budget,
                static_prompt,
            },
            limits: RunLimits::from(&BudgetConfig::default()),
            system_prompt,
            repo_brief: String::new(),
            cancel: CancellationToken::new(),
            tool_timeout: std::time::Duration::from_secs(10),
            path_jail: false,
            window: crate::agent::ContextWindow {
                server_window: Default::default(),
                usage_check: Default::default(),
                window_source: WindowSource::Default,
                window_truth: None,
                window_notice: None,
                window_notice_sent: std::sync::Once::new(),
                detected_window: Default::default(),
                window_cache: Default::default(),
            },
            mcp: Default::default(),
            startup: None,
        }
    }

    struct WritePair(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl Provider for WritePair {
        async fn chat_stream(
            &self,
            _: ChatRequest,
            tx: UnboundedSender<StreamItem>,
            _: CancellationToken,
        ) {
            use crate::provider::StreamEvent;
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                for (index, path) in ["first.txt", "second.txt"].into_iter().enumerate() {
                    tx.send(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: Some(format!("w{index}")),
                        name: Some("write".into()),
                        arguments: Some(json!({"path":path,"content":"landed"}).to_string()),
                    }))
                    .unwrap();
                }
                tx.send(Ok(StreamEvent::Finish("tool_calls".into())))
                    .unwrap();
            } else {
                tx.send(Ok(StreamEvent::Delta("done".into()))).unwrap();
                tx.send(Ok(StreamEvent::Finish("stop".into()))).unwrap();
            }
        }

        fn endpoint(&self) -> &str {
            "http://127.0.0.1:0"
        }
        fn model(&self) -> &str {
            "m"
        }
    }

    fn write_pair_core(dir: &std::path::Path, provider: Arc<WritePair>) -> Core {
        let mut core = probe_core(dir, provider.endpoint().into());
        core.model.provider = provider;
        core.surface.tools = vec![core.surface.registry.get("write").unwrap()];
        let header = core.session.lock().unwrap().header().unwrap().clone();
        let session = Session::create(&core.paths, header, false).unwrap();
        core.artifacts = session.artifacts.clone();
        core.session = Arc::new(Mutex::new(session));
        core
    }

    async fn completed_write_session() -> (tempfile::TempDir, Session) {
        let dir = tempfile::tempdir().unwrap();
        let core = write_pair_core(dir.path(), Arc::new(WritePair(Default::default())));
        let path = core.session.lock().unwrap().path.clone().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_turn(
            Arc::new(core),
            "write two files".into(),
            tx,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(outcome.status, TurnStatus::Done);
        let saved = Session::open(&path).unwrap();
        (dir, saved)
    }

    #[tokio::test]
    async fn completed_write_receipts_keep_checkout_ownership() {
        let (_dir, saved) = completed_write_session().await;
        let owner = saved
            .context_path()
            .into_iter()
            .find(|e| e.has_tool_calls())
            .unwrap();
        let results = saved.tree.complete_batch(&owner.id).unwrap();
        assert_eq!(results.len(), 2);
        let dispatches = saved.customs_on_path("tool-dispatch");
        let changes = saved.customs_on_path("fs-change");
        assert_eq!((dispatches.len(), changes.len()), (2, 2));
        for id in [
            &owner.id,
            &dispatches[0].id,
            &results[0],
            &changes[0].id,
            &dispatches[1].id,
            &results[1],
            &changes[1].id,
        ] {
            assert_eq!(saved.tree.resolve_checkout(id).unwrap(), changes[1].id);
        }
        for id in results {
            assert_eq!(saved.tree.owner_of_result(&id).as_ref(), Some(&owner.id));
        }
    }

    #[tokio::test]
    async fn a_compaction_after_a_complete_batch_keeps_batch_ownership() {
        let (_dir, mut saved) = completed_write_session().await;
        let owner = saved
            .context_path()
            .into_iter()
            .find(|e| e.has_tool_calls())
            .unwrap()
            .id
            .clone();
        let results = saved.tree.complete_batch(&owner).unwrap();
        saved
            .append(crate::session::EntryKind::Compaction(
                crate::session::CompactionData {
                    summary: "summary".into(),
                    tokens_before: 100,
                    reason: "auto".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: Vec::new(),
                    note: None,
                },
            ))
            .unwrap();
        let compaction = saved.tree.active_leaf_id().unwrap();
        assert_eq!(saved.tree.complete_batch(&owner).unwrap(), results);
        let changes = saved.customs_on_path("fs-change");
        for id in [&owner, &results[0]] {
            assert_eq!(saved.tree.resolve_checkout(id).unwrap(), changes[1].id);
        }
        // The compaction is a boundary of its own, not a rewrite of the batch.
        assert_eq!(
            saved.tree.resolve_checkout(&compaction).unwrap(),
            compaction
        );
        for id in &results {
            assert_eq!(saved.tree.owner_of_result(id).as_ref(), Some(&owner));
        }
    }

    async fn run_with_write_failure(
        fail: fn(&crate::session::EntryKind) -> bool,
        first_landed: bool,
        pending: usize,
        verify: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(WritePair(Default::default()));
        let mut core = write_pair_core(dir.path(), provider.clone());
        if verify {
            // Verification is configured, so a mutation must leave an
            // obligation even when its change fact cannot be written.
            core.config.verify.steps = vec![crate::config::VerifyStep {
                name: "check".into(),
                command: vec!["true".into()],
                timeout_secs: 10,
            }];
            core.surface
                .tools
                .push(core.surface.registry.get("verify").unwrap());
        }
        let path = core.session.lock().unwrap().path.clone().unwrap();
        core.session.lock().unwrap().fail_write = Some(fail);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_turn(
            Arc::new(core),
            "write two files".into(),
            tx,
            CancellationToken::new(),
        )
        .await;
        let first = dir.path().join("first.txt");
        assert_eq!(first.exists(), first_landed);
        if first_landed {
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "landed");
        }
        assert!(
            !dir.path().join("second.txt").exists(),
            "second write ran without a receipt for the first"
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(outcome.error.unwrap().0, "session_write");
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(
                event,
                AgentEvent::ToolFinished {
                    is_error: false,
                    ..
                }
            ));
        }
        let reopened = Session::open(&path).unwrap();
        if verify {
            // The change fact never reached the log; the mutation result must
            // carry its own obligation, or a reopened session would look
            // settled and the next turn would never verify.
            assert!(
                reopened.customs_on_path("fs-change").is_empty(),
                "this case fails on the change-fact write"
            );
            let first_result = reopened
                .context_path()
                .into_iter()
                .find_map(|entry| entry.tool_result())
                .expect("the first write left a result");
            assert_eq!(
                first_result
                    .details
                    .as_ref()
                    .and_then(|details| details.get("verify_required"))
                    .and_then(|value| value.as_bool()),
                Some(true),
                "the mutation result carries the obligation its change fact lost"
            );
            let facts = crate::agent::gates::analyze_turn(&reopened, true);
            assert!(
                facts.unverified_mutations,
                "the verify obligation must survive a failed change-fact write"
            );
        }
        assert_eq!(
            crate::context::interrupted_calls(&reopened).unwrap().len(),
            pending
        );
        assert_eq!(
            reopened.customs_on_path("tool-dispatch").len(),
            usize::from(first_landed)
        );

        // Actually resume from disk twice. No automatic retry of either
        // mutation, no duplicate repairs and no inferred cancellation.
        let mut resumed = probe_core(dir.path(), provider.endpoint().into());
        resumed.model.provider = provider;
        resumed.artifacts = reopened.artifacts.clone();
        resumed.session = Arc::new(Mutex::new(reopened));
        let resumed = Arc::new(resumed);
        for _ in 0..2 {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let outcome = run_turn(
                resumed.clone(),
                "continue".into(),
                tx,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(outcome.status, TurnStatus::Done);
        }
        drop(resumed);
        let saved = Session::open(&path).unwrap();
        let results: Vec<_> = saved
            .context_path()
            .into_iter()
            .filter_map(|e| e.tool_result())
            .collect();
        assert_eq!(results.len(), 2);
        let repaired = &results[2 - pending..];
        for (i, result) in repaired.iter().enumerate() {
            let details = result.details.as_ref().unwrap();
            assert!(result.is_error);
            assert_eq!(details["code"], "tool_outcome_unknown");
            assert_eq!(
                details["dispatch_recorded"],
                first_landed && pending == 2 && i == 0
            );
            assert!(
                result.content.contains("its effects are unknown"),
                "a write with no receipt must not suggest a safe retry: {}",
                result.content
            );
        }
        if verify {
            // A later turn starts after its own user message: the obligation
            // must still be visible when the failed turn is already history.
            let facts = crate::agent::gates::analyze_turn(&saved, true);
            assert!(
                facts.unverified_mutations,
                "a later turn must still recover the obligation from the result"
            );
        }
        assert_eq!(first.exists(), first_landed);
        assert!(!dir.path().join("second.txt").exists());
    }

    #[tokio::test]
    async fn missing_tool_receipt_stops_the_batch_before_the_next_effect() {
        run_with_write_failure(
            |kind| matches!(kind, crate::session::EntryKind::ToolResult(_)),
            true,
            2,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn missing_tool_dispatch_prevents_effects() {
        run_with_write_failure(|kind| matches!(kind, crate::session::EntryKind::Custom(c) if c.kind == "tool-dispatch"), false, 2, false).await;
    }

    #[tokio::test]
    async fn missing_tool_change_fact_stops_the_batch() {
        run_with_write_failure(
            |kind| matches!(kind, crate::session::EntryKind::Custom(c) if c.kind == "fs-change"),
            true,
            1,
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn deferred_startup_refreshes_window_tokenizer_and_static_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = probe_server().await;
        let core = probe_core(dir.path(), endpoint);
        assert_eq!(core.model.budget.context_window, 32_768);
        assert!(!core.model.tokenize);
        assert_eq!(core.model.budget.chars_per_token, DEFAULT_CHARS_PER_TOKEN);

        let turn = prepare_turn_context(&core, true, false).await;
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
            core.window
                .detected_window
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
        assert_ne!(turn.static_prompt, core.model.static_prompt);
    }
}
