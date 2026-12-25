//! Guards and settle gates: loop detection, todo/verify/review settlement.

use std::collections::VecDeque;

use crate::session::{EntryKind, Session};
use crate::tools::ToolResult;

use super::limits::RunProgress;

/// Longest call cycle [`LoopGuard`] looks for, and how often it must repeat.
/// The history has to hold the whole product or long cycles never trip.
const MAX_CYCLE: usize = 8;
const CYCLE_REPEATS: usize = 4;

/// Signature-based loop detection over recent calls. It only trips on genuine
/// repetition: four identical calls in a row, or an exact 2-8 call cycle
/// repeated four times in a row. Legitimate multi-step work (edit A, verify,
/// edit B, verify, edit A, verify) must not trip it: an exact argument cycle
/// means nothing changed in between, and a file change clears the history.
///
/// A read-only call is recorded but never trips it: polling `bg logs`, reading
/// many files, or fetching URLs is inspection, and the same arguments can
/// carry new output every time (a build that keeps writing). The identical
/// results that make a read loop useless are caught by the stall guard, which
/// compares fingerprints including the result.
#[derive(Debug)]
pub struct LoopGuard {
    history: VecDeque<String>,
    capacity: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopDecision {
    Ok,
    Tripped { reason: String },
}

impl Default for LoopGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopGuard {
    pub fn new() -> Self {
        Self {
            history: VecDeque::new(),
            capacity: MAX_CYCLE * CYCLE_REPEATS,
        }
    }

    /// Record the call about to run and decide whether it continues a loop.
    /// `read_only` calls are history only: they break a run of identical
    /// mutations but cannot themselves be a loop worth stopping.
    pub fn check_and_record(
        &mut self,
        signature: impl Into<String>,
        read_only: bool,
    ) -> LoopDecision {
        let signature = signature.into();
        self.history.push_back(signature.clone());
        while self.history.len() > self.capacity {
            self.history.pop_front();
        }
        if read_only {
            return LoopDecision::Ok;
        }

        let consecutive = self
            .history
            .iter()
            .rev()
            .take_while(|s| **s == signature)
            .count();
        if consecutive >= 4 {
            return LoopDecision::Tripped {
                reason: format!(
                    "the same call ({signature}) ran {consecutive} times in a row. Stop repeating it; change approach or report the blocker."
                ),
            };
        }

        for period in 2..=MAX_CYCLE {
            if self.history.len() < period * CYCLE_REPEATS {
                continue;
            }
            let window: Vec<&String> = self
                .history
                .iter()
                .rev()
                .take(period * CYCLE_REPEATS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let cycles = window
                .iter()
                .enumerate()
                .all(|(index, value)| *value == window[index % period]);
            if cycles {
                return LoopDecision::Tripped {
                    reason: format!(
                        "a {period}-call cycle repeated four times in a row ({signature}). Stop the cycle and switch to a different strategy."
                    ),
                };
            }
        }
        LoopDecision::Ok
    }

    /// Clear the accumulated history. The agent loop calls this after a file
    /// change or a passing verification, so genuine progress resets the guard
    /// and a long task's earlier calls cannot count toward a false loop.
    pub fn record_progress(&mut self) {
        self.history.clear();
    }
}

/// Outcome of the project check, distinct from the model finishing its answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    NotConfigured,
    #[default]
    Skipped,
    Unavailable,
    Passed,
    Failed,
    Stale,
}

/// Facts about the current turn, recomputed from the branch.
#[derive(Debug, Clone, Default)]
pub struct TurnFacts {
    pub mutations: usize,
    pub files: Vec<String>,
    /// All recorded changes, including shell snapshots (which do not count toward planning).
    pub review_paths: Vec<String>,
    pub todo_plan_present: bool,
    /// The turn's latest plan was derived by the harness, not written by the
    /// model (`source: "harness"`).
    pub todo_plan_derived: bool,
    pub todo_all_done: bool,
    pub todo_final_done: bool,
    pub verify_configured: bool,
    pub unverified_mutations: bool,
    pub last_verify_passed: Option<bool>,
    /// A project verifier could not run. Not a failing assertion or a pass.
    pub verify_problem: Option<&'static str>,
    pub verify_called: bool,
    pub review_called: bool,
    pub tool_calls: usize,
    pub findings_open: usize,
}

impl TurnFacts {
    pub fn verification_status(&self, available: bool) -> VerificationStatus {
        if !self.verify_configured {
            return VerificationStatus::NotConfigured;
        }
        if !available || self.verify_problem.is_some() {
            return VerificationStatus::Unavailable;
        }
        match (self.last_verify_passed, self.unverified_mutations) {
            (Some(_), true) => VerificationStatus::Stale,
            (Some(true), false) => VerificationStatus::Passed,
            (Some(false), false) => VerificationStatus::Failed,
            (None, _) => VerificationStatus::Skipped,
        }
    }

