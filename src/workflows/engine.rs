//! Deterministic workflow steps: conditions, bounded retries, approval gates,
//! declared artifacts, and resume.
//!
//! The engine is the only place a step's outcome is decided. Conditions read a
//! fixed fact set, never code; steps cannot select tools or a profile; and an
//! approval is recorded whether it is accepted or denied.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::session::verification::{CheckOutcome, VerificationEvent, VerificationEvidence};
use crate::session::{EntryKind, Session};

/// A retry count above this is a configuration mistake, not persistence.
pub const MAX_RETRIES: u32 = 5;
/// Steps in one workflow.
pub const MAX_STEPS: usize = 32;
/// Declared artifacts in one workflow (top level plus one step).
pub const MAX_ARTIFACTS: usize = 16;

/// Why a step runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepRun {
    /// One agent turn with the step prompt.
    Prompt,
    /// Block until the user accepts or denies.
    Approval,
}

/// What a prompt step must prove before it counts as complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requirement {
    None,
    /// The step called `name` (and the exit code matched when given).
    Tool {
        name: String,
        exit: Option<i32>,
    },
    /// The step's own verify result matched.
    Verify {
        passed: bool,
    },
    /// The named artifact exists and is non-empty.
    Artifact(String),
}

/// One step in a workflow. Tool policy is not a field: a step cannot change
/// it, only the workflow-level profile and allowlist can.
#[derive(Debug, Clone)]
pub struct StepSpec {
    pub id: String,
    pub run: StepRun,
    /// Prompt text for `Prompt` steps.
    pub prompt: String,
    /// Question for `Approval` steps.
    pub message: Option<String>,
    pub when: Option<Condition>,
    pub require: Requirement,
    /// Extra attempts after the first.
    pub retry: u32,
    /// Artifacts that must exist and be non-empty after this step.
    pub artifacts: Vec<String>,
}

impl StepSpec {
    pub fn is_approval(&self) -> bool {
        self.run == StepRun::Approval
    }
}

/// A condition over the fixed fact set. The grammar is
/// `<fact> <op> <literal>` clauses joined by `and`; anything else is a
/// configuration error, so a typo never silently skips a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    clauses: Vec<Clause>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Clause {
    Numeric {
        fact: NumericFact,
        op: CompareOp,
        value: i64,
    },
    Verify {
        op: CompareOp,
        value: VerifyState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericFact {
    ChangedFiles,
    OpenTasks,
    LastExit,
    StepsCompleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompareOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Condition {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("condition is empty; use e.g. `changed_files > 0`".into());
        }
        let mut clauses = Vec::new();
        for part in raw.split(" and ") {
            let part = part.trim();
            let tokens: Vec<&str> = part.split_whitespace().collect();
            if tokens.len() != 3 {
                return Err(format!(
                    "condition {part:?} is not `<fact> <op> <value>`; facts: changed_files, open_tasks, last_exit, steps_completed, last_verify"
                ));
            }
            let (fact, op, value) = (tokens[0], tokens[1], tokens[2]);
            let op = match op {
                "==" => CompareOp::Eq,
                "!=" => CompareOp::Ne,
                ">" => CompareOp::Gt,
                ">=" => CompareOp::Ge,
                "<" => CompareOp::Lt,
                "<=" => CompareOp::Le,
                other => {
                    return Err(format!(
                        "condition operator {other:?} is not supported; use ==, !=, >, >=, <, <="
                    ));
                }
            };
            if fact == "last_verify" {
                if !matches!(op, CompareOp::Eq | CompareOp::Ne) {
                    return Err("last_verify compares with == or != only (pass, fail, none)".into());
                }
                let value = match value {
                    "pass" => VerifyState::Pass,
                    "fail" => VerifyState::Fail,
                    "none" => VerifyState::None,
                    other => {
                        return Err(format!(
                            "last_verify value {other:?} is not pass, fail, or none"
                        ));
                    }
                };
                clauses.push(Clause::Verify { op, value });
                continue;
            }
            let fact = match fact {
                "changed_files" => NumericFact::ChangedFiles,
                "open_tasks" => NumericFact::OpenTasks,
                "last_exit" => NumericFact::LastExit,
                "steps_completed" => NumericFact::StepsCompleted,
                other => {
                    return Err(format!(
                        "unknown condition fact {other:?}; facts: changed_files, open_tasks, last_exit, steps_completed, last_verify"
                    ));
                }
            };
            let value: i64 = value
                .parse()
                .map_err(|_| format!("{value:?} is not a number"))?;
            if fact == NumericFact::LastExit && value < 0 {
                return Err("last_exit compares against a non-negative exit code".into());
            }
            clauses.push(Clause::Numeric { fact, op, value });
        }
        Ok(Self { clauses })
    }

    pub fn evaluate(&self, facts: &Facts) -> bool {
        self.clauses.iter().all(|clause| match clause {
            Clause::Numeric { fact, op, value } => {
                let actual = match fact {
                    NumericFact::ChangedFiles => facts.changed_files as i64,
                    NumericFact::OpenTasks => facts.open_tasks as i64,
                    NumericFact::LastExit => facts.last_exit.map(i64::from).unwrap_or(-1),
                    NumericFact::StepsCompleted => facts.steps_completed as i64,
                };
                compare(*op, actual, *value)
            }
            Clause::Verify { op, value } => match op {
                CompareOp::Eq => facts.last_verify == *value,
                CompareOp::Ne => facts.last_verify != *value,
                _ => false,
            },
        })
    }
}

fn compare(op: CompareOp, actual: i64, expected: i64) -> bool {
    match op {
        CompareOp::Eq => actual == expected,
        CompareOp::Ne => actual != expected,
        CompareOp::Gt => actual > expected,
        CompareOp::Ge => actual >= expected,
        CompareOp::Lt => actual < expected,
        CompareOp::Le => actual <= expected,
    }
}

/// Last verify result in the run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifyState {
    Pass,
    Fail,
    #[default]
    None,
}

/// Fixed facts a condition may read. They come from session entries only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub changed_files: u64,
    pub last_verify: VerifyState,
    pub open_tasks: u64,
    pub last_exit: Option<i32>,
    pub steps_completed: u64,
}

impl Facts {
    /// Facts from the whole active branch: unique changed files, the last
    /// verify result, incomplete todo tasks, and the last bash exit code.
    pub fn from_session(session: &Session) -> Self {
        let mut files = HashSet::new();
        let mut calls: HashMap<String, String> = HashMap::new();
        let mut facts = Facts::default();
        let mut evidence = VerificationEvidence::default();
        for entry in session.branch_entries() {
            if let Some(event) = VerificationEvent::from_entry(&entry.kind) {
                evidence.observe(event);
                if let VerificationEvent::WorkspaceChange(Some(path)) = event {
                    files.insert(path.to_string());
                }
            }
            match &entry.kind {
                EntryKind::Custom(custom) => match custom.kind.as_str() {
                    "todo-state" => {
                        facts.open_tasks = custom
                            .payload
                            .get("tasks")
                            .and_then(|v| v.as_array())
                            .map(|tasks| {
                                tasks
                                    .iter()
                                    .filter(|task| {
                                        task.get("status").and_then(|s| s.as_str())
                                            != Some("completed")
                                    })
                                    .count() as u64
                            })
                            .unwrap_or(0);
                    }
                    _ => {}
                },
                EntryKind::Assistant(assistant) => {
                    if let Some(tool_calls) = &assistant.tool_calls {
                        for call in tool_calls {
                            calls.insert(call.id.clone(), call.name.clone());
                        }
                    }
                }
                EntryKind::ToolResult(result)
                    if calls
                        .get(&result.call_id)
                        .is_some_and(|name| name == "bash") =>
                {
                    facts.last_exit = result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("exit_code"))
                        .and_then(|code| code.as_i64())
                        .and_then(|code| i32::try_from(code).ok());
                }
                _ => {}
            }
        }
        facts.changed_files = files.len() as u64;
        facts.last_verify = Self::verify_state(evidence.current_readable());
        facts
    }

    /// The last verify result after branch index `start`.
    pub fn verify_since(session: &Session, start: usize) -> VerifyState {
        let branch = session.branch_entries();
        // All recognized events are decisive for a step, including a full
        // check whose stored outcome cannot be read.
        Self::verify_state(
            branch
                .iter()
                .skip(start)
                .rev()
                .find_map(|entry| VerificationEvent::from_entry(&entry.kind))
                .and_then(VerificationEvent::outcome),
        )
    }

    fn verify_state(outcome: Option<CheckOutcome>) -> VerifyState {
        match outcome {
            Some(CheckOutcome::Passed) => VerifyState::Pass,
            Some(CheckOutcome::Failed) => VerifyState::Fail,
            Some(CheckOutcome::Unreadable) | None => VerifyState::None,
        }
    }
}

/// A tool result observed since a step began.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolObservation {
    pub name: String,
    pub is_error: bool,
    pub exit: Option<i32>,
}

