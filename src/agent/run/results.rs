//! Shaping one call's result for the model and recording it: capping,
//! session entries, change accounting, and progress.

use serde_json::Value;

use crate::context;
use crate::tools::{ToolResult, display_path};

use crate::agent::gates;
use crate::agent::limits::{FileChange, ProgressEvent, ToolOutcome, Verification, tool_family};
use crate::session::CustomData;

use super::batch::{Batch, CallRun, ThreadSplit};
use super::support::{
    append_tool_result, credit_bash_reads, inside_workspace, mutates_workspace, note_gate_error,
    record_evidence,
};

/// Whether the batch will defer a `fs-change` fact for this result: a
/// file-writing tool, or any tool whose details carry one (`bash`, `git`).
fn produces_change_fact(run: &CallRun, details: Option<&Value>) -> bool {
    // A nonzero exit doesn't undo changes the command already reported.
    (!run.result.is_error && mutates_workspace(&run.call.name) && run.args_path.is_some())
        || details
            .and_then(|details| details.get("session"))
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.get("kind").and_then(Value::as_str) == Some("fs-change"))
            })
}

/// Record on the result that its mutation still needs a verification fact.
/// The change fact is appended after the result; if that write fails, this
/// marker is what keeps the obligation visible when the session is reopened.
pub(super) fn mark_verify_required(tool_result: &mut ToolResult, plan_verify: bool, mutated: bool) {
    if !plan_verify || !mutated {
        return;
    }
    let details = tool_result
        .details
        .get_or_insert_with(|| Value::Object(Default::default()));
    if let Some(object) = details.as_object_mut() {
        object.insert("verify_required".into(), Value::Bool(true));
    }
}

fn workspace_file_change<'a>(
    ctx: &crate::tools::ToolContext,
    entry: &'a Value,
    display: &str,
) -> Option<FileChange<'a>> {
    let path = ctx.resolve(display).ok()?;
    if !inside_workspace(&ctx.cwd, &path) {
        return None;
    }
    let deleted = entry.get("deleted").and_then(Value::as_bool) == Some(true)
        || entry.get("removed").and_then(Value::as_bool) == Some(true);
    let after = if deleted {
        None
    } else {
        Some(entry.get("after_sha256").and_then(Value::as_str)?)
    };
    Some(FileChange { path, after })
}

