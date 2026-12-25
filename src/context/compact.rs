//! Compaction summaries, built from session entries. The one part a model
//! writes is the optional findings note, which is labelled as such.

use crate::context::budget::TokenBudget;
use crate::session::{CompactionSource, CustomData, Entry, EntryKind, Session, ToolResultData};
use crate::text::one_line;

/// Upper bound for a summary, kept for large windows.
pub const COMPACTION_BUDGET_CHARS: usize = 4500;
/// Floor so a tiny window still gets a usable summary.
pub const COMPACTION_BUDGET_MIN_CHARS: usize = 1200;
/// A summary may never take more than this share of the usable prompt.
pub const COMPACTION_MAX_PERCENT: usize = 40;
pub const LAST_INSTRUCTION_CHARS: usize = 600;
/// Upper bound for the findings note. It comes on top of the summary target,
/// so a note never displaces recorded facts.
pub const NOTE_MAX_CHARS: usize = 1500;
/// Share of the usable prompt (percent) an automatic compaction may keep as
/// the verbatim recent exchange.
pub const TAIL_MAX_PERCENT: usize = 20;
/// Prefix of every message the harness writes into the user role (gate
/// continuations, output-recovery nudges). The prefix alone distinguishes
/// these messages only in legacy sessions without provenance.
pub const HARNESS_PREFIX: &str = "[totality]";
/// The prefix harness messages carried before 0.3, still found in older
/// sessions.
pub const LEGACY_HARNESS_PREFIX: &str = "[localharness]";

/// Whether a user-role message was written by the harness, not the user.
pub fn is_harness_message(content: &str) -> bool {
    let content = content.trim_start();
    content.starts_with(HARNESS_PREFIX) || content.starts_with(LEGACY_HARNESS_PREFIX)
}

/// Window-derived summary limits: a third of the usable prompt characters,
/// clamped, plus the hard 40% ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryBudget {
    pub target_chars: usize,
    pub max_chars: usize,
}

pub fn summary_budget(budget: &TokenBudget) -> SummaryBudget {
    let usable_chars = budget.chars_for(budget.usable_prompt());
    SummaryBudget {
        target_chars: (usable_chars / 3)
            .clamp(COMPACTION_BUDGET_MIN_CHARS, COMPACTION_BUDGET_CHARS),
        max_chars: (usable_chars * COMPACTION_MAX_PERCENT / 100).max(1),
    }
}

impl From<usize> for SummaryBudget {
    /// A fixed character budget with no hard ceiling, for callers that already
    /// computed their own limit.
    fn from(target_chars: usize) -> Self {
        Self {
            target_chars,
            max_chars: usize::MAX,
        }
    }
}

impl From<&TokenBudget> for SummaryBudget {
    fn from(budget: &TokenBudget) -> Self {
        summary_budget(budget)
    }
}

#[derive(Debug, Clone, Default)]
pub struct FindingSummary {
    pub open: usize,
    pub high: usize,
    pub other: usize,
}

#[derive(Debug, Clone)]
pub struct CompactionSummary {
    pub summary: String,
    pub tokens_before: u64,
    /// The entry and call behind each action the summary cites.
    pub sources: Vec<CompactionSource>,
    /// The findings note the summary shows, new or carried.
    pub note: Option<String>,
}

#[derive(Default)]
struct ThreadInfo {
    title: Option<String>,
    objective: Option<String>,
    constraints: Vec<String>,
    files: Vec<String>,
    done: Vec<String>,
    open: Vec<String>,
    facts: Vec<String>,
}

/// Character budget for the verbatim tail of an automatic compaction.
pub fn tail_budget(budget: &TokenBudget) -> usize {
    budget.chars_for(budget.usable_prompt()) * TAIL_MAX_PERCENT / 100
}

/// The first entry of the most recent exchange that fits in `max_chars`,
/// for a compaction to keep verbatim after its summary.
///
/// Without a tail, a compaction in the middle of a run leaves the model a
/// summary and nothing it just read, so it re-reads files and re-runs
/// commands. The tail starts on a user or assistant entry, holds every tool
/// result with its call, and comes only from after the latest compaction.
/// Without an earlier compaction it never covers the whole context (that
/// would compact nothing); after one it may keep everything since, because
/// the earlier summary is still folded away (the loop compacts again without
/// a tail if that leaves the context over budget).
pub fn recent_tail_start(session: &Session, max_chars: usize) -> Option<String> {
    let branch = session.branch_entries();
    let after = branch
        .iter()
        .rposition(|entry| entry.is_compaction())
        .map_or(0, |pos| pos + 1);
    let body = &branch[after..];
    let first_allowed = usize::from(after == 0);
    let first_message = body
        .iter()
        .position(|entry| matches!(entry.kind, EntryKind::User(_) | EntryKind::Assistant(_)))?;
    let mut used = 0usize;
    let mut start = None;
    for (index, entry) in body.iter().enumerate().rev() {
        if !entry.replay_in_compacted_tail() {
            continue;
        }
        used += entry_char_len(entry);
        if used > max_chars {
            break;
        }
        if index >= first_message + first_allowed
            && matches!(entry.kind, EntryKind::User(_) | EntryKind::Assistant(_))
        {
            start = Some(index);
        }
    }
    let tail = &body[start?..];
    let calls: std::collections::HashSet<&str> = tail
        .iter()
        .filter_map(|entry| entry.assistant())
        .flat_map(|assistant| assistant.tool_calls.as_deref().unwrap_or_default())
        .map(|call| call.id.as_str())
        .collect();
    let paired = tail.iter().all(|entry| match &entry.kind {
        EntryKind::ToolResult(result) => calls.contains(result.call_id.as_str()),
        _ => true,
    });
    paired.then(|| tail[0].id.clone())
}

/// Build a compaction summary for the active branch.
pub fn build_summary(
    session: &Session,
    findings: Option<&FindingSummary>,
    budget: impl Into<SummaryBudget>,
) -> CompactionSummary {
    build_summary_keeping(session, findings, None, budget, None)
}

