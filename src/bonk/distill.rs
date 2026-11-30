//! `/bonk distill` and `tot bonk distill`: pending bonks in, a checked
//! proposal for the rule file out.
//!
//! The model gets a fresh context with no tools: the pending bonks with the
//! calls captured when each was made, and the rules already in force. It
//! answers with JSON. The harness, not the model, decides what is proposed:
//! a rule must compile ([`Rule::compile`]), cite a pending bonk, and get a
//! fresh id; it is then replayed against the calls captured with its bonks,
//! and the proposal says whether it would have caught them. The person
//! applies the proposal (or not); only then is anything written and the
//! bonks marked.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::rules::{self, Action, Rule, RuleSet, RuleSpec};
use super::{Bonk, Resolution, Status};
use crate::agent::Core;
use crate::provider::ChatMessage;

/// Bonks shown to the model at once; the rest wait for the next distill.
pub const MAX_BONKS: usize = 20;
/// Characters of the current rule file shown to the model.
const RULES_BUDGET: usize = 8 * 1024;
/// Characters of one bonk's captured context shown to the model.
const CONTEXT_BUDGET: usize = 4 * 1024;

/// What the model is asked to return.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelReply {
    #[serde(default)]
    pub rules: Vec<ModelRule>,
    #[serde(default)]
    pub skipped: Vec<ModelSkip>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelRule {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub bonks: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelSkip {
    #[serde(default)]
    pub bonk: String,
    #[serde(default)]
    pub reason: String,
}

/// One rule the proposal adds, with what the harness found out about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedRule {
    pub spec: RuleSpec,
    /// `would have caught the edit to a.py (call 2 of b…)`, or why not.
    pub evidence: Vec<String>,
}

/// Everything a distill proposes, before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The rule file the proposal appends to.
    pub path: PathBuf,
    /// Its content when the proposal was made; `None` when it did not exist.
    pub before: Option<String>,
    pub after: String,
    pub rules: Vec<ProposedRule>,
    /// Bonks the model looked at and turned down, with its reason.
    pub skipped: Vec<(String, String)>,
    /// The bonks shown to the model.
    pub considered: Vec<String>,
    pub notes: Vec<String>,
}

impl Proposal {
    /// Whether applying would change anything (a file or a bonk's status).
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.skipped.is_empty()
    }

    /// The status changes applying makes.
    pub fn resolutions(&self) -> Vec<Resolution> {
        let mut out: Vec<Resolution> = Vec::new();
        for rule in &self.rules {
            for bonk in &rule.spec.bonks {
                match out.iter_mut().find(|r| &r.id == bonk) {
                    Some(resolution) => resolution.rules.push(rule.spec.id.clone()),
                    None => out.push(Resolution {
                        id: bonk.clone(),
                        status: Status::Distilled,
                        rules: vec![rule.spec.id.clone()],
                        note: None,
                    }),
                }
            }
        }
        for (bonk, reason) in &self.skipped {
            if out.iter().any(|r| &r.id == bonk) {
                continue;
            }
            out.push(Resolution {
                id: bonk.clone(),
                status: Status::Dismissed,
                rules: Vec::new(),
                note: Some(reason.clone()),
            });
        }
        out
    }
}

const SYSTEM_PROMPT: &str = "You turn a developer's complaints about a coding agent (\"bonks\") into lint rules that a harness enforces on the agent's future tool calls. \
Reply with ONE JSON object and nothing else, shaped exactly like:\n\
{\"rules\": [{\"id\": \"py-input-str\", \"message\": \"...\", \"pattern\": \"...\", \"tools\": [\"write\", \"edit\", \"patch\"], \"paths\": [\"*.py\"], \"action\": \"fix\", \"bonks\": [\"<bonk id>\"]}], \"skipped\": [{\"bonk\": \"<bonk id>\", \"reason\": \"...\"}], \"notes\": []}\n\n\
How rules are enforced: before a tool call runs, `pattern` (a Rust `regex` crate expression: no lookaround, no backreferences; multi-line mode, so ^ and $ match at line ends) is searched in the text the call adds. \
For write that is the new file content, for edit the `new` text, for patch the replacement text, for bash and bg the shell command; for any other tool, every string argument. \
Matches the file already contained are ignored. `tools` lists the tool names the rule checks (omit it for the default write, edit, patch); `paths` optionally limits file tools to glob patterns such as \"*.py\" or \"src/**/*.ts\". \
action \"fix\" (use this for almost every rule) lets a file change land with `message` next to the result and keeps the agent from finishing until the flagged text is gone; for a command it denies the call so the agent reruns it correctly. \
action \"warn\" only shows `message` next to the result, for a pattern that can also match legitimate code. \
action \"block\" denies any call outright, file changes included; use it only for text that must never be written at all, such as a secret.\n\n\
Write rules that are narrow: match the mistake, not the surrounding language. Prefer one precise rule per bonk. A pattern must never match empty text. \
`message` speaks to the agent in one or two sentences: what is wrong and exactly what to do instead. \
`id` is short kebab-case. `bonks` lists the ids of the bonks the rule comes from. \
The captured tool calls show what the agent actually did; a good rule matches them. \
A complaint that no pattern can check (tone, planning, \"ask before X\") goes in `skipped` with a reason; suggest AGENTS.md for those. \
Do not repeat a rule that already exists. notes: anything the developer should check, or an empty list.";

