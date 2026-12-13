# Totality internals: make the existing engine easier to trust and change

**Status:** design proposal, not an implementation or a compatibility change.  
**Reviewed baseline:** Totality `e7f341049b479d9fb17c5dd837305a9afccb20a2` (after #252).

Totality already has a shared agent loop, a recoverable session tree, artifact
spilling, and verification gates. Preserve those strengths and simplify the
boundaries around them. Do not replace the Rust runtime, the JSONL session
format, or the CLI/TUI with a new platform.

## Proposed boundaries

```text
CLI / TUI / ACP / HTTP / workflows
           | commands + projected events
        Turn driver
           | outcome + ordered receipts
   Provider / tool scheduler / session journal
           | replayable facts
   Context projection and frontend presentation
```

A provider response can propose work; it cannot certify that it happened. The
driver owns terminal state. The journal owns execution facts. Context and UI
derive what they show from those facts; neither owns completion.

## 1. Make one turn contract observable everywhere

`agent::run_turn` is already shared, but CLI, TUI, ACP/HTTP, and workflows each
wire event consumption, task join, and cancellation independently. In
`workflows/runner.rs`, for example, text deltas go into the stage summary while
the retry discard event is ignored. CLI and TUI do process the discard. Do not
make the workflow consume a CLI renderer: extract a reducer for accepted
assistant text and a shared terminal-outcome contract. Transport adapters can
still choose how to show live deltas. ACP cannot be assumed to support
retracting a published message; document the fallback instead of dropping
information silently.

**Sequence:** fix the workflow fixture first; then move lifecycle glue toward
`host::Turn` one surface at a time. Keep output formats and exit codes stable
unless deliberately versioned. Compare CLI, workflow, ACP and HTTP against the
same scripted provider for partial Unicode text + retry, cancel, and blocked
verification. Each surface gets one final outcome; only accepted text feeds the
workflow summary.

## 2. Keep execution facts separate from presentation

Use typed transitions for **proposed**, **started**, and **settled** actions.
A missing result after a recorded start is an unknown outcome, not evidence
that the action did not happen. Record a recoverable error, check the workspace
or other authoritative postcondition, and never automatically replay an
uncertain mutation. Verify that persistence failures stop the turn before an
unrecorded result can count toward progress. Avoid promising exactly-once
external effects: a file or subprocess can change state between intent and
receipt.

Separate the ordered receipt from model-facing summaries, TUI rows, and bulky
artifact bodies. Start with the existing structs and JSONL; introduce a new
event shape only when characterization tests demonstrate that an existing
shape cannot represent the needed distinction. Keep durable-write latency
visible so improvements do not penalize the read-heavy path without a reason.

**Acceptance:** inject failure before the body and after the write but before
the receipt. Check exit status, exact on-disk bytes, and two reopen attempts.
Count executions rather than trusting an assistant response.

There is also duplicated interpretation of verification records across
`context/mod.rs`, `workflows/engine.rs`, `tools/thread.rs`, and `tools/pr.rs`.
A follow-up should use one typed branch-level evidence reducer, not one policy
for all consumers. In the reviewed source, the turn can record `verify-stale`
after checks change while the PR preflight reads earlier results and compares
HEAD without consulting that marker. Add an end-to-end fixture for the same
HEAD with changed checks before changing the decision. Preserve the
distinctions between full and targeted verification, stale and failed
evidence, required checks, and the PR-specific HEAD check.

## 3. Make tool parallelism narrow and measurable

The current batch driver executes tools in order. Preserve that for commands,
edits, approvals and anything with unknown effects. Only consider bounded
parallelism for eligible contiguous local reads/searches; keep ordered
authorization, result commitment, budget charging and cancellation. Tools and
hooks that rely on preceding outputs or shared mutable execution state stay
serial. Reuse the existing policy checks instead of building a second unchecked
execution path.

**Acceptance:** compare final journal order and tool-result IDs against the
serial oracle; test out-of-order finishes, cancellation and a file edit between
two read groups. Report p50/p95 batch duration on local SSD and with an
artificially slow read. Leave the serial path as the baseline until parity is
demonstrated.

## 4. Keep prompt work proportional to the active window

First bound branch traversal by the latest compaction and its kept anchor;
never lose the assistant/tool pairs or branch semantics. The turn's prompt
assembler, cost gate, status projection, and workflow reporting also ask for
overlapping views of the same branch. Profile these callers and pass an
ephemeral borrowed branch view through each assembly before considering a
persistent replay cache. Then, if long logs
still distort timing or repeat reads, introduce a cheap projection of old
results that keeps their receipt and recoverable location, without rewriting
the journal. Prefer fingerprints/redacted metadata for diagnosing outbound
request changes; do not persist sensitive request bodies by default.

**Acceptance:** compare outbound messages and tool pairing before/after at
fixed branch tips, then measure assembly and first-token time separately at
1K/10K/100K session entries with the same active tail. Track prompt tokens,
provider-reported cached tokens (when available), and repeated file reads.
Do not confuse a faster projection with faster model generation.

## 5. Apply configuration changes as a transaction

In `app.rs`, rebuilding a running model/profile already builds a fresh `Core`
and installs it only at the end, so live configuration, provider and
permissions stay in place until validation succeeds. The session history is
what changes early: `record_profile_change` appends warnings and a
`profile-change` entry before the new core is installed, so a rejected profile
can leave the history claiming a switch that never took effect. Prepare the
resolved profile, provider identity and candidate tool surface without
touching live state; swap the candidate and record the profile change only
after all preparation succeeds. Key reuse to the configuration that actually determines the
connection and model behavior, not only endpoint and model name. Rejecting a
profile must leave the current turn configuration intact.

Avoid holding the session lock during filesystem or Git work where possible.
For compaction source checks and PR preflight, take the necessary branch
snapshot under the lock, perform slow reads outside it, then revalidate that
the branch/version is still current before recording a decision. Add a
deliberately slow I/O fixture to verify that cancellation and unrelated reads
are not delayed.

**Acceptance:** invalid profile switches leave the old profile and tool
surface usable; valid switches match a fresh start. Stale I/O results from a
previous branch or profile are discarded. Measure lock hold time separately
from total work time.

## 6. Subtract code only after checking its contract

Start with behavior duplicated across live frontends, not files that merely
look large. Inventory CLI aliases, TOML keys, public wire events, bundled
skills, dynamically registered tools and Windows-only branches before calling
something dead. A Rust search on Linux is not evidence a protocol field or a
platform path is unused. Delete truly unreachable private glue behind existing
tests; deprecate public surfaces separately. Do not add a plugin framework, a
generic repository layer, or a new storage engine to unify two call sites.

Order the work as independently reviewable PRs: correctness and fault
fixtures; cheap traversal performance; common event reduction; typed
interfaces and proven deletions; then experimental concurrency or context
projection. Require a clear invariant or measurement for each PR.