/// Build a compaction summary for a compaction that keeps the entries from
/// `keep_from` verbatim. Actions and the last instruction come only from
/// before the kept range: the model sees the rest as they were.
///
/// `note` is what the model wrote about its findings for this compaction.
/// Without one, the note of the previous compaction is carried forward: the
/// entries it was written from are gone from the context.
pub fn build_summary_keeping(
    session: &Session,
    findings: Option<&FindingSummary>,
    note: Option<&str>,
    budget: impl Into<SummaryBudget>,
    keep_from: Option<&str>,
) -> CompactionSummary {
    let budget = budget.into();
    let branch = session.branch_entries();
    let kept_at = keep_from.and_then(|id| branch.iter().position(|entry| entry.id == id));
    let summarized = &branch[..kept_at.unwrap_or(branch.len())];
    let latest = branch
        .iter()
        .rposition(|entry| user_instruction(entry).is_some());
    let carried = branch.iter().rev().find_map(|entry| match &entry.kind {
        EntryKind::Compaction(compaction) => Some(compaction.note.as_deref()),
        _ => None,
    });
    let shown_note = note.or(carried.flatten());
    let task_start = latest.unwrap_or(0);
    let current = &branch[task_start..];
    let thread = thread_info(session, current);
    let summarized_task = summarized.get(task_start..).unwrap_or_default();
    // Hash a cited file once per summary, even when multiple ranges and
    // action receipts point to it. Never carry these values to the next
    // assembly: edits between turns must still invalidate the source.
    let mut digests = SummaryDigests::default();
    let (reads, failed_reads, read_sources) = recent_reads(session, summarized_task, &mut digests);
    let observation = summarized_task
        .iter()
        .rev()
        // A reply the repetition guard stopped would restart the loop.
        .filter(|entry| entry.replay_in_compacted_tail())
        .filter_map(|entry| entry.assistant())
        .filter_map(|a| a.content.as_deref())
        .map(crate::agent::output::strip_reasoning_markup)
        .find(|text| !text.trim().is_empty())
        .map(|text| one_line(text.trim(), 280));
    let changed = changed_files(&branch);
    let verify = verify_status(&branch);
    let (actions, mut sources) = last_actions(session, summarized, &mut digests);
    // The latest instruction, unless the kept range already shows it.
    let instruction = latest
        .filter(|&index| kept_at.is_none_or(|kept| index < kept))
        .and_then(|index| user_instruction(branch[index]));
    let earlier = latest
        .map(|index| earlier_brief(&branch, index, kept_at))
        .unwrap_or_default();

    let latest_text = latest.and_then(|index| user_instruction(branch[index]));
    let brief_title = earlier.first().copied().or(latest_text);
    let mut title = thread
        .title
        .clone()
        .or_else(|| {
            brief_title
                .and_then(|text| text.trim().lines().next())
                .map(str::to_string)
        })
        .unwrap_or_else(|| session.title())
        .trim()
        .to_string();
    if title.is_empty() {
        title = "main".into();
    }
    let title = one_line(&title, 100);
    let objective = thread
        .objective
        .clone()
        .or_else(|| latest_text.map(str::to_string))
        .unwrap_or_else(|| session.title());
    let objective = one_line(objective.trim(), 400);

    // What this compaction replaces: the current context, not the whole
    // branch with every earlier compaction's history.
    let tokens_before: u64 = session
        .context_path()
        .iter()
        .map(|entry| entry_char_len(entry))
        .sum::<usize>()
        .div_ceil(4) as u64;

    let last_instruction = instruction.unwrap_or_default().trim();

    let compose = |actions_kept: bool,
                   facts_kept: bool,
                   list_limit: usize,
                   instruction_chars: usize,
                   earlier_chars: usize,
                   minimal: bool| {
        let mut out = String::new();
        out.push_str("[totality] deterministic compaction\n\n");
        out.push_str(&format!("## Active thread T1 - {title}\n"));
        if !objective.is_empty() {
            out.push_str(&format!("objective: {objective}\n"));
        }
        if !minimal && !thread.constraints.is_empty() {
            out.push_str(&format!("constraints: {}\n", thread.constraints.join("; ")));
        }
        if !minimal {
            let files: Vec<&str> = changed
                .iter()
                .map(|s| s.as_str())
                .chain(thread.files.iter().map(|s| s.as_str()))
                .collect::<Vec<_>>();
            if !files.is_empty() {
                out.push_str(&format!(
                    "files: {}\n",
                    join_limited(&files, list_limit.max(6))
                ));
            }
            if !thread.done.is_empty() {
                out.push_str(&format!(
                    "done: {}\n",
                    join_limited_str(&thread.done, list_limit)
                ));
            }
        }
        if !thread.open.is_empty() {
            out.push_str(&format!(
                "open: {}\n",
                join_limited_str(&thread.open, list_limit)
            ));
        }
        if !minimal && facts_kept && !thread.facts.is_empty() {
            out.push_str(&format!(
                "facts: {}\n",
                join_limited_str(&thread.facts, list_limit)
            ));
        }
        if !minimal && !changed.is_empty() {
            out.push_str("\n## Repo\n");
            out.push_str(&format!("changed: {}\n", join_limited_str(&changed, 12)));
            if let Some((passed, ago)) = &verify {
                out.push_str(&format!(
                    "verify: {} ({} entries ago)\n",
                    if *passed { "passed" } else { "failed" },
                    ago
                ));
            }
        }
        if !minimal
            && let Some(findings) = findings
            && findings.open > 0
        {
            out.push_str("\n## Findings\n");
            out.push_str(&format!(
                "{} open ({} high, {} medium)",
                findings.open, findings.high, findings.other
            ));
            out.push('\n');
        }
        if earlier_chars > 0 && !earlier.is_empty() {
            out.push_str("\n## Earlier user brief (latest instruction takes precedence)\n");
            for text in &earlier {
                out.push_str(&brief_excerpt(text, earlier_chars));
                out.push('\n');
            }
        }
        if !last_instruction.is_empty() {
            out.push_str("\n## Last instruction (verbatim)\n");
            // Whole and unflattened when it fits: it is the one thing the
            // model must not lose. Clipped only as a last resort.
            if last_instruction.chars().count() <= instruction_chars {
                out.push_str(last_instruction);
            } else {
                out.push_str(&one_line(last_instruction, instruction_chars));
            }
            out.push('\n');
        }
        if !minimal && actions_kept {
            if !reads.is_empty() {
                out.push_str(&format!("\nread (tool ranges): {}\n", reads.join(", ")));
            }
            if !failed_reads.is_empty() {
                out.push_str(&format!("\nread (failed): {}\n", failed_reads.join(", ")));
            }
            if note.is_none()
                && let Some(observation) = &observation
            {
                out.push_str(&format!(
                    "prior assistant observation (unverified): {observation}\n"
                ));
            }
        }
        if !minimal && actions_kept && !actions.is_empty() {
            out.push_str("\n## Last actions\n");
            for action in actions.iter().take(5) {
                out.push_str(action);
                out.push('\n');
            }
        }
        if kept_at.is_some() {
            out.push_str("\n## Recent exchange\nkept verbatim below; continue from it.\n");
        }
        out.truncate(out.trim_end().len());
        out
    };

    // Drop detail before clipping the instruction: actions, facts, long
    // lists, and only then the instruction itself.
    const WHOLE: usize = usize::MAX;
    let fitting = [
        (true, true, usize::MAX, WHOLE, WHOLE),
        (false, true, usize::MAX, WHOLE, WHOLE),
        (false, false, usize::MAX, WHOLE, WHOLE),
        (false, false, 3, WHOLE, WHOLE),
        (false, false, 3, WHOLE, LAST_INSTRUCTION_CHARS),
        (false, false, 3, LAST_INSTRUCTION_CHARS, 300),
        (false, false, 3, 300, 160),
    ];
    let mut summary = String::new();
    for (actions_kept, facts_kept, list_limit, instruction_chars, earlier_chars) in fitting {
        summary = compose(
            actions_kept,
            facts_kept,
            list_limit,
            instruction_chars,
            earlier_chars,
            false,
        );
        if summary.chars().count() <= budget.target_chars {
            break;
        }
    }
    // The hard postcondition: never let the summary take more than 40% of the
    // usable prompt. Drop the earlier brief before risking loss of the
    // latest user instruction.
    for (list_limit, instruction_chars, earlier_chars) in
        [(3, WHOLE, 300), (3, 300, 160), (1, 120, 0)]
    {
        if summary.chars().count() <= budget.max_chars {
            break;
        }
        summary = compose(
            false,
            false,
            list_limit,
            instruction_chars,
            earlier_chars,
            true,
        );
    }
    if summary.chars().count() > budget.max_chars {
        summary = one_line(&summary, budget.max_chars);
    }
    // Fit the recorded summary first, then add the note on top only where
    // the hard ceiling still has room. A note never displaces facts or
    // actions; if it cannot fit whole it is left out of this summary.
    let heading = if note.is_some() {
        "## Findings note (written by the model, unverified)"
    } else {
        "## Findings note (written by the model before an earlier compaction, unverified)"
    };
    let included_note = shown_note.filter(|text| {
        let block = 1 + heading.chars().count() + 1 + text.chars().count();
        summary.chars().count() + block <= budget.max_chars
    });
    if let Some(text) = included_note {
        summary.push('\n');
        summary.push_str(heading);
        summary.push('\n');
        summary.push_str(text);
    }

    if summary
        .lines()
        .any(|line| line.starts_with("read (tool ranges): "))
    {
        for source in read_sources {
            if !sources
                .iter()
                .any(|other| other.entry == source.entry && other.path == source.path)
            {
                sources.push(source);
            }
        }
    }
    CompactionSummary {
        summary,
        tokens_before,
        sources,
        note: included_note.map(str::to_string),
    }
}

