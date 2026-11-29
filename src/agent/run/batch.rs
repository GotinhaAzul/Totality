//! One tool batch: routing, the pre-dispatch decision and gates, execution,
//! and the post-processing that shapes what the model sees.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context;
use crate::session::{CustomData, EntryKind, ToolCall};
use crate::tools::{ToolResult, display_path};

use super::support::{
    BASH_NATIVE_NOTES, append_tool_result, arguments_raw, bash_native_note, credit_bash_reads,
    guard_args, inside_workspace, note_gate_error, preview_block, reads_only, record_evidence,
    summarize_args, tool_body, unique_file_count,
};
use super::{AgentEvent, Core, hook_env};
use crate::agent::gates::{self, LoopDecision, LoopGuard};
use crate::agent::limits::{ProgressEvent, RunProgress, ToolOutcome, tool_family};

pub(super) struct BatchOutcome {
    pub(super) cancelled: bool,
    pub(super) end_turn: bool,
    pub(super) thread_split: Option<ThreadSplit>,
    /// Calls rejected by the active profile's one-call rule.
    pub(super) invalid_calls: u32,
}

/// A reviewed mutation that ran against a capture buffer: the file has not
/// been touched yet, and its result text is provisional until the review
/// decision is applied.
pub(super) struct BufferedCall {
    pub(super) call: ToolCall,
    /// Repaired arguments, as the `post_tool` hook sees them.
    pub(super) args: Value,
    pub(super) result: ToolResult,
    pub(super) writes: Vec<crate::tools::hunk::PendingWrite>,
    pub(super) started: Instant,
    pub(super) summary_args: String,
    /// Hook warnings and context from the pre-dispatch decision.
    pub(super) notes: Vec<String>,
}

fn is_file_mutation(name: &str) -> bool {
    matches!(name, "edit" | "patch" | "write")
}

/// The canonical tool name the executor will use for a raw call.
fn routed_tool_name(name: &str, active: &[&str]) -> String {
    match crate::agent::repair::resolve_tool_name(name, active) {
        crate::agent::repair::ToolName::Exact(name) => name.to_string(),
        crate::agent::repair::ToolName::Routed { to, .. } => to.to_string(),
        crate::agent::repair::ToolName::Unknown { .. } => name.to_string(),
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

pub(super) struct ThreadSplit {
    pub(super) kickoff: Option<String>,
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
pub(super) struct Batch<'a> {
    pub(super) core: &'a std::sync::Arc<Core>,
    pub(super) tx: &'a UnboundedSender<AgentEvent>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) progress: &'a mut RunProgress,
    pub(super) loop_guard: &'a mut LoopGuard,
    pub(super) gate_tools: gates::GateTools,
    pub(super) read_available: bool,
    pub(super) turn_start: Option<&'a str>,
    pub(super) plan_mode: crate::config::TodoPlanMode,
    pub(super) plan_verify: bool,
    /// Session entries a tool asked for, flushed once the batch ends.
    pub(super) deferred: Vec<CustomData>,
    pub(super) inferred_mutations: usize,
    pub(super) inferred_files: HashSet<String>,
    pub(super) plan_present: bool,
    /// Files this batch changed, in order and in display form, so a derived
    /// plan lists them as they happened (`inferred_files` is a set).
    pub(super) batch_files: Vec<String>,
    /// Whether the latest plan this batch recorded was derived by the harness
    /// (`None`: no plan recorded yet; the session's turn facts decide).
    pub(super) batch_plan_derived: Option<bool>,
    pub(super) guard_trip: Option<(String, String)>,
    pub(super) loop_recorded: bool,
    pub(super) cancelled: bool,
    pub(super) batch_chars: usize,
    pub(super) end_turn: bool,
    pub(super) thread_split: Option<ThreadSplit>,
    pub(super) invalid_calls: u32,
    pub(super) review_mode: crate::config::ReviewMode,
    pub(super) reviewer: Option<std::sync::Arc<dyn crate::tools::hunk::HunkReviewer>>,
    pub(super) review_trigger: Option<String>,
    pub(super) capture: Option<crate::tools::hunk::Capture>,
    pub(super) last_reviewed: Option<usize>,
    pub(super) buffered: Vec<BufferedCall>,
    pub(super) review_done: bool,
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
    match crate::agent::repair::resolve_tool_name(&original.name, active) {
        crate::agent::repair::ToolName::Exact(name) if name != original.name => RoutedCall {
            call: ToolCall {
                name,
                ..original.clone()
            },
            note: None,
            from: None,
            suggestion: None,
        },
        crate::agent::repair::ToolName::Routed { from, to } => RoutedCall {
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
        crate::agent::repair::ToolName::Unknown { suggestion } => RoutedCall {
            call: original.clone(),
            note: None,
            from: None,
            suggestion,
        },
        crate::agent::repair::ToolName::Exact(_) => RoutedCall {
            call: original.clone(),
            note: None,
            from: None,
            suggestion: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_batch(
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
                                crate::agent::repair::repair(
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
            Some(from) => {
                crate::agent::repair::repair_routed(from, &run.call.name, &run.raw, &schema)
            }
            None => crate::agent::repair::repair_with_notes(&run.call.name, &run.raw, &schema),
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
        run.args_path = args.get("path").and_then(|v| v.as_str()).map(|raw| {
            crate::agent::authorize::target_path(self.core, &run.call.name, raw).to_string()
        });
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
            crate::agent::authorize::decide(core, run.tool.as_deref().unwrap(), &run.call, args)
                .await;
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
            && let Err(denied) = crate::agent::authorize::confirm(core, request, self.cancel).await
        {
            run.result = denied;
        }
        self.gate_frontend(args, run).await;
        // Provenance approval decided above: spend `/permissions approve` or
        // ask the frontend only now that the call can run.
        if !run.result.is_error
            && let Some(required) = pending_provenance.take()
            && let Err(denied) = crate::agent::authorize::confirm_provenance(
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
            crate::agent::authorize::log_decision(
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
            crate::agent::repair::canonical_json(&guard_args(&call_name, args))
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
    fn arguments_raw_roundtrips_objects_and_strings() {
        assert_eq!(arguments_raw(&json!({"a":1})), "{\"a\":1}");
        assert_eq!(arguments_raw(&json!("{}")), "{}");
    }
}