    /// A run that changed three distinct files is multi-step. Counting edits
    /// instead made two follow-up edits to one file look like a whole project.
    pub fn multi_step(&self) -> bool {
        self.files.len() >= 3
    }

    /// Whether the settle path considers this run multi-step work without a
    /// plan. Informational only: the plan gate runs before an edit, never as
    /// the last action, so a finished turn is not reopened for ceremony.
    pub fn needs_plan(&self) -> bool {
        self.multi_step()
            && !self.todo_plan_present
            && (self.last_verify_passed != Some(true) || self.unverified_mutations)
    }
}

/// Facts for the current turn, using the last user entry as the boundary.
/// Synthetic gate continuations are user entries too, so the agent loop must
/// pass the real turn start id with [`analyze_turn_since`].
pub fn analyze_turn(session: &Session, verify_configured: bool) -> TurnFacts {
    analyze_turn_since(session, verify_configured, None)
}

/// A `verify_required` marker: the change fact and the mutation result that
/// stands in for it carry the same key.
fn requires_verify(payload: &serde_json::Map<String, serde_json::Value>) -> bool {
    payload
        .get("verify_required")
        .and_then(|value| value.as_bool())
        == Some(true)
}

fn result_requires_verify(result: &crate::session::ToolResultData) -> bool {
    result
        .details
        .as_ref()
        .and_then(|details| details.as_object())
        .is_some_and(requires_verify)
}

/// Facts after the entry `since` (the user message that began the turn).
pub fn analyze_turn_since(
    session: &Session,
    verify_configured: bool,
    since: Option<&str>,
) -> TurnFacts {
    let branch = session.branch_entries();
    let turn_start = match since.and_then(|id| branch.iter().position(|entry| entry.id == id)) {
        Some(index) => index + 1,
        None => branch
            .iter()
            .rposition(|entry| matches!(entry.kind, EntryKind::User(_)))
            .map(|index| index + 1)
            .unwrap_or(0),
    };
    let turn = &branch[turn_start..];
    let mut facts = TurnFacts {
        verify_configured,
        ..TurnFacts::default()
    };

    // A previous turn may have been interrupted between writing and
    // verifying. Recover the obligation without importing its plan or files.
    if verify_configured {
        for entry in branch[..turn_start].iter().rev() {
            match &entry.kind {
                EntryKind::Custom(custom) => {
                    if custom.kind == "verify-result"
                        && Session::counts_as_project_verify(&custom.payload)
                    {
                        break;
                    }
                    if custom.kind == "fs-change" && requires_verify(&custom.payload) {
                        facts.unverified_mutations = true;
                        break;
                    }
                }
                // A mutation result carries the obligation its change fact
                // would record: when that fact never reached the log, the
                // result is the only trace left.
                EntryKind::ToolResult(result) if result_requires_verify(result) => {
                    facts.unverified_mutations = true;
                    break;
                }
                _ => {}
            }
        }
    }

    for entry in turn {
        match &entry.kind {
            EntryKind::Custom(custom) => match custom.kind.as_str() {
                "fs-change" => {
                    facts.mutations += 1;
                    facts.unverified_mutations = true;
                    facts.review_called = false;
                    // A pre-command snapshot from `bash` is recovery
                    // bookkeeping; it does not make the run a multi-file edit
                    // that needs a plan.
                    let from_bash =
                        custom.payload.get("bash").and_then(|value| value.as_bool()) == Some(true);
                    if let Some(path) = custom.payload.get("path").and_then(|v| v.as_str())
                        && !facts.review_paths.iter().any(|p| p == path)
                    {
                        facts.review_paths.push(path.to_owned());
                    }
                    if !from_bash
                        && let Some(path) = custom.payload.get("path").and_then(|v| v.as_str())
                        && !facts.files.iter().any(|f| f == path)
                    {
                        facts.files.push(path.to_string());
                    }
                }
                "todo-state" => {
                    facts.todo_plan_present = custom
                        .payload
                        .get("tasks")
                        .and_then(|v| v.as_array())
                        .is_some_and(|tasks| !tasks.is_empty());
                    facts.todo_plan_derived = facts.todo_plan_present
                        && custom.payload.get("source").and_then(|v| v.as_str())
                            == Some(DERIVED_PLAN_SOURCE);
                    if let Some(tasks) = custom.payload.get("tasks").and_then(|v| v.as_array()) {
                        let mut all_done = !tasks.is_empty();
                        for task in tasks {
                            let done =
                                task.get("status").and_then(|s| s.as_str()) == Some("completed");
                            all_done &= done;
                        }
                        facts.todo_all_done = all_done;
                        facts.todo_final_done = facts.todo_plan_present && all_done;
                    }
                }
                // A review the harness ran at settle counts like a call.
                "review-result" => facts.review_called = true,
                "verify-unavailable" if Session::counts_as_project_verify(&custom.payload) => {
                    facts.verify_called = true;
                    facts.verify_problem =
                        Some(match custom.payload.get("code").and_then(|v| v.as_str()) {
                            Some("verify_script_missing") => "verify_script_missing",
                            Some("verify_spawn") => "verify_spawn",
                            Some("verify_config") => "verify_config",
                            _ => "verify_missing",
                        });
                }
                "verify-result" => {
                    facts.verify_called = true;
                    if crate::session::Session::counts_as_project_verify(&custom.payload) {
                        facts.verify_problem = None;
                        facts.unverified_mutations = false;
                        facts.last_verify_passed =
                            custom.payload.get("passed").and_then(|v| v.as_bool());
                    }
                }
                _ => {}
            },
            EntryKind::Assistant(assistant) => {
                if let Some(calls) = &assistant.tool_calls {
                    facts.tool_calls += calls.len();
                    if calls.iter().any(|c| c.name == "verify") {
                        facts.verify_called = true;
                    }
                }
            }
            EntryKind::ToolResult(result) if result_requires_verify(result) => {
                facts.unverified_mutations = true;
            }
            _ => {}
        }
    }

    facts
}

/// Which guard tools are present in the active profile. An unavailable tool
/// must not run, but it cannot waive a configured verification obligation.
#[derive(Debug, Clone, Copy)]
pub struct GateTools {
    pub todo: bool,
    pub verify: bool,
    pub review: bool,
}

impl GateTools {
    pub fn from_names<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let names: Vec<&str> = names.collect();
        Self {
            todo: names.contains(&"todo"),
            verify: names.contains(&"verify"),
            review: names.contains(&"review"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleKind {
    Verify,
    Review,
}

#[derive(Debug, Clone)]
pub enum SettleDecision {
    Done,
    Continue { kind: SettleKind, message: String },
    Block { code: &'static str, message: String },
}

/// Which checks the harness should run itself when the model settles
/// (`[gates] auto_settle`). Mirrors [`settle`]: the todo gate goes first and
/// is left to it; verify runs while attempts remain; review runs once after
/// changes, when verify is not needed or passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoChecks {
    pub verify: bool,
    pub review: bool,
}

pub fn auto_checks(facts: &TurnFacts, progress: &RunProgress, tools: GateTools) -> AutoChecks {
    let pending = verification_pending(facts);
    // A correction after the last nudge still deserves a check. This final
    // check never grants an additional model turn or repeats an unchanged red.
    let limit = progress.limits.verify_attempts;
    let last_correction = limit > 0
        && progress.verify_attempts == limit
        && facts.unverified_mutations
        && facts.last_verify_passed.is_some();
    let verify = tools.verify
        && pending
        && facts.verify_problem.is_none()
        && !fresh_failure(facts)
        && (progress.verify_attempts < limit || last_correction);
    let review =
        tools.review && facts.mutations > 0 && !facts.review_called && (!pending || verify);
    AutoChecks { verify, review }
}

fn fresh_failure(facts: &TurnFacts) -> bool {
    !facts.unverified_mutations && facts.last_verify_passed == Some(false)
}

pub(super) fn verification_pending(facts: &TurnFacts) -> bool {
    facts.verify_configured
        && (facts.unverified_mutations
            || facts.verify_problem.is_some()
            || fresh_failure(facts)
            || (facts.todo_final_done && facts.last_verify_passed != Some(true)))
}

/// Decide whether the turn settles or continues with a gate instruction.
///
/// The plan gate is enforced before an edit ([`todo_edit_gate`]), not here: a
/// turn that reached settlement is finishing, and demanding a plan as the last
/// action only produces a plan written after the work.
pub fn settle(facts: &TurnFacts, progress: &mut RunProgress, tools: GateTools) -> SettleDecision {
    if verification_pending(facts) {
        if !tools.verify {
            return SettleDecision::Block {
                code: "verify_unavailable",
                message: "Not verified: the active tool profile does not expose verify. Resume with a permitted profile that includes verify to run the configured checks.".into(),
            };
        }
        if let Some(code) = facts.verify_problem {
            let message = match code {
                "verify_script_missing" => {
                    "Not verified: restore the missing script or correct its path relative to the project working directory, then retry verify."
                }
                "verify_missing" => {
                    "Not verified: the configured check was not permitted. Retry verify with approval."
                }
                _ => {
                    "Not verified: the configured check could not start. Check its command and retry verify."
                }
            };
            return SettleDecision::Block {
                code,
                message: message.into(),
            };
        }
        if fresh_failure(facts) {
            return SettleDecision::Block {
                code: "verify_failed",
                message: "Verification failed. Fix the failing step and run verify again.".into(),
            };
        }
        if progress.verify_attempts < progress.limits.verify_attempts
            && progress.can_continue_settle()
        {
            progress.verify_attempts += 1;
            progress.settle_continuations += 1;
            return SettleDecision::Continue {
                kind: SettleKind::Verify,
                message: "[totality] verify gate: files changed after the last passing verification. Run the verify tool now and fix any failure before settling.".into(),
            };
        }
        return SettleDecision::Block {
            code: if facts.last_verify_passed.is_some() {
                "verify_stale"
            } else {
                "verify_missing"
            },
            message: "No current project verification. Run verify before finishing.".into(),
        };
    }

    if tools.review && facts.mutations > 0 && !facts.review_called && !progress.review_nudged {
        progress.review_nudged = true;
        return SettleDecision::Continue {
            kind: SettleKind::Review,
            message: "[totality] review nudge: changes are in the working tree. Call the review tool once, address any real risk it reports, then finish.".into(),
        };
    }

    SettleDecision::Done
}

/// Whether a mutation of `target` makes this run's third distinct changed
/// file with no plan. Re-editing a file the run already changed never counts:
/// the gate counts logical files, not edits.
pub fn plan_gate_fires(
    tool: &str,
    target: Option<&str>,
    files: &[String],
    plan_present: bool,
) -> bool {
    if !matches!(tool, "edit" | "write" | "patch") || plan_present {
        return false;
    }
    if target.is_some_and(|target| files.iter().any(|file| file == target)) {
        return false;
    }
    files.len() + usize::from(target.is_some()) >= 3
}

/// The todo edit gate in `require` mode: once a run has changed two distinct
/// files, an edit to a third distinct file needs a plan. Returns a block
/// result when the call must not run.
pub fn todo_edit_gate(
    tool: &str,
    target: Option<&str>,
    files: &[String],
    plan_present: bool,
) -> Option<ToolResult> {
    if !plan_gate_fires(tool, target, files, plan_present) {
        return None;
    }
    let logical = files.len() + usize::from(target.is_some());
    Some(ToolResult::err(
        "TODO_PLAN",
        format!(
            "this run has changed {logical} distinct files; a plan is now required. Call todo with {{\"action\":\"plan\",\"tasks\":[\"...\"]}} first, then retry this edit. Editing a file already changed does not need a new plan."
        ),
    ))
}

/// `source` of a `todo-state` entry the harness derived from session facts.
pub const DERIVED_PLAN_SOURCE: &str = "harness";

/// The line a mutation result carries when the harness derived the plan.
pub const DERIVED_PLAN_NOTICE: &str = "[totality] plan derived from changed files; call todo action=\"plan\" to replace it with your own.";

/// The plan the harness records instead of blocking (`[gates] todo_plan =
/// "derive"`): one `change <file>` task per file the run already changed, in
/// session order and completed; `change <target>` in progress; and `verify`
/// pending when verification is configured. Every field comes from session
/// facts, so the same session yields the same plan. A ledger of the work,
/// not a forecast of it.
pub fn derived_plan(
    files: &[String],
    target: Option<&str>,
    verify: bool,
) -> crate::session::CustomData {
    let mut tasks: Vec<serde_json::Value> = files
        .iter()
        .filter(|file| Some(file.as_str()) != target)
        .map(|file| serde_json::json!({"content": format!("change {file}"), "status": "completed"}))
        .collect();
    if let Some(target) = target {
        tasks.push(
            serde_json::json!({"content": format!("change {target}"), "status": "in_progress"}),
        );
    }
    if verify {
        tasks.push(serde_json::json!({"content": "verify", "status": "pending"}));
    }
    crate::session::CustomData::new("todo-state")
        .with("tasks", tasks)
        .with("source", DERIVED_PLAN_SOURCE)
}

/// The derived plan as the turn settles: every `change <file>` completed,
/// and `verify` completed only when a project verify passed after the last
/// change. Recorded at settle so the plan panel and compaction's `open:` list
/// show what happened, not the last in-progress step.
pub fn settled_derived_plan(facts: &TurnFacts, verify: bool) -> crate::session::CustomData {
    let mut plan = derived_plan(&facts.files, None, false);
    if verify {
        let passed = facts.last_verify_passed == Some(true) && !facts.unverified_mutations;
        if let Some(tasks) = plan.payload.get_mut("tasks").and_then(|v| v.as_array_mut()) {
            tasks.push(serde_json::json!({
                "content": "verify",
                "status": if passed { "completed" } else { "pending" },
            }));
        }
    }
    plan
}

/// One line for the result of a mutation that leaves the run one step from
/// [`todo_edit_gate`]: `files` counts this mutation. `None` when a plan exists
/// or the gate is still more than one step away.
pub fn todo_gate_notice(files: usize, plan_present: bool) -> Option<&'static str> {
    if plan_present || files < 2 {
        return None;
    }
    Some("[totality] the next edit to a new file needs a plan: call todo action=\"plan\" first.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BudgetConfig;
    use crate::session::*;

    #[test]
    fn a_derived_plan_is_a_deterministic_ledger_of_the_run() {
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];
        let plan = derived_plan(&files, Some("c.rs"), true);
        assert_eq!(plan.kind, "todo-state");
        assert_eq!(plan.payload["source"], DERIVED_PLAN_SOURCE);
        let tasks: Vec<(&str, &str)> = plan.payload["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["content"].as_str().unwrap(),
                    t["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            tasks,
            vec![
                ("change a.rs", "completed"),
                ("change b.rs", "completed"),
                ("change c.rs", "in_progress"),
                ("verify", "pending"),
            ]
        );
        // No verify task without verification; same input, same plan.
        let without = derived_plan(&files, Some("c.rs"), false);
        assert_eq!(without.payload["tasks"].as_array().unwrap().len(), 3);
        assert_eq!(
            derived_plan(&files, Some("c.rs"), true).payload,
            plan.payload
        );
    }

    #[test]
    fn a_settled_derived_plan_completes_changes_and_verify_only_when_fresh() {
        let mut facts = TurnFacts {
            files: vec!["a.rs".into(), "b.rs".into()],
            unverified_mutations: true,
            ..TurnFacts::default()
        };
        let status = |plan: &crate::session::CustomData| -> Vec<String> {
            plan.payload["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["status"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            status(&settled_derived_plan(&facts, true)),
            vec!["completed", "completed", "pending"]
        );
        facts.unverified_mutations = false;
        facts.last_verify_passed = Some(true);
        assert_eq!(
            status(&settled_derived_plan(&facts, true)),
            vec!["completed", "completed", "completed"]
        );
        assert_eq!(status(&settled_derived_plan(&facts, false)).len(), 2);
    }

    #[test]
    fn turn_facts_mark_a_derived_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "go".into(),
            }))
            .unwrap();
        session
            .append(EntryKind::Custom(derived_plan(
                &["a.rs".into()],
                Some("b.rs"),
                false,
            )))
            .unwrap();
        let facts = analyze_turn(&session, false);
        assert!(facts.todo_plan_present && facts.todo_plan_derived);
        session
            .append(EntryKind::Custom(CustomData::new("todo-state").with(
                "tasks",
                serde_json::json!([{"content": "mine", "status": "pending"}]),
            )))
            .unwrap();
        let facts = analyze_turn(&session, false);
        assert!(facts.todo_plan_present && !facts.todo_plan_derived);
    }