/// The prompt for one distill.
pub fn messages(bonks: &[Bonk], current_rules: Option<&str>) -> Vec<ChatMessage> {
    let mut user = String::new();
    match current_rules.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => {
            user.push_str("Rules already in force (do not repeat them):\n```toml\n");
            user.push_str(&crate::text::clip(text, RULES_BUDGET));
            user.push_str("\n```\n\n");
        }
        None => user.push_str("There are no rules yet.\n\n"),
    }
    user.push_str("Bonks to turn into rules:\n");
    for bonk in bonks {
        user.push_str(&format!("\n## bonk {}\n", bonk.id));
        user.push_str(&format!("complaint: {}\n", bonk.complaint.trim()));
        if let Some(prompt) = &bonk.context.last_prompt {
            user.push_str(&format!(
                "the agent was working on: {}\n",
                crate::text::clip(prompt, 300)
            ));
        }
        if !bonk.context.calls.is_empty() {
            let mut calls = String::new();
            for (index, call) in bonk.context.calls.iter().enumerate() {
                calls.push_str(&format!(
                    "{}. {} {}{}\n",
                    index + 1,
                    call.tool,
                    call.arguments,
                    if call.error { " (failed)" } else { "" }
                ));
            }
            user.push_str("the agent's last tool calls, oldest first:\n");
            user.push_str(&crate::text::clip(&calls, CONTEXT_BUDGET));
        }
    }
    vec![
        ChatMessage::System {
            content: SYSTEM_PROMPT.into(),
        },
        ChatMessage::user(user),
    ]
}

/// The JSON schema of the reply, for engines with structured output.
pub fn reply_schema() -> serde_json::Value {
    let string = serde_json::json!({"type": "string"});
    let strings = serde_json::json!({"type": "array", "items": {"type": "string"}});
    serde_json::json!({
        "type": "object",
        "properties": {
            "rules": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": string,
                        "message": string,
                        "pattern": string,
                        "tools": strings,
                        "paths": strings,
                        "action": {"type": "string", "enum": ["fix", "block", "warn"]},
                        "bonks": strings
                    },
                    "required": ["id", "message", "pattern", "action", "bonks"]
                }
            },
            "skipped": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"bonk": string, "reason": string},
                    "required": ["bonk", "reason"]
                }
            },
            "notes": strings
        },
        "required": ["rules", "skipped", "notes"]
    })
}

/// Read the model's JSON, tolerating a code fence or prose around it.
pub fn parse_reply(text: &str) -> Result<ModelReply, String> {
    let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) else {
        return Err("the reply held no JSON object".into());
    };
    if end < start {
        return Err("the reply held no JSON object".into());
    }
    serde_json::from_str(&text[start..=end])
        .map_err(|error| format!("the reply is not the expected JSON ({error})"))
}