fn thread_info(session: &Session, current_task: &[&Entry]) -> ThreadInfo {
    let mut info = ThreadInfo::default();
    if let Some(entry) = session.latest_custom_on_path("thread-state")
        && let EntryKind::Custom(custom) = &entry.kind
    {
        info.title = custom
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        info.objective = custom
            .payload
            .get("objective")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        for key in ["constraints", "facts"] {
            if let Some(values) = custom.payload.get(key).and_then(|v| v.as_array()) {
                let target = if key == "constraints" {
                    &mut info.constraints
                } else {
                    &mut info.facts
                };
                *target = values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
            }
        }
        if let Some(open) = custom.payload.get("open").and_then(|v| v.as_str()) {
            info.open.push(open.to_string());
        }
    }
    if let Some(entry) = current_task
        .iter()
        .rev()
        .find(|entry| matches!(&entry.kind, EntryKind::Custom(c) if c.kind == "todo-state"))
        && let EntryKind::Custom(custom) = &entry.kind
        && let Some(tasks) = custom.payload.get("tasks").and_then(|v| v.as_array())
    {
        for task in tasks {
            let status = task
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending");
            let content = task.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if content.is_empty() {
                continue;
            }
            if status == "completed" {
                info.done.push(content.to_string());
            } else {
                info.open.push(content.to_string());
            }
        }
    }
    info
}

fn changed_files(branch: &[&Entry]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for entry in branch {
        if let EntryKind::Custom(custom) = &entry.kind
            && custom.kind == "fs-change"
            && let Some(path) = custom.payload.get("path").and_then(|v| v.as_str())
            && !files.iter().any(|f| f == path)
        {
            files.push(path.to_string());
        }
    }
    files
}

fn verify_status(branch: &[&Entry]) -> Option<(bool, usize)> {
    for (index, entry) in branch.iter().enumerate().rev() {
        if let EntryKind::Custom(custom) = &entry.kind {
            if matches!(custom.kind.as_str(), "fs-change" | "verify-stale") {
                return None;
            }
            if custom.kind != "verify-result"
                || !crate::session::Session::counts_as_project_verify(&custom.payload)
            {
                continue;
            }
            let passed = custom
                .payload
                .get("passed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            return Some((passed, branch.len() - 1 - index));
        }
    }
    None
}

/// Use recorded provenance when present; only pre-provenance sessions need
/// the old prefix convention. A human may type either prefix literally.
fn user_instruction(entry: &Entry) -> Option<&str> {
    let EntryKind::User(user) = &entry.kind else {
        return None;
    };
    match entry.provenance.as_deref() {
        Some(crate::provenance::USER) => Some(&user.content),
        None if !is_harness_message(&user.content) => Some(&user.content),
        _ => None,
    }
}

/// User entries have no task relationship; carry an earlier brief only
/// when the latest message explicitly reads as an addendum. Unknown forms
/// start a fresh task rather than reactivating older instructions.
fn is_addendum(text: &str) -> bool {
    let lower = text.trim_start().to_lowercase();
    [
        "also ",
        "also, ",
        "additionally ",
        "additionally, ",
        "and ",
        "também ",
        "também, ",
        "além disso ",
        "além disso, ",
        "e também ",
        "además ",
        "además, ",
        "y también ",
        "en plus ",
        "de plus ",
        "de plus, ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Carry at most three linked instructions, stopping at a standalone brief,
/// workflow step or explicit thread split. Do not widen the scope of todos,
/// read ranges or observations.
fn earlier_brief<'a>(branch: &[&'a Entry], latest: usize, kept_at: Option<usize>) -> Vec<&'a str> {
    let mut carry = user_instruction(branch[latest]).is_some_and(is_addendum);
    let mut earlier = Vec::new();
    for (index, entry) in branch[..latest].iter().enumerate().rev() {
        if !carry || earlier.len() == 3 {
            break;
        }
        if matches!(&entry.kind, EntryKind::Custom(c) if c.kind == super::WORKFLOW_STEP_ENTRY)
            || matches!(&entry.kind, EntryKind::Compaction(c) if c.reason == "thread_split")
        {
            break;
        }
        if let Some(text) = user_instruction(entry).map(str::trim) {
            if text.is_empty() {
                continue;
            }
            carry = is_addendum(text);
            if kept_at.is_none_or(|kept| index < kept) {
                earlier.push(text);
            }
        }
    }
    earlier.reverse();
    earlier
}

/// Preserve both the opening objective and ending constraints when the full
/// brief cannot fit; visibly mark the omitted middle.
fn brief_excerpt(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    if limit < 5 {
        return crate::text::clip(text, limit);
    }
    let head = (limit - 3) / 2;
    let tail = limit - 3 - head;
    let suffix_start = text.char_indices().rev().nth(tail - 1).unwrap().0;
    let prefix: String = text.chars().take(head).collect();
    format!("{prefix} … {}", &text[suffix_start..])
}

/// Files one summary lists as read, and ranges listed per file.
const READ_FILES: usize = 8;
const READ_RANGES: usize = 6;

