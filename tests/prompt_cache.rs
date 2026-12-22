//! Integration checks for the cache-stable prompt prefix and the tool schema
//! accounting (#41, #42, #43). No network or real model.

use std::path::Path;
use std::sync::Arc;

use totality::agent::prompt::{SESSION_FACTS_HEADING, build_system_prompt, stable_prefix_chars};
use totality::config::{Config, ProfileConfig};
use totality::context::{
    AssembledContext, JSON_CHARS_PER_TOKEN, TokenBudget, ToolSpecCost, assemble,
    common_prefix_chars, prompt_prefix,
};
use totality::paths::Paths;
use totality::provider::{ChatMessage, ToolSpec, tools_json, tools_payload};
use totality::session::{EntryKind, Session, SessionData, UserData};
use totality::skills::SkillIndex;
use totality::tools::{Tool, ToolRegistry};

fn paths(dir: &Path) -> Paths {
    let mut paths = Paths::discover(dir).unwrap();
    paths.data_dir = dir.join("data");
    paths.config_dir = dir.join("config");
    paths
}

fn full_profile() -> (Config, ProfileConfig) {
    let mut config = Config::builtin();
    config.profile_name = "full".into();
    let profile = config.profile().clone();
    (config, profile)
}

fn full_tools(profile: &ProfileConfig) -> Vec<Arc<dyn Tool>> {
    ToolRegistry::builtin().select(profile, &[]).unwrap()
}