/// Turn the model's reply (or its failure) into a proposal. Deterministic:
/// the same inputs give the same proposal.
pub fn build_proposal(
    path: &Path,
    before: Option<String>,
    existing: &RuleSet,
    bonks: &[Bonk],
    reply: Result<ModelReply, String>,
) -> Proposal {
    let mut notes = Vec::new();
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            notes.push(format!(
                "the model's answer could not be used ({error}); nothing is proposed"
            ));
            ModelReply::default()
        }
    };
    notes.extend(
        reply
            .notes
            .iter()
            .map(|note| note.trim())
            .filter(|note| !note.is_empty())
            .map(|note| format!("model: {}", crate::text::clip(note, 300))),
    );
    let known: BTreeSet<&str> = bonks.iter().map(|bonk| bonk.id.as_str()).collect();
    let mut ids = existing.ids();
    let mut rules: Vec<ProposedRule> = Vec::new();
    for drafted in &reply.rules {
        match check_rule(path, drafted, &known, &mut ids, bonks) {
            Ok(rule) => rules.push(rule),
            Err(reason) => notes.push(format!(
                "dropped the model's rule {:?}: {reason}",
                drafted.id
            )),
        }
    }
    let ruled: BTreeSet<&str> = rules
        .iter()
        .flat_map(|rule| rule.spec.bonks.iter().map(String::as_str))
        .collect();
    let mut skipped = Vec::new();
    for skip in &reply.skipped {
        let id = skip.bonk.trim();
        if !known.contains(id) || ruled.contains(id) || skipped.iter().any(|(s, _)| s == id) {
            continue;
        }
        let reason = match skip.reason.trim() {
            "" => "no pattern can check this".to_string(),
            reason => crate::text::clip(reason, 300),
        };
        skipped.push((id.to_string(), reason));
    }
    for bonk in bonks {
        if !ruled.contains(bonk.id.as_str()) && !skipped.iter().any(|(id, _)| *id == bonk.id) {
            notes.push(format!(
                "bonk {} got no rule and no reason; it stays pending",
                bonk.id
            ));
        }
    }
    let after = render(before.as_deref(), &rules, bonks);
    Proposal {
        path: path.to_path_buf(),
        before,
        after,
        rules,
        skipped,
        considered: bonks.iter().map(|bonk| bonk.id.clone()).collect(),
        notes,
    }
}

fn check_rule(
    path: &Path,
    drafted: &ModelRule,
    known: &BTreeSet<&str>,
    ids: &mut BTreeSet<String>,
    bonks: &[Bonk],
) -> Result<ProposedRule, String> {
    let cited: Vec<String> = drafted
        .bonks
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| known.contains(id.as_str()))
        .collect();
    if cited.is_empty() {
        return Err("it cites no bonk from this distill".into());
    }
    let action = match drafted.action.trim().to_ascii_lowercase().as_str() {
        "warn" => Action::Warn,
        "block" => Action::Block,
        _ => Action::Fix,
    };
    let base: String = drafted
        .id
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = if base.is_empty() {
        "rule".to_string()
    } else {
        crate::text::clip(&base, 40)
            .trim_end_matches('…')
            .to_string()
    };
    let mut id = base.clone();
    let mut suffix = 2;
    while ids.contains(&id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    let spec = RuleSpec {
        id: id.clone(),
        message: drafted.message.trim().to_string(),
        pattern: drafted.pattern.clone(),
        tools: drafted
            .tools
            .iter()
            .map(|tool| tool.trim().to_string())
            .filter(|tool| !tool.is_empty())
            .collect(),
        paths: drafted
            .paths
            .iter()
            .map(|glob| glob.trim().to_string())
            .filter(|glob| !glob.is_empty())
            .collect(),
        action,
        bonks: cited,
    };
    let rule = Rule::compile(spec, path)?;
    ids.insert(id);
    let evidence = replay(&rule, bonks);
    Ok(ProposedRule {
        spec: rule.spec,
        evidence,
    })
}

/// Run the rule over the calls captured with its bonks.
fn replay(rule: &Rule, bonks: &[Bonk]) -> Vec<String> {
    let mut set = RuleSet::default();
    set.rules.push(rule.clone());
    let mut out = Vec::new();
    for bonk in bonks.iter().filter(|b| rule.spec.bonks.contains(&b.id)) {
        if bonk.context.calls.is_empty() {
            out.push(format!(
                "{}: no calls were captured, so the rule is untested",
                bonk.id
            ));
            continue;
        }
        let caught: Vec<String> = bonk
            .context
            .calls
            .iter()
            .enumerate()
            .filter_map(|(index, call)| {
                let subject = rules::Subject {
                    // Replay against the call alone: the file has changed
                    // since, so its current content proves nothing.
                    before: match call.tool.as_str() {
                        "edit" => call
                            .arguments
                            .get("old")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        _ => String::new(),
                    },
                    ..rules::subject(&call.tool, &call.arguments, Path::new("/nonexistent"))
                };
                rules::check_subject(&set, &call.tool, &subject)
                    .first()
                    .map(|hit| format!("call {} ({}, line {})", index + 1, call.tool, hit.line))
            })
            .collect();
        if caught.is_empty() {
            out.push(format!(
                "{}: matches none of the {} captured calls; check the pattern",
                bonk.id,
                bonk.context.calls.len()
            ));
        } else {
            out.push(format!(
                "{}: would have caught {}",
                bonk.id,
                caught.join(", ")
            ));
        }
    }
    out
}