    #[test]
    fn verified_work_is_not_reopened_for_a_plan() {
        let mut facts = TurnFacts {
            mutations: 3,
            files: vec!["src/lib.rs".into(), "src/a.rs".into(), "src/b.rs".into()],
            verify_configured: true,
            ..TurnFacts::default()
        };
        // Unverified multi-step work still needs a plan.
        facts.unverified_mutations = true;
        assert!(facts.needs_plan());
        // A failing verification does too.
        facts.unverified_mutations = false;
        facts.last_verify_passed = Some(false);
        assert!(facts.needs_plan());
        // Every change verified and passing: done, no plan demanded.
        facts.last_verify_passed = Some(true);
        assert!(!facts.needs_plan());
    }

    #[test]
    fn loop_guard_trips_on_fourth_consecutive_repeat() {
        let mut guard = LoopGuard::new();
        let signature = "read:{\"path\":\"a\"}";
        for _ in 0..3 {
            assert_eq!(guard.check_and_record(signature, false), LoopDecision::Ok);
        }
        assert!(matches!(
            guard.check_and_record(signature, false),
            LoopDecision::Tripped { .. }
        ));
    }

    #[test]
    fn loop_guard_never_trips_on_a_read_only_call() {
        let mut guard = LoopGuard::new();
        // Polling the same job is inspection: the output can be new every time,
        // and the arguments alone are not a loop.
        for _ in 0..30 {
            assert_eq!(
                guard.check_and_record("bg:{\"action\":\"logs\"}", true),
                LoopDecision::Ok
            );
        }
    }