fn session(dir: &Path) -> Session {
    Session::create(
        &paths(dir),
        SessionData {
            cwd: dir.display().to_string(),
            endpoint: "http://127.0.0.1:0".into(),
            model: "test-model".into(),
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

/// Concatenate the request messages the way the provider sends them, without
/// depending on serde field order.
fn message_bytes(assembled: &AssembledContext) -> Vec<u8> {
    let mut out = Vec::new();
    for message in &assembled.messages {
        match message {
            ChatMessage::System { content } => {
                out.extend_from_slice(b"system\0");
                out.extend_from_slice(content.as_bytes());
            }
            ChatMessage::User { content, images } => {
                out.extend_from_slice(b"user\0");
                out.extend_from_slice(content.as_bytes());
                out.extend_from_slice(b"\0images\0");
                out.extend_from_slice(images.len().to_string().as_bytes());
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                out.extend_from_slice(b"assistant\0");
                if let Some(reasoning) = reasoning {
                    out.extend_from_slice(b"reasoning\0");
                    out.extend_from_slice(reasoning.as_bytes());
                }
                out.extend_from_slice(content.as_deref().unwrap_or("").as_bytes());
                for call in tool_calls {
                    out.extend_from_slice(b"\0call\0");
                    out.extend_from_slice(call.id.as_bytes());
                    out.extend_from_slice(b"\0");
                    out.extend_from_slice(call.name.as_bytes());
                    out.extend_from_slice(b"\0");
                    out.extend_from_slice(call.arguments.to_string().as_bytes());
                }
            }
            ChatMessage::Tool { call_id, content } => {
                out.extend_from_slice(b"tool\0");
                out.extend_from_slice(call_id.as_bytes());
                out.extend_from_slice(b"\0");
                out.extend_from_slice(content.as_bytes());
            }
        }
        out.push(b'\n');
    }
    out
}

fn assert_sorted_keys(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let keys: Vec<&String> = map.keys().collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted, "JSON object keys must have a stable order");
            for value in map.values() {
                assert_sorted_keys(value);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(assert_sorted_keys),
        _ => {}
    }
}

#[test]
fn full_profile_prompt_never_repeats_a_tool_description() {
    let dir = tempfile::tempdir().unwrap();
    let (config, profile) = full_profile();
    let tools = full_tools(&profile);
    let specs = ToolRegistry::specs(&tools);
    let prompt = build_system_prompt(
        &config,
        &paths(dir.path()),
        &SkillIndex::bundled(),
        &tools,
        None,
    );

    let payload = tools_payload(&specs);
    let functions = payload.as_array().expect("tools array");
    for function in functions {
        let description = function["function"]["description"]
            .as_str()
            .expect("tool description");
        assert!(!description.is_empty());
        assert!(
            !prompt.contains(description),
            "the system prompt repeats tools[].function.description for {}",
            function["function"]["name"]
        );
    }

    // The request body still carries every active tool, with its schema.
    let json = tools_json(&specs);
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let sent = parsed.as_array().expect("tools array");
    assert_eq!(sent.len(), tools.len());
    for spec in &specs {
        assert!(json.contains(&format!("\"name\":\"{}\"", spec.name)));
        assert!(json.contains("parameters"));
    }

    // The old inventory was one `- name: description` line per tool.
    let names = tools
        .iter()
        .map(|tool| tool.name())
        .collect::<Vec<_>>()
        .join(", ");
    let index_chars = format!(
        "Available tools (names only; descriptions and schemas travel with the request): {names}"
    )
    .chars()
    .count();
    let old_inventory_chars: usize = specs
        .iter()
        .map(|spec| {
            format!("- {}: {}\n", spec.name, spec.description)
                .chars()
                .count()
        })
        .sum();
    assert!(
        old_inventory_chars >= index_chars + 1_800,
        "the full-profile prompt shrank by only {} characters",
        old_inventory_chars - index_chars
    );
}

#[test]
fn tool_schema_cost_uses_json_density_and_is_fixed() {
    let (_config, profile) = full_profile();
    let tools = full_tools(&profile);
    let specs = ToolRegistry::specs(&tools);
    let json = tools_json(&specs);
    let budget = TokenBudget::new(32_768, 4_096);
    let cost = ToolSpecCost::from_json(&json, &budget);

    assert_eq!(cost.chars, json.chars().count());
    assert_eq!(
        cost.tokens,
        ((cost.chars as f64) / JSON_CHARS_PER_TOKEN).ceil() as u32
    );
    // Prose pricing would book the same schemas roughly a quarter cheaper.
    let prose = budget.estimate_char_len(cost.chars);
    assert!(cost.tokens > prose);

    // At the measured JSON density the fixed term is within the 8% first-call
    // target; the old prose ratio is not.
    let actual = ((cost.chars as f64) / JSON_CHARS_PER_TOKEN).round() as f64;
    let error = |estimate: u32| (f64::from(estimate) - actual).abs() / actual;
    assert!(error(cost.tokens) < 0.08, "JSON estimate error too high");
    assert!(
        error(prose) > 0.08,
        "the prose ratio must not price schemas"
    );

    // `/tokenize` replaces only the token estimate; the fixed chars remain.
    assert_eq!(cost.with_tokens(1_234).tokens, 1_234);
    assert_eq!(cost.with_tokens(1_234).chars, cost.chars);
    assert_eq!(
        ToolSpecCost::from_json("", &budget),
        ToolSpecCost::default()
    );
}

#[test]
fn full_profile_first_call_estimate_is_within_eight_percent() {
    const PROSE_CHARS_PER_TOKEN: f64 = 3.2;
    let dir = tempfile::tempdir().unwrap();
    let (config, profile) = full_profile();
    let tools = full_tools(&profile);
    let specs = ToolRegistry::specs(&tools);
    let json = tools_json(&specs);
    let prompt = build_system_prompt(
        &config,
        &paths(dir.path()),
        &SkillIndex::bundled(),
        &tools,
        None,
    );
    let user = "Read src/context/budget.rs and explain how the token estimate is assembled.";
    let mut session = session(dir.path());
    session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: user.into(),
        }))
        .unwrap();

    // A first call against a tokenizer that spends 3.2 characters per token on
    // prose. The build path calibrates once from a `/tokenize` sample.
    let mut budget = TokenBudget::new(32_768, 4_096);
    let measured_system = (prompt.chars().count() as f64 / PROSE_CHARS_PER_TOKEN).ceil() as u32;
    budget.calibrate(prompt.chars().count(), measured_system);
    let cost = ToolSpecCost::from_json(&json, &budget);
    let assembled = assemble(&prompt, &session, None, &budget);
    let estimate = assembled.estimated_tokens + cost.tokens;
    let measured_tools = (json.chars().count() as f64 / JSON_CHARS_PER_TOKEN).round() as u32;
    let measured_user = (user.chars().count() as f64 / PROSE_CHARS_PER_TOKEN).ceil() as u32;
    let actual = measured_system + measured_tools + measured_user + 8;
    let error = |tokens: u32| (f64::from(tokens) - f64::from(actual)).abs() / f64::from(actual);
    assert!(
        error(estimate) < 0.08,
        "first-call estimate {estimate} vs prompt {actual}: {:.3}",
        error(estimate)
    );

    // The old prose ratio for the same schemas misses the target, which is
    // why the JSON density is a separate constant.
    let old_json_estimate = budget.estimate_char_len(json.chars().count());
    let old_estimate = assembled.estimated_tokens + old_json_estimate;
    assert!(
        error(old_estimate) > 0.08,
        "prose-priced schemas must not pass: {old_estimate} vs {actual}"
    );
}