/// Completed reads from this task, using the lines actually returned, not
/// the requested limits. A file read in chunks is one item with its joined
/// ranges, so paging through a long file cannot push every other file (or
/// its own first pages) off the list. Never copy file contents into the
/// summary.
fn recent_reads(
    session: &Session,
    entries: &[&Entry],
    digests: &mut SummaryDigests,
) -> (Vec<String>, Vec<String>, Vec<CompactionSource>) {
    // Most recently read file first.
    let mut files: Vec<(&str, Vec<(u64, u64)>)> = Vec::new();
    let mut failed: Vec<&str> = Vec::new();
    let mut sources = Vec::new();
    let cwd = session.header().map(|h| std::path::PathBuf::from(&h.cwd));
    for entry in entries.iter().rev() {
        let EntryKind::ToolResult(result) = &entry.kind else {
            continue;
        };
        let shown = shown_ranges(result);
        if shown.is_empty()
            || !session
                .tree
                .owner_of_result(&entry.id)
                .and_then(|id| session.tree.get(&id))
                .and_then(|e| e.assistant())
                .and_then(|a| a.tool_calls.as_deref())
                .is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|c| c.id == result.call_id && c.name == "read")
                })
        {
            continue;
        }
        for path in read_failures(result) {
            if failed.len() < READ_FILES && !failed.contains(&path) {
                failed.push(path);
            }
        }
        for (path, start, end) in shown {
            if let Some((_, ranges)) = files.iter_mut().find(|(known, _)| *known == path) {
                ranges.push((start, end));
                continue;
            }
            if files.len() == READ_FILES {
                continue;
            }
            files.push((path, vec![(start, end)]));
            // All paths in a batched read share the receipt, but each needs a
            // separate baseline for stale-source detection.
            if let Some(cwd) = &cwd
                && std::path::Path::new(path).components().all(|p| {
                    matches!(
                        p,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
            {
                sources.push(CompactionSource {
                    entry: entry.id.clone(),
                    call_id: result.call_id.clone(),
                    tool: "read".into(),
                    path: Some(path.to_owned()),
                    sha256: digests.get(cwd.join(path)),
                });
            }
        }
    }
    let reads = files
        .into_iter()
        .map(|(path, ranges)| format!("{}:{}", one_line(path, 160), joined_ranges(ranges)))
        .collect();
    let failed = failed.into_iter().map(|path| one_line(path, 160)).collect();
    (reads, failed, sources)
}

/// Paths in a mixed read batch that failed and have no range in the summary.
fn read_failures(result: &ToolResultData) -> Vec<&str> {
    let Some(details) = result.details.as_ref().filter(|_| !result.is_error) else {
        return Vec::new();
    };
    details
        .get("files")
        .and_then(|files| files.as_array())
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(details))
        .iter()
        .filter(|file| file.get("error").is_some())
        .filter_map(|file| file["path"].as_str())
        .collect()
}

/// The `(path, start, end)` line ranges a successful `read` put in context.
fn shown_ranges(result: &ToolResultData) -> Vec<(&str, u64, u64)> {
    let Some(details) = result.details.as_ref().filter(|_| !result.is_error) else {
        return Vec::new();
    };
    details
        .get("files")
        .and_then(|files| files.as_array())
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(details))
        .iter()
        .filter_map(|file| {
            Some((
                file["path"].as_str()?,
                file["start"].as_u64()?,
                file["end"].as_u64()?,
            ))
        })
        .collect()
}

/// Sort ranges, join the ones that overlap or touch, and print them as
/// `1-300,420-480`.
fn joined_ranges(mut ranges: Vec<(u64, u64)>) -> String {
    ranges.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        match joined.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => joined.push((start, end)),
        }
    }
    let more = joined.len().saturating_sub(READ_RANGES);
    let mut text = joined
        .iter()
        .take(READ_RANGES)
        .map(|(start, end)| format!("{start}-{end}"))
        .collect::<Vec<_>>()
        .join(",");
    if more > 0 {
        text.push_str(&format!(" (+{more} more)"));
    }
    text
}

/// The one line of a result worth keeping. Command output ends with its
/// verdict (`test result: ok. 12 passed`); every other tool leads with it.
fn outcome_line<'a>(tool: &str, result: &'a ToolResultData) -> &'a str {
    let body = crate::text::tool_body(&result.content);
    let mut lines = body.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.clone().next().unwrap_or("");
    if !matches!(tool, "bash" | "verify" | "test") {
        return first;
    }
    // Harness notes and stream labels surround the output.
    lines
        .rfind(|line| {
            !line.starts_with(['[', '('])
                && !line.starts_with("note: ")
                && !matches!(*line, "stdout:" | "stderr:")
        })
        .unwrap_or(first)
}

