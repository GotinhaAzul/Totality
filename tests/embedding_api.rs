//! These use only paths available to an external Rust frontend.

use totality::agent::{
    GateTools, RunLimits, RunProgress, SettleDecision, TurnFacts, TurnOutcome, TurnStatus,
    VerificationStatus, settle,
};
use totality::context::{BATCH_CAP_CHARS, RECALL_CAP_CHARS, cap_batch, cap_result};
use totality::session::{ArtifactStore, CustomData, EntryKind, SessionData};
use totality::{Config, Paths, Session};

#[test]
fn embedder_can_settle_and_distinguish_stale_verification() {
    let facts = TurnFacts {
        verify_configured: true,
        last_verify_passed: Some(true),
        unverified_mutations: true,
        ..Default::default()
    };
    let outcome = TurnOutcome {
        status: TurnStatus::Done,
        verification: facts.verification_status(true),
        error: None,
        gate_errors: Default::default(),
    };
    assert!(matches!(outcome.verification, VerificationStatus::Stale));
    let tools = GateTools::from_names(["todo"].into_iter());
    let mut progress = RunProgress::new(RunLimits::from(&Config::builtin().budgets));
    assert!(matches!(
        settle(&facts, &mut progress, tools),
        SettleDecision::Block {
            code: "verify_unavailable",
            ..
        }
    ));
}

#[test]
#[allow(deprecated)] // Compatibility with v0.6.5 is the point of this call.
fn latest_verify_result_tracks_the_active_branch_including_targeted_checks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::discover(dir.path()).unwrap();
    let header = SessionData {
        cwd: paths.cwd.display().to_string(),
        endpoint: "test".into(),
        model: "test".into(),
        profile: "test".into(),
        app: "test".into(),
        redact: true,
        context: None,
        permissions: None,
    };
    let mut session = Session::create(&paths, header, true).unwrap();
    assert!(session.latest_verify_result().is_none());
    assert!(session.tree.last_checkout().is_none());
    let first = session.append_custom("verify-result").unwrap();
    let targeted = session
        .append(EntryKind::Custom(
            CustomData::new("verify-result").with("targeted", true),
        ))
        .unwrap();
    assert_eq!(session.latest_verify_result().unwrap().id, targeted.id);
    session.move_leaf(&first.id, "switch branch").unwrap();
    assert_eq!(session.tree.active_leaf().unwrap().id, first.id);
    let marker = session.tree.last_checkout().unwrap().id.clone();
    let note = session.append_custom("note").unwrap();
    assert_eq!(session.tree.last_checkout().unwrap().id, marker);
    assert_eq!(session.tree.active_leaf().unwrap().id, note.id);
    assert_eq!(session.latest_verify_result().unwrap().id, first.id);
}

#[test]
fn fixed_batch_cap_archives_overflow_and_preserves_full_artifact_handles() {
    let store = ArtifactStore::ephemeral();
    assert_eq!(RECALL_CAP_CHARS, 4000);
    let piece = "é".repeat(BATCH_CAP_CHARS / 4);
    let mut batch: Vec<_> = (0..4).map(|_| cap_result(&store, &piece)).collect();
    let overflow = "partial output";
    batch.push(cap_result(&store, overflow));
    let full = "a".repeat(BATCH_CAP_CHARS * 2);
    let capped = cap_result(&store, &full);
    let full_id = capped.artifact.clone().unwrap();
    batch.push(capped);

    cap_batch(&store, &mut batch);
    assert!(
        batch[..4]
            .iter()
            .all(|r| r.content == piece && !r.truncated)
    );
    assert!(batch[4].truncated);
    assert_eq!(
        store
            .read_all(batch[4].artifact.as_deref().unwrap())
            .unwrap(),
        overflow
    );
    assert_eq!(batch[5].artifact.as_deref(), Some(full_id.as_str()));
    assert_eq!(store.read_all(&full_id).unwrap(), full);
}

#[test]
fn temperature_only_sampler_does_not_enable_other_options() {
    use totality::provider::{SamplerField, SamplerSettings};
    let sampler = SamplerSettings::with_temperature(0.25);
    assert_eq!(sampler.temperature, Some(0.25));
    assert_eq!(sampler.requested(), [SamplerField::Temperature]);
}

#[tokio::test]
async fn quiet_stdin_replaces_a_requested_input_pipe() {
    use std::process::Stdio;
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .arg("--list")
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    totality::platform::program::quiet_stdin(&mut command);
    let mut child = command.spawn().unwrap();
    assert!(child.stdin.is_none());
    assert!(child.wait().await.unwrap().success());
}

#[test]
fn external_fixture_can_use_the_platform_bash() {
    use totality::platform::testkit::{bash_available, run_shell};
    if bash_available() {
        assert_eq!(run_shell("printf '  ok  \\n'"), "ok");
    }
}