/// Tool results after branch index `start`, in call order.
pub fn observations_since(session: &Session, start: usize) -> Vec<ToolObservation> {
    let branch = session.branch_entries();
    let mut calls: HashMap<String, String> = HashMap::new();
    for entry in &branch {
        if let EntryKind::Assistant(assistant) = &entry.kind
            && let Some(tool_calls) = &assistant.tool_calls
        {
            for call in tool_calls {
                calls.insert(call.id.clone(), call.name.clone());
            }
        }
    }
    let mut found = Vec::new();
    for entry in branch.iter().skip(start) {
        if let EntryKind::ToolResult(result) = &entry.kind
            && let Some(name) = calls.get(&result.call_id)
        {
            found.push(ToolObservation {
                name: name.clone(),
                is_error: result.is_error,
                exit: result
                    .details
                    .as_ref()
                    .and_then(|details| details.get("exit_code"))
                    .and_then(|code| code.as_i64())
                    .and_then(|code| i32::try_from(code).ok()),
            });
        }
    }
    found
}

/// The result of one prompt attempt.
#[derive(Debug, Clone)]
pub struct StepReport {
    pub status: StepStatus,
    /// Facts after the turn, cumulative for the workflow.
    pub facts: Facts,
    /// Tool results produced during this attempt.
    pub tools: Vec<ToolObservation>,
    /// Verify result produced during this attempt.
    pub verify: VerifyState,
    /// One line for the journal, e.g. the last assistant text.
    pub detail: Option<String>,
}

impl StepReport {
    pub fn succeeded(facts: Facts) -> Self {
        Self {
            status: StepStatus::Succeeded,
            facts,
            tools: Vec::new(),
            verify: VerifyState::None,
            detail: None,
        }
    }

    pub fn failed(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: StepStatus::Failed {
                code: code.into(),
                message: message.into(),
            },
            facts: Facts::default(),
            tools: Vec::new(),
            verify: VerifyState::None,
            detail: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum StepStatus {
    Succeeded,
    Failed { code: String, message: String },
    Cancelled,
}

/// What the user chose at an approval gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    Accepted,
    Denied,
    Cancelled,
}

/// The engine's only dependency on the outside world. In production this is
/// the agent loop; in tests it is a scripted executor.
#[async_trait]
pub trait StepExecutor {
    /// Run one prompt attempt. `previous` is the failure that caused a retry.
    async fn prompt(&mut self, step: &StepSpec, attempt: u32, previous: Option<&str>)
    -> StepReport;

    /// Ask the user. Must block until a decision or cancellation.
    async fn approve(&mut self, step: &StepSpec) -> Approval;
}

/// Where the run is stored, and whether to continue an earlier one.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub journal_path: PathBuf,
    /// Directory artifacts are resolved against.
    pub cwd: PathBuf,
    pub resume: bool,
    /// Session created for this run, stored for resume.
    pub session_id: Option<String>,
    pub session_file: Option<PathBuf>,
    /// Write the journal to disk. `--no-session` keeps it in memory.
    pub persist: bool,
    /// Redact secret-shaped values before they reach the journal.
    pub redact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Completed,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRecord {
    pub id: String,
    pub status: StepState,
    pub attempts: u32,
    /// Hash of the step definition. A changed step is not treated as
    /// completed on resume.
    #[serde(default)]
    pub fingerprint: String,
    /// SHA-256 of every artifact the step was checked against when it
    /// completed. A resume trusts the completed step only while each one
    /// still hashes the same. Empty in journals written before this field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub checked: BTreeMap<String, String>,
    /// Non-derived facts recorded after a successful prompt. On resume they
    /// must be restored in workflow order, not taken from a later step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_facts: Option<Facts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub step: String,
    pub decision: Approval,
    pub at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Durable state for one workflow run. A restart resumes from this file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(default)]
    pub facts: Facts,
    #[serde(default)]
    pub steps: Vec<StepRecord>,
    #[serde(default)]
    pub approvals: Vec<ApprovalRecord>,
    pub status: RunState,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

impl Journal {
    fn new(workflow: &str) -> Self {
        let now = now();
        Self {
            workflow: workflow.to_string(),
            session_id: None,
            session_file: None,
            facts: Facts::default(),
            steps: Vec::new(),
            approvals: Vec::new(),
            status: RunState::Running,
            started_at: now.clone(),
            updated_at: now,
            failure: None,
        }
    }

    pub fn step(&self, id: &str) -> Option<&StepRecord> {
        self.steps.iter().find(|step| step.id == id)
    }

    fn step_mut(&mut self, id: &str) -> Option<&mut StepRecord> {
        self.steps.iter_mut().find(|step| step.id == id)
    }

    fn ensure_step(&mut self, id: &str) -> &mut StepRecord {
        if self.step(id).is_none() {
            self.steps.push(StepRecord {
                id: id.to_string(),
                status: StepState::Pending,
                attempts: 0,
                fingerprint: String::new(),
                checked: BTreeMap::new(),
                result_facts: None,
                detail: None,
                started_at: now(),
                finished_at: None,
            });
        }
        self.step_mut(id).expect("step was just inserted")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|error| format!("cannot parse {}: {error}", path.display()))
    }

    pub fn save(&mut self, path: &Path) -> Result<(), String> {
        use std::io::Write;
        self.updated_at = now();
        let Some(parent) = path.parent() else {
            return Err(format!("{} has no parent directory", path.display()));
        };
        crate::platform::fs::create_private_dir(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("cannot encode workflow state: {error}"))?;
        let mut file = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            crate::platform::fs::apply_private_mode(&mut options);
            options
                .open(&tmp)
                .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?
        };
        file.write_all(&body)
            .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
        drop(file);
        let _ = crate::platform::fs::set_private_file(&tmp);
        if let Err(error) = crate::platform::fs::atomic_replace(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("cannot replace {}: {error}", path.display()));
        }
        Ok(())
    }
}

/// A typed workflow failure. The code is stable and names the step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFailure {
    pub code: &'static str,
    pub step: Option<String>,
    pub message: String,
}

impl WorkflowFailure {
    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn step(&self) -> Option<&str> {
        self.step.as_deref()
    }
}

impl std::fmt::Display for WorkflowFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.step {
            Some(step) => write!(f, "{} ({step}): {}", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

/// Emitted for the CLI and for tests. Serializes as a tagged JSON object.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    WorkflowStarted {
        workflow: String,
        steps: usize,
        resumed: bool,
    },
    StepStarted {
        step: String,
        attempt: u32,
    },
    StepSucceeded {
        step: String,
        attempts: u32,
    },
    StepSkipped {
        step: String,
        reason: String,
    },
    StepRetry {
        step: String,
        attempt: u32,
        reason: String,
    },
    ApprovalRequested {
        step: String,
        message: String,
    },
    ApprovalRecorded {
        step: String,
        decision: Approval,
    },
    ArtifactChecked {
        artifact: String,
        ok: bool,
    },
    /// A completed step's saved check no longer holds: an artifact it was
    /// checked against changed or vanished. The step runs again.
    StaleCheck {
        step: String,
        artifacts: Vec<String>,
    },
    WorkflowFinished {
        status: RunState,
    },
    Failure {
        code: String,
        step: Option<String>,
        message: String,
    },
}

pub struct RunReport {
    pub journal: Journal,
    pub events: Vec<Event>,
    pub failure: Option<WorkflowFailure>,
}

/// Run every step in order, persisting after each change. Resume trusts the
/// completed prefix and invalidates later prompt results if an earlier step
/// is reopened.
pub async fn execute(
    spec: &crate::workflows::WorkflowSpec,
    options: RunOptions,
    executor: &mut dyn StepExecutor,
    on_event: &mut dyn FnMut(&Event),
) -> RunReport {
    let redactor = crate::security::redact::Redactor::new(options.redact);
    let mut run = match begin_run(spec, &options, &redactor, on_event) {
        Ok(run) => run,
        Err(report) => return *report,
    };
    if let Err(report) = run.save(on_event) {
        return *report;
    }

    for (index, step) in spec.steps.iter().enumerate() {
        if let Err(report) = run.step(index, step, executor, on_event).await {
            return *report;
        }
    }

    if let Err(report) = run.check_final_artifacts(on_event) {
        return *report;
    }
    run.finish(on_event)
}

/// A report that stopped a phase early; the caller returns it from `execute`.
type Stop = Box<RunReport>;

/// The run's mutable state, threaded through each phase of `execute`.
struct RunCtx<'a> {
    spec: &'a crate::workflows::WorkflowSpec,
    options: &'a RunOptions,
    redactor: &'a crate::security::redact::Redactor,
    journal: Journal,
    facts: Facts,
    // Only processed steps contribute to the current condition fact.
    through: usize,
    events: Vec<Event>,
}