    #[test]
    fn a_read_between_identical_mutations_keeps_them_apart() {
        let mut guard = LoopGuard::new();
        for _ in 0..3 {
            assert_eq!(guard.check_and_record("edit:a", false), LoopDecision::Ok);
        }
        assert_eq!(
            guard.check_and_record("read:{\"path\":\"a\"}", true),
            LoopDecision::Ok
        );
        for _ in 0..3 {
            assert_eq!(guard.check_and_record("edit:a", false), LoopDecision::Ok);
        }
    }

    #[test]
    fn loop_guard_trips_on_four_repetitions_of_a_two_call_cycle() {
        let mut guard = LoopGuard::new();
        for cycle in 1..=4 {
            let mut tripped = false;
            tripped |= matches!(
                guard.check_and_record("a", false),
                LoopDecision::Tripped { .. }
            );
            tripped |= matches!(
                guard.check_and_record("b", false),
                LoopDecision::Tripped { .. }
            );
            if cycle < 4 {
                assert!(!tripped, "cycle {cycle} must not trip the guard");
            } else {
                assert!(tripped, "the fourth repetition must trip the guard");
            }
        }
    }

    #[test]
    fn loop_guard_trips_on_four_repetitions_of_a_longer_cycle() {
        let mut guard = LoopGuard::new();
        for cycle in 1..=4 {
            let mut tripped = false;
            for call in ["a", "b", "c", "d", "e"] {
                tripped |= matches!(
                    guard.check_and_record(call, false),
                    LoopDecision::Tripped { .. }
                );
            }
            if cycle < 4 {
                assert!(!tripped, "cycle {cycle} must not trip the guard");
            } else {
                assert!(tripped, "the fourth repetition must trip the guard");
            }
        }
    }

