//! Hunk review of the mutations a batch captured before they touch the disk.

use serde_json::json;

use crate::context;
use crate::session::CustomData;
use crate::tools::{ToolResult, display_path};

use super::batch::{Batch, BufferedCall};
use super::support::{append_tool_result, arguments_raw, inside_workspace, preview_block};
use super::{AgentEvent, hook_env};
use crate::agent::limits::{FileChange, ProgressEvent, ToolOutcome, tool_family};

/// The committed outcome of one hunk review, shared by every call it covered.
pub(super) struct ReviewedSet {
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
    workspace_changes: Vec<(std::path::PathBuf, Option<String>)>,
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
        let mut workspace_changes = Vec::new();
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
                        let after = outcome.final_content.as_ref().map(|final_content| {
                            // Hash the bytes that land on disk, encoding
                            // included, so undo and rewind compare the file.
                            let bytes =
                                crate::tools::encoding::encode(final_content, write.encoding)
                                    .unwrap_or_else(|| final_content.as_bytes().to_vec());
                            crate::tools::undo::content_hash(&bytes)
                        });
                        if let Some(hash) = &after {
                            final_hashes.push(hash.clone());
                        }
                        if outcome.changed && inside_workspace(&ctx.cwd, &write.path) {
                            workspace_changes.push((write.path.clone(), after));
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
            workspace_changes,
        }
    }
}

impl Batch<'_> {
    /// Apply a batch of captured mutations after the frontend's hunk review.
    /// Asks which hunks to keep, writes the accepted ones atomically, then
    /// appends the final tool results and events, records the decisions in the
    /// session, and reports rejected ranges in the tool result the model sees.
    pub(super) async fn review_buffered(
        &mut self,
        ctx: &crate::tools::ToolContext,
        reviewer: &std::sync::Arc<dyn crate::tools::hunk::HunkReviewer>,
    ) -> anyhow::Result<()> {
        if self.buffered.is_empty() {
            return Ok(());
        }
        let calls = std::mem::take(&mut self.buffered);
        let mut reviewed = self.commit_review(ctx, reviewer, &calls).await;
        for (index, call) in calls.iter().enumerate() {
            self.deliver_reviewed_call(ctx, call, index, &mut reviewed)
                .await?;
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
        self.state.deferred.push(entry);
        Ok(())
    }

    /// Ask the reviewer and commit the accepted hunks in one atomic write.
    pub(super) async fn commit_review(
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
                    cancel: self.env.cancel.clone(),
                })
                .await
        };
        let decision = if self.env.cancel.is_cancelled() {
            crate::tools::hunk::HunkDecision::reject_all(total_hunks)
        } else {
            decision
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
    pub(super) async fn deliver_reviewed_call(
        &mut self,
        ctx: &crate::tools::ToolContext,
        call: &BufferedCall,
        index: usize,
        reviewed: &mut ReviewedSet,
    ) -> anyhow::Result<()> {
        let ReviewedCall {
            mut result,
            changed,
            final_hashes,
            workspace_changes,
        } = reviewed.apply_to(ctx, call, index);

        // The call ran against the capture and its hunks have now landed (or
        // been rejected): run post_tool exactly as for an unreviewed call.
        let post = crate::hooks::post_tool(
            &hook_env(self.env.core),
            &call.call.name,
            &call.args,
            &result.content,
            result.is_error,
            call.started.elapsed().as_millis() as u64,
        )
        .await;
        for warning in &post.warnings {
            let _ = self
                .env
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
            let _ = self.env.tx.send(AgentEvent::Notice(message.clone()));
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
        if self.state.batch_chars + capped.content.chars().count() > ctx.caps.batch {
            match ctx.artifacts.write(&text) {
                Ok(artifact) => {
                    capped.content = crate::context::archive::archived_batch_preview(
                        &text,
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
        self.state.batch_chars += capped.content.chars().count();
        let mut tool_result = ToolResult {
            content: capped.content.clone(),
            is_error: result.is_error,
            details: result.details.clone(),
        };
        // The reviewed hunk landed; its `fs-change` is written below. Keep
        // the same obligation on the result in case that write fails.
        super::results::mark_verify_required(&mut tool_result, self.plan_verify, changed);
        append_tool_result(
            &self.env.core.session,
            &call.call,
            &tool_result,
            capped.artifact.clone(),
            Some(crate::provenance::tool_tag(&call.call.name)),
        )?;

        let write_path = call
            .writes
            .first()
            .map(|write| write.path.as_path())
            .unwrap_or(ctx.cwd.as_path());
        let display = display_path(&ctx.cwd, write_path);
        if changed {
            self.state.inferred_mutations += 1;
            self.state.inferred_files.insert(display.clone());
            let mut details = result.details.clone().unwrap_or_else(|| json!({}));
            if let Some(object) = details.as_object_mut() {
                if let Some(hash) = final_hashes.first() {
                    object.insert("after_sha256".into(), json!(hash));
                }
                object.insert("path".into(), json!(display));
            }
            self.state
                .deferred
                .push(crate::tools::undo::fs_change_entry(
                    display.clone(),
                    Some(&details),
                ));
            if let Some(write) = call.writes.first() {
                crate::tools::write::record_own_write(ctx, &write.path);
            }
        }
        self.commit_details(true)?;
        let raw = arguments_raw(&call.call.arguments);
        let family = tool_family(&call.call.name, &raw);
        let changes: Vec<_> = workspace_changes
            .iter()
            .map(|(path, after)| FileChange {
                path: path.clone(),
                after: after.as_deref(),
            })
            .collect();
        let event = self.env.progress.record_tool_result(
            &ctx.cwd,
            ToolOutcome {
                family: &family,
                arguments: &raw,
                result: &tool_result.content,
                is_error: tool_result.is_error,
                changed_file: changed,
                changes: &changes,
                verification: None,
            },
        );
        if matches!(event, ProgressEvent::Changed | ProgressEvent::Verified) {
            self.env.loop_guard.record_progress();
        }
        let _ = self.env.tx.send(AgentEvent::ToolFinished {
            call_id: call.call.id.clone(),
            name: call.call.name.clone(),
            is_error: tool_result.is_error,
            duration_ms: call.started.elapsed().as_millis() as u64,
            preview: preview_block(crate::text::tool_body(&tool_result.content)),
            artifact: capped.artifact,
        });
        Ok(())
    }
}