impl RunCtx<'_> {
    fn emit(&mut self, on_event: &mut dyn FnMut(&Event), event: Event) {
        push(&mut self.events, on_event, event);
    }

    /// Refresh the derived facts after the journal changed.
    fn sync_facts(&mut self) {
        self.facts.steps_completed = self.spec.steps[..self.through]
            .iter()
            .filter(|step| {
                self.journal
                    .step(&step.id)
                    .is_some_and(|record| record.status == StepState::Completed)
            })
            .count() as u64;
        self.journal.facts = self.facts.clone();
    }

    /// Persist the journal, turning a write error into a failed report.
    fn save(&mut self, on_event: &mut dyn FnMut(&Event)) -> Result<(), Stop> {
        self.journal
            .steps
            .sort_by_key(|record| self.spec.steps.iter().position(|step| step.id == record.id));
        match save_state(&mut self.journal, self.options) {
            Ok(()) => Ok(()),
            Err(message) => Err(self.fail(state_failure(message), on_event)),
        }
    }

    /// End the run with `failure`, consuming its state into the report. The
    /// caller returns immediately, so the emptied fields are never read.
    fn fail(&mut self, failure: WorkflowFailure, on_event: &mut dyn FnMut(&Event)) -> Stop {
        let journal = std::mem::replace(&mut self.journal, Journal::new(&self.spec.name));
        let events = std::mem::take(&mut self.events);
        Box::new(fail(
            journal,
            events,
            failure,
            self.options,
            self.redactor,
            on_event,
        ))
    }

    /// End the run as cancelled, consuming its state into the report.
    fn cancel(&mut self, step: Option<String>, on_event: &mut dyn FnMut(&Event)) -> Stop {
        let journal = std::mem::replace(&mut self.journal, Journal::new(&self.spec.name));
        let events = std::mem::take(&mut self.events);
        Box::new(cancel(journal, events, step, self.options, on_event))
    }
}

/// Load or create the journal and state the run, emitting `WorkflowStarted`.
fn begin_run<'a>(
    spec: &'a crate::workflows::WorkflowSpec,
    options: &'a RunOptions,
    redactor: &'a crate::security::redact::Redactor,
    on_event: &mut dyn FnMut(&Event),
) -> Result<RunCtx<'a>, Stop> {
    let mut events = Vec::new();
    let mut journal = if options.resume && options.journal_path.is_file() {
        match Journal::load(&options.journal_path) {
            Ok(journal) if journal.workflow == spec.name => journal,
            Ok(journal) => {
                let message = format!(
                    "{} belongs to workflow {:?}, not {:?}",
                    options.journal_path.display(),
                    journal.workflow,
                    spec.name
                );
                // Never overwrite another workflow's resume state.
                let failure = WorkflowFailure {
                    code: "workflow_state_mismatch",
                    step: None,
                    message,
                };
                push(
                    &mut events,
                    on_event,
                    Event::Failure {
                        code: failure.code.to_string(),
                        step: None,
                        message: redactor.redact_owned(&failure.message),
                    },
                );
                return Err(Box::new(RunReport {
                    journal: Journal::new(&spec.name),
                    events,
                    failure: Some(failure),
                }));
            }
            Err(message) => {
                let mut run = RunCtx {
                    spec,
                    options,
                    redactor,
                    journal: Journal::new(&spec.name),
                    facts: Facts::default(),
                    through: 0,
                    events,
                };
                return Err(run.fail(
                    WorkflowFailure {
                        code: "workflow_state_invalid",
                        step: None,
                        message,
                    },
                    on_event,
                ));
            }
        }
    } else {
        Journal::new(&spec.name)
    };

    journal.workflow = spec.name.clone();
    journal.status = RunState::Running;
    journal.failure = None;
    if let Some(session_id) = &options.session_id {
        journal.session_id = Some(session_id.clone());
    }
    if let Some(session_file) = &options.session_file {
        journal.session_file = Some(session_file.display().to_string());
    }
    // Journal entries normally appear in execution order. A removed or
    // moved step also changes the inputs of subsequent prompt steps.
    if options.resume {
        let prefix = journal
            .steps
            .iter()
            .zip(&spec.steps)
            .take_while(|(record, step)| record.id == step.id)
            .count();
        if prefix < journal.steps.len() {
            invalidate_from(&mut journal, spec, prefix);
        }
        journal
            .steps
            .retain(|record| spec.steps.iter().any(|step| step.id == record.id));
    }
    // Old journals do not have per-step facts, so keep their legacy
    // fallback until a successful prompt provides a checkpoint.
    let mut facts = if journal
        .steps
        .iter()
        .any(|record| record.result_facts.is_some())
    {
        Facts::default()
    } else {
        journal.facts.clone()
    };
    facts.steps_completed = 0;
    journal.facts = facts.clone();

    let mut run = RunCtx {
        spec,
        options,
        redactor,
        journal,
        facts,
        through: 0,
        events,
    };
    run.emit(
        on_event,
        Event::WorkflowStarted {
            workflow: spec.name.clone(),
            steps: spec.steps.len(),
            resumed: options.resume,
        },
    );
    Ok(run)
}

