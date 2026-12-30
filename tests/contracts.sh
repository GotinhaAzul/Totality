#!/bin/sh
# A small, named slice of the existing suite. Run from the project root.
set -eu

portable=no
case "${1:-}" in
    '') lint=yes ;;
    --tests-only) lint=no ;;
    --portable-cli) lint=no; portable=yes ;;
    *) echo 'usage: sh tests/contracts.sh [--tests-only | --portable-cli]' >&2; exit 2 ;;
esac
[ "$#" -le 1 ] || exit 2
for tool in cargo git bash sh; do
    command -v "$tool" >/dev/null || { echo "contracts: missing $tool" >&2; exit 1; }
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

if [ "$lint" = yes ]; then
    cargo fmt --all -- --check
    cargo clippy --locked --all-targets -- -D warnings
    TOT_HOME="$tmp" TOT_CONFIG_DIR="$tmp/config" TOT_DATA_DIR="$tmp/data" \
        cargo run --locked --quiet -- skill lint --all
fi

# Exact names are shared with the normal suite, not copied test bodies.
set -- \
    agent::gates::tests::settlement_requires_fresh_proof_within_the_turn_budget \
    agent::run::tests::missing_tool_dispatch_prevents_effects \
    agent::run::tests::missing_tool_receipt_stops_the_batch_before_the_next_effect \
    agent::run::tests::missing_tool_change_fact_stops_the_batch \
    agent::run::tests::a_compaction_after_a_complete_batch_keeps_batch_ownership \
    session::tree::tests::every_batch_prefix_preserves_ownership_and_checkout_boundaries \
    session::tree::tests::a_fork_after_all_changes_does_not_hide_the_completed_step \
    ui::tui::tests::unfinished_steers_are_restored_before_the_draft_without_auto_send \
    native_cli_edits_and_verifies_a_crlf_file \
    interrupted_receipts_still_run_the_project_check_on_resume \
    rewind_preserves_both_writes_at_the_batch_boundary \
    verify_with_a_failed_step_is_not_reported_as_ok \
    piped_text_drops_partial_stream_even_when_usage_arrived \
    workflow_retry_discards_partial_text_from_output_and_journal \
    only_an_explicit_red_requirement_can_accept_a_failed_project_check \
    a_change_after_a_pass_expires_the_proof_without_running_checks_on_read \
    ignored_red_check_blocks_instead_of_repeating_or_claiming_success \
    model_budget_stops_before_another_call \
    blocked_steer_restores_fifo_without_replay \
    cancelling_during_a_steer_hook_restores_fifo_without_replay \
    accepted_steer_keeps_its_own_hook_context_once
if [ "$portable" = yes ]; then
    set -- \
        native_cli_edits_and_verifies_a_crlf_file \
        piped_text_drops_partial_stream_even_when_usage_arrived \
        continue_after_a_partial_session_write_preserves_the_next_turn
fi

# Require a passing result for every exact name. Cargo itself returns zero
# for an empty filter, and our test kit can skip a fixture at runtime.
require_passes() {
    for name do
        if ! grep -Fxq "test $name ... ok" "$report"; then
            echo "contracts: missing or ignored test: $name" >&2
            return 1
        fi
    done
    if grep -q '^SKIP:' "$report"; then
        echo 'contracts: a required fixture was skipped' >&2
        return 1
    fi
}

# Exercise the two false-green cases before trusting the real report.
report="$tmp/fixture"
echo 'test present ... ok' >"$report"
if require_passes present absent 2>/dev/null; then
    echo 'contracts: selector accepted a missing case' >&2
    exit 1
fi
echo 'SKIP: unavailable fixture' >>"$report"
if require_passes present 2>/dev/null; then
    echo 'contracts: selector accepted a skipped fixture' >&2
    exit 1
fi

report="$tmp/results"
unset RUST_TEST_NOCAPTURE
run_selected() {
    set -- -- --exact --format pretty --color never --show-output "$@"
    if [ "$portable" = yes ]; then
        set -- --test headless "$@"
    else
        set -- --lib --test agent_loop --test headless --test workflows "$@"
    fi
    cargo test --locked --no-fail-fast "$@"
}
if ! run_selected "$@" >"$tmp/raw-results"; then
    cat "$tmp/raw-results" >&2
    exit 1
fi
# A native Windows process may emit CRLF even under Git Bash. Normalize
# line endings before requiring exact, uncolored test names.
tr -d '\r' <"$tmp/raw-results" >"$report"
cat "$report"
require_passes "$@"
echo "contracts: $# passed, none skipped"