#[test]
fn same_branch_assembles_a_byte_identical_prefix_and_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (config, profile) = full_profile();
    let tools = full_tools(&profile);
    let specs: Vec<ToolSpec> = ToolRegistry::specs(&tools);
    let tools_json = tools_json(&specs);
    let prompt = build_system_prompt(
        &config,
        &paths(dir.path()),
        &SkillIndex::bundled(),
        &tools,
        None,
    );
    let mut session = session(dir.path());
    session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "inspect the parser".into(),
        }))
        .unwrap();

    let budget = TokenBudget::new(32_768, 4_096);
    let first = assemble(&prompt, &session, None, &budget);
    let second = assemble(&prompt, &session, None, &budget);
    assert_eq!(message_bytes(&first), message_bytes(&second));

    let prefix = prompt_prefix(&prompt, &tools_json);
    assert_eq!(prefix, prompt_prefix(&prompt, &tools_json));
    assert_eq!(prefix.hash.len(), 64);
    assert_eq!(
        prefix.chars,
        prompt.chars().count() + tools_json.chars().count()
    );

    // Volatile facts live behind the stable head, so a different checkout
    // keeps nearly the whole prefix.
    let stable = stable_prefix_chars(&prompt);
    assert!(stable > 0);
    assert!(prompt[..stable].starts_with("You are Totality"));
    assert!(prompt[..stable].contains("## Operating rules"));
    assert!(!prompt[..stable].contains("Working directory:"));
    assert!(prompt[stable..].starts_with(SESSION_FACTS_HEADING));
    let mut other_paths = paths(dir.path());
    other_paths.cwd = dir.path().join("another checkout");
    let other = build_system_prompt(&config, &other_paths, &SkillIndex::bundled(), &tools, None);
    assert!(
        common_prefix_chars(&prompt, &other) >= prompt[..stable].chars().count(),
        "the stable head must survive a cwd change"
    );
}

/// The map carries line numbers and symbol counts, so every edit changes it.
/// The next session must still reuse the rules, skills, and instructions.
#[test]
fn an_edited_repository_keeps_the_stable_head() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.profile_name = "full".into();
    let tools = full_tools(config.profile());
    let prompt = |brief: Option<&str>| {
        build_system_prompt(
            &config,
            &paths(dir.path()),
            &SkillIndex::bundled(),
            &tools,
            brief,
        )
    };
    let before = prompt(Some("src/main.rs\n  fn main (line 5)"));
    let after = prompt(Some("src/main.rs\n  fn main (line 6)"));
    assert!(before.contains("fn main (line 5)"));
    let stable = stable_prefix_chars(&before);
    assert!(before[..stable].contains("## Skills"));
    assert_eq!(before[..stable], after[..stable_prefix_chars(&after)]);
    // A repository without a map shares the same head.
    assert!(prompt(None).starts_with(&before[..stable]));
}

#[test]
fn tool_order_and_schema_key_order_are_stable_across_restarts() {
    let (_config, profile) = full_profile();
    let first = full_tools(&profile);
    let second = full_tools(&profile);
    let first_specs = ToolRegistry::specs(&first);
    let second_specs = ToolRegistry::specs(&second);

    let names = |specs: &[ToolSpec]| -> Vec<String> {
        specs.iter().map(|spec| spec.name.clone()).collect()
    };
    assert_eq!(
        names(&first_specs),
        names(&second_specs),
        "a fresh process must select tools in the same order"
    );
    let first_json = tools_json(&first_specs);
    let second_json = tools_json(&second_specs);
    assert_eq!(
        first_json, second_json,
        "schema serialization must be byte-identical"
    );
    let parsed: serde_json::Value = serde_json::from_str(&first_json).unwrap();
    assert_sorted_keys(&parsed);
}

/// The serialized request up to (not including) its last message: what an
/// engine can reuse from the previous call when only the tail changed.
fn bytes_before_last(assembled: &AssembledContext) -> Vec<u8> {
    let trimmed = AssembledContext {
        messages: assembled.messages[..assembled.messages.len() - 1].to_vec(),
        estimated_tokens: 0,
        char_count: 0,
    };
    message_bytes(&trimmed)
}

fn leading_system(assembled: &AssembledContext) -> &str {
    match assembled.messages.first() {
        Some(ChatMessage::System { content }) => content,
        other => panic!("no leading system message: {other:?}"),
    }
}