impl Batch<'_> {
    /// Cap the result for the model, archive an over-budget batch entry, and
    /// keep the read tracker and progress counters honest.
    pub(super) fn cap_result(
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
            && self.state.batch_chars + capped.content.chars().count() > ctx.caps.batch
        {
            match ctx.artifacts.write(&run.result.content) {
                Ok(artifact) => {
                    capped.content = crate::context::archive::archived_batch_preview(
                        &run.result.content,
                        &artifact.id,
                        artifact.bytes,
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
        self.state.batch_chars += capped.content.chars().count();
        capped
    }

    /// Append the capped result to the session and record its evidence entry.
    pub(super) fn append_result(
        &mut self,
        run: &CallRun,
        evidence_output: &str,
        duration_ms: u64,
        capped: &context::CappedContent,
        origin_tag: &str,
    ) -> anyhow::Result<ToolResult> {
        if run.result.is_error {
            note_gate_error(self.env.core, &run.result.content);
        }
        let mut tool_result = ToolResult {
            content: capped.content.clone(),
            is_error: run.result.is_error,
            details: run.result.details.clone(),
        };
        // The change fact is appended after this result. Keep the same
        // obligation on the result itself: if that append fails, the turn dies
        // with the mutation already in the log, and the next turn must still
        // verify instead of treating the batch as settled.
        let mutated = produces_change_fact(run, tool_result.details.as_ref());
        mark_verify_required(&mut tool_result, self.plan_verify, mutated);
        let entry_id = append_tool_result(
            &self.env.core.session,
            &run.call,
            &tool_result,
            capped.artifact.clone(),
            Some(origin_tag.to_string()),
        )?;
        if let (Some(tool), Some(args)) = (run.tool.as_deref(), run.evidence_args.as_ref())
            && tool.evidence_enabled()
            && let Err(error) = record_evidence(
                self.env.core,
                tool,
                &run.call,
                args,
                evidence_output,
                run.result.is_error,
                run.result.details.as_ref(),
                &entry_id,
                duration_ms,
            )
        {
            tracing::warn!(%error, tool = run.call.name, "evidence entry was not recorded");
        }
        Ok(tool_result)
    }

    /// Fold the entries and flags a tool put in `details` into the batch:
    /// session entries, end-turn, thread split, and change accounting.
    pub(super) fn apply_details(
        &mut self,
        ctx: &crate::tools::ToolContext,
        run: &CallRun,
        tool_result: &ToolResult,
    ) -> (bool, bool) {
        let mut verified_ok = false;
        let mut changed = false;
        if let Some(details) = &tool_result.details {
            // A requested or denied review is not proof. Record the successful
            // working-tree result in batch order, interleaved with fs-change.
            if run.call.name == "review"
                && !tool_result.is_error
                && details.get("staged").and_then(Value::as_bool) == Some(false)
                && let Some(findings) = details.get("findings").and_then(Value::as_u64)
            {
                self.state
                    .deferred
                    .push(CustomData::new("review-result").with("findings", findings));
            }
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
                        self.state.plan_present = true;
                        self.state.batch_plan_derived = Some(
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
                            self.state.inferred_mutations += 1;
                            if !from_bash {
                                self.state.inferred_files.insert(path.to_string());
                                if !self.state.batch_files.iter().any(|file| file == path) {
                                    self.state.batch_files.push(path.to_string());
                                }
                            }
                        }
                    }
                    self.state.deferred.push(custom);
                }
            }
            if details.get("end_turn").and_then(|v| v.as_bool()) == Some(true) {
                self.state.end_turn = true;
            }
            if details.get("thread_split").and_then(|v| v.as_bool()) == Some(true) {
                self.state.thread_split = Some(ThreadSplit {
                    kickoff: details
                        .get("kickoff")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                });
                self.state.end_turn = true;
            }
        }
        if !tool_result.is_error
            && mutates_workspace(&run.call.name)
            && let Some(path) = &run.args_path
        {
            // A write to a path outside the session directory (including a
            // temporary root) is scratch: it neither counts as progress nor
            // clears the loop guard's counts.
            changed = ctx
                .resolve(path)
                .map(|resolved| inside_workspace(&ctx.cwd, &resolved))
                .unwrap_or(false);
            self.state.inferred_mutations += 1;
            let display = if run.repaired.is_some() {
                display_path(&ctx.cwd, &ctx.cwd.join(path))
            } else {
                path.clone()
            };
            let ordered = ctx
                .resolve(path)
                .map(|resolved| display_path(&ctx.cwd, &resolved))
                .unwrap_or_else(|_| display.clone());
            // The same spelling the session facts use, so `./a.rs` and `a.rs`
            // count as one file.
            self.state.inferred_files.insert(ordered.clone());
            if !self.state.batch_files.contains(&ordered) {
                self.state.batch_files.push(ordered);
            }
            self.state
                .deferred
                .push(crate::tools::undo::fs_change_entry(
                    display,
                    tool_result.details.as_ref(),
                ));
        }
        (verified_ok, changed)
    }

    /// Record the outcome in the progress ledger and the loop guard.
    pub(super) fn record_progress(
        &mut self,
        ctx: &crate::tools::ToolContext,
        run: &CallRun,
        tool_result: &ToolResult,
        changed: bool,
        verified_ok: bool,
    ) {
        let family = tool_family(&run.call.name, &run.raw);
        let details = tool_result.details.as_ref();
        let entries: &[Value] = details
            .and_then(|details| details.get("session"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut changes = Vec::new();
        for entry in entries {
            if entry.get("kind").and_then(Value::as_str) == Some("fs-change")
                && let Some(path) = entry.get("path").and_then(Value::as_str)
                && let Some(file) = workspace_file_change(ctx, entry, path)
            {
                changes.push(file);
            }
        }
        if changed
            && !tool_result.is_error
            && matches!(run.call.name.as_str(), "write" | "edit" | "patch" | "undo")
            && let Some(details) = details
            && let Some(path) = details
                .get("path")
                .and_then(Value::as_str)
                .or(run.args_path.as_deref())
            && let Some(file) = workspace_file_change(ctx, details, path)
        {
            changes.push(file);
        }
        let verification = if verified_ok {
            entries.iter().find_map(|entry| {
                let payload = entry.as_object()?;
                (entry.get("kind").and_then(Value::as_str) == Some("verify-result")
                    && crate::session::Session::counts_as_project_verify(payload)
                    && entry.get("passed").and_then(Value::as_bool) == Some(true))
                .then(|| Verification {
                    tree: entry.get("tree").and_then(Value::as_str),
                    steps: entry
                        .get("steps")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                })
            })
        } else {
            None
        };
        // The uncapped result: a capped preview names a fresh `out-N` artifact
        // each time, which would make a repeated read look new.
        let event = self.env.progress.record_tool_result(
            &ctx.cwd,
            ToolOutcome {
                family: &family,
                arguments: &run.raw,
                result: &run.result.content,
                is_error: tool_result.is_error,
                changed_file: changed,
                changes: &changes,
                verification,
            },
        );
        if let Some((_, reason)) = &self.state.guard_trip
            && !self.state.loop_recorded
        {
            // The loop guard is certain: it spends the idle budget at once, and
            // the ledger's one stop rule pivots or ends the turn.
            self.state.loop_recorded = true;
            self.env.progress.record_loop(format!(
                "{reason} The next step should use a different approach."
            ));
        }
        if matches!(event, ProgressEvent::Changed | ProgressEvent::Verified) {
            // A file change, a passing verification, or a workspace that moved
            // under an idle streak is real progress; the loop guard must not
            // count calls from before it.
            self.env.loop_guard.record_progress();
        }
    }
}
