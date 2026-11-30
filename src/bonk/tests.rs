use std::path::Path;

use serde_json::json;

use super::distill::{self, ModelReply, ModelRule, ModelSkip};
use super::rules::{Action, RuleSet};
use super::*;

fn bonk_with_call(complaint: &str, tool: &str, arguments: Value) -> Bonk {
    let mut bonk = Bonk::new(complaint, Path::new("/work"), None).unwrap();
    bonk.context.calls.push(CallSnapshot {
        tool: tool.into(),
        arguments,
        error: false,
        result: String::new(),
    });
    bonk
}

#[test]
fn a_complaint_is_required_and_bounded() {
    assert!(Bonk::new("   ", Path::new("/w"), None).is_err());
    let long = "x".repeat(COMPLAINT_CHARS + 1);
    assert!(Bonk::new(&long, Path::new("/w"), None).is_err());
    let bonk = Bonk::new("  don't do that ", Path::new("/w"), None).unwrap();
    assert_eq!(bonk.complaint, "don't do that");
    assert_eq!(bonk.status, Status::Pending);
    assert!(bonk.id.starts_with('b'));
}

#[test]
fn append_load_and_resolve_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("bonks.jsonl");
    let a = Bonk::new("first", Path::new("/w"), None).unwrap();
    let mut b = Bonk::new("second", Path::new("/w"), None).unwrap();
    b.id.push('x');
    assert_eq!(append(&log, &a).unwrap(), 1);
    assert_eq!(append(&log, &b).unwrap(), 2);
    // A broken line does not hide the others.
    std::fs::write(
        &log,
        format!("{}not json\n", std::fs::read_to_string(&log).unwrap()),
    )
    .unwrap();
    assert_eq!(load(&log).len(), 2);

    let missing = resolve(
        &log,
        &[
            Resolution {
                id: a.id.clone(),
                status: Status::Distilled,
                rules: vec!["r1".into()],
                note: None,
            },
            Resolution {
                id: "nope".into(),
                status: Status::Dismissed,
                rules: Vec::new(),
                note: None,
            },
        ],
    )
    .unwrap();
    assert_eq!(missing, vec!["nope".to_string()]);
    let bonks = load(&log);
    assert_eq!(bonks[0].status, Status::Distilled);
    assert_eq!(bonks[0].rules, vec!["r1".to_string()]);
    assert_eq!(pending(&log).len(), 1);
    assert!(render_list(&bonks).contains("rules: r1"));
}

#[test]
fn context_captures_the_last_calls_with_results() {
    use crate::session::{AssistantData, ToolCall, ToolResultData, UserData};
    let dir = tempfile::tempdir().unwrap();
    let mut paths = crate::paths::Paths::discover(dir.path()).unwrap();
    paths.config_dir = dir.path().join("config");
    paths.data_dir = dir.path().join("data");
    let mut session =
        Session::create(&paths, crate::session::SessionData::default(), true).unwrap();
    session
        .append(EntryKind::User(UserData {
            content: "write a colors script".into(),
            ..UserData::default()
        }))
        .unwrap();
    session
        .append(EntryKind::Assistant(AssistantData {
            content: None,
            reasoning: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_0001".into(),
                name: "write".into(),
                arguments: json!({"path": "c.py", "content": "y".repeat(5000)}),
            }]),
            usage: None,
            stop_reason: None,
        }))
        .unwrap();
    session
        .append(EntryKind::ToolResult(ToolResultData {
            call_id: "call_0001".into(),
            content: "wrote c.py".into(),
            is_error: false,
            details: None,
            artifact: None,
        }))
        .unwrap();
    let context = capture_context(&session);
    assert_eq!(
        context.last_prompt.as_deref(),
        Some("write a colors script")
    );
    assert_eq!(context.calls.len(), 1);
    assert_eq!(context.calls[0].tool, "write");
    assert_eq!(context.calls[0].result, "wrote c.py");
    let content = context.calls[0].arguments["content"].as_str().unwrap();
    assert_eq!(content.chars().count(), ARG_STRING_CHARS);
}