    #[test]
    fn loop_guard_allows_distinct_edit_verify_work() {
        let mut guard = LoopGuard::new();
        for call in [
            "edit:{\"path\":\"a.rs\",\"old\":\"x\"}",
            "verify:{}",
            "edit:{\"path\":\"b.rs\",\"old\":\"y\"}",
            "verify:{}",
            "edit:{\"path\":\"a.rs\",\"old\":\"z\"}",
            "verify:{}",
            "edit:{\"path\":\"c.rs\",\"old\":\"w\"}",
            "verify:{}",
        ] {
            assert_eq!(guard.check_and_record(call, false), LoopDecision::Ok);
        }
    }

    #[test]
    fn loop_guard_progress_resets_history() {
        let mut guard = LoopGuard::new();
        for _ in 0..3 {
            assert_eq!(guard.check_and_record("same", false), LoopDecision::Ok);
        }
        guard.record_progress();
        for _ in 0..3 {
            assert_eq!(guard.check_and_record("same", false), LoopDecision::Ok);
        }
        assert!(matches!(
            guard.check_and_record("same", false),
            LoopDecision::Tripped { .. }
        ));
    }

    fn limits() -> crate::agent::limits::RunLimits {
        crate::agent::limits::RunLimits::from(&BudgetConfig::default())
    }