/// The latest tool actions, newest first, each ending with the entry it
/// came from, and the source record behind each line.
fn last_actions(
    session: &Session,
    branch: &[&Entry],
    digests: &mut SummaryDigests,
) -> (Vec<String>, Vec<CompactionSource>) {
    // Each line with its entry and how often it occurred. A run stuck on one
    // call would otherwise fill the list with it and show it as the pattern.
    let mut actions: Vec<(String, &str, usize)> = Vec::new();
    let mut sources = Vec::new();
    let cwd = session
        .header()
        .map(|header| std::path::PathBuf::from(&header.cwd))
        .unwrap_or_default();
    for entry in branch.iter().rev() {
        if actions.len() >= 8 {
            break;
        }
        let EntryKind::ToolResult(result) = &entry.kind else {
            continue;
        };
        let Some(owner) = session.tree.owner_of_result(&entry.id) else {
            continue;
        };
        let Some(assistant) = session.tree.get(&owner).and_then(|e| e.assistant()) else {
            continue;
        };
        let Some(call) = assistant
            .tool_calls
            .as_ref()
            .and_then(|calls| calls.iter().find(|c| c.id == result.call_id))
        else {
            continue;
        };
        // Already listed with its line range.
        if call.name == "read" && !shown_ranges(result).is_empty() {
            continue;
        }
        // The most telling argument: a search's pattern over its directory.
        let argument = call
            .arguments
            .get("command")
            .or_else(|| call.arguments.get("pattern"))
            .or_else(|| call.arguments.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let status = if result.is_error { "error" } else { "ok" };
        let line = format!(
            "{}({}) -> {} {}",
            call.name,
            one_line(argument, 60),
            status,
            one_line(outcome_line(&call.name, result), 100),
        );
        if let Some((_, _, times)) = actions.iter_mut().find(|(known, _, _)| *known == line) {
            *times += 1;
            continue;
        }
        actions.push((line, &entry.id, 1));
        let path = call
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .filter(|path| !path.trim().is_empty())
            .map(str::to_string);
        let sha256 = path.as_deref().and_then(|path| digests.get(cwd.join(path)));
        sources.push(CompactionSource {
            entry: entry.id.clone(),
            call_id: result.call_id.clone(),
            tool: call.name.clone(),
            path,
            sha256,
        });
    }
    let actions = actions
        .into_iter()
        .map(|(line, entry, times)| match times {
            1 => format!("{line} [{entry}]"),
            _ => format!("{line} (x{times}) [{entry}]"),
        })
        .collect();
    (actions, sources)
}

#[derive(Default)]
struct SummaryDigests(std::collections::HashMap<std::path::PathBuf, Option<String>>);

impl SummaryDigests {
    fn get(&mut self, path: std::path::PathBuf) -> Option<String> {
        self.0
            .entry(path)
            .or_insert_with_key(|path| file_digest(path))
            .clone()
    }
}

/// SHA-256 of a file's bytes; `None` when it cannot be read.
fn file_digest(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    Some(
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Session entry kind for a recheck of the files a compaction cited.
pub const SOURCE_RECHECK_ENTRY: &str = "source-recheck";

/// Recheck the files the compaction at the head of the context cited.
///
/// Each cited file is hashed again and compared with the hash in force: the
/// one saved with the compaction, or the one a later recheck recorded. A
/// file that changed (or vanished) is reported once in the returned
/// `source-recheck` entry, which also records the new hash, so the same
/// change is never reported twice. `None` when nothing is stale.
pub fn recheck_sources(session: &Session, cwd: &std::path::Path) -> Option<CustomData> {
    let path = session.context_path();
    let head = path.first().filter(|entry| entry.is_compaction())?;
    let EntryKind::Compaction(compaction) = &head.kind else {
        return None;
    };
    // path -> hash in force (None: the file was missing).
    let mut known: std::collections::BTreeMap<String, Option<String>> =
        std::collections::BTreeMap::new();
    for source in &compaction.sources {
        if let Some(file) = &source.path {
            known.entry(file.clone()).or_insert(source.sha256.clone());
        }
    }
    if known.is_empty() {
        return None;
    }
    for entry in path.iter().skip(1) {
        if let EntryKind::Custom(custom) = &entry.kind
            && custom.kind == SOURCE_RECHECK_ENTRY
            && custom.payload.get("compaction").and_then(|v| v.as_str()) == Some(head.id.as_str())
            && let Some(items) = custom.payload.get("stale").and_then(|v| v.as_array())
        {
            for item in items {
                if let Some(file) = item.get("path").and_then(|v| v.as_str()) {
                    known.insert(
                        file.to_string(),
                        item.get("now").and_then(|v| v.as_str()).map(str::to_string),
                    );
                }
            }
        }
    }
    let mut stale = Vec::new();
    let mut lines = Vec::new();
    for (file, was) in &known {
        let now = file_digest(&cwd.join(file));
        if &now == was {
            continue;
        }
        let cited: Vec<&CompactionSource> = compaction
            .sources
            .iter()
            .filter(|source| source.path.as_deref() == Some(file.as_str()))
            .collect();
        let entries: Vec<&str> = cited.iter().map(|source| source.entry.as_str()).collect();
        let calls: Vec<&str> = cited.iter().map(|source| source.call_id.as_str()).collect();
        lines.push(format!(
            "{file} {} since the summary cited it [{}]; re-read it before relying on the summary",
            if now.is_some() { "changed" } else { "is gone" },
            entries.join(", ")
        ));
        stale.push(serde_json::json!({
            "path": file,
            "entries": entries,
            "calls": calls,
            "was": was,
            "now": now,
        }));
    }
    if stale.is_empty() {
        return None;
    }
    Some(
        CustomData::new(SOURCE_RECHECK_ENTRY)
            .with("compaction", head.id.as_str())
            .with("stale", stale)
            .with("text", lines.join("\n")),
    )
}

fn entry_char_len(entry: &Entry) -> usize {
    match &entry.kind {
        EntryKind::User(u) => {
            u.content.chars().count()
                + u.attachments
                    .iter()
                    .map(|attachment| attachment.content.chars().count())
                    .sum::<usize>()
        }
        EntryKind::Assistant(a) => {
            a.content.as_ref().map_or(0, |c| c.chars().count())
                + a.reasoning.as_ref().map_or(0, |r| r.chars().count())
                + a.tool_calls
                    .as_ref()
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|c| c.arguments.to_string().chars().count() + 16)
                            .sum()
                    })
                    .unwrap_or(0)
        }
        EntryKind::ToolResult(t) => t.content.chars().count(),
        EntryKind::Compaction(c) => c.summary.chars().count(),
        EntryKind::Error(e) => e.message.chars().count(),
        _ => 0,
    }
}

fn join_limited(items: &[&str], limit: usize) -> String {
    if items.len() <= limit {
        items.join(", ")
    } else {
        items[..limit].join(", ") + &format!(" … (+{} more)", items.len() - limit)
    }
}

