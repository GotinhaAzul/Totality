# Test suite notes

The suite runs on Linux, macOS, and Windows. Tests isolate their state in
temporary directories and never touch the runner's real profile.

## Interactive system journeys

Build the same `tot` executable a person launches, then drive it through a real
PTY. Linux and macOS (Intel) CI run both **Classic** (a VT screen, not a byte
grep) and **Tern** (a protocol host that applies and acknowledges frames).
The only server is a scripted loopback HTTP/SSE peer. Sessions, app config
and projects live in disposable directories. No credentials, model, GPU,
sound device, or external provider is needed.

```sh
cargo build --locked --bin tot
python3.12 -m venv /tmp/tot-ui-venv
/tmp/tot-ui-venv/bin/python -m pip install --require-hashes --only-binary=:all: -r tests/requirements-ui.txt
/tmp/tot-ui-venv/bin/python tests/system_journeys.py target/debug/tot
# Optional: isolate one path, or rerun the complementary wire-level checks.
# --ui chooses the *starting* frontend in the cross-frontend resume journey.
/tmp/tot-ui-venv/bin/python tests/system_journeys.py target/debug/tot --case conversation --ui classic
python3 tests/manual/tern_pty.py target/debug/tot
```

| Journey | What must agree |
|---|---|
| Chat and restart (both directions) | `/model` changes the ID on real inference requests. A partial answer is visible before the server can finish. After interruption a new turn completes **while the old stream is still held**. After the old server attempts a late suffix, a fresh UI action must finish without that suffix appearing in the VT/TSP updates. The live screen, on-disk journal, and a second process's `--continue` request agree on completed turns, with no stale tail or duplicates. |
| Tool approval and provider failure (each frontend) | A fragmented tool request prompts before writing. Denial leaves the file absent; allow-once creates the exact bytes. The matching result is sent back to the model and the journal distinguishes success and denial. A visible provider error does not stop the next prompt. |
| Offline configuration and login (each frontend) | With no server listening, change a setting and reject an invalid value without altering the file. Connect to the fixture through `/login`, then restart with **no endpoint/model flags**. The saved connection works and unrelated settings survive. |
| Exit during a streamed reply (both frontends) | Withhold the stream terminator until the host actually waits for the idle composer. Exactly one Ctrl+D must be sent, the process must exit normally, the terminal must be restored, and the complete reply must be persisted. |
| Tern backpressure | Hold the sole frame credit until a model turn has finished **and been journaled**. Tern must not overrun its window. Acknowledging the frame must yield the final visible answer and restore a usable editor. |

Terminal exit is checked against the full original termios snapshot.
On Darwin only, an otherwise exact match containing the kernel-added PENDIN
flag triggers a non-consuming readiness query and a second full comparison.
The oracle never resets terminal settings or flushes input. Its real-PTY
roundtrip and deliberately leaked-raw-mode controls run before the journeys.

The exit driver waits for the visible idle composer before sending one Ctrl+D
and drains the PTY until actual process exit. It does not retry the quit key
or ignore a hung process.

Watchdogs detect hangs, not speed regressions; released stream events and
on-disk completion separate phases without sleeps. The Tern test host is not a
pixel test of a native compositor. The POSIX PTY driver does not claim Windows
ConPTY coverage. Windows CI runs `sh tests/contracts.sh --portable-cli` with its
native executable instead: verified edit, truncated SSE retry, and recovery of
a partially written session. A missing or skipped named case fails that gate.

## Fast functional contracts

From the repository root on Linux or macOS:

```sh
sh tests/contracts.sh
```

Requires stable Rust with rustfmt and Clippy, Git, Bash, sh and loopback HTTP.
The default command runs formatting, all-target Clippy with warnings as errors,
bundled skill lint and the named tests below. Skill lint preserves its existing
warning policy. Use `--tests-only` to rerun just the contracts. With dependencies
cached, set `CARGO_NET_OFFLINE=true` to keep Cargo offline too.

The command uses the same Rust tests as `cargo test --locked`. It requires a
passing libtest result for **each** selected name, not just Cargo exit zero:
missing, renamed, ignored and runtime-skipped cases fail the gate. Two tiny
negative controls check the selector itself on every run. Keep the
exact names in `tests/contracts.sh` in sync with test renames. It uses libtest's
plain, colorless output and the test kit's `SKIP:` marker. If that output changes,
update the runner rather than dropping the check.