    #[test]
    fn a_finished_turn_is_not_reopened_for_a_plan() {
        // Three changed files without a plan is a warning at settlement, not
        // a continuation; the plan gate lives before the next edit.
        let mut progress = RunProgress::new(limits());
        let facts = TurnFacts {
            mutations: 3,
            files: vec!["a".into(), "b".into(), "c".into()],
            ..TurnFacts::default()
        };
        assert!(facts.needs_plan());
        assert!(matches!(
            settle(
                &facts,
                &mut progress,
                GateTools {
                    todo: true,
                    verify: false,
                    review: false
                }
            ),
            SettleDecision::Done
        ));
        assert_eq!(progress.settle_continuations, 0);
    }

    #[test]
    fn the_edit_gate_counts_distinct_files_not_edits() {
        let files = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        // Two edits to one file are one change: the second is not a new file.
        assert!(todo_edit_gate("edit", Some("a.rs"), &files(&["a.rs"]), false).is_none());
        assert!(todo_edit_gate("edit", Some("b.rs"), &files(&["a.rs"]), false).is_none());
        // The edit that would touch a third distinct file needs a plan.
        assert!(todo_edit_gate("edit", Some("c.rs"), &files(&["a.rs", "b.rs"]), false).is_some());
        // Editing a file already changed is always allowed.
        assert!(todo_edit_gate("edit", Some("a.rs"), &files(&["a.rs", "b.rs"]), false).is_none());
        // A plan, or a read-only tool, is never blocked.
        assert!(todo_edit_gate("edit", Some("c.rs"), &files(&["a.rs", "b.rs"]), true).is_none());
        assert!(todo_edit_gate("read", Some("c.rs"), &files(&["a.rs", "b.rs"]), false).is_none());
        assert!(todo_gate_notice(2, false).is_some());
        assert!(todo_gate_notice(2, true).is_none());
        assert!(todo_gate_notice(1, false).is_none());
    }