fn join_limited_str(items: &[String], limit: usize) -> String {
    if items.len() <= limit {
        items.join("; ")
    } else {
        items[..limit].join("; ") + &format!(" … (+{} more)", items.len() - limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AssistantData, CustomData, ToolResultData, UserData};
    use serde_json::json;

    fn session(dir: &std::path::Path) -> Session {
        crate::context::test_session(dir, "http://127.0.0.1:8080")
    }

    fn fs_change(session: &mut Session, path: &str) {
        session
            .append(EntryKind::Custom(
                CustomData::new("fs-change").with("path", path),
            ))
            .unwrap();
    }

    fn read_call(session: &mut Session, id: &str, path: &str) {
        session
            .append(EntryKind::Assistant(AssistantData {
                tool_calls: Some(vec![crate::session::ToolCall {
                    id: id.into(),
                    name: "read".into(),
                    arguments: json!({ "path": path }),
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: id.into(),
                content: "1  fn main() {}".into(),
                is_error: false,
                details: None,
                artifact: None,
            }))
            .unwrap();
    }

    #[test]
    fn duplicate_citations_share_one_snapshot_but_the_next_summary_rechecks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repeated.txt");
        std::fs::write(&path, "old").unwrap();
        let mut digests = SummaryDigests::default();
        let old = digests.get(path.clone()).unwrap();
        std::fs::write(&path, "new").unwrap();
        assert_eq!(digests.get(path.clone()).unwrap(), old);
        assert_eq!(digests.0.len(), 1);
        assert_ne!(SummaryDigests::default().get(path).unwrap(), old);
    }

    #[test]
    fn actions_cite_their_entry_and_a_changed_file_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let mut session = session(dir.path());
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "look at main".into(),
            }))
            .unwrap();
        read_call(&mut session, "call_7", "main.rs");
        let summary = build_summary(&session, None, 4000);
        assert_eq!(summary.sources.len(), 1);
        let source = &summary.sources[0];
        assert_eq!(source.call_id, "call_7");
        assert_eq!(source.tool, "read");
        assert_eq!(source.path.as_deref(), Some("main.rs"));
        assert!(source.sha256.is_some());
        // The summary line names the entry it came from.
        assert!(
            summary.summary.contains(&format!("[{}]", source.entry)),
            "{}",
            summary.summary
        );
        session
            .append(EntryKind::Compaction(crate::session::CompactionData {
                summary: summary.summary.clone(),
                tokens_before: summary.tokens_before,
                reason: "auto".into(),
                thread_id: None,
                keep_from: None,
                sources: summary.sources.clone(),
                note: None,
            }))
            .unwrap();

        // Unchanged: nothing to report.
        assert!(recheck_sources(&session, dir.path()).is_none());

        std::fs::write(dir.path().join("main.rs"), "fn main() { edited() }\n").unwrap();
        let recheck = recheck_sources(&session, dir.path()).expect("stale");
        let text = recheck.payload["text"].as_str().unwrap();
        assert!(text.contains("main.rs changed"), "{text}");
        assert!(text.contains(&source.entry), "{text}");
        assert_eq!(recheck.payload["stale"][0]["calls"][0], "call_7");
        session.append(EntryKind::Custom(recheck)).unwrap();
        // Reported once: the recheck recorded the new hash.
        assert!(recheck_sources(&session, dir.path()).is_none());

        std::fs::remove_file(dir.path().join("main.rs")).unwrap();
        let gone = recheck_sources(&session, dir.path()).expect("gone");
        assert!(gone.payload["text"].as_str().unwrap().contains("is gone"));
    }

    /// One finished call with the result shape the loop records.
    fn call(
        session: &mut Session,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
        content: &str,
        details: serde_json::Value,
    ) {
        session
            .append(EntryKind::Assistant(AssistantData {
                tool_calls: Some(vec![crate::session::ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments,
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: id.into(),
                content: format!("[tool] {name} - x\n{content}"),
                is_error: false,
                details: Some(details),
                artifact: None,
            }))
            .unwrap();
    }

    #[test]
    fn a_file_read_in_pages_is_one_item_with_joined_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Audit both files.");
        let page = |session: &mut Session, id: &str, path: &str, start: u64, end: u64| {
            let details = json!({"path": path, "start": start, "end": end});
            call(session, id, "read", json!({"path": path}), "1  x", details);
        };
        page(&mut session, "first", "small.rs", 1, 40);
        for index in 0..12u64 {
            let start = index * 50 + 1;
            page(
                &mut session,
                &format!("p{index}"),
                "big.rs",
                start,
                start + 50,
            );
        }
        page(&mut session, "far", "big.rs", 900, 950);
        let summary = build_summary(&session, None, 4000);
        assert!(
            summary
                .summary
                .contains("read (tool ranges): big.rs:1-601,900-950, small.rs:1-40"),
            "{}",
            summary.summary
        );
        assert!(
            !summary.summary.contains("## Last actions"),
            "{}",
            summary.summary
        );
    }

    #[test]
    fn a_note_uses_spare_room_and_never_displaces_recorded_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Fix the parser.");
        call(
            &mut session,
            "b",
            "bash",
            json!({"command": "cargo test"}),
            "stdout:\ntest result: ok. 12 passed",
            json!({}),
        );
        let full = build_summary_keeping(&session, None, None, 100_000, None).summary;
        assert!(full.contains("## Last actions"), "{full}");
        let chars = full.chars().count();
        let limits = SummaryBudget {
            target_chars: chars + 20,
            max_chars: chars + 2000,
        };
        let note = "- parser.rs:3 parses input";
        let summary = build_summary_keeping(&session, None, Some(note), limits, None);
        assert!(
            summary.summary.contains("## Last actions"),
            "{}",
            summary.summary
        );
        assert!(summary.summary.starts_with(&full), "{}", summary.summary);
        assert!(summary.summary.ends_with(note), "{}", summary.summary);
        assert_eq!(summary.note.as_deref(), Some(note));
    }

    #[test]
    fn a_note_is_left_out_at_the_hard_ceiling_without_losing_details() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Fix the parser.");
        call(
            &mut session,
            "b",
            "bash",
            json!({"command": "cargo test"}),
            "stdout:\ntest result: ok. 12 passed",
            json!({}),
        );
        let full = build_summary_keeping(&session, None, None, 100_000, None).summary;
        let chars = full.chars().count();
        let limits = SummaryBudget {
            target_chars: chars,
            max_chars: chars + 20,
        };
        let note = "- parser.rs:3 parses input";
        let summary = build_summary_keeping(&session, None, Some(note), limits, None);
        assert!(
            summary.summary.contains("## Last actions"),
            "{}",
            summary.summary
        );
        assert_eq!(summary.summary, full);
        assert!(summary.summary.chars().count() <= limits.max_chars);
        assert!(!summary.summary.contains("## Findings note"));
        assert_eq!(summary.note, None);
    }

    #[test]
    fn a_partially_failed_read_batch_keeps_its_failure_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Audit both files.");
        call(
            &mut session,
            "batch",
            "read",
            json!({"paths": ["good.rs", "missing.rs"]}),
            "== good.rs (lines 1-4 of 4) ==\n1  fn main() {}",
            json!({"files": [
                {"path": "good.rs", "start": 1, "end": 4},
                {"path": "missing.rs", "error": "cannot read missing.rs: No such file"}
            ]}),
        );
        let summary = build_summary(&session, None, 4000).summary;
        assert!(
            summary.contains("read (tool ranges): good.rs:1-4"),
            "{summary}"
        );
        assert!(summary.contains("read (failed): missing.rs"), "{summary}");
    }

    #[test]
    fn actions_say_what_happened_not_the_result_header() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Fix the parser.");
        call(
            &mut session,
            "t",
            "bash",
            json!({"command": "cargo test"}),
            "stdout:\nrunning 12 tests\ntest result: ok. 12 passed\n[changed] Cargo.lock\nnote: call verify",
            json!({}),
        );
        call(
            &mut session,
            "g",
            "grep",
            json!({"pattern": "fn parse", "path": "src"}),
            "src/parser.rs:3:fn parse() {",
            json!({}),
        );
        let summary = build_summary(&session, None, 4000).summary;
        assert!(
            summary.contains("bash(cargo test) -> ok test result: ok. 12 passed ["),
            "{summary}"
        );
        assert!(
            summary.contains("grep(fn parse) -> ok src/parser.rs:3:fn parse() { ["),
            "{summary}"
        );
    }

    #[test]
    fn summary_contains_spec_sections() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Fix the parser bug and rerun tests");
        session
            .append(EntryKind::Assistant(AssistantData {
                content: None,
                tool_calls: Some(vec![crate::session::ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: json!({"command":"cargo test"}),
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: "call_1".into(),
                content: "PASS 42 tests".into(),
                is_error: false,
                details: None,
                artifact: None,
            }))
            .unwrap();
        fs_change(&mut session, "src/parser.rs");
        let summary = build_summary(
            &session,
            None,
            summary_budget(&TokenBudget::new(32_768, 4096)),
        );
        assert!(summary.summary.contains("## Active thread T1"));
        assert!(summary.summary.contains("objective: Fix the parser bug"));
        assert!(summary.summary.contains("src/parser.rs"));
        assert!(summary.summary.contains("## Last instruction"));
        assert!(summary.summary.contains("bash(cargo test)"));
        assert!(summary.tokens_before > 0);
    }

    fn user(session: &mut Session, text: impl Into<String>) -> String {
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: text.into(),
            }))
            .unwrap()
            .id
            .clone()
    }

    /// One assistant call and its result; returns the assistant entry id.
    fn step(session: &mut Session, id: &str, command: &str, output: &str) -> String {
        let entry = session
            .append(EntryKind::Assistant(AssistantData {
                content: None,
                tool_calls: Some(vec![crate::session::ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: json!({ "command": command }),
                }]),
                ..AssistantData::default()
            }))
            .unwrap();
        session
            .append(EntryKind::ToolResult(ToolResultData {
                call_id: id.into(),
                content: output.into(),
                is_error: false,
                details: None,
                artifact: None,
            }))
            .unwrap();
        entry.id.clone()
    }

    #[test]
    fn tail_starts_on_a_step_boundary_and_never_covers_everything() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "fix the build");
        let first_step = step(&mut session, "call_1", "cargo build", &"old ".repeat(400));
        let recent = step(&mut session, "call_2", "cargo test", "2 failed");
        // Room for the last step only: it starts at its assistant entry, so
        // the result travels with its call.
        assert_eq!(
            recent_tail_start(&session, 200).as_deref(),
            Some(recent.as_str())
        );
        // Room for everything: keeping it all would compact nothing.
        assert_eq!(
            recent_tail_start(&session, 100_000).as_deref(),
            Some(first_step.as_str())
        );
        // Room for nothing.
        assert_eq!(recent_tail_start(&session, 5), None);
    }

    #[test]
    fn after_a_compaction_the_tail_may_keep_everything_since() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "fix the build");
        step(&mut session, "call_1", "cargo build", "built");
        session
            .append(EntryKind::Compaction(crate::session::CompactionData {
                summary: "s".into(),
                tokens_before: 10,
                reason: "auto".into(),
                thread_id: None,
                keep_from: None,
                sources: Vec::new(),
                note: None,
            }))
            .unwrap();
        // One large step since the compaction: keep its output verbatim.
        let only = step(&mut session, "call_2", "cat big.rs", &"x".repeat(400));
        assert_eq!(
            recent_tail_start(&session, 100_000).as_deref(),
            Some(only.as_str())
        );
    }

    #[test]
    fn harness_nudges_are_not_the_last_instruction() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Rename the config loader");
        step(&mut session, "call_1", "cargo test", "ok");
        session
            .append_tagged(
                EntryKind::User(UserData {
                    content: "verify gate without a textual prefix".into(),
                    attachments: Vec::new(),
                }),
                Some(crate::provenance::CONTINUATION.into()),
            )
            .unwrap();
        let summary = build_summary(&session, None, 4000);
        assert!(
            summary
                .summary
                .contains("## Last instruction (verbatim)\nRename the config loader"),
            "{}",
            summary.summary
        );
        assert!(
            !summary.summary.contains("verify gate"),
            "{}",
            summary.summary
        );
    }

    #[test]
    fn provenance_beats_literal_harness_prefix_and_legacy_prefixes_still_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Explain WIREFRAME, please.");
        for prefix in [HARNESS_PREFIX, LEGACY_HARNESS_PREFIX] {
            let text = format!("{prefix} Keep ORCHID safe.");
            let mut entry = session
                .append(EntryKind::User(UserData {
                    content: text.clone(),
                    attachments: Vec::new(),
                }))
                .unwrap();
            assert_eq!(user_instruction(&entry), Some(text.as_str()));
            entry.provenance = None;
            assert_eq!(user_instruction(&entry), None);
            let summary = build_summary(&session, None, 4000).summary;
            assert!(summary.contains(&format!("## Last instruction (verbatim)\n{text}")));
            assert!(!summary.contains("WIREFRAME"), "{summary}");
        }
    }

    #[test]
    fn addenda_keep_the_active_brief_but_not_older_tasks_or_todos() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Explain WIREFRAME, please.");
        let brief = format!(
            "Prepare the migration plan. {} \nPreserve LAVENDER and do not drop Windows.",
            "additional context ".repeat(180)
        );
        user(&mut session, &brief);
        session
            .append(EntryKind::Custom(CustomData::new("todo-state").with(
                "tasks",
                json!([
                    {"status": "pending", "content": "OLD_TODO"}
                ]),
            )))
            .unwrap();
        user(&mut session, "Also include operating costs.");
        let latest = user(&mut session, "Além disso, inclua um cronograma.");
        let limits = SummaryBudget {
            target_chars: 1200,
            max_chars: 1500,
        };
        let summary = build_summary(&session, None, limits).summary;
        assert!(summary.chars().count() <= limits.max_chars, "{summary}");
        for expected in [
            "Prepare the migration plan.",
            "Preserve LAVENDER and do not drop Windows.",
            "Also include operating costs.",
            "Além disso, inclua um cronograma.",
        ] {
            assert!(summary.contains(expected), "missing {expected}: {summary}");
        }
        assert!(!summary.contains("WIREFRAME"), "{summary}");
        assert!(!summary.contains("OLD_TODO"), "{summary}");

        let kept = build_summary_keeping(&session, None, None, 4500, Some(&latest)).summary;
        assert!(!kept.contains("## Last instruction"), "{kept}");
        assert!(kept.contains(&brief), "{kept}");
        assert!(kept.contains("Also include operating costs."), "{kept}");

        user(&mut session, "Summarize ORCHID.");
        let standalone = build_summary(&session, None, 4000).summary;
        assert!(!standalone.contains("LAVENDER"), "{standalone}");
        assert!(!standalone.contains("OLD_TODO"), "{standalone}");
    }

    #[test]
    fn addenda_do_not_cross_the_workflow_step_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Prepare a report about LAVENDER.");
        session
            .append(EntryKind::Custom(CustomData::new(
                super::super::WORKFLOW_STEP_ENTRY,
            )))
            .unwrap();
        user(&mut session, "Also include operating costs.");
        let summary = build_summary(&session, None, 4000).summary;
        assert!(!summary.contains("LAVENDER"), "{summary}");
    }

    #[test]
    fn stale_verify_is_not_reported_as_current() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Verify the project.");
        fs_change(&mut session, "main.rs");
        let verify = CustomData::new("verify-result").with("passed", true);
        session.append(EntryKind::Custom(verify.clone())).unwrap();
        assert!(
            build_summary(&session, None, 4000)
                .summary
                .contains("verify: passed")
        );
        fs_change(&mut session, "main.rs");
        assert!(
            !build_summary(&session, None, 4000)
                .summary
                .contains("verify: passed")
        );
        session.append(EntryKind::Custom(verify)).unwrap();
        assert!(
            build_summary(&session, None, 4000)
                .summary
                .contains("verify: passed")
        );
        session
            .append(EntryKind::Custom(CustomData::new("verify-stale")))
            .unwrap();
        assert!(
            !build_summary(&session, None, 4000)
                .summary
                .contains("verify: passed")
        );
    }

    #[test]
    fn a_repeated_action_is_one_line_with_its_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "check it".into(),
            }))
            .unwrap();
        for (id, command) in [
            ("c1", "cargo build"),
            ("c2", "cargo test"),
            ("c3", "cargo test"),
            ("c4", "cargo test"),
        ] {
            session
                .append(EntryKind::Assistant(AssistantData {
                    content: None,
                    reasoning: None,
                    tool_calls: Some(vec![crate::session::ToolCall {
                        id: id.into(),
                        name: "bash".into(),
                        arguments: json!({"command": command}),
                    }]),
                    usage: None,
                    stop_reason: None,
                }))
                .unwrap();
            session
                .append(EntryKind::ToolResult(ToolResultData {
                    call_id: id.into(),
                    content: "1 failed".into(),
                    is_error: true,
                    details: None,
                    artifact: None,
                }))
                .unwrap();
        }
        let summary = build_summary(&session, None, 4000).summary;
        assert_eq!(summary.matches("bash(cargo test)").count(), 1, "{summary}");
        assert!(
            summary.contains("bash(cargo test) -> error 1 failed (x3) ["),
            "{summary}"
        );
        assert!(
            summary.contains("bash(cargo build) -> error 1 failed ["),
            "{summary}"
        );
    }

    #[test]
    fn a_kept_tail_is_not_repeated_in_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "first task");
        step(&mut session, "call_1", "cargo build", "built");
        let user_entry = user(&mut session, "now run the tests");
        let kept = step(&mut session, "call_2", "cargo test", "2 failed");
        let summary = build_summary_keeping(&session, None, None, 4000, Some(&kept));
        let text = &summary.summary;
        assert!(text.contains("## Recent exchange"), "{text}");
        assert!(text.contains("bash(cargo build)"), "{text}");
        assert!(!text.contains("cargo test"), "kept action repeated: {text}");
        // The latest instruction precedes the tail, so the summary keeps it.
        assert!(text.contains("now run the tests"), "{text}");

        // An instruction inside the tail is shown there, not in the summary.
        let summary = build_summary_keeping(&session, None, None, 4000, Some(&user_entry));
        assert!(
            !summary.summary.contains("## Last instruction"),
            "{}",
            summary.summary
        );
    }

    #[test]
    fn last_instruction_is_kept_whole_when_it_fits() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let mut brief = String::from("Wire serve into the CLI.\n\nConstraints:\n");
        while brief.chars().count() < 1500 {
            brief.push_str("- keep every existing test passing and report what ran\n");
        }
        brief.push_str("Final report: list the commands you ran. END-OF-BRIEF");
        user(&mut session, &brief);
        for index in 0..6 {
            step(&mut session, &format!("c{index}"), "cargo test", "ok");
        }
        // Keep a tail with no user entry, as a long single agentic turn does.
        let keep = step(&mut session, "c9", "cargo build", "ok");
        let summary = build_summary_keeping(&session, None, None, 10_000, Some(&keep));
        assert!(
            summary.summary.contains(brief.trim()),
            "the instruction must survive verbatim: {}",
            summary.summary
        );
        assert!(summary.summary.contains("END-OF-BRIEF"));
        // A tight budget still clips it rather than overflow.
        let tight = build_summary_keeping(
            &session,
            None,
            None,
            SummaryBudget {
                target_chars: 900,
                max_chars: usize::MAX,
            },
            Some(&keep),
        );
        assert!(!tight.summary.contains("END-OF-BRIEF"));
        assert!(tight.summary.contains("## Last instruction (verbatim)"));
    }

    #[test]
    fn budget_trims_actions_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "x ".repeat(500));
        let summary = build_summary(
            &session,
            None,
            SummaryBudget {
                target_chars: 300,
                max_chars: usize::MAX,
            },
        );
        assert!(!summary.summary.contains("## Last actions"));
        assert!(summary.summary.contains("## Active thread T1"));
        assert!(summary.summary.contains("objective:"));
    }

    #[test]
    fn small_window_summary_is_capped_at_forty_percent() {
        let budget = TokenBudget::new(4096, 1024);
        let limits = summary_budget(&budget);
        let usable_chars = budget.chars_for(budget.usable_prompt());
        assert_eq!(
            limits.max_chars,
            usable_chars * COMPACTION_MAX_PERCENT / 100
        );

        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        let constraints: Vec<String> = (0..12)
            .map(|index| format!("constraint {index} {}", "c".repeat(300)))
            .collect();
        let facts: Vec<String> = (0..8)
            .map(|index| format!("fact {index} {}", "f".repeat(300)))
            .collect();
        session
            .append(EntryKind::Custom(
                CustomData::new("thread-state")
                    .with("title", "small window")
                    .with("objective", "finish the slice")
                    .with("constraints", json!(constraints))
                    .with("facts", json!(facts))
                    .with("open", "keep the objective and open tasks".repeat(4)),
            ))
            .unwrap();
        fs_change(&mut session, "src/parser.rs");
        user(&mut session, "x ".repeat(4000));

        let findings = FindingSummary {
            open: 3,
            high: 1,
            other: 2,
        };
        let summary = build_summary(&session, Some(&findings), limits);
        assert!(
            summary.summary.chars().count() <= limits.max_chars,
            "{} chars > {} cap",
            summary.summary.chars().count(),
            limits.max_chars
        );
        assert!(summary.summary.contains("objective: finish the slice"));
        assert!(summary.summary.contains("open:"));
        assert!(!summary.summary.contains("## Repo"));
        assert!(!summary.summary.contains("## Findings"));
        assert!(!summary.summary.contains("## Last actions"));
    }

    #[test]
    fn large_window_keeps_the_fixed_summary_budget() {
        let limits = summary_budget(&TokenBudget::new(32_768, 4096));
        assert_eq!(limits.target_chars, COMPACTION_BUDGET_CHARS);
        assert!(limits.max_chars > limits.target_chars);

        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        user(&mut session, "Fix the parser bug and rerun tests");
        fs_change(&mut session, "src/parser.rs");
        let fixed = build_summary(&session, None, COMPACTION_BUDGET_CHARS);
        let windowed = build_summary(&session, None, limits);
        assert_eq!(fixed.summary, windowed.summary);
    }

    #[test]
    fn the_kept_tail_is_measured_in_characters_not_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = crate::context::test_session(dir.path(), "e");
        for text in ["first".to_string(), "é".repeat(120)] {
            session
                .append(EntryKind::User(crate::session::UserData {
                    content: text,
                    ..Default::default()
                }))
                .unwrap();
        }
        // 240 bytes, but only 120 characters.
        assert!(recent_tail_start(&session, 200).is_some());
    }
}
