//! Settling a reply that carried no tool calls: plan mode, the bonk `fix`
//! rules, the auto-settle checks, and the settle gates.

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::context;
use crate::session::{CustomData, EntryKind, ToolCall};
use crate::tools::ToolResult;

use super::support::{
    append_custom, append_error, append_user, count_gate_error, preview_block, report_error,
    tool_body,
};
use super::{AgentEvent, AgentState, Core, Step, TurnOutcome, TurnStatus, hook_env};
use crate::agent::gates::{self, SettleDecision};
use crate::agent::limits::RunProgress;

impl super::turn::TurnState<'_> {
    /// Settle a reply that carried no tool calls: plan mode, bonk `fix` rules,
    /// the auto-settle checks, then the settle gates.
    pub(super) async fn settle(&mut self) -> Step {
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

    pub(super) fn plan_mode_settle(&mut self, facts: &gates::TurnFacts) -> Step {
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
            report_error(core.as_ref(), tx, "gate_block", &message, true);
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
    pub(super) fn bonk_settle_gate(&mut self) -> Option<Step> {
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
            "Required bonk fixes still pending ({}). Correct them before finishing.",
            rules.join(", ")
        );
        Some(self.block_settle("bonk_unfixed", message))
    }

    fn block_settle(&self, code: &'static str, message: String) -> Step {
        let core = self.core;
        count_gate_error(core.as_ref(), code);
        append_custom(
            &core.session,
            "guard-trip",
            json!({"code":code,"message":message}),
        );
        report_error(core.as_ref(), self.tx, code, &message, true);
        Step::Done(TurnOutcome {
            status: TurnStatus::Blocked,
            error: Some((code.into(), message)),
            verification: Default::default(),
            gate_errors: Default::default(),
        })
    }

    /// Auto-settle: run verify and review here instead of asking the model to
    /// relay them. Clean results settle on the answer the model already wrote;
    /// a failure or a flagged review continues with one message that carries
    /// both results.
    pub(super) async fn auto_settle_gate(&mut self, facts: &mut gates::TurnFacts) -> Option<Step> {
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
        let outcome = auto_settle(
            core,
            tx,
            self.cancel,
            &mut self.progress,
            checks,
            caps,
            &facts.review_paths,
        )
        .await;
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

    pub(super) fn apply_settle_decision(&mut self, facts: &gates::TurnFacts) -> Step {
        let core = self.core;
        let tx = self.tx;
        match gates::settle(facts, &mut self.progress, self.gate_tools) {
            SettleDecision::Done => {
                if facts.todo_plan_derived {
                    let settled = gates::settled_derived_plan(facts, self.verify_configured);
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
                Step::Done(TurnOutcome::ok(TurnStatus::Done))
            }
            SettleDecision::Continue { message, .. } => {
                if let Err(err) = append_user(&core.session, &message) {
                    return Step::Done(TurnOutcome::error("session_write", err.to_string()));
                }
                let _ = tx.send(AgentEvent::Notice(message));
                Step::Restart
            }
            SettleDecision::Block { code, message } => self.block_settle(code, message),
        }
    }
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
    review_paths: &[String],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut clean: Vec<&str> = Vec::new();
    let mut failed = false;
    if checks.verify {
        progress.verify_attempts += 1;
        let SettleCheck { result, executed } =
            run_settle_check(core, tx, cancel, "verify", caps, None).await?;
        let passed = !result.is_error
            && result
                .details
                .as_ref()
                .and_then(|details| details.pointer("/session/0/passed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if passed {
            clean.push("verify passed");
        } else if crate::tools::verify::unavailable(&result) {
            // A missing verifier is a setup issue, not a failed assertion
            // for the model to fix by editing the project.
            return None;
        } else if !executed {
            // Refused by a rule, a hook or the frontend: nothing for the model
            // to fix, and asking again would be refused again. Settle records
            // the run as unverified.
            progress.verify_attempts = progress.limits.verify_attempts;
            append_custom(
                &core.session,
                "verify-unavailable",
                json!({"code":"verify_missing"}),
            );
            let _ = tx.send(AgentEvent::Notice(
                "[harness] verify skipped (not permitted)".into(),
            ));
            return None;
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
        let SettleCheck { result, .. } =
            run_settle_check(core, tx, cancel, "review", caps, Some(review_paths)).await?;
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
    review_paths: Option<&[String]>,
) -> Option<SettleCheck> {
    let tool = core
        .surface
        .tools
        .iter()
        .find(|tool| tool.name() == name)?
        .clone();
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
    let verdict = crate::agent::authorize::decide(core, tool.as_ref(), &call, &args).await;
    for notice in &verdict.notices {
        let _ = tx.send(AgentEvent::Notice(notice.clone()));
    }
    let mut result = match verdict.decision {
        crate::policy::Decision::Deny { code, message } => ToolResult::err(&code, message),
        crate::policy::Decision::Ask(request) => {
            match crate::agent::authorize::confirm(core, request, cancel).await {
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
        crate::agent::authorize::log_decision(core, &call, tool.as_ref(), &args, false, "frontend");
        result = ToolResult::err("permission_denied", message);
    }
    if !result.is_error
        && let Some(required) = verdict.provenance
        && let Err(denied) = crate::agent::authorize::confirm_provenance(
            core,
            &call,
            tool.as_ref(),
            &args,
            required,
            cancel,
        )
        .await
    {
        result = denied;
    }
    if !result.is_error {
        let mut ctx = core.tool_context_with(cancel.clone());
        ctx.policy.review_paths = review_paths.map(<[String]>::to_vec);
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
    if (!result.is_error || (name == "verify" && crate::tools::verify::unavailable(&result)))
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
    if name == "review" && executed && !result.is_error {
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
        is_error: result.is_error
            || (name == "verify" && crate::tools::verify::check_failed(&result)),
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