    /// Independent oracle: after a write, only the most recent full check
    /// matters. A targeted pass cannot cancel a red or cover another edit.
    #[test]
    fn settlement_requires_fresh_proof_within_the_turn_budget() {
        let dir = tempfile::tempdir().unwrap();
        let tools = GateTools::from_names(["verify"].into_iter());
        // Every length-three suffix after a write: 4^3 distinct histories.
        for word in 0..64 {
            let mut log = session(dir.path());
            let mut proof = None;
            let mut trace = String::new();
            for event in [0, word / 16, word / 4 % 4, word % 4] {
                let fact = match event {
                    0 => {
                        trace.push('W');
                        proof = None;
                        CustomData::new("fs-change").with("path", "sample.txt")
                    }
                    1 | 2 => {
                        let pass = event == 1;
                        trace.push(if pass { '+' } else { '-' });
                        proof = Some(pass);
                        CustomData::new("verify-result").with("passed", pass)
                    }
                    _ => {
                        trace.push('T');
                        CustomData::new("verify-result")
                            .with("passed", true)
                            .with("targeted", true)
                    }
                };
                log.append(EntryKind::Custom(fact)).unwrap();
            }
            let facts = analyze_turn(&log, true);
            for attempts in [0, 1, 4] {
                let mut budget = limits();
                budget.verify_attempts = attempts;
                let mut progress = RunProgress::new(budget);
                // The two-continuation turn cap is shared with other gates.
                let allowance = if proof.is_none() { attempts.min(2) } else { 0 };
                for _ in 0..allowance {
                    assert!(
                        matches!(
                            settle(&facts, &mut progress, tools),
                            SettleDecision::Continue {
                                kind: SettleKind::Verify,
                                ..
                            }
                        ),
                        "{trace}, attempts={attempts}"
                    );
                }
                let decision = settle(&facts, &mut progress, tools);
                assert!(
                    matches!(
                        (proof, &decision),
                        (Some(true), SettleDecision::Done)
                            | (
                                Some(false),
                                SettleDecision::Block {
                                    code: "verify_failed",
                                    ..
                                }
                            )
                            | (None, SettleDecision::Block { .. })
                    ),
                    "{trace}, attempts={attempts}: {decision:?}"
                );
                assert_eq!(progress.verify_attempts, allowance, "{trace}");
                assert_eq!(progress.settle_continuations, allowance, "{trace}");
            }
        }
    }