impl RunCtx<'_> {
    /// Decide whether `step` still runs, then dispatch to its approval gate or
    /// prompt attempts. `Ok(())` means the workflow continues to the next step.
    async fn step(
        &mut self,
        index: usize,
        step: &StepSpec,
        executor: &mut dyn StepExecutor,
        on_event: &mut dyn FnMut(&Event),
    ) -> Result<(), Stop> {
        self.through = index;
        self.sync_facts();
        let condition_met = step
            .when
            .as_ref()
            .is_none_or(|condition| condition.evaluate(&self.facts));
        self.through = index + 1;
        let fingerprint = step_fingerprint(step);
        let prior = self.journal.step(&step.id).cloned();
        let unchanged = prior
            .as_ref()
            .is_some_and(|record| record.fingerprint == fingerprint);
        let stale = prior
            .as_ref()
            .filter(|record| record.status == StepState::Completed)
            .map(|record| stale_artifacts(record, &self.options.cwd))
            .unwrap_or_default();
        if self.options.resume && unchanged && !stale.is_empty() {
            // Reported once: the rerun replaces the record and its hashes.
            self.emit(
                on_event,
                Event::StaleCheck {
                    step: step.id.clone(),
                    artifacts: stale.clone(),
                },
            );
        }
        if self.options.resume
            && unchanged
            && stale.is_empty()
            && prior.as_ref().is_some_and(|record| match record.status {
                StepState::Completed => !step.is_approval() || condition_met,
                StepState::Skipped => !step.is_approval() || !condition_met,
                _ => false,
            })
        {
            if let Some(facts) = prior
                .as_ref()
                .and_then(|record| record.result_facts.as_ref())
            {
                self.facts = facts.clone();
            }
            self.sync_facts();
            self.emit(
                on_event,
                Event::StepSkipped {
                    step: step.id.clone(),
                    reason: "completed in an earlier run".into(),
                },
            );
            return Ok(());
        }

        // Everything that reaches this point is about to run. Mark it
        // Pending before any work so a crash during a fresh run cannot leave
        // a stale Completed record from an earlier invocation.
        if self.options.resume {
            // Persist this invalidation together with Pending, before the
            // prompt can modify any inputs. A crash here cannot resurrect a
            // stale downstream completion on the next resume.
            invalidate_from(&mut self.journal, self.spec, index + 1);
        }
        {
            let record = self.journal.ensure_step(&step.id);
            record.fingerprint = fingerprint.clone();
            record.status = StepState::Pending;
            record.checked.clear();
            record.result_facts = None;
            record.detail = None;
            record.finished_at = None;
            if !unchanged {
                record.attempts = 0;
            }
        }
        self.save(on_event)?;

        if !condition_met {
            let record = self.journal.ensure_step(&step.id);
            record.status = StepState::Skipped;
            record.detail = Some("condition was false".into());
            record.finished_at = Some(now());
            self.sync_facts();
            self.save(on_event)?;
            self.emit(
                on_event,
                Event::StepSkipped {
                    step: step.id.clone(),
                    reason: "condition was false".into(),
                },
            );
            return Ok(());
        }

        if step.is_approval() {
            return self.approval_step(step, executor, on_event).await;
        }
        self.prompt_step(step, executor, on_event, fingerprint, prior, unchanged)
            .await
    }

    /// Record one approval decision and settle the step from it.
    async fn approval_step(
        &mut self,
        step: &StepSpec,
        executor: &mut dyn StepExecutor,
        on_event: &mut dyn FnMut(&Event),
    ) -> Result<(), Stop> {
        let message = step.message.clone().unwrap_or_default();
        self.emit(
            on_event,
            Event::ApprovalRequested {
                step: step.id.clone(),
                message: message.clone(),
            },
        );
        let decision = executor.approve(step).await;
        self.journal.approvals.push(ApprovalRecord {
            step: step.id.clone(),
            decision,
            at: now(),
        });
        self.emit(
            on_event,
            Event::ApprovalRecorded {
                step: step.id.clone(),
                decision,
            },
        );
        match decision {
            Approval::Accepted => self.approval_accepted(step, on_event),
            Approval::Denied => Err(self.approval_denied(step, message, on_event)),
            Approval::Cancelled => {
                let record = self.journal.ensure_step(&step.id);
                record.status = StepState::Pending;
                record.detail = Some("cancelled".into());
                Err(self.cancel(Some(step.id.clone()), on_event))
            }
        }
    }

    fn approval_accepted(
        &mut self,
        step: &StepSpec,
        on_event: &mut dyn FnMut(&Event),
    ) -> Result<(), Stop> {
        if let Some(reason) = missing_artifacts(&step.artifacts, &self.options.cwd) {
            let record = self.journal.ensure_step(&step.id);
            record.status = StepState::Failed;
            record.attempts = 1;
            record.detail = Some("accepted, but an artifact is missing".into());
            record.finished_at = Some(now());
            self.journal.facts = self.facts.clone();
            return Err(self.fail(
                WorkflowFailure {
                    code: "workflow_artifact_missing",
                    step: Some(step.id.clone()),
                    message: reason,
                },
                on_event,
            ));
        }
        for artifact in &step.artifacts {
            self.emit(
                on_event,
                Event::ArtifactChecked {
                    artifact: artifact.clone(),
                    ok: true,
                },
            );
        }
        let checked = artifact_digests(step, &self.options.cwd);
        refresh_earlier(&mut self.journal, self.spec, &step.id, &self.options.cwd);
        let record = self.journal.ensure_step(&step.id);
        record.status = StepState::Completed;
        record.attempts = 1;
        record.checked = checked;
        record.detail = Some("accepted".into());
        record.finished_at = Some(now());
        self.sync_facts();
        self.save(on_event)
    }

    fn approval_denied(
        &mut self,
        step: &StepSpec,
        message: String,
        on_event: &mut dyn FnMut(&Event),
    ) -> Stop {
        let record = self.journal.ensure_step(&step.id);
        record.status = StepState::Failed;
        record.attempts = 1;
        record.detail = Some("denied".into());
        record.finished_at = Some(now());
        self.journal.facts = self.facts.clone();
        self.fail(
            WorkflowFailure {
                code: "workflow_approval_denied",
                step: Some(step.id.clone()),
                message,
            },
            on_event,
        )
    }

    /// Run a prompt step's attempts, retrying while the budget allows.
    async fn prompt_step(
        &mut self,
        step: &StepSpec,
        executor: &mut dyn StepExecutor,
        on_event: &mut dyn FnMut(&Event),
        fingerprint: String,
        prior: Option<StepRecord>,
        unchanged: bool,
    ) -> Result<(), Stop> {
        // A step left Pending by a crash continues its budget. A Failed step
        // is only resumed by a human `--resume`, which starts a fresh budget
        // for this invocation; the journal keeps the cumulative attempt count.
        let mut attempt = if self.options.resume
            && unchanged
            && prior
                .as_ref()
                .is_some_and(|record| record.status == StepState::Pending)
        {
            prior.as_ref().map(|record| record.attempts).unwrap_or(0)
        } else {
            0
        };
        if attempt > step.retry {
            let record = self.journal.ensure_step(&step.id);
            record.status = StepState::Failed;
            record.finished_at = Some(now());
            self.journal.facts = self.facts.clone();
            return Err(self.fail(
                WorkflowFailure {
                    code: "workflow_step_failed",
                    step: Some(step.id.clone()),
                    message: format!(
                        "retry budget exhausted after {attempt} attempt{}; change the step or start a new run",
                        if attempt == 1 { "" } else { "s" }
                    ),
                },
                on_event,
            ));
        }

        let mut previous: Option<String> = None;
        loop {
            attempt += 1;
            self.emit(
                on_event,
                Event::StepStarted {
                    step: step.id.clone(),
                    attempt,
                },
            );
            {
                let record = self.journal.ensure_step(&step.id);
                record.attempts = record.attempts.saturating_add(1);
                record.fingerprint = fingerprint.clone();
            }
            self.save(on_event)?;

            let report = executor.prompt(step, attempt, previous.as_deref()).await;
            self.facts = report.facts.clone();
            self.sync_facts();

            match attempt_outcome(step, &report, &self.options.cwd) {
                AttemptOutcome::Succeeded => {
                    for artifact in &step.artifacts {
                        self.emit(
                            on_event,
                            Event::ArtifactChecked {
                                artifact: artifact.clone(),
                                ok: true,
                            },
                        );
                    }
                    let checked = artifact_digests(step, &self.options.cwd);
                    refresh_earlier(&mut self.journal, self.spec, &step.id, &self.options.cwd);
                    let record = self.journal.ensure_step(&step.id);
                    record.status = StepState::Completed;
                    record.checked = checked;
                    record.result_facts = Some(self.facts.clone());
                    record.detail = report
                        .detail
                        .as_deref()
                        .map(|detail| self.redactor.redact_owned(detail));
                    record.finished_at = Some(now());
                    self.sync_facts();
                    self.save(on_event)?;
                    self.emit(
                        on_event,
                        Event::StepSucceeded {
                            step: step.id.clone(),
                            attempts: attempt,
                        },
                    );
                    return Ok(());
                }
                AttemptOutcome::Cancelled => {
                    return Err(self.cancel(Some(step.id.clone()), on_event));
                }
                AttemptOutcome::Unmet(reason) => {
                    if attempt < step.retry + 1 {
                        self.emit(
                            on_event,
                            Event::StepRetry {
                                step: step.id.clone(),
                                attempt,
                                reason: reason.clone(),
                            },
                        );
                        previous = Some(reason);
                        continue;
                    }
                    let record = self.journal.ensure_step(&step.id);
                    record.status = StepState::Failed;
                    record.detail = Some(self.redactor.redact_owned(&reason));
                    record.finished_at = Some(now());
                    self.journal.facts = self.facts.clone();
                    return Err(self.fail(
                        WorkflowFailure {
                            code: "workflow_step_failed",
                            step: Some(step.id.clone()),
                            message: reason,
                        },
                        on_event,
                    ));
                }
            }
        }
    }

    /// Check every artifact after the last step, reopening the owner of a
    /// missing one so `--resume` can recreate it.
    fn check_final_artifacts(&mut self, on_event: &mut dyn FnMut(&Event)) -> Result<(), Stop> {
        // Every artifact that belongs to a completed step must still exist,
        // and top-level artifacts are checked last. A later step cannot
        // delete an earlier step's declared output and still report success.
        let required = self.required_artifacts();
        let missing: Vec<String> = required
            .iter()
            .filter(|artifact| !artifact_ok(&self.options.cwd, artifact))
            .cloned()
            .collect();
        for artifact in &required {
            self.emit(
                on_event,
                Event::ArtifactChecked {
                    artifact: artifact.clone(),
                    ok: artifact_ok(&self.options.cwd, artifact),
                },
            );
        }
        if missing.is_empty() {
            return Ok(());
        }

        // The steps are recorded as completed, so a plain resume would skip
        // them and fail this same check again. Reopen each owner instead.
        self.reopen_artifact_owners(&missing);
        let names: Vec<&str> = missing.iter().map(String::as_str).collect();
        Err(self.fail(
            WorkflowFailure {
                code: "workflow_artifact_missing",
                step: None,
                message: format!("declared artifacts missing or empty: {}", names.join(", ")),
            },
            on_event,
        ))
    }

    fn required_artifacts(&self) -> Vec<String> {
        let mut required = self.spec.artifacts.clone();
        for step in &self.spec.steps {
            if self
                .journal
                .step(&step.id)
                .is_some_and(|record| record.status == StepState::Completed)
            {
                required.extend(step.artifacts.iter().cloned());
            }
        }
        let mut seen = HashSet::new();
        required.retain(|artifact| seen.insert(artifact.clone()));
        required
    }

    fn reopen_artifact_owners(&mut self, missing: &[String]) {
        let mut owners: HashMap<String, Vec<String>> = HashMap::new();
        for step in &self.spec.steps {
            // An approval gate cannot recreate a file; reopen the prompt step
            // that can.
            if step.is_approval() {
                continue;
            }
            for artifact in &step.artifacts {
                owners
                    .entry(artifact.clone())
                    .or_default()
                    .push(step.id.clone());
            }
        }
        let mut reopen: Vec<String> = Vec::new();
        for artifact in missing {
            if let Some(ids) = owners.get(artifact.as_str()) {
                for id in ids {
                    if !reopen.contains(id) {
                        reopen.push(id.clone());
                    }
                }
            }
        }
        if reopen.is_empty()
            && let Some(step) = self.spec.steps.iter().rev().find(|step| {
                !step.is_approval()
                    && self
                        .journal
                        .step(&step.id)
                        .is_some_and(|record| record.status == StepState::Completed)
            })
        {
            reopen.push(step.id.clone());
        }
        for id in &reopen {
            let record = self.journal.ensure_step(id);
            if record.status == StepState::Completed {
                record.status = StepState::Pending;
                record.attempts = 0;
                record.detail =
                    Some("final artifact check failed; rerun this step to recreate it".into());
                record.finished_at = None;
            }
        }
        self.sync_facts();
    }

    fn finish(mut self, on_event: &mut dyn FnMut(&Event)) -> RunReport {
        self.journal.status = RunState::Completed;
        self.journal.facts = self.facts.clone();
        if let Err(report) = self.save(on_event) {
            return *report;
        }
        self.emit(
            on_event,
            Event::WorkflowFinished {
                status: RunState::Completed,
            },
        );
        RunReport {
            journal: self.journal,
            events: self.events,
            failure: None,
        }
    }
}

/// What one prompt attempt came to.
enum AttemptOutcome {
    Succeeded,
    Cancelled,
    /// The failure that blocks completion and, when retries remain, the reason
    /// fed to the next attempt.
    Unmet(String),
}

