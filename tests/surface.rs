//! Freezes the model-facing tool surface.
//!
//! Every built-in profile, in both edit modes and both schema densities, is
//! rendered to the exact `tools` array the model receives, together with each
//! tool's harness flags. A refactor that changes a name, description, schema,
//! pack, or flag fails here and shows the diff.
//!
//! Regenerate after an intended change: `UPDATE_SNAPSHOTS=1 cargo test --test surface`.

use std::path::PathBuf;

use serde_json::{Value, json};
use totality::config::EditMode;
use totality::{Config, ToolRegistry};

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/surface")
        .join(format!("{name}.json"))
}

fn check(name: &str, actual: &Value) {
    let path = snapshot_path(name);
    let rendered = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &rendered).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing snapshot {}; run with UPDATE_SNAPSHOTS=1",
            path.display()
        )
    });
    assert!(
        expected == rendered,
        "tool surface {name} changed; diff {} against the new output, then rerun with UPDATE_SNAPSHOTS=1 if intended\n--- new ---\n{rendered}",
        path.display()
    );
}

#[test]
fn every_builtin_profile_presents_the_same_tools_to_the_model() {
    let config = Config::builtin();
    let registry = ToolRegistry::builtin();
    let mut names: Vec<_> = config.profiles.keys().cloned().collect();
    names.sort();
    for profile_name in names {
        let profile = &config.profiles[&profile_name];
        for (mode_name, mode) in [("text", EditMode::Text), ("hash", EditMode::Hash)] {
            let selection = registry.select_for(profile, mode, &[]).unwrap();
            for short in [false, true] {
                let specs = ToolRegistry::specs_with(&selection.tools, short);
                let snapshot = json!({
                    "warnings": selection.warnings,
                    "specs": specs.iter().map(|spec| json!({
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    })).collect::<Vec<_>>(),
                });
                let density = if short { "short" } else { "full" };
                check(&format!("{profile_name}-{mode_name}-{density}"), &snapshot);
            }
            let reference = totality::agent::prompt::tool_argument_reference(&selection.tools);
            check(
                &format!("{profile_name}-{mode_name}-prompt-reference"),
                &json!(reference),
            );
        }
    }
}

#[test]
fn every_builtin_tool_keeps_its_harness_flags() {
    let registry = ToolRegistry::builtin();
    let flags: Vec<Value> = registry
        .all()
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name(),
                "pack": format!("{:?}", tool.pack()),
                "read_only": tool.read_only(),
                "result_cap": tool.result_cap(),
                "preview_tail": tool.preview_tail(),
                "opt_in": tool.opt_in(),
                "evidence_enabled": tool.evidence_enabled(),
                "evidence_command": tool.evidence_command(&json!({"command": "probe"})),
            })
        })
        .collect();
    check("flags", &Value::Array(flags));
}