    #[test]
    fn verify_gate_is_capped_and_does_not_fight_review() {
        let mut progress = RunProgress::new(limits());
        let facts = TurnFacts {
            mutations: 1,
            files: vec!["a".into()],
            verify_configured: true,
            unverified_mutations: true,
            todo_plan_present: true,
            todo_all_done: true,
            todo_final_done: true,
            ..TurnFacts::default()
        };
        for _ in 0..2 {
            assert!(matches!(
                settle(
                    &facts,
                    &mut progress,
                    GateTools {
                        todo: true,
                        verify: true,
                        review: true
                    }
                ),
                SettleDecision::Continue {
                    kind: SettleKind::Verify,
                    ..
                }
            ));
        }
        assert!(matches!(
            settle(
                &facts,
                &mut progress,
                GateTools {
                    todo: true,
                    verify: true,
                    review: true
                }
            ),
            SettleDecision::Block {
                code: "verify_missing",
                ..
            }
        ));
    }

    fn session(dir: &std::path::Path) -> Session {
        let mut paths = crate::paths::Paths::discover(dir).unwrap();
        paths.data_dir = dir.join("data");
        Session::create(
            &paths,
            SessionData {
                cwd: dir.display().to_string(),
                endpoint: "e".into(),
                model: "m".into(),
                profile: "full".into(),
                app: "test".into(),
                redact: true,
                context: None,
                permissions: None,
            },
            true,
        )
        .unwrap()
    }

    #[test]
    fn analyze_turn_ignores_previous_turns() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "old turn".into(),
            }))
            .unwrap();
        session
            .append(EntryKind::Custom(
                CustomData::new("fs-change").with("path", "old.rs"),
            ))
            .unwrap();
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "new turn".into(),
            }))
            .unwrap();
        let facts = analyze_turn(&session, false);
        assert_eq!(facts.mutations, 0);
        assert!(facts.files.is_empty());
    }

    #[test]
    fn every_advertised_cycle_length_trips() {
        for period in 2..=MAX_CYCLE {
            let mut guard = LoopGuard::new();
            let tripped = (0..period * CYCLE_REPEATS).any(|call| {
                guard.check_and_record(format!("call{}", call % period), false) != LoopDecision::Ok
            });
            assert!(tripped, "a {period}-call cycle must trip");
        }
    }
}