fn attempt_outcome(step: &StepSpec, report: &StepReport, cwd: &Path) -> AttemptOutcome {
    match &report.status {
        StepStatus::Cancelled => return AttemptOutcome::Cancelled,
        StepStatus::Failed { code, message } => {
            // The shared turn gate correctly blocks a failed project check.
            // A workflow can explicitly designate that red check as evidence
            // for this stage (e.g. reproduce a regression before repairing it).
            if !(code == "verify_failed"
                && matches!(step.require, Requirement::Verify { passed: false })
                && report.verify == VerifyState::Fail)
            {
                return AttemptOutcome::Unmet(format!("{code}: {message}"));
            }
        }
        StepStatus::Succeeded => {}
    }
    if let Some(reason) = requirement_failure(step, report, cwd) {
        return AttemptOutcome::Unmet(reason);
    }
    match missing_artifacts(&step.artifacts, cwd) {
        Some(reason) => AttemptOutcome::Unmet(reason),
        None => AttemptOutcome::Succeeded,
    }
}

/// Without explicit dependencies, every later prompt may consume an earlier
/// step's output. Keep manual approval decisions for identical gates, but
/// re-evaluate their conditions in the new execution order.
fn invalidate_from(journal: &mut Journal, spec: &crate::workflows::WorkflowSpec, index: usize) {
    let Some(suffix) = spec.steps.get(index..) else {
        return;
    };
    for step in suffix.iter().filter(|step| !step.is_approval()) {
        if let Some(record) = journal.step_mut(&step.id) {
            record.status = StepState::Pending;
            record.attempts = 0;
            record.checked.clear();
            record.result_facts = None;
            record.detail = None;
            record.finished_at = None;
        }
    }
}

/// Hash the fields that decide what a step does. A resumed step whose
/// definition changed is rerun instead of being skipped by id alone.
pub(crate) fn step_fingerprint(step: &StepSpec) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{:?}|{}|{}|{:?}|{:?}|{}|{:?}",
        step.run,
        step.prompt,
        step.message.as_deref().unwrap_or(""),
        step.when,
        step.require,
        step.retry,
        step.artifacts
    ));
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn save_state(journal: &mut Journal, options: &RunOptions) -> Result<(), String> {
    if options.persist {
        journal.save(&options.journal_path)
    } else {
        Ok(())
    }
}

fn requirement_failure(step: &StepSpec, report: &StepReport, cwd: &Path) -> Option<String> {
    match &step.require {
        Requirement::None => None,
        Requirement::Tool { name, exit } => {
            let Some(observed) = report.tools.iter().rev().find(|tool| &tool.name == name) else {
                return Some(format!("the step did not call tool {name}"));
            };
            if let Some(expected) = exit {
                match observed.exit {
                    Some(actual) if actual == *expected => {}
                    Some(actual) => {
                        return Some(format!("{name} exited {actual}, required {expected}"));
                    }
                    None => {
                        return Some(format!(
                            "{name} did not report an exit code, required {expected}"
                        ));
                    }
                }
            } else if observed.is_error {
                return Some(format!("{name} failed"));
            }
            None
        }
        Requirement::Verify { passed } => {
            let expected = if *passed {
                VerifyState::Pass
            } else {
                VerifyState::Fail
            };
            if report.verify == expected {
                None
            } else {
                Some(format!(
                    "verify was {:?}, required {:?}",
                    report.verify, expected
                ))
            }
        }
        Requirement::Artifact(name) => {
            if artifact_ok(cwd, name) {
                None
            } else {
                Some(format!("artifact {name:?} is missing or empty"))
            }
        }
    }
}

/// Every artifact a step is checked against: its declared artifacts and an
/// artifact requirement.
fn checked_artifacts(step: &StepSpec) -> Vec<String> {
    let mut names = step.artifacts.clone();
    if let Requirement::Artifact(name) = &step.require
        && !names.contains(name)
    {
        names.push(name.clone());
    }
    names
}

/// SHA-256 of an artifact's content, when it passes [`artifact_ok`].
pub fn artifact_digest(cwd: &Path, name: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    if !artifact_ok(cwd, name) {
        return None;
    }
    let bytes = std::fs::read(cwd.join(name)).ok()?;
    Some(
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn artifact_digests(step: &StepSpec, cwd: &Path) -> BTreeMap<String, String> {
    checked_artifacts(step)
        .into_iter()
        .filter_map(|name| artifact_digest(cwd, &name).map(|digest| (name, digest)))
        .collect()
}

/// A step that completes during a run may legitimately change an earlier
/// step's artifact (a later step appends to a report). Those changes are the
/// workflow's own, so the earlier steps' saved hashes move with them; only a
/// change made outside a run makes a check stale. Only steps before
/// `current` are refreshed: they were already checked in this run.
fn refresh_earlier(
    journal: &mut Journal,
    spec: &crate::workflows::WorkflowSpec,
    current: &str,
    cwd: &Path,
) {
    for step in spec.steps.iter().take_while(|step| step.id != current) {
        let Some(record) = journal.step_mut(&step.id) else {
            continue;
        };
        if record.status != StepState::Completed {
            continue;
        }
        for (name, digest) in record.checked.iter_mut() {
            if let Some(now) = artifact_digest(cwd, name) {
                *digest = now;
            }
        }
    }
}

/// Artifacts whose content no longer matches the hash saved when the step
/// completed, or that are gone.
fn stale_artifacts(record: &StepRecord, cwd: &Path) -> Vec<String> {
    record
        .checked
        .iter()
        .filter(|(name, digest)| artifact_digest(cwd, name).as_deref() != Some(digest.as_str()))
        .map(|(name, _)| name.clone())
        .collect()
}

/// True when the artifact exists under `cwd`, is a non-empty file, and still
/// resolves inside `cwd` after symlinks.
pub fn artifact_ok(cwd: &Path, name: &str) -> bool {
    if validate_artifact(name).is_err() {
        return false;
    }
    let Ok(root) = cwd.canonicalize() else {
        return false;
    };
    let Ok(real) = cwd.join(name).canonicalize() else {
        return false;
    };
    crate::platform::fs::contains(&root, &real)
        && real.is_file()
        && std::fs::metadata(&real)
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
}

fn missing_artifacts(artifacts: &[String], cwd: &Path) -> Option<String> {
    let missing: Vec<&str> = artifacts
        .iter()
        .filter(|name| !artifact_ok(cwd, name))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "declared artifact{} {} missing or empty",
            if missing.len() == 1 { "" } else { "s" },
            missing.join(", ")
        ))
    }
}

fn state_failure(message: String) -> WorkflowFailure {
    WorkflowFailure {
        code: "workflow_state_failed",
        step: None,
        message,
    }
}

fn push(events: &mut Vec<Event>, on_event: &mut dyn FnMut(&Event), event: Event) {
    on_event(&event);
    events.push(event);
}

fn fail(
    mut journal: Journal,
    mut events: Vec<Event>,
    mut failure: WorkflowFailure,
    options: &RunOptions,
    redactor: &crate::security::redact::Redactor,
    on_event: &mut dyn FnMut(&Event),
) -> RunReport {
    failure.message = redactor.redact_owned(&failure.message);
    journal.status = RunState::Failed;
    journal.failure = Some(failure.to_string());
    let _ = save_state(&mut journal, options);
    push(
        &mut events,
        on_event,
        Event::Failure {
            code: failure.code.to_string(),
            step: failure.step.clone(),
            message: failure.message.clone(),
        },
    );
    RunReport {
        journal,
        events,
        failure: Some(failure),
    }
}

fn cancel(
    mut journal: Journal,
    mut events: Vec<Event>,
    step: Option<String>,
    options: &RunOptions,
    on_event: &mut dyn FnMut(&Event),
) -> RunReport {
    journal.status = RunState::Cancelled;
    journal.failure = Some("workflow cancelled".into());
    let _ = save_state(&mut journal, options);
    push(
        &mut events,
        on_event,
        Event::WorkflowFinished {
            status: RunState::Cancelled,
        },
    );
    RunReport {
        journal,
        events,
        failure: Some(WorkflowFailure {
            code: "workflow_cancelled",
            step,
            message: "the workflow was cancelled".into(),
        }),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Validate and normalize a step definition shared by file and bundled
/// workflows.
pub fn validate_step(
    id: &str,
    run: StepRun,
    prompt: &str,
    message: Option<&str>,
    when: Option<&str>,
    retry: u32,
    artifacts: &[String],
) -> Result<(Option<Condition>, String, Vec<String>), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("step has an empty id".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "step id {id:?} must use lowercase letters, digits, - or _"
        ));
    }
    if retry > MAX_RETRIES {
        return Err(format!(
            "step {id:?} asks for {retry} retries; the maximum is {MAX_RETRIES}"
        ));
    }
    match run {
        StepRun::Prompt if prompt.trim().is_empty() => {
            return Err(format!("prompt step {id:?} has no prompt"));
        }
        StepRun::Approval if message.is_none_or(|message| message.trim().is_empty()) => {
            return Err(format!("approval step {id:?} has no message"));
        }
        _ => {}
    }
    let condition = when.map(Condition::parse).transpose()?;
    for artifact in artifacts {
        validate_artifact(artifact)?;
    }
    if artifacts.len() > MAX_ARTIFACTS {
        return Err(format!(
            "step {id:?} declares {} artifacts; the maximum is {MAX_ARTIFACTS}",
            artifacts.len()
        ));
    }
    Ok((condition, prompt.trim().to_string(), artifacts.to_vec()))
}