| Failure to catch | Executable check | Observable contract |
|---|---|---|
| A model says “done” after a failed or outdated check | `agent::gates`, `headless`, `workflows` | 64 histories after a write × three retry budgets. A targeted pass cannot clear a red check or cover another edit. The CLI exits 1, reports terminal `Blocked`, and stores a failed project check. Only an explicit negative workflow requirement can accept red. |
| An interrupted write repeats or the next effect runs without a receipt | `agent::run`, `interrupted_receipts_still_run_the_project_check_on_resume` | Inject failure at dispatch, result and change-fact append. Reopen genuine JSONL prefixes after a partial command. Appending to a file makes replay visible; check exact bytes and one real failed verification. |
| Checkout splits a batch or rewind undoes a retained write | `session::tree`, `rewind_preserves_both_writes_at_the_batch_boundary` | Enumerate every read/write ordering of one to four calls. At each recorded step, check every target and result owner. The real CLI preserves both files and refuses ambiguous legacy forks. |
| A truncated stream contaminates a later answer | `piped_text_drops_partial_stream_even_when_usage_arrived`, `workflow_retry_discards_partial_text_from_output_and_journal` | Check stdout, retry request, saved assistant entries, a new process with `--continue`, workflow journal and JSON discard events. |
| A queued message is lost, reordered or replayed | `agent_loop`, `ui::tui` | Pause a prompt hook with a file barrier. Check FIFO on cancel or block, accepted context once, and restoration to the draft without auto-send. |

The CLI fixtures run the compiled `tot` binary against a scripted local SSE
endpoint, real temporary files and subprocesses. The smaller cases exercise
the state machine and UI directly. These are behavioral checks, not an import
graph or a guarantee of model quality.

**Cost and scope.** On one Linux cloud runner with a warm debug build the
command took about 4 seconds (three runs); tests alone took about 2 seconds.
A clean build costs more. Linux CI runs the named checks before the full suite;
the other CI jobs retain their platform-specific coverage. This does not
replace the full suite, release builds, packaging checks, or the separate
advisory dependency audit. Before release, also exercise a real model,
interactive terminal cancellation and reload on the target OS. Session
prefixes and injected write failures do not simulate power loss or prove
exactly-once execution.

## Tests with a track record

These failed on a pull request or a local agent run between 2026-11-24 and
2026-12-24 because of a real defect or an unnoticed change in our code, not
because of the runner. Think twice before you weaken or delete one.