fn input_reply(bonk: &str) -> ModelReply {
    ModelReply {
        rules: vec![ModelRule {
            id: "Py Input Str".into(),
            message: "input() already returns str; drop the str().".into(),
            pattern: r"str\(\s*input\s*\(".into(),
            tools: Vec::new(),
            paths: vec!["*.py".into()],
            action: "fix".into(),
            bonks: vec![bonk.into()],
        }],
        skipped: Vec::new(),
        notes: Vec::new(),
    }
}

#[test]
fn a_distilled_rule_is_checked_replayed_and_rendered() {
    let bonk = bonk_with_call(
        "Don't make 'variable = str(input(\"\"))'; input already returns a string",
        "write",
        json!({"path": "main.py", "content": "name = str(input(\"\"))\n"}),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bonk-rules.toml");
    let proposal = distill::build_proposal(
        &path,
        None,
        &RuleSet::default(),
        std::slice::from_ref(&bonk),
        Ok(input_reply(&bonk.id)),
    );
    assert_eq!(proposal.rules.len(), 1, "{:?}", proposal.notes);
    let rule = &proposal.rules[0];
    assert_eq!(rule.spec.id, "py-input-str");
    assert!(
        rule.evidence[0].contains("would have caught call 1"),
        "{:?}",
        rule.evidence
    );
    // The rendered file parses back to the same rule.
    let mut set = RuleSet::default();
    set.add_file(&path, &proposal.after);
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    assert_eq!(set.rules[0].spec, rule.spec);
    assert!(proposal.after.contains("# bonk "));
    assert!(distill::report(&proposal).contains("py-input-str [fix]"));

    // Apply writes the file and marks the bonk.
    let log = dir.path().join("bonks.jsonl");
    append(&log, &bonk).unwrap();
    let message = distill::apply(&proposal, &log).unwrap();
    assert!(message.contains("wrote 1 rule"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), proposal.after);
    let saved = load(&log);
    assert_eq!(saved[0].status, Status::Distilled);
    assert_eq!(saved[0].rules, vec!["py-input-str".to_string()]);
    // The write is in the change ledger, and rolling it back restores the
    // file as it was (absent).
    assert!(message.contains("recorded as ch-"), "{message}");
    let changes = crate::changes::ChangeLog::at(dir.path().join("changes"));
    let recorded = changes.load();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].kind, crate::changes::KIND_BONK_RULES);
    assert!(recorded[0].why.contains("py-input-str"));
    // A second apply of the same proposal is refused: the file changed.
    assert!(distill::apply(&proposal, &log).is_err());
    changes.rollback(&recorded[0].id, false).unwrap();
    assert!(!path.exists());
}

#[test]
fn a_rule_file_that_fails_its_trial_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.toml");
    let bonk = bonk_with_call("input", "write", json!({"path": "a.py", "content": "x"}));
    let mut proposal = distill::build_proposal(
        &path,
        None,
        &RuleSet::default(),
        std::slice::from_ref(&bonk),
        Ok(input_reply(&bonk.id)),
    );
    assert_eq!(proposal.rules.len(), 1, "{:?}", proposal.notes);
    proposal
        .after
        .push_str("\n[[rule]]\nid = \"broken\"\npattern = \"(\"\nmessage = \"x\"\n");
    let log = dir.path().join("bonks.jsonl");
    append(&log, &bonk).unwrap();
    let error = distill::apply(&proposal, &log).unwrap_err();
    assert!(error.contains("trial"), "{error}");
    assert!(!path.exists());
    assert!(
        crate::changes::ChangeLog::at(dir.path().join("changes"))
            .load()
            .is_empty()
    );
}