/// The new file: the old text as it was, then each rule with a comment that
/// quotes its bonks.
fn render(before: Option<&str>, rules: &[ProposedRule], bonks: &[Bonk]) -> String {
    let mut out = match before {
        Some(text) if !text.trim().is_empty() => {
            let mut text = text.trim_end().to_string();
            text.push('\n');
            text
        }
        _ => String::from(
            "# Bonk rules: lints the harness enforces on tool calls before they run.\n\
             # Made from /bonk complaints by `bonk distill`; edit freely. See docs/bonk.md.\n",
        ),
    };
    let quote = |text: &str| toml::Value::String(text.to_string()).to_string();
    let list = |items: &[String]| {
        items
            .iter()
            .map(|item| quote(item))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for rule in rules {
        out.push('\n');
        for id in &rule.spec.bonks {
            if let Some(bonk) = bonks.iter().find(|bonk| &bonk.id == id) {
                out.push_str(&format!(
                    "# bonk {id}: {}\n",
                    crate::text::clip(&bonk.complaint.replace(['\n', '\r'], " "), 160)
                ));
            }
        }
        let spec = &rule.spec;
        out.push_str("[[rule]]\n");
        out.push_str(&format!("id = {}\n", quote(&spec.id)));
        out.push_str(&format!("message = {}\n", quote(&spec.message)));
        out.push_str(&format!("pattern = {}\n", quote(&spec.pattern)));
        if !spec.tools.is_empty() {
            out.push_str(&format!("tools = [{}]\n", list(&spec.tools)));
        }
        if !spec.paths.is_empty() {
            out.push_str(&format!("paths = [{}]\n", list(&spec.paths)));
        }
        out.push_str(&format!("action = {}\n", quote(spec.action.label())));
        out.push_str(&format!("bonks = [{}]\n", list(&spec.bonks)));
    }
    out
}

/// A unified diff of the proposed change, or the whole new file.
pub fn preview(proposal: &Proposal) -> String {
    let path = proposal.path.display().to_string();
    match &proposal.before {
        None => proposal.after.clone(),
        Some(before) => similar::TextDiff::from_lines(before, &proposal.after)
            .unified_diff()
            .context_radius(2)
            .header(&path, &path)
            .to_string(),
    }
}

/// A plain-text report of the proposal, for the CLI and the transcript.
pub fn report(proposal: &Proposal) -> String {
    let mut out = String::new();
    if proposal.rules.is_empty() {
        out.push_str("distill: no new rules.\n");
    } else {
        out.push_str(&format!(
            "── {} (+{} rule{})\n",
            proposal.path.display(),
            proposal.rules.len(),
            if proposal.rules.len() == 1 { "" } else { "s" }
        ));
        for rule in &proposal.rules {
            out.push_str(&format!(
                "  {} [{}]\n",
                rule.spec.id,
                rule.spec.action.label()
            ));
            for line in &rule.evidence {
                out.push_str(&format!("    · {line}\n"));
            }
        }
        out.push('\n');
        out.push_str(preview(proposal).trim_end());
        out.push_str("\n\n");
    }
    for (bonk, reason) in &proposal.skipped {
        out.push_str(&format!("skip {bonk}: {reason}\n"));
    }
    for note in &proposal.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    out
}

/// Write the rule file and mark the bonks. The file is refused when it
/// changed since the proposal was made, so a concurrent edit is never lost.
pub fn apply(proposal: &Proposal, log: &Path) -> Result<String, String> {
    let current = std::fs::read_to_string(&proposal.path).ok();
    if current != proposal.before {
        return Err(format!(
            "{} changed since the proposal was made; nothing was written. Run distill again.",
            proposal.path.display()
        ));
    }
    let mut recorded = None;
    if !proposal.rules.is_empty() {
        trial(proposal)?;
        // The change ledger lives next to the bonk log, in the data dir.
        let changes = crate::changes::ChangeLog::at(
            log.parent()
                .unwrap_or_else(|| Path::new("."))
                .join("changes"),
        );
        let pending = changes.begin(&[proposal.path.as_path()])?;
        super::write_atomic(&proposal.path, &proposal.after)?;
        let ids: Vec<&str> = proposal
            .rules
            .iter()
            .map(|rule| rule.spec.id.as_str())
            .collect();
        let why = format!(
            "distilled rules {} from bonks {}",
            ids.join(", "),
            proposal.considered.join(", ")
        );
        let result = format!(
            "wrote {} rule(s); checked in a scratch rule set first",
            ids.len()
        );
        match changes.record(
            pending,
            crate::changes::KIND_BONK_RULES,
            &format!("rule file {}", proposal.path.display()),
            &why,
            &result,
        ) {
            Ok(change) => recorded = change.map(|change| change.id),
            Err(error) => tracing::warn!(%error, "the rule change was not recorded"),
        }
    }
    let missing = super::resolve(log, &proposal.resolutions())?;
    let mut message = if proposal.rules.is_empty() {
        String::from("no rules written")
    } else {
        format!(
            "wrote {} rule{} to {}; they apply from the next tool call",
            proposal.rules.len(),
            if proposal.rules.len() == 1 { "" } else { "s" },
            proposal.path.display()
        )
    };
    if !proposal.skipped.is_empty() {
        message.push_str(&format!("; dismissed {} bonk(s)", proposal.skipped.len()));
    }
    if !missing.is_empty() {
        message.push_str(&format!(
            "; bonks no longer in the log: {}",
            missing.join(", ")
        ));
    }
    if let Some(id) = recorded {
        message.push_str(&format!(
            "; recorded as {id} (`tot changes rollback {id}` undoes it)"
        ));
    }
    Ok(message)
}

/// Load the proposed file into a scratch rule set before it is written: it
/// must parse, every proposed rule must compile, and it must not add an
/// error the current file does not have. Nothing in force changes until
/// this passes.
fn trial(proposal: &Proposal) -> Result<(), String> {
    let mut before = RuleSet::default();
    if let Some(text) = &proposal.before {
        before.add_file(&proposal.path, text);
    }
    let mut after = RuleSet::default();
    after.add_file(&proposal.path, &proposal.after);
    let new_errors: Vec<&String> = after
        .errors
        .iter()
        .filter(|error| !before.errors.contains(error))
        .collect();
    if !new_errors.is_empty() {
        return Err(format!(
            "the proposed rule file failed its trial load; nothing was written: {}",
            new_errors
                .iter()
                .map(|error| error.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    let loaded = after.ids();
    if let Some(missing) = proposal
        .rules
        .iter()
        .find(|rule| !loaded.contains(&rule.spec.id))
    {
        return Err(format!(
            "rule {:?} did not load in the trial; nothing was written",
            missing.spec.id
        ));
    }
    Ok(())
}

/// Gather, ask the model once (no tools), and build the proposal.
pub async fn draft(core: &Core, cancel: CancellationToken) -> Result<Proposal, String> {
    let log = super::log_path(&core.paths);
    let mut bonks = super::pending(&log);
    if bonks.is_empty() {
        return Err("no pending bonks; /bonk <complaint> records one".into());
    }
    let deferred = bonks.len().saturating_sub(MAX_BONKS);
    bonks.truncate(MAX_BONKS);
    let path = rules::global_file(&core.paths);
    let before = std::fs::read_to_string(&path).ok();
    let existing = rules::load(&core.paths, core.config.trust);
    let mut shown = before.clone().unwrap_or_default();
    if core.config.trust
        && let Ok(text) = std::fs::read_to_string(rules::project_file(&core.paths))
    {
        shown.push('\n');
        shown.push_str(&text);
    }
    let format = crate::init::reply_format(core.model.engine, "bonk_rules", &reply_schema());
    let reply = crate::init::ask_no_tools(core, messages(&bonks, Some(&shown)), format, &cancel)
        .await
        .and_then(|text| parse_reply(&text));
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut proposal = build_proposal(&path, before, &existing, &bonks, reply);
    if deferred > 0 {
        proposal.notes.push(format!(
            "{deferred} more pending bonk(s) wait for the next distill"
        ));
    }
    Ok(proposal)
}