| Test | What it caught |
|---|---|
| `tools::changes`: `a_repository_reports_edits_creations_and_deletions`, `a_commit_is_not_a_change_but_a_checkout_is`, `a_reset_that_rewrites_files_reports_them` | On Windows, a verbatim path never matched git's, so shell edits went unreported (`5646915`). |
| `tools::git::rewrite`: `removes_a_path_from_every_branch_and_tag_and_keeps_the_rest`, `reflog_only_commits_survive_in_the_bundle`, `a_path_is_data_not_shell_text` | On Windows, the backup bundle could not be created, so every history rewrite failed (`5646915`). |
| `headless`: `verify_distinguishes_unavailable_launchers_from_a_real_exit_two` | On Linux, a missing verifier was reported as a failing check (#269). |
| `surface`: both snapshots | A `serde_json` feature silently reordered every tool schema the model sees. The new order was reviewed and accepted (`06a5f45`). |
| `tools::bash`: `an_unchanged_redirection_target_gets_no_undo_entry` | An identical overwrite was recorded as a change (agent run, 2026-11-29). |
| `serve`: `a_non_loopback_bind_requires_the_flag_and_warns` | Looked like a flake: the server said it was listening before it handled SIGTERM, so an early stop killed it uncleanly. |

## Native conversation setup E2E

Linux `cargo test --locked --test omni_setup_e2e` uses the real compiled CLI
in a Classic PTY and the repository's acknowledged Tern/TSP test host. Its
Python 3.11+ fixture uses only the standard library, transient settings and
a loopback HTTP server with responses intentionally held until after the
assertions. On both inherited and dedicated (unapproved HTTPS) destinations,
Alt+S and an explicit protocol choice must persist only that setting and
process the next input without any request to the held ordinary backend.
No wall-clock speed threshold, physical microphone or real model is required.
The fixture's watchdog and cleanup release the server and terminate the
terminal even on a regression. Linux CI includes this via the full
`cargo test --locked` invocation.

## Keeping the suite honest

- A test must be able to fail because of a change in our code. Benchmarks that
  only print numbers belong in `examples/` or a scratch branch.
- Do not assert wall-clock speed. Compare against a baseline from the same run,
  or bound a wait far above any scheduling delay.
- Do not write a script and then execute it from the same test process. Another
  thread can fork while the file is open for writing, and the exec fails with
  "Text file busy". Check the script in under `tests/fixtures/`.

## Missing host tools

Some tests need an external program. On Windows, Git for Windows normally
provides both `git` and the POSIX `bash` the shell-backed tools use; a minimal
runner may have neither. Those tests print a `SKIP:` line and return instead of
failing for a missing tool, so the rest of the suite still runs:

| Helper | Needs |
|---|---|
| `bash_available()` | `bash` (Git for Windows / MSYS2); `bash`, `bg`, undo snapshots, findings replay, PoC replay, `model.start_command` |
| `sh_available()` | `sh`; `verify` test fixtures and the Homebrew renderer |
| `git_available()` | `git`; repository, history, PR, and `AGENTS.md` tests |
| `powershell_available()` | a PowerShell that actually writes stdout; `.ps1` fixtures |
| `program_available("python3")` | the MCP stdio fixture |

## Unix-only tests

These are gated with `#[cfg(unix)]` because the behaviour itself is Unix-only,
not because a Windows run is inconvenient:

- `tests/installer.rs` — `install.sh`, POSIX tarballs, and mode bits.
- `tests/packaging.rs` — the Homebrew formula renderer (`sh`, macOS/Linux
  artifacts). Windows uses `install.ps1` instead.
- Mode-bit assertions (`0o600`, `0o700`) and symlink fixtures in read, write,
  session, and artifact tests. Windows has no mode bits; the DACL tests cover
  those paths there.
- `src/session/artifact.rs` `disk_artifacts_are_private` (mode bits).
- `tests/agents_md.rs` symlink confinement.

## Windows-only tests

- `src/platform/testkit.rs` — junction escape, `taskkill /T /F` process-tree
  termination, and the private-DACL assertion.
- `src/platform/fs.rs` — case-insensitive containment and private
  file/directory DACLs.
- `src/tools/mod.rs` — path jail follows a junction outside the root.
- `src/tools/read.rs` — `C:\a.rs:10-20` and UNC range parsing; CRLF reads.
- `src/policy/mod.rs` — drive-colon range suffixes on paths.
- `src/tools/write.rs` / `src/tools/edit.rs` — CRLF write and edit preservation.
- `src/hooks.rs` — `.cmd` and `.ps1` hook launch through the launcher.
- `tests/mcp.rs` — a `.cmd` MCP server launched through `PATHEXT`.
- `tests/serve.rs` — `icacls` token-file privacy; console Ctrl+Break shutdown.
- `src/config.rs`, `src/session/store.rs`, `src/security/evidence.rs` — DACLs on
  config, session/lock, and evidence files.
- `tests/installer_windows.rs` — parses `install.ps1` without executing it.

## Running the Windows tests here with Wine

```sh
export PATH="/tmp/opencode/win-tools:$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld:$PATH"
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine
export WINEPREFIX=/tmp/opencode/wineprefix WINEDEBUG=-all
cargo xwin test --target x86_64-pc-windows-msvc --lib
```

Wine has no `git` or `bash`, so the runtime skips above are what keep the run
green. Wine's ACL support also keeps inherited `SYSTEM`/`Administrators` ACEs
on a protected DACL; `assert_private` therefore checks that a DACL exists, and
the real-Windows token test additionally inspects `icacls` output.

## Known gaps

`src/tools/lsp.rs` builds its fake language server as an extensionless `bash`
script. `CreateProcess` cannot launch that on Windows, so the eight LSP gate
tests return early there; a native `.cmd` or `.exe` fixture would let them run.
`verify` steps are a direct argv chosen by the user, and the test fixtures use
`sh -c`; on a Windows host without Git Bash those fixtures skip, while a step
written as `["bash", "-c", ...]` or `["pwsh", "-File", ...]` runs normally.
Security PoC replay uses the discovered POSIX bash, not a hard-coded `sh`.