fn tool_step(session: &mut Session, n: usize) {
    use totality::session::{AssistantData, ToolCall, ToolResultData};
    session
        .append(EntryKind::Assistant(AssistantData {
            content: Some(format!("step {n}")),
            tool_calls: Some(vec![ToolCall {
                id: format!("call_{n}"),
                name: "read".into(),
                arguments: serde_json::json!({"path": format!("f{n}.rs")}),
            }]),
            ..AssistantData::default()
        }))
        .unwrap();
    session
        .append(EntryKind::ToolResult(ToolResultData {
            call_id: format!("call_{n}"),
            content: format!("body of f{n}.rs"),
            is_error: false,
            details: None,
            artifact: None,
        }))
        .unwrap();
}

fn hook_context(session: &mut Session, event: &str, text: &str) {
    use totality::session::CustomData;
    session
        .append(EntryKind::Custom(
            CustomData::new("hook-context")
                .with("hook", "ctx")
                .with("event", event)
                .with("text", text),
        ))
        .unwrap();
}

#[test]
fn state_block_after_compaction_leaves_the_head_byte_identical() {
    use totality::session::CompactionData;
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path());
    session
        .append(EntryKind::Compaction(CompactionData {
            summary: "[totality] summary of earlier work".into(),
            tokens_before: 9000,
            reason: "auto".into(),
            thread_id: None,
            keep_from: None,
            sources: Vec::new(),
            note: None,
        }))
        .unwrap();
    session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "keep going".into(),
        }))
        .unwrap();
    let budget = TokenBudget::new(32_768, 4096);

    tool_step(&mut session, 1);
    let first = assemble(
        "system",
        &session,
        Some("[totality] state\nverify: not run\ncontext: under 50% of usable prompt"),
        &budget,
    );
    tool_step(&mut session, 2);
    // The state changed between the calls (a file changed, the band moved).
    let second = assemble(
        "system",
        &session,
        Some(
            "[totality] state\nchanged: f1.rs\nverify: failed\ncontext: over 50% of usable prompt",
        ),
        &budget,
    );
    assert_eq!(leading_system(&first), leading_system(&second));
    assert!(!leading_system(&second).contains("[totality] state"));
    // Everything the first request sent before its last message is reused.
    let reused = bytes_before_last(&first);
    assert!(message_bytes(&second).starts_with(&reused));
    // The model still sees the state, on the last message.
    assert!(matches!(second.messages.last(),
        Some(ChatMessage::Tool { content, .. }) if content.ends_with("verify: failed\ncontext: over 50% of usable prompt")));
}

/// The rules, tools, and session-start context do not change when the
/// conversation is compacted, so neither may the block that carries them:
/// the engine then re-reads the summary and tail, not the whole prompt.
#[test]
fn a_compaction_leaves_the_system_block_byte_identical() {
    use totality::session::CompactionData;
    let dir = tempfile::tempdir().unwrap();
    let budget = TokenBudget::new(32_768, 4096);
    for keep_tail in [false, true] {
        let cwd = dir.path().join(keep_tail.to_string());
        std::fs::create_dir(&cwd).unwrap();
        let mut session = session(&cwd);
        hook_context(&mut session, "session_start", "repo uses tabs");
        session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "fix it".into(),
            }))
            .unwrap();
        tool_step(&mut session, 1);
        let tail = session.active_leaf_id().unwrap();
        let keep_from = session.tree.owner_of_result(&tail);
        assert!(keep_from.is_some());
        let before = assemble("system", &session, None, &budget);
        hook_context(&mut session, "pre_compact", "about to compact");
        session
            .append(EntryKind::Compaction(CompactionData {
                summary: "[totality] summary of earlier work".into(),
                tokens_before: 9000,
                reason: "auto".into(),
                thread_id: None,
                keep_from: keep_from.filter(|_| keep_tail),
                sources: Vec::new(),
                note: None,
            }))
            .unwrap();
        let after = assemble("system", &session, Some("STATE"), &budget);
        assert!(leading_system(&before).contains("repo uses tabs"));
        assert_eq!(leading_system(&before), leading_system(&after));
        assert!(matches!(&after.messages[1],
            ChatMessage::User { content, .. } if content.contains("summary of earlier work")));
    }
}