/// Artifacts are confined to the working directory: a workflow cannot declare
/// `/etc/shadow` or `../outside` and have the engine read it.
pub fn validate_artifact(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("artifact name is empty".into());
    }
    let path = Path::new(name);
    // `has_root` catches `/etc/passwd` and `\Windows\...` on Windows, where
    // `is_absolute` is false without a drive prefix.
    if path.is_absolute() || path.has_root() {
        return Err(format!(
            "artifact {name:?} must be relative to the working directory"
        ));
    }
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "artifact {name:?} must not contain . or .. segments"
                ));
            }
        }
    }
    Ok(())
}

/// True when `name` resolves under `cwd`.
pub fn artifact_within(cwd: &Path, name: &str) -> bool {
    validate_artifact(name).is_ok() && crate::platform::fs::contains(cwd, &cwd.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, SessionData};
    use crate::workflows::{StepSpec, WorkflowSpec};

    fn spec(steps: Vec<StepSpec>, artifacts: Vec<String>) -> WorkflowSpec {
        WorkflowSpec {
            name: "release".into(),
            description: None,
            profile: None,
            prompt: String::new(),
            skills: Vec::new(),
            tools: Vec::new(),
            steps,
            artifacts,
        }
    }

    fn prompt_step(id: &str, retry: u32, require: Requirement) -> StepSpec {
        StepSpec {
            id: id.into(),
            run: StepRun::Prompt,
            prompt: format!("do {id}"),
            message: None,
            when: None,
            require,
            retry,
            artifacts: Vec::new(),
        }
    }

    fn approval_step(id: &str) -> StepSpec {
        StepSpec {
            id: id.into(),
            run: StepRun::Approval,
            prompt: String::new(),
            message: Some("push?".into()),
            when: None,
            require: Requirement::None,
            retry: 0,
            artifacts: Vec::new(),
        }
    }

    #[derive(Clone)]
    enum Action {
        /// Remove a file on the Nth prompt call (1-based).
        Remove { path: PathBuf, at: usize },
        /// Write a file on the Nth prompt call (1-based).
        Create {
            path: PathBuf,
            content: String,
            at: usize,
        },
    }

    struct Fake {
        /// One report per prompt attempt, in order. Exhausted means success.
        reports: Vec<StepReport>,
        calls: Vec<(String, u32, Option<String>)>,
        approvals: Vec<Approval>,
        approval_calls: Vec<String>,
        actions: Vec<Action>,
        prompts: usize,
    }

    impl Fake {
        fn new(reports: Vec<StepReport>, approvals: Vec<Approval>) -> Self {
            Self {
                reports,
                calls: Vec::new(),
                approvals,
                approval_calls: Vec::new(),
                actions: Vec::new(),
                prompts: 0,
            }
        }

        fn with_action(mut self, action: Action) -> Self {
            self.actions.push(action);
            self
        }
    }

    #[async_trait]
    impl StepExecutor for Fake {
        async fn prompt(
            &mut self,
            step: &StepSpec,
            attempt: u32,
            previous: Option<&str>,
        ) -> StepReport {
            self.calls
                .push((step.id.clone(), attempt, previous.map(str::to_string)));
            self.prompts += 1;
            if self.actions.first().is_some_and(|action| {
                matches!(action, Action::Remove { at, .. } | Action::Create { at, .. } if *at == self.prompts)
            }) {
                let action = self.actions.remove(0);
                match action {
                    Action::Remove { path, .. } => {
                        let _ = std::fs::remove_file(path);
                    }
                    Action::Create {
                        path, content, ..
                    } => {
                        let _ = std::fs::create_dir_all(
                            path.parent().unwrap_or_else(|| Path::new(".")),
                        );
                        let _ = std::fs::write(path, content);
                    }
                }
            }
            if self.reports.is_empty() {
                StepReport::succeeded(Facts::default())
            } else {
                self.reports.remove(0)
            }
        }

        async fn approve(&mut self, step: &StepSpec) -> Approval {
            self.approval_calls.push(step.id.clone());
            if self.approvals.is_empty() {
                Approval::Accepted
            } else {
                self.approvals.remove(0)
            }
        }
    }

    fn temp_journal() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/run.json");
        (dir, path)
    }

    fn options(path: PathBuf, cwd: &Path, resume: bool) -> RunOptions {
        RunOptions {
            journal_path: path,
            cwd: cwd.to_path_buf(),
            resume,
            session_id: Some("s1".into()),
            session_file: None,
            persist: true,
            redact: false,
        }
    }

    /// Run `spec` against `fake`, journaling to `path` under `dir`.
    async fn run(
        spec: &WorkflowSpec,
        path: PathBuf,
        dir: &Path,
        resume: bool,
        fake: &mut Fake,
    ) -> RunReport {
        execute(spec, options(path, dir, resume), fake, &mut |_| {}).await
    }

    #[tokio::test]
    async fn a_failing_required_step_ends_the_workflow_and_names_it() {
        let (dir, path) = temp_journal();
        let mut fake = Fake::new(
            vec![StepReport {
                status: StepStatus::Succeeded,
                facts: Facts::default(),
                tools: vec![ToolObservation {
                    name: "bash".into(),
                    is_error: true,
                    exit: Some(1),
                }],
                verify: VerifyState::None,
                detail: None,
            }],
            vec![],
        );
        let spec = spec(
            vec![prompt_step(
                "reproduce",
                0,
                Requirement::Tool {
                    name: "bash".into(),
                    exit: Some(0),
                },
            )],
            vec![],
        );
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_step_failed");
        assert_eq!(failure.step.as_deref(), Some("reproduce"));
        assert!(failure.message.contains("bash exited 1"));
        assert_eq!(Journal::load(&path).unwrap().status, RunState::Failed);
    }

    #[tokio::test]
    async fn a_retry_runs_at_most_the_configured_times_and_logs_each_attempt() {
        let (dir, path) = temp_journal();
        let mut fake = Fake::new(
            vec![
                StepReport::failed("verify_failed", "first"),
                StepReport::failed("verify_failed", "second"),
                StepReport::succeeded(Facts::default()),
            ],
            vec![],
        );
        let spec = spec(vec![prompt_step("test", 2, Requirement::None)], vec![]);
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(fake.calls.len(), 3);
        assert_eq!(
            fake.calls.iter().map(|(_, a, _)| *a).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(fake.calls[2].2.as_deref().unwrap().contains("second"));
        let retries: Vec<_> = report
            .events
            .iter()
            .filter(|event| matches!(event, Event::StepRetry { .. }))
            .collect();
        assert_eq!(retries.len(), 2);
        assert_eq!(
            Journal::load(&path).unwrap().step("test").unwrap().attempts,
            3
        );

        // One more failure than retries is fatal, with no extra attempt.
        let (dir, path) = temp_journal();
        let mut fake = Fake::new(
            vec![
                StepReport::failed("verify_failed", "a"),
                StepReport::failed("verify_failed", "b"),
                StepReport::failed("verify_failed", "c"),
                StepReport::succeeded(Facts::default()),
            ],
            vec![],
        );
        let report = run(&spec, path, dir.path(), false, &mut fake).await;
        assert_eq!(fake.calls.len(), 3);
        assert_eq!(report.failure.unwrap().code, "workflow_step_failed");
    }

    #[tokio::test]
    async fn an_approval_gate_blocks_and_records_accept_or_deny() {
        let (dir, path) = temp_journal();
        let mut fake = Fake::new(vec![], vec![Approval::Accepted]);
        let spec = spec(
            vec![
                prompt_step("work", 0, Requirement::None),
                approval_step("push"),
            ],
            vec![],
        );
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        assert!(report.failure.is_none());
        assert_eq!(fake.approval_calls, vec!["push"]);
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.approvals.len(), 1);
        assert_eq!(journal.approvals[0].decision, Approval::Accepted);
        assert_eq!(journal.step("push").unwrap().status, StepState::Completed);

        let (dir, path) = temp_journal();
        let mut fake = Fake::new(vec![], vec![Approval::Denied]);
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_approval_denied");
        assert_eq!(failure.step.as_deref(), Some("push"));
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.approvals[0].decision, Approval::Denied);
        assert_eq!(journal.step("push").unwrap().status, StepState::Failed);
    }

    #[tokio::test]
    async fn a_missing_artifact_fails_before_success() {
        let (dir, path) = temp_journal();
        let mut fake = Fake::new(vec![], vec![]);
        let spec = spec(
            vec![prompt_step("work", 0, Requirement::None)],
            vec!["out/report.md".into()],
        );
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_artifact_missing");
        assert!(failure.message.contains("out/report.md"));
        assert_eq!(Journal::load(&path).unwrap().status, RunState::Failed);

        // An empty file is not an artifact.
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("out/report.md"), "").unwrap();
        let (_, path) = temp_journal();
        let mut fake = Fake::new(vec![], vec![]);
        let report = run(&spec, path, dir.path(), false, &mut fake).await;
        assert_eq!(report.failure.unwrap().code, "workflow_artifact_missing");

        std::fs::write(dir.path().join("out/report.md"), "done\n").unwrap();
        let (_, path) = temp_journal();
        let report = run(&spec, path, dir.path(), false, &mut fake).await;
        assert!(report.failure.is_none());
    }

    #[tokio::test]
    async fn resume_starts_at_the_first_incomplete_step() {
        let (dir, path) = temp_journal();
        let spec = spec(
            vec![
                prompt_step("one", 0, Requirement::None),
                prompt_step("two", 0, Requirement::None),
                prompt_step("three", 0, Requirement::None),
            ],
            vec![],
        );
        let mut fake = Fake::new(
            vec![
                StepReport::succeeded(Facts::default()),
                StepReport::failed("turn_failed", "boom"),
            ],
            vec![],
        );
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        assert_eq!(report.failure.unwrap().code, "workflow_step_failed");
        assert_eq!(
            fake.calls
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );

        let mut fake = Fake::new(vec![StepReport::succeeded(Facts::default())], vec![]);
        let report = run(&spec, path.clone(), dir.path(), true, &mut fake).await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(
            fake.calls
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["two", "three"]
        );
        assert!(report.events.iter().any(|event| matches!(
            event,
            Event::StepSkipped { step, .. } if step == "one"
        )));
    }

    #[tokio::test]
    async fn a_changed_artifact_invalidates_a_completed_step_on_resume() {
        let (dir, path) = temp_journal();
        let output = dir.path().join("out.txt");
        std::fs::write(&output, "first\n").unwrap();
        let mut first = prompt_step("one", 0, Requirement::None);
        first.artifacts = vec!["out.txt".into()];
        let spec = spec(
            vec![first, prompt_step("two", 0, Requirement::None)],
            vec![],
        );
        let mut fake = Fake::new(
            vec![
                StepReport::succeeded(Facts::default()),
                StepReport::failed("turn_failed", "boom"),
            ],
            vec![],
        );
        let report = execute(
            &spec,
            options(path.clone(), dir.path(), false),
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert_eq!(report.failure.unwrap().code, "workflow_step_failed");
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.step("one").unwrap().checked.len(), 1);

        // Unchanged: the completed step is trusted.
        let mut fake = Fake::new(vec![StepReport::failed("turn_failed", "boom")], vec![]);
        let report = execute(
            &spec,
            options(path.clone(), dir.path(), true),
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert!(
            !report
                .events
                .iter()
                .any(|event| matches!(event, Event::StaleCheck { .. }))
        );
        assert_eq!(fake.calls.len(), 1);
        assert_eq!(fake.calls[0].0, "two");

        // Changed underneath the record: reported once, and the step reruns.
        std::fs::write(&output, "edited by hand\n").unwrap();
        let mut fake = Fake::new(vec![], vec![]);
        let report = execute(
            &spec,
            options(path.clone(), dir.path(), true),
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        let stale: Vec<&Event> = report
            .events
            .iter()
            .filter(|event| matches!(event, Event::StaleCheck { step, artifacts } if step == "one" && artifacts == &vec!["out.txt".to_string()]))
            .collect();
        assert_eq!(stale.len(), 1);
        assert_eq!(
            fake.calls
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        // The record now holds the new hash.
        let journal = Journal::load(&path).unwrap();
        assert_eq!(
            journal.step("one").unwrap().checked["out.txt"],
            artifact_digest(dir.path(), "out.txt").unwrap()
        );
    }

    #[tokio::test]
    async fn a_later_step_changing_an_earlier_artifact_is_not_stale() {
        let (dir, path) = temp_journal();
        let output = dir.path().join("report.md");
        std::fs::write(&output, "part one\n").unwrap();
        let mut first = prompt_step("one", 0, Requirement::None);
        first.artifacts = vec!["report.md".into()];
        let spec = spec(
            vec![
                first,
                prompt_step("two", 0, Requirement::None),
                prompt_step("three", 0, Requirement::None),
            ],
            vec![],
        );
        // Step two appends to step one's report, then step three fails.
        let mut fake = Fake::new(
            vec![
                StepReport::succeeded(Facts::default()),
                StepReport::succeeded(Facts::default()),
                StepReport::failed("turn_failed", "boom"),
            ],
            vec![],
        )
        .with_action(Action::Create {
            path: output.clone(),
            content: "part one\npart two\n".into(),
            at: 2,
        });
        let report = execute(
            &spec,
            options(path.clone(), dir.path(), false),
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert_eq!(report.failure.unwrap().code, "workflow_step_failed");

        let mut fake = Fake::new(vec![], vec![]);
        let report = execute(
            &spec,
            options(path.clone(), dir.path(), true),
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert!(
            !report
                .events
                .iter()
                .any(|event| matches!(event, Event::StaleCheck { .. })),
            "{:?}",
            report.events
        );
        assert_eq!(fake.calls.len(), 1);
        assert_eq!(fake.calls[0].0, "three");
    }

    #[test]
    fn conditions_read_only_fixed_facts() {
        let facts = Facts {
            changed_files: 2,
            last_verify: VerifyState::Pass,
            open_tasks: 0,
            last_exit: Some(0),
            steps_completed: 1,
        };
        assert!(
            Condition::parse("changed_files > 0")
                .unwrap()
                .evaluate(&facts)
        );
        assert!(
            !Condition::parse("changed_files == 0")
                .unwrap()
                .evaluate(&facts)
        );
        assert!(
            Condition::parse("last_verify == pass")
                .unwrap()
                .evaluate(&facts)
        );
        assert!(
            Condition::parse("changed_files > 0 and open_tasks == 0")
                .unwrap()
                .evaluate(&facts)
        );
        assert!(Condition::parse("last_exit == 0").unwrap().evaluate(&facts));

        for bad in [
            "changed_files > 0 || true",
            "$(touch /tmp/x)",
            "std::process::Command::new(\"sh\")",
            "changed_files >",
            "unknown_fact > 0",
            "last_verify > pass",
            "changed_files = 1",
        ] {
            assert!(Condition::parse(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn artifacts_cannot_escape_the_working_directory() {
        let cwd = Path::new("/work/project");
        assert!(!artifact_ok(cwd, "out/report.md"));
        for name in ["/etc/passwd", "../outside", "./x", "a/../../b"] {
            assert!(
                validate_artifact(name).is_err(),
                "{name:?} should be rejected"
            );
        }
        assert!(validate_artifact("out/report.md").is_ok());
        assert!(artifact_within(cwd, "out/report.md"));
        assert!(!artifact_within(cwd, "/etc/passwd"));
    }

    #[test]
    fn facts_come_from_the_session_branch() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::Paths::discover(dir.path()).unwrap();
        paths.config_dir = dir.path().join("config");
        paths.data_dir = dir.path().join("data");
        let mut session = Session::create(
            &paths,
            SessionData {
                cwd: dir.path().display().to_string(),
                endpoint: "http://x".into(),
                model: "m".into(),
                profile: "coding".into(),
                app: "test".into(),
                redact: true,
                context: None,
                permissions: None,
            },
            true,
        )
        .unwrap();
        session
            .append(EntryKind::Custom(crate::session::CustomData::new(
                "fs-change",
            )))
            .unwrap();
        // The helper above writes no payload; use a real one.
        let mut change = crate::session::CustomData::new("fs-change");
        change
            .payload
            .insert("path".into(), serde_json::json!("src/a.rs"));
        session.append(EntryKind::Custom(change)).unwrap();
        let mut verify = crate::session::CustomData::new("verify-result");
        verify
            .payload
            .insert("passed".into(), serde_json::json!(true));
        session.append(EntryKind::Custom(verify)).unwrap();
        let mut todo = crate::session::CustomData::new("todo-state");
        todo.payload.insert(
            "tasks".into(),
            serde_json::json!([
                {"status": "completed"},
                {"status": "in_progress"}
            ]),
        );
        session.append(EntryKind::Custom(todo)).unwrap();
        let facts = Facts::from_session(&session);
        assert_eq!(facts.changed_files, 1);
        assert_eq!(facts.last_verify, VerifyState::Pass);
        assert_eq!(facts.open_tasks, 1);
        assert_eq!(Facts::verify_since(&session, 0), VerifyState::Pass);
    }

    #[test]
    fn verification_consumers_keep_their_distinct_branch_policies() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::Paths::discover(dir.path()).unwrap();
        paths.config_dir = dir.path().join("config");
        paths.data_dir = dir.path().join("data");
        let mut session = Session::create(
            &paths,
            SessionData {
                cwd: dir.path().display().to_string(),
                endpoint: "http://x".into(),
                model: "m".into(),
                profile: "coding".into(),
                app: "test".into(),
                redact: true,
                context: None,
                permissions: None,
            },
            true,
        )
        .unwrap();
        use crate::session::CustomData;
        let append = |session: &mut Session, data| session.append(EntryKind::Custom(data)).unwrap();
        let check = |session: &Session, summary: &str, aggregate, step| {
            let block = crate::context::state_block(session, None, 10.0);
            assert!(block.lines().any(|line| line == summary), "{block}");
            assert_eq!(Facts::from_session(session).last_verify, aggregate);
            assert_eq!(Facts::verify_since(session, 0), step);
        };

        check(
            &session,
            "verify: not run",
            VerifyState::None,
            VerifyState::None,
        );
        // Historical records without a targeted field are full checks.
        let pass = append(
            &mut session,
            CustomData::new("verify-result").with("passed", true),
        );
        let step_start = session.branch_entries().len();

        append(
            &mut session,
            CustomData::new("verify-result")
                .with("targeted", true)
                .with("passed", false),
        );
        check(
            &session,
            "verify: passed",
            VerifyState::Pass,
            VerifyState::Pass,
        );
        assert_eq!(Facts::verify_since(&session, step_start), VerifyState::None);

        // An unreadable full report is shown as failed, does not replace the
        // aggregate's last readable proof, and cannot satisfy a step.
        append(
            &mut session,
            CustomData::new("verify-result").with("passed", "unknown"),
        );
        check(
            &session,
            "verify: failed",
            VerifyState::Pass,
            VerifyState::None,
        );

        append(
            &mut session,
            CustomData::new("fs-change").with("path", "retired.rs"),
        );
        check(
            &session,
            "verify: failed",
            VerifyState::None,
            VerifyState::None,
        );
        assert_eq!(Facts::from_session(&session).changed_files, 1);

        session.move_leaf(&pass.id, "tree").unwrap();
        append(&mut session, CustomData::new("verify-stale"));
        append(
            &mut session,
            CustomData::new("verify-result")
                .with("targeted", true)
                .with("passed", true),
        );
        check(
            &session,
            "verify: stale (workspace or checks changed; rerun verify)",
            VerifyState::None,
            VerifyState::None,
        );
        assert_eq!(Facts::from_session(&session).changed_files, 0);
        assert!(!crate::context::state_block(&session, None, 10.0).contains("retired.rs"));

        append(
            &mut session,
            CustomData::new("verify-result").with("passed", false),
        );
        check(
            &session,
            "verify: failed",
            VerifyState::Fail,
            VerifyState::Fail,
        );
        append(
            &mut session,
            CustomData::new("verify-result").with("passed", true),
        );
        check(
            &session,
            "verify: passed",
            VerifyState::Pass,
            VerifyState::Pass,
        );
    }

    #[tokio::test]
    async fn a_resume_file_for_another_workflow_is_left_alone() {
        let (dir, path) = temp_journal();
        let mut other = Journal::new("other");
        other.status = RunState::Completed;
        other.save(&path).unwrap();
        let mut fake = Fake::new(vec![], vec![]);
        let spec = spec(vec![prompt_step("one", 0, Requirement::None)], vec![]);
        let report = run(&spec, path.clone(), dir.path(), true, &mut fake).await;
        assert_eq!(report.failure.unwrap().code, "workflow_state_mismatch");
        let untouched = Journal::load(&path).unwrap();
        assert_eq!(untouched.workflow, "other");
        assert_eq!(untouched.status, RunState::Completed);
    }

    #[tokio::test]
    async fn steps_completed_counts_finished_steps_across_prompt_reports() {
        let (dir, path) = temp_journal();
        let mut third = prompt_step("three", 0, Requirement::None);
        third.when = Some(Condition::parse("steps_completed >= 2").unwrap());
        let spec = spec(
            vec![
                prompt_step("one", 0, Requirement::None),
                prompt_step("two", 0, Requirement::None),
                third,
            ],
            vec![],
        );
        let mut fake = Fake::new(vec![], vec![]);
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(
            fake.calls
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two", "three"],
            "the third step must see steps_completed >= 2"
        );
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.facts.steps_completed, 3);
        assert_eq!(journal.step("three").unwrap().status, StepState::Completed);
    }

    #[tokio::test]
    async fn a_changed_step_is_not_skipped_on_resume() {
        let (dir, path) = temp_journal();
        let first = approval_step("push");
        let workflow = spec(vec![first.clone()], vec![]);
        let mut fake = Fake::new(vec![], vec![Approval::Accepted]);
        let report = run(&workflow, path.clone(), dir.path(), false, &mut fake).await;
        assert!(report.failure.is_none());

        // Same id, different question: the gate must be asked again.
        let mut changed = first;
        changed.message = Some("Push to production?".into());
        let workflow = spec(vec![changed], vec![]);
        let mut fake = Fake::new(vec![], vec![Approval::Denied]);
        let report = run(&workflow, path.clone(), dir.path(), true, &mut fake).await;
        assert_eq!(fake.approval_calls, vec!["push"]);
        assert_eq!(report.failure.unwrap().code, "workflow_approval_denied");
        assert_eq!(Journal::load(&path).unwrap().approvals.len(), 2);
    }

    #[tokio::test]
    async fn a_pending_step_from_a_crash_keeps_its_retry_budget() {
        let (dir, path) = temp_journal();
        let step = prompt_step("one", 0, Requirement::None);
        let mut journal = Journal::new("release");
        {
            let record = journal.ensure_step("one");
            record.status = StepState::Pending;
            record.attempts = 1;
            record.fingerprint = step_fingerprint(&step);
        }
        journal.save(&path).unwrap();
        let mut fake = Fake::new(vec![], vec![]);
        let report = run(&spec(vec![step], vec![]), path, dir.path(), true, &mut fake).await;
        assert!(fake.calls.is_empty(), "the budget is already exhausted");
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_step_failed");
        assert!(failure.message.contains("retry budget exhausted"));
    }

    #[tokio::test]
    async fn a_step_artifact_removed_by_a_later_step_fails_the_run() {
        let (dir, path) = temp_journal();
        let output = dir.path().join("out.txt");
        std::fs::write(&output, "report\n").unwrap();
        let mut first = prompt_step("one", 0, Requirement::None);
        first.artifacts = vec!["out.txt".into()];
        let spec = spec(
            vec![first, prompt_step("two", 0, Requirement::None)],
            vec![],
        );
        let mut fake = Fake::new(vec![], vec![]).with_action(Action::Remove {
            path: output.clone(),
            at: 2,
        });
        // The first step's artifact check passes; the second prompt attempt
        // removes it before the final check.
        let report = run(&spec, path.clone(), dir.path(), false, &mut fake).await;
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_artifact_missing");
        assert!(failure.message.contains("out.txt"));

        // The owner is reopened so a resume can recreate the output instead
        // of skipping every step and failing the same check again.
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.step("one").unwrap().status, StepState::Pending);
        assert_eq!(journal.step("one").unwrap().attempts, 0);
        let mut fake = Fake::new(vec![], vec![]).with_action(Action::Create {
            path: output,
            content: "recreated\n".into(),
            at: 1,
        });
        let report = run(&spec, path.clone(), dir.path(), true, &mut fake).await;
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(
            fake.calls
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            // Recreating an input invalidates its consumers too.
            vec!["one", "two"]
        );
        assert_eq!(Journal::load(&path).unwrap().status, RunState::Completed);
    }

    #[tokio::test]
    async fn an_approval_step_checks_its_declared_artifact() {
        let (dir, path) = temp_journal();
        let mut gate = approval_step("push");
        gate.artifacts = vec!["out/report.md".into()];
        let mut fake = Fake::new(vec![], vec![Approval::Accepted]);
        let report = run(
            &spec(vec![gate], vec![]),
            path,
            dir.path(),
            false,
            &mut fake,
        )
        .await;
        let failure = report.failure.unwrap();
        assert_eq!(failure.code, "workflow_artifact_missing");
        assert_eq!(failure.step.as_deref(), Some("push"));
    }

    #[tokio::test]
    async fn no_session_keeps_the_journal_in_memory() {
        let (dir, path) = temp_journal();
        let spec = spec(vec![prompt_step("one", 0, Requirement::None)], vec![]);
        let mut fake = Fake::new(vec![], vec![]);
        let mut options = options(path.clone(), dir.path(), false);
        options.persist = false;
        let report = execute(&spec, options, &mut fake, &mut |_| {}).await;
        assert!(report.failure.is_none());
        assert!(!path.exists(), "the journal must not be written");
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[tokio::test]
    async fn journal_details_are_redacted_when_requested() {
        let (dir, path) = temp_journal();
        let mut report = StepReport::succeeded(Facts::default());
        report.detail = Some("remote: ghp_0123456789abcdefghijklmnopqrstuvwxyz".into());
        let mut fake = Fake::new(vec![report], vec![]);
        let mut options = options(path.clone(), dir.path(), false);
        options.redact = true;
        let report = execute(
            &spec(vec![prompt_step("one", 0, Requirement::None)], vec![]),
            options,
            &mut fake,
            &mut |_| {},
        )
        .await;
        assert!(report.failure.is_none());
        let stored = Journal::load(&path).unwrap();
        let detail = stored.step("one").unwrap().detail.clone().unwrap();
        assert!(!detail.contains("ghp_0123456789"), "{detail}");
        assert!(detail.contains("[REDACTED:github"), "{detail}");
    }

    #[test]
    fn an_artifact_symlink_outside_the_root_is_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join("out")).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("out/report.md")).unwrap();
        #[cfg(unix)]
        assert!(!artifact_ok(&root, "out/report.md"));
        // A real file inside the root is still accepted.
        std::fs::write(root.join("out/real.md"), "ok\n").unwrap();
        assert!(artifact_ok(&root, "out/real.md"));
    }

    #[test]
    fn journal_is_valid_json_and_reloads() {
        let (dir, path) = temp_journal();
        let mut journal = Journal::new("release");
        journal.ensure_step("one").status = StepState::Completed;
        journal.save(&path).unwrap();
        let loaded = Journal::load(&path).unwrap();
        assert_eq!(loaded.workflow, "release");
        assert_eq!(loaded.step("one").unwrap().status, StepState::Completed);
        assert!(!path.with_extension("json.tmp").exists());
        drop(dir);
    }
}