#[test]
fn bad_model_rules_are_dropped_with_a_reason() {
    let bonk = bonk_with_call("no", "bash", json!({"command": "python3 x.py"}));
    let reply = ModelReply {
        rules: vec![
            ModelRule {
                id: "everything".into(),
                message: "m".into(),
                pattern: ".*".into(),
                bonks: vec![bonk.id.clone()],
                ..ModelRule::default()
            },
            ModelRule {
                id: "uncited".into(),
                message: "m".into(),
                pattern: "x".into(),
                bonks: vec!["b-made-up".into()],
                ..ModelRule::default()
            },
        ],
        skipped: vec![ModelSkip {
            bonk: "b-made-up".into(),
            reason: "r".into(),
        }],
        notes: vec!["check me".into()],
    };
    let proposal = distill::build_proposal(
        Path::new("/x/bonk-rules.toml"),
        None,
        &RuleSet::default(),
        std::slice::from_ref(&bonk),
        Ok(reply),
    );
    assert!(proposal.rules.is_empty());
    assert!(proposal.skipped.is_empty(), "unknown bonks are not skipped");
    let notes = proposal.notes.join("\n");
    assert!(notes.contains("matches empty text"), "{notes}");
    assert!(notes.contains("cites no bonk"), "{notes}");
    assert!(notes.contains("model: check me"), "{notes}");
    assert!(notes.contains("stays pending"), "{notes}");
    assert!(proposal.is_empty());
}

#[test]
fn ids_never_collide_with_existing_rules_and_skips_dismiss() {
    let a = bonk_with_call("uv", "bash", json!({"command": "ls; python3 colors.py"}));
    let mut b = Bonk::new("be nicer", Path::new("/w"), None).unwrap();
    b.id.push('z');
    let mut existing = RuleSet::default();
    existing.add_file(
        Path::new("old.toml"),
        "[[rule]]\nid = \"use-uv\"\nmessage = \"m\"\npattern = 'q'\n",
    );
    let reply = ModelReply {
        rules: vec![ModelRule {
            id: "use-uv".into(),
            message: "Run Python through uv.".into(),
            pattern: r"(^|[;&|]\s*)python3?\s".into(),
            tools: vec!["bash".into()],
            action: "warn".into(),
            bonks: vec![a.id.clone()],
            ..ModelRule::default()
        }],
        skipped: vec![ModelSkip {
            bonk: b.id.clone(),
            reason: "tone is not a pattern".into(),
        }],
        notes: Vec::new(),
    };
    let proposal = distill::build_proposal(
        Path::new("/x/bonk-rules.toml"),
        Some("# mine\n".into()),
        &existing,
        &[a.clone(), b.clone()],
        Ok(reply),
    );
    assert_eq!(proposal.rules[0].spec.id, "use-uv-2");
    assert_eq!(proposal.rules[0].spec.action, Action::Warn);
    assert!(proposal.rules[0].evidence[0].contains("would have caught"));
    assert!(proposal.after.starts_with("# mine\n"));
    let resolutions = proposal.resolutions();
    assert_eq!(resolutions.len(), 2);
    assert_eq!(resolutions[1].status, Status::Dismissed);
    assert_eq!(
        resolutions[1].note.as_deref(),
        Some("tone is not a pattern")
    );
}

#[test]
fn a_failed_reply_proposes_nothing() {
    let bonk = Bonk::new("x", Path::new("/w"), None).unwrap();
    let proposal = distill::build_proposal(
        Path::new("/x/r.toml"),
        None,
        &RuleSet::default(),
        &[bonk],
        distill::parse_reply("sorry, no"),
    );
    assert!(proposal.is_empty());
    assert!(proposal.notes[0].contains("could not be used"));
}

#[test]
fn the_reply_is_read_through_fences_and_matches_the_schema() {
    let text = "```json\n{\"rules\": [], \"skipped\": [], \"notes\": []}\n```";
    assert!(distill::parse_reply(text).is_ok());
    let format = crate::init::reply_format(
        crate::provider::Engine::Vllm,
        "bonk_rules",
        &distill::reply_schema(),
    );
    if let Some(format) = format {
        assert!(
            format
                .validate_response(r#"{"rules": [], "skipped": [], "notes": []}"#)
                .is_ok()
        );
    }
}

#[test]
fn messages_carry_complaints_calls_and_current_rules() {
    let bonk = bonk_with_call("use uv", "bash", json!({"command": "python3 x.py"}));
    let messages = distill::messages(std::slice::from_ref(&bonk), Some("[[rule]]\nid = \"a\""));
    let ChatMessage::User { content: text, .. } = &messages[1] else {
        panic!("expected a user message");
    };
    assert!(text.contains(&bonk.id));
    assert!(text.contains("use uv"));
    assert!(text.contains("python3 x.py"));
    assert!(text.contains("Rules already in force"));
}

use crate::provider::ChatMessage;