#[test]
fn a_session_start_hook_after_compaction_shares_the_summary_turn() {
    use totality::session::CompactionData;
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path());
    session
        .append(EntryKind::Compaction(CompactionData {
            summary: "[totality] summary of earlier work".into(),
            tokens_before: 9000,
            reason: "auto".into(),
            thread_id: None,
            keep_from: None,
            sources: Vec::new(),
            note: None,
        }))
        .unwrap();
    hook_context(&mut session, "session_start", "configured after compaction");
    session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "next request".into(),
        }))
        .unwrap();
    let budget = TokenBudget::new(32_768, 4096);
    let assembled = assemble("system", &session, None, &budget);
    assert!(
        matches!(&assembled.messages[0], ChatMessage::System { content }
        if content.contains("configured after compaction"))
    );
    assert!(
        matches!(&assembled.messages[1], ChatMessage::User { content, .. }
        if content.contains("summary of earlier work") && content.contains("next request"))
    );
    assert_eq!(assembled.messages.len(), 2);
    assert!(
        assembled
            .messages
            .windows(2)
            .all(|pair| pair[0].role() != pair[1].role())
    );
    // The turn loop records user_prompt after the actual user message. With
    // a late session_start, this used to emit a second user role for the hook.
    hook_context(&mut session, "user_prompt", "ticket ABC-1");
    let with_prompt_hook = assemble("system", &session, None, &budget);
    assert_eq!(
        leading_system(&with_prompt_hook),
        leading_system(&assembled)
    );
    assert!(matches!(with_prompt_hook.messages.as_slice(),
        [ChatMessage::System { .. }, ChatMessage::User { content, .. }]
        if content.ends_with("next request\n\n[hook context: ctx]\nticket ABC-1")));
}

#[test]
fn hook_context_during_a_session_does_not_grow_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path());
    hook_context(&mut session, "session_start", "repo uses tabs");
    session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "fix it".into(),
        }))
        .unwrap();
    hook_context(&mut session, "user_prompt", "ticket ABC-1 is open");
    let budget = TokenBudget::new(32_768, 4096);
    let mut previous: Option<AssembledContext> = None;
    for n in 1..=4 {
        tool_step(&mut session, n);
        // A post_tool hook returns context on every call (its text is part of
        // the tool result itself), and a stop-style hook adds more.
        hook_context(&mut session, "post_tool", &format!("lint ok {n}"));
        hook_context(&mut session, "stop", &format!("note {n}"));
        let assembled = assemble("system", &session, None, &budget);
        let head = leading_system(&assembled);
        assert_eq!(head, "system\n\n[hook context: ctx]\nrepo uses tabs");
        if let Some(previous) = &previous {
            assert_eq!(leading_system(previous), head);
            assert!(message_bytes(&assembled).starts_with(&bytes_before_last(previous)));
        }
        previous = Some(assembled);
    }
    let last = previous.unwrap();
    // The model still sees the in-session context, in place.
    let user = last
        .messages
        .iter()
        .find_map(|m| match m {
            ChatMessage::User { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(user, "fix it\n\n[hook context: ctx]\nticket ABC-1 is open");
    assert!(last.messages.iter().any(|m| matches!(m,
        ChatMessage::Tool { content, .. } if content.contains("[hook context: ctx]\nnote 3"))));
}

#[test]
fn auto_tool_schemas_go_short_on_a_small_window_and_full_on_a_large_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.profile_name = "coding".into();
    let profile = config.profile().clone();
    let tools = ToolRegistry::builtin().select(&profile, &[]).unwrap();
    let prompt = build_system_prompt(
        &config,
        &paths(dir.path()),
        &SkillIndex::bundled(),
        &tools,
        None,
    );
    let static_tokens = |specs: &[ToolSpec], budget: &TokenBudget| {
        budget.estimate_text(&prompt) + ToolSpecCost::from_json(&tools_json(specs), budget).tokens
    };

    let small = TokenBudget::new(32_768, 8192);
    let mut specs = ToolRegistry::specs_with(&tools, false);
    let before = static_tokens(&specs, &small);
    let choice =
        totality::tools::choose_schemas(&tools, &mut specs, &prompt, &small).expect("a choice");
    assert!(choice.short, "{choice:?}");
    assert_eq!(
        tools_json(&specs),
        tools_json(&ToolRegistry::specs_with(&tools, true))
    );
    let after = static_tokens(&specs, &small);
    assert!(
        before - after >= 1600,
        "short schemas save {} tokens",
        before - after
    );
    // Decided once: the same inputs give byte-identical schemas.
    let mut again = ToolRegistry::specs_with(&tools, false);
    totality::tools::choose_schemas(&tools, &mut again, &prompt, &small);
    assert_eq!(tools_json(&again), tools_json(&specs));

    let large = TokenBudget::new(131_072, 8192);
    let mut specs = ToolRegistry::specs_with(&tools, false);
    let choice =
        totality::tools::choose_schemas(&tools, &mut specs, &prompt, &large).expect("a choice");
    assert!(!choice.short, "{choice:?}");
    assert_eq!(
        tools_json(&specs),
        tools_json(&ToolRegistry::specs_with(&tools, false))
    );
}
