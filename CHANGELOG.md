# Changelog

All notable changes to Totality are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Before 1.0, a minor
release may change defaults when the change is called out below.

## [0.8.5]

### Added

- Keep model-provider setup, connection validation and setting edits inside
  Totality. The contained settings interface groups options and opens
  field-specific choice or replacement panels without using the chat draft.
- Use system-default microphone and speaker devices automatically or choose
  another available device from the settings panel. Audio device discovery
  stays outside the terminal transport.
- Review and edit supported profile overrides and configuration collections
  inside the settings interface.
- Conversation mode exposes microphone and vision controls, with explicit
  consent tied to the reviewed source and receiving endpoint.
- A predictable composer contact indicator distinguishes the route of a draft
  before submission, including slash commands and active-turn steering.

### Fixed

- Preserve endpoint-bound credentials across contained setup and validation;
  do not copy replacement credentials into conversation or prompt history.
- Detect and reject conflicting settings writes rather than silently applying
  stale endpoint or credential state from another session.
- Keep settings navigation and permission decisions within the owning
  interface, including when native Tern rendering is delayed.

### Tests

- Exercise the compiled CLI in Classic and Tern through model changes, streamed
  replies, cancellation, stale responses, restart and session persistence,
  approvals, local provider errors, offline setup and frame backpressure.
- Gate previously manual Tern protocol and contained settings journeys in CI,
  and require the selected portable CLI tests on Windows. Real model or audio
  hardware is not required by these deterministic fixtures.

## [0.8.1]

### Added

- Configure native conversation mode with `/talk setup`, Alt+S, or the
  Tern setup button. Choose the protocol explicitly, see the receiving
  server and backend requirements, and use `/settings omni` for the ten
  Omni options. Setup preserves the conversation and unsent draft.
  Opening setup never starts capture or authorizes remote media. The
  complete settings panel continues to use Tern's existing Classic handoff.

### Fixed

- Bare `/login` shows connection status without rediscovering unrelated
  skills, themes or workflows. Native skill discovery skips special files
  such as FIFOs rather than opening them as Markdown.
- `/model` gives picker/selection feedback without synchronously rescanning
  unrelated completion sources. After a model rebuild, the picker reuses
  the skill index used for that model's actual prompt and tools. Required
  model/endpoint probes and rebuilds are unchanged.
- Typed `/talk setup` and explicit protocol selection skip the redundant
  completion refresh; protocol selection still applies the normal
  validated configuration rebuild and save. No new model/media capability
  or device support is implied by these interface changes.

## [0.8.0] - 2026-12-29

### Added: native omni sessions

- `/talk` is a compact voice and media view of the existing harness; `/chat`
  returns to the same session. Explicit microphone/device control, native audio
  playback, local WAV input, and native MiniCPM audio/video units share the
  existing tool permission, review, provenance and session ledger.
- Turn-based llama.cpp realtime and the separate MiniCPM FC live actor use
  native model media rather than an external mandatory ASR/TTS pipeline.
  Capabilities differ by protocol; no webcam/screen capture or unsupported
  media is silently simulated.
  The Python FC and single-model C++ GGUF workers use separate, explicitly
  selected protocols. The C++ worker accepts audio/video input with text
  output; the app checks the model alias and capabilities before opening it.
- `/talk inspect <file> -- <question>` sends one selected local audio/video
  file to a capable llama.cpp HTTP backend for a text reply. It never
  resends that file for tool follow-ups. Totality does not store the raw
  media in the session; an approved remote server can have its own policy.
- Native-audio-enabled Linux GNU x86_64, macOS and Windows build paths;
  portable Linux MUSL remains available. `tot doctor` reports compiled audio
  support separately from configured (not yet negotiated) realtime protocol.

### UI polish

- Responsive chrome prioritizes critical permission/approval information;
  pickers distinguish highlighted and active rows even without colors, and
  long tool output preserves useful final lines without opening other tools.

### Changed

- The native Tern view is redesigned around one 760 px column and an ASCII
  identity: Sköll and Hati chase the eclipse on the welcome, the moon crosses
  the sun beside live work, and the context window is an ASCII meter. `/` and
  `@` completions float over the composer and take clicks, the permission mode
  is one click away, each answer to an approval shows its shortcut, and a turn
  names its speaker once.
- The native Tern view reacts to input at once instead of on a 16 ms timer,
  rebuilds only the transcript blocks that changed, streams Markdown as
  appended text, and no longer sends a frame ten times a second while a tool
  runs or an approval waits. See [Totality in Tern](docs/tern.md).
- Startup and model switches overlap independent server probes. `/model`
  accepts filtering and Esc while the endpoint is still listing models.

### Added

- `tests/manual/compare_behavior.py` runs the same benchmark tasks on two
  commits and reports refused calls, failed calls, prompt tokens and score, to
  catch a change in model behavior before a release is tagged.

### Fixed

- `tot serve` handles SIGTERM and Ctrl+C before it announces that it is
  listening. A supervisor that stopped it right after startup killed it without
  a clean shutdown.
- The summary written when a stalled or over-budget turn ends keeps the tool
  schemas in the request, so a local engine reuses its prompt cache instead of
  reading the whole conversation again. A server that rejects this gets the old
  request.
- A resumed session keeps the repository map it started with, so `--continue`
  after an edit no longer makes a local engine read the whole conversation
  again. The map refreshes in a new session and on the first resume after a
  compaction; the `repo_map` tool always reads the current files.
- `tot --continue` and `tot --rewind last` choose the newest session with a
  user message from file metadata and read only candidates until the first
  match, instead of opening and parsing every saved session file.
- Short tool schemas say again that file paths are relative to the working
  directory. Without it a small model asked for `/app/server.py` instead of
  `app/server.py` and spent much of the session on refused calls.
- A refused or missing path names the workspace file it ends with, when there is
  exactly one.
- A turn no longer ends as "context truncated" because the harness's own
  estimate was too high, which could happen in a small window on an endpoint
  without `/tokenize`. It ends when the server does not count newly added text.
- A crash inside a turn no longer freezes the terminal app: the turn ends with an
  error and the session goes on.
- Text with accented or other multi-byte characters no longer crashes the page
  reader (a broken closing tag), the injection scanner, a theme color, or the
  workspace fingerprint after a file rename.
- IPv6 targets are checked against the engagement scope. A bare address used to
  pass unchecked, and `http://[::1]:8080` was refused even when in scope.
- `-h` and `-V` no longer switch the scope check off: `nikto -h <host>` was never
  checked, because `-h` was taken for help.
- After an injection warning, `read` with `paths`, `${HOME}`, and `$Home` need
  approval like any other path outside the workspace. A hidden character early in
  a page no longer masks a later hidden instruction.
- `sort -ro out`, `fd -Hx`, `curl -sSo out` and other writing flags inside a
  cluster of short options are no longer treated as read-only.
- Only a plain `y` confirms `skip-ask` or `yolo`; Ctrl+Y and Alt+Y cancel.
- `/settings permissions.mode plan` enters plan mode in the running session, and
  `/settings <key> -` restores the default theme, model and profile.
- The loop guard catches repeated cycles of 7 and 8 calls.
- A reply cut off with `max_tokens` is continued like one cut off with `length`,
  and a completion body without choices is an error, not an empty answer.
- `undo` covers empty files a command created or deleted, and new files it also
  staged.
- A reviewed write to a BOM, UTF-16 or Latin-1 file no longer fails as "changed
  while the review was open".
- Structured output: keywords beside a `$ref` add to the referenced schema instead
  of replacing it, and limits of the wrong type are refused.
- `/init` proposes steps for an empty `verify.toml`; detected Python steps use the
  interpreter that is installed.
- `install.sh` with `TOT_INSTALL_SOURCE_DIR` never contacts GitHub.
- Closing a finding frees a slot under the 50-finding cap, and attack paths of
  exactly the maximum depth are found.
- `tot doctor` prints its output limit once, with the value a session would use,
  and shows the configured reasoning field.

## [0.7.0] - 2026-12-22

### Added

- Before an automatic compaction the model writes a short findings note, so
  what it worked out survives next to the recorded facts. A note that loops,
  fails, or carries an instruction pattern is dropped. Turn it off with
  `[budgets] compaction_notes = false`.
- The usage instructions an MCP server sends when it connects now reach the
  model, marked as untrusted, capped, and only while the server's tools are
  active. Text that matches an injection pattern is left out with a warning.
  Set `instructions = false` in `[mcp.<name>]` to turn this off.

### Changed

- Library modules that nothing outside the crate used are now private, so the
  compiler reports dead code in them. Embedders can still reach the types
  re-exported from the crate root.
- `tot doctor` no longer writes `doctor-cache.json`, which nothing read. An
  existing file in the data directory can be deleted.
- The native Tern interface is drawn with Tern's own chat, Markdown, step,
  list and diff views: messages and Markdown replies, a step card per tool
  call with live timer and streamed output, a native permission list whose
  highlighted row is what Enter takes, starter prompts and a context meter.
  A working row names what the harness is doing right now. Motion is short,
  and stops under reduced motion. See [Totality in Tern](docs/tern.md).
- `short_tool_schemas` defaults to `"auto"`: in a small context window, where
  the system prompt and tool schemas would take more than 20% of the usable
  prompt, the model gets shortened tool schemas. Set it to `false` in the model
  profile for the old behavior.
- Short tool schemas keep the parameter descriptions that show an example value.

### Fixed

- Narrow Tern panes on HiDPI displays now get the compact composer; the
  pane's cell size is reported in device pixels.
- `tot --print` and `tot workflow run` now print startup warnings to stderr,
  such as an MCP server that failed to start or a prompt too large for the
  context window. Only the TUI showed them before.
- `/new` in a session nobody has used yet no longer leaves an extra empty
  session file behind.
- `verify` finds Python tests in `tests/` or `test/` when the project has no
  manifest. Pointing it at a source file without tests now runs the project's
  tests instead of reporting that none ran.

## [0.6.5] - 2026-12-20

### Added

- Native Totality interface in a direct Tern pane on Linux and macOS: a
  welcome screen, live transcript and composer, model and history controls,
  and a vertical permission picker with clearly labeled approval scopes.
  See [Totality in Tern](docs/tern.md) for setup and reduced-motion options.
- Press `Alt+T` to return to the classic TUI within the same session. Advanced
  panels fall back automatically; non-Tern terminals and ACP are unchanged.

## [0.6.1] - 2026-12-13

This patch carries the verification and session internals from #262 and #263
into the 0.6 series. It requires no session format migration and does not
enable parallel tool execution or change prompt placement by default.

### Changed

- CLI, TUI, and workflows share the logic for retracting streamed text after
  retries. Model and profile switches are staged before taking effect (#262).
- Reuse the active session branch when assembling context. During a turn,
  validate only newly appended tool call/result pairs when safe; compaction
  and changes to the active branch fall back to full validation (#262, #263).
- Set `TOT_TRACE_PROMPT_PREFIX=1` to diagnose prefix changes without logging
  prompt text. The diagnostic does not guarantee a provider cache-hit rate (#263).

### Fixed

- Changing project checks invalidates previous PR verification, even when
  the commit has not changed. A targeted check cannot replace a full project
  pass (#263).

## [0.6.0] - 2026-12-13

Totality now ships native macOS and Windows builds. A failed project
check now blocks a model's claim that an edit is done. Interrupted batches
can be reconciled on resume without replaying tool calls.

### Added

- Opt in to Keep work going with `/settings budgets.keep_work_going true`.
  After a model cutoff or loop, Totality can compact and resume at most
  twice per turn. It does not resume a cancellation, a blocked hook or an
  exhausted budget (#233).
- Sleeping llama.cpp models get a separate cold-start timeout (#232).
- Contributors can run `sh tests/contracts.sh` on Linux or macOS to check
  the linters and 21 named contracts without a model server (#259).
- Windows x86_64 support (#226):
  - The crate compiles for `x86_64-pc-windows-msvc`. A `src/platform` layer
    keeps the Unix implementation and gives Windows the same contracts:
    private filesystem DACLs, atomic replacement, path identity, process-tree
    termination, bash discovery, `PATHEXT` and `.cmd`/`.ps1` launchers, console
    setup, and shutdown signals. Linux and macOS behavior is unchanged.
  - Config stays in `%APPDATA%\totality` and data in `%LOCALAPPDATA%\totality`.
    Sensitive files get a current-user-only DACL instead of mode bits. The
    path jail and permission globs are case-insensitive and refuse a junction
    escape.
  - Shell-backed tools need Git for Windows or MSYS2 bash. Discovery follows
    `TOT_BASH`, the Git installation that owns `git --exec-path`, `PATH`, then
    the standard install locations, and skips the WSL launcher in
    `System32`. Without a shell they return `SHELL_REQUIRED` and the other
    tools keep working.
  - `install.ps1` (PowerShell 5.1 compatible, TLS 1.2, SHA-256 verified) installs
    `tot.exe`, `totality.exe`, and the PowerShell completion under
    `%LOCALAPPDATA%\Programs\Totality`; `uninstall.ps1` removes them and
    optionally the config and data directories.
  - Release tags build `x86_64-pc-windows-msvc` and publish
    `tot-vX.Y.Z-x86_64-pc-windows-msvc.zip` with `tot.exe`, `tot.ps1`, the man
    page, licenses, and README; `SHA256SUMS` covers the zip.
  - Windows CI runs format, Clippy, a compile check of every target, library
    unit tests, a native CLI edit-and-verify smoke test and a release build.
    The full integration suite is still being ported.
  - The Windows AppContainer sandbox backend is not included. `--sandbox`
    fails closed with `SANDBOX_UNAVAILABLE`.
- macOS support (#177):
  - CI runs format, clippy, the full test suite, and a release build on
    `macos-15` (Apple silicon) and `macos-15-intel` (x86_64). Release tags
    publish `aarch64-apple-darwin` and `x86_64-apple-darwin` tarballs with the
    Linux artifacts and one `SHA256SUMS`.
  - `install.sh` detects Darwin and picks the matching artifact; the offline
    installer tests run on macOS and cover the Darwin branch on every host.
  - Config and data use separate subdirectories under
    `~/Library/Application Support/totality`; a pre-0.3 `localharness`
    directory is still used whole, including one renamed to `totality`.
  - The process umask is captured before the async runtime starts on macOS, so
    new files get `0666 & !umask` without reading `/proc`.
  - `--sandbox` fails closed on macOS with an error naming Linux and
    `--no-sandbox`; a `bwrap` binary on `PATH` is never selected.
  - The release workflow signs and notarizes macOS binaries when the Apple
    Developer secrets are configured, and ships unsigned artifacts otherwise.

### Changed

- **For scripts and workflows:** when verification is required, a failed,
  missing or stale project check blocks completion even if the model says
  it is done. The CLI exits 1 and reports `Blocked` in JSON. A workflow can
  still explicitly require a failed check with `require = { verify = "fail" }`.
  Automatic review focuses on this turn's changes (#244, #252).
- The generation budget adapts to the current prompt. A response cut off
  at the output limit gets a chance to continue before context is discarded.
  Compaction retains the current objective and refreshes summaries when
  cited sources change (#245, #248, #250, #252).
- Qwen coding presets distinguish thinking and non-thinking sampling.
  Retained reasoning is replayed only within its user turn (#246, #247).
- The prompt prefix stays stable after compaction. Long sessions avoid
  walking past the active compaction boundary, hashing the same source
  repeatedly in a snapshot and copying unused request data
  (#249, #251, #252, #254, #256).

### Fixed

- Resume reconciles interrupted tool batches without rerunning the tools.
  If a required session record cannot be saved, the batch stops before
  the next effect. Rewind keeps a completed batch together and refuses
  ambiguous file changes in older session branches (#243, #257).
- Retrying a broken stream discards the unfinished answer from piped
  output, session history and workflow journals (#252, #255).
- Steering messages queued while a prompt hook is running keep their
  order. Rejected or cancelled input returns to the draft instead of being
  silently replayed (#258).
- Reasoning that repeats across model calls, separated by tool results, now
  reaches the repetition guard (#225). A turn-scoped history of normalized
  reasoning trips when a block is at least 80% contained in earlier blocks and
  the same decision phrase recurs in two consecutive blocks after the first
  occurrence. A file change or a passing verification restarts the streak, so a
  legitimate re-plan is not cut. The existing `repetition` recovery then drops
  the tool calls, nudges once, and ends the turn as stalled if it repeats.

## [0.5.0] - 2026-11-30

A minor release about the harness checking and keeping the work: durable
state (background jobs that survive a restart, a state block on every
request, expiring checks, and a rollback ledger for self-tuning changes),
`/bonk` rules, gates that see file changes made through `bash`, and a quieter
TUI. Internals were split into smaller modules with no change in behaviour.

### Added

- Durable state (#219):
  - Background jobs survive a restart. `bg` records a `bg-job` entry when a
    job starts and a `bg-exit` entry when it ends; a resumed session lists a
    job the old process left behind as `unknown` with its log path, never
    reruns it, and never reuses its id. `bg logs` still reads its log.
  - A `[totality] state` block now ends every request, not only requests
    after a compaction: the workflow step, background jobs, open todos,
    files changed since the last verify, verify status, and the context
    band. It rides on the last message, so the system prompt and the prefix
    hash do not change, and it is capped at 1200 characters, dropping
    lower-priority rows first. `[prompt] state_block = "always" |
    "after_compaction" | "off"` chooses when it is sent.
  - Saved checks expire. A completed workflow step stores the SHA-256 of each
    artifact it was checked against; a resume that finds one changed outside
    the workflow reports the stale check once and reruns the step (a later
    step changing an earlier step's artifact during a run is the workflow's
    own change and moves the saved hash). Compaction actions cite their
    entry (`[e42]`), and the compaction stores entry ids, call ids, and file
    hashes; a cited file that changed is reported once at the next prompt.
  - `tot changes list|diff|rollback`: a ledger of self-tuning changes (bonk
    rule files, skill installs, updates, and removals) with old and new
    hashes, why, and the result. A change is marked stale when its target
    changed underneath it. Rule files are trial-loaded and skills are loaded
    from their staged copy before they replace what is in force. Blobs are
    kept for the latest 20 changes per target.
  - Settings suggestions (`[ui] suggestions`, default on): after a turn, the
    harness reads what went wrong in it and shows a one-line `[suggestion]`
    naming the setting that would help, once per session. The first rule:
    repeated compactions in a small window suggest
    `[prompt] state_block = "after_compaction"`.

- `/bonk` and `tot bonk`: turn corrections into rules the harness enforces
  (see [docs/bonk.md](docs/bonk.md)). `/bonk <complaint>` records what the
  agent did wrong, with its last prompt and tool calls as evidence, without
  interrupting the turn. `/bonk distill` asks the model, on a fresh context
  with no tools, to turn pending bonks into regex rules; the harness checks
  each one, replays it against the captured calls, and writes it to
  `bonk-rules.toml` only after `/bonk apply`. Before every tool call, the
  text the call adds is matched against the rules. A `fix` rule (the
  default) lets a file change land with the rule's advice and keeps the turn
  from settling until the flagged text is gone, so one bad line never throws
  away a whole write; a command is denied instead. `block` denies any call,
  `warn` only advises, and matches already in the file are ignored. `tot bonk list --json`,
  `check`, and `resolve` let another agent do the distill step.

### Changed

- The TUI says each thing once. The status line keeps the directory, branch,
  model, and context (`1.5k/131k`, coloured only past 70%) and drops what is
  at its default: `no git`, the default profile, `tools:native`, the session
  id, and the context gauge. The footer row folds away unless it carries a
  notice, a question, or a non-default permission mode; the always-on key
  hints are gone (they live in `/help`). The welcome card no longer repeats
  the model, context, and directory, and lists only what needs attention
  (login, a guessed window, verify not configured). A session warning shows
  once in the transcript instead of also filling the footer.
- File work done through `bash` no longer slips past the gates. A file a
  command changes without naming it (a script, a generator, `dd`,
  `git checkout -- file`) is found by comparing the workspace before and after
  the command and recorded as an `fs-change`, so the verify gate and review
  nudge fire; before, a `sed -i` or a Python one-liner let a turn settle with
  no verify. `sed -i`, `perl -i`, `ruby -i`, `tee`, and `cp` destinations are
  now snapshotted first, so `undo` and `/rewind` restore them.
- A plain `cat`, `head`, `tail`, or `sed -n` whose whole output reached the
  model counts as a read for the read-before-edit guard.
- A `bash` result whose command only did what `read`, `grep`, `glob`, `write`,
  or `edit` does names that tool (at most twice a turn, only when it is
  active) and records it as `details.native` in the session. The system
  prompt now says to use the file tools for files and `bash` for running
  programs.
- Internal: the agent loop, CLI dispatch, workflow engine, and context
  assembly are split into smaller modules, and dead dependencies and
  duplicate types are gone (#178). No behaviour change.
- Dependencies: hyper 1.13.0, clap 4.6.10, anyhow 1.0.105, ignore 0.4.35,
  globset 0.4.22.

## [0.4.0] - 2026-11-27

A minor release bundling the interface and interaction work merged since
0.3.0: `/settings`, `/copy` and `/scrollback`, queued messages mid-turn,
richer permission answers, a live tail for `bash` calls, and a stronger
weak-model probe.

### Added

- Getting text out of the alternate screen (#197): `/copy` puts the last
  answer on the clipboard via OSC 52 (`/copy code`: its last code block; works
  over SSH and in tmux with `set-clipboard on`), `/scrollback` writes the
  transcript to the terminal's own scrollback, and quitting prints the
  session path and the `tot --resume` line on the normal screen.

- A running `bash` call shows a live tail of its last three output lines
  under its tool row (`⇣ tick 4`), updated four times a second; the model
  still gets only the capped final result (#201). `--json` emits
  `tool_progress` events.

- Messages typed while a turn runs are queued instead of refused (#196): they
  show as `queued` after the live turn and reach the model as user messages
  after the current tool batch, before the next request; the stall ledger,
  checkpoint allowance, and gate retries treat them as new intent. Up on an
  empty prompt takes the newest queued message back; a queue left when the
  turn finishes becomes the next prompt, and one left by a cancelled turn
  returns to the prompt. `--json` emits a `steered` event.

- Richer permission answers (#194): **session: `cargo test *`** allows a
  family of calls (command prefix, fetch site, or edit directory) for the
  rest of the session, in memory only; typing a message and pressing Enter
  denies the call and sends the message to the model as the reason.
  `/permissions rules` lists saved rules and session patterns, and
  `/permissions forget <n|all>` removes patterns.

- A paste over eight lines or 1000 characters shows as a `[Pasted text #1
  +120 lines]` chip in the prompt; the full text is sent and kept in history,
  and `Alt+E` expands it for editing (#195).

- `/settings`: one list of every configurable key with its current value and
  what it does. Enter toggles, picks, or edits; the change is validated,
  applied to the running session, and saved to the global config (`-`
  restores a default). Rows note keys that take effect next launch and values
  a `TOT_*` variable or trusted project config overrides. `/settings where`
  shows the config files, directories, and collections.

- `skip-ask` permission level (`--skip-ask`, `/permissions skip-ask`,
  `"permission_mode": "skip-ask"` with `tot serve --allow-skip-ask`): every
  call runs without asking, while deny rules, the provenance approval, and the
  destructive git guard still apply. Like `yolo`, it needs a one-key
  confirmation in the TUI, cannot be set in a config file, and is recorded in
  the session.

- A failed tool-call conformance probe picks the weak-model surface when
  nothing is pinned ([#144](https://github.com/GotinhaAzul/Totality/issues/144)):
  `rejected_400`/`empty_call` start the session on `strict` (six tools, short
  schemas, `one_call`, repair), `tools_dropped`/`prose_fallback` on the same
  tools without `one_call`. The model's sampler preset is kept, a notice and a
  `profile-change` entry name the evidence, and `tot doctor` prints a
  `surface:` line. Any `--profile`, `default_profile`, `--model-profile`, or
  matching user model profile wins.
- `[gates] todo_plan = "derive" | "require" | "off"`. The default, `derive`,
  replaces the `TODO_PLAN` block at a run's third distinct file with a plan the
  harness records from session facts (`change <file>` per changed file, the
  current target in progress, `verify` pending when configured), tagged
  `source: "harness"`, and lets the edit run
  ([#161](https://github.com/GotinhaAzul/Totality/issues/161)). A model
  `todo plan` replaces it; `todo list` shows the source. `require` keeps the
  old blocking gate.
- `review = "auto"` is the new default for hunk review: a single-file mutation
  opens the review when its path is a lockfile, a config or credential file, or
  a CI workflow, or when the new text matches a secret pattern, and multi-file
  turns behave as before. `always` and `off` remain explicit overrides, and the
  `hunk-review` session entry records the triggering rule (`trigger`) so the
  user can see why the modal appeared
  ([#145](https://github.com/GotinhaAzul/Totality/issues/145)).
- `git` action `rewrite_history` removes paths from every branch and tag with
  guardrails in the action itself: clean-tree and repository-root checks, a
  backup bundle under `<data-dir>/rewrites/`, `git filter-repo` (or
  `filter-branch`) with paths passed as data, verification of refs, commit
  metadata, merges and tags, rollback on any mismatch, and an old → new OID
  report ([#173](https://github.com/GotinhaAzul/Totality/issues/173)). The
  backup also packs commits only reflogs hold, so the cleanup cannot lose a
  reset-away or amended commit. It is
  an ordinary permission subject (`git rewrite_history -- <paths>`): the TUI
  asks; headless runs deny it unless an allow rule or `--yolo` opts in.
- `tot doctor` prints the policy state of `git rewrite_history`.
- The repetition guard now also stops reasoning loops that are not exact
  (`Good. Good.\nGood! good.`, a few sentences cycling in random order, or a
  loop longer than 400 bytes). Once the last 600 words of chain-of-thought
  fall below 20% distinct word trigrams, the stream stops and the loop is
  nudged and ended like an exact one. Visible content keeps the exact-only
  check ([#183](https://github.com/GotinhaAzul/Totality/issues/183)).

### Changed

- `/settings` is a full-screen view: category tabs across the top, the tab's
  sections on the left, keys and values grouped under section headings, a
  description line with when a change applies and what overrides it, and a
  key-hint footer. Left/Right switch tabs, Tab jumps sections, typing
  searches every tab.

- Prompt editing (#199): Up/Down keep walking history while the recalled
  entry is unedited (Up used to stop at the newest prompt); **Ctrl+R now
  searches prompt history**, so the thinking toggle moves to **Ctrl+T** and
  the plan toggle to **Alt+P**; Ctrl+U clears to the line start as in
  readline (undo is Ctrl+_ or Ctrl+Z, redo Ctrl+Shift+Z or Alt+Z, which works
  on terminals that cannot report Shift); Ctrl+G edits the
  prompt in `$VISUAL`/`$EDITOR`; the scrolled-up footer names End or
  Ctrl+End, whichever works with the prompt as it is.
- Ctrl+C on an idle prompt clears the draft (Up recalls it) instead of
  quitting; on an empty prompt it asks for a second press within 1.5 s (#198).
- `/approve` is now `/permissions approve`, next to the other permission
  controls. It still runs while the model is working and still permits
  exactly the next sensitive action after a provenance warning; `/permissions
  why` also runs mid-turn now. Typing `/approve` points to the new spelling.
- Hunk review is off by default (`review = "off"`): edits land immediately,
  and the undo log and `/rewind` still cover them. Set `review = "auto"` (or
  `/settings review auto`) for the previous pause before risky or multi-file
  edits.

- `--yolo` is now unrestricted: besides approvals, it turns off deny rules,
  the provenance approval after an injection warning (the warning is still
  shown, and the bypass is recorded as a `provenance-approval` entry with
  `decision: "bypassed"`), and the destructive git guard in `bash`/`bg`. The
  sandbox, path jail, engagement scope, and hooks keep their own settings.
  The old behavior is the new `skip-ask` level.
- A headless run that hits a provenance approval no longer tells the model to
  `/approve` in a TUI it does not have: the denial says nothing in this run
  can approve it, not to retry, and to report it, so the turn ends instead of
  looping until the stall guard
  ([#189](https://github.com/GotinhaAzul/LocalHarness/issues/189)).

- One progress ledger replaces the stall guard, the three tool-family
  counters, the duplicate-result counter, and the checkpoints' own progress
  windows ([#169](https://github.com/GotinhaAzul/Totality/issues/169)). Every
  tool result is `changed`, `verified`, `learned` (output not seen this turn),
  `failed-new` (an error not seen this turn, ignoring echoed arguments), or
  idle; `[budgets] idle_budget` (8) idle calls within the last 16 since a
  change or passing verify is a stall that pivots once, then ends the turn.
  Distinct exploration such as many `python3 -c` probes with new output no
  longer trips a guard. The loop guard now spends the idle budget instead of
  ending the turn on its own, so its first trip pivots like any other stall.
  `stall_calls` is an alias for `idle_budget`; `max_same_tool_family` and
  `max_same_tool_family_success` are ignored with a warning.

- `bash` and `bg` also refuse the standalone history rewriters
  (`git-filter-repo`, `git-filter-branch`, `bfg`, `python -m
  git_filter_repo`), including inside nested `sh -c` / `bash -c` scripts and
  `eval` text, and
  the refusal names `rewrite_history` instead of
  telling the model to ask a user a headless session does not have.

### Fixed

- Cancelling a running `bash` call keeps what it printed: the result is
  marked partial instead of being replaced by `cancelled during execution`
  (#201).

- Typing while a permission question is open no longer drops the text, and a
  `y` or `n` in a sentence no longer answers it (#193). Every bare letter or
  digit goes to the prompt; `Alt+y`/`Alt+n` allow or deny, `Alt+s` allows the
  session pattern, `Alt+a` saves the suggested rule, and Up/Down + Enter pick.
  The initial selection is **no**, so a stray Enter denies instead of
  approving.

- A permission question, warning, or other note raised during a turn renders
  below the prompt and the running tool that caused it, and stays there
  after the turn, instead of above the prompt (#200).
- Pasting text whose lines end in a lone CR (tmux's `paste-buffer`, some
  terminals, old Mac text) keeps every line instead of only the last (#195).

- Editing a paste chip expands the pasted text instead of sending a broken
  `[Pasted text …]` marker with the content dropped; duplicated chips all
  expand, and trailing blank lines count toward the collapse threshold.
- A note raised after a recorded harness notice (a guard nudge, a compaction)
  keeps its place below the tool that caused it instead of jumping above it.
- Cancelling during a running tool no longer consumes a queued message: it is
  left for the prompt, where a cancelled turn restores it. A queued message
  also resolves `@path` attachments and runs the `user_prompt` hook.
- `/copy code` understands nested and tilde fences and an unterminated final
  block, instead of copying an empty string or an earlier snippet.
- A cancelled `bash` call keeps the output already read even when a stray
  grandchild still holds the pipe, and a non-`bash` call is not polled once
  more after cancel.
- The settings screen says so and ignores keys below 30×10 instead of acting
  on an invisible list; a failed save leaves the warning visible. Up/Down
  walk soft-wrapped prompt history by visual row, Ctrl+G cannot quit the TUI
  through the editor's Ctrl+C, Ctrl+R keeps the hidden history draft, Ctrl+U
  does nothing at the start of a line, and a quit hint expires with its 1.5 s
  window. Stashed drafts reach `prompt_history.jsonl` when finally sent.
- `/permissions rules` says last matching rule wins, matching the evaluator,
  and the stale `/approve`/`Ctrl+R` references in `ARCHITECTURE.md` are
  updated.

## [0.3.0] - 2026-11-19

Quality-of-life updates: `/init` for workspace onboarding, `/tree` and
`/rewind` pickers for moving around a session, `/approve` while the model
works, and TUI, permission, and tool-surface refinements merged since 0.2.0.
It is a minor release because it removes the `test` tool and the `git` read
actions ([#170](https://github.com/GotinhaAzul/Totality/issues/170); see
Removed).

### Added

- `/init` (TUI) and `tot init` (CLI) draft `AGENTS.md` and
  `.harness/verify.toml` for a workspace
  ([#175](https://github.com/GotinhaAzul/Totality/issues/175)). The harness
  reads a bounded set of files and detects steps itself, including
  `make`/`just`/`task` targets with the line each is defined on, so a
  Makefile-only project gets steps. One tool-less model request writes the
  prose and may add steps, which are kept only when their cited evidence
  checks out. Each file is reviewed (full content or diff) and approved before
  it is written; an existing `AGENTS.md` only gains a section. `tot init` is a
  dry run without `--apply`.
- `tot doctor` names verify steps whose `make`/`just`/`task` target or
  package script no longer exists.
- `/approve` works while the model is working, so a sensitive action the
  provenance gate held back can be approved and retried in the same turn.
  `/help`, `/debug`, `/quit`, and `/trust` (but not `/trust confirm`) also run
  mid-turn; before, the prompt refused every command until the turn ended.
- `/rewind` with no argument opens a picker of your messages on the branch,
  newest first, with when each was sent and which files the rewind restores;
  type to filter, Enter rewinds. `/rewind [turns] [force]` is unchanged.
- `/tree` is a navigator: it opens on the current step, marks the active
  branch with `●`, folds tool results into the step that called them, and
  indents only at real branch points. `[`/`]` jump between your messages and
  `.` returns to the current step. Enter on one of your messages goes back to
  just before it and puts the text in the prompt to edit and resend; `r` does
  the same and restores files too (a rewind), `R` forces it.

- Files named in a prompt without `@` are attached like `@` mentions:
  `the panic at src/parser.rs:88:5`, a pasted stack trace, or
  `File "pkg/mod.py", line 3` attaches up to three existing text files under
  the working directory, after the `@` mentions and within the same budget.
  Words that only look like paths are ignored silently
  (`[prompt] attach_named_files`, default `true`).
- Repeated approvals become a rule. Approvals of each exact `bash`/`bg`
  command are counted per project; from the third ask on, the prompt shows an
  exact-match allow rule and `a` saves it to the global config. Commands with
  shell control operators, substitution, or redirection are never offered one.
- `/permissions why` lists the last calls that changed files or ran commands
  and the layer that decided each one: a rule, the mode default, plan mode, a
  session approval, your answer, a hook, provenance, the ACP client, or a
  headless run that could not ask.
- `edit`, exact-text `patch`, and `write` run the project's formatter on the
  new content before writing it (`[format] on_edit`, default `true`):
  `rustfmt`, `gofmt`, `ruff`/`black`, or `prettier`. A file is formatted only
  when it was already formatter-clean, so an unformatted project never gets
  churn. A failing or missing formatter writes the content as given, and a
  project's own `node_modules/.bin/prettier` runs only in a trusted project.
- A failing `verify` attaches the first three `file:line` locations its
  output names (rustc, Rust panics, tsc, Python tracebacks, pytest, Go, gcc,
  eslint) with three lines of context each, and records them as read. Only
  existing files under the working directory count.
- `/permissions` gathers the permission levels in one TUI command. With no
  argument it opens the filterable picker over `normal`, `accept-edits`,
  `deny-all`, and `yolo`, marking the current level and describing each one;
  `/permissions <level>` sets one directly, and Tab completes the names. The
  footer spells out a non-default level (`yolo: no approvals`,
  `deny-all: anything that would ask is denied`). `yolo` needs a one-key
  confirmation, lasts only for the session, never edits the config, and is
  recorded in the session like `--yolo`. `/plan` is unchanged.
- A welcome screen with Skoll and Hati, two pixel-art wolves closing in on an
  eclipse, drawn with half blocks (the eclipse alone on narrow terminals,
  outlines only with `NO_COLOR`).
- `sun` and `moon` theme tokens for the interface's two voices (the model and
  the harness), and the bundled themes `hati` and `skoll`.
- Live, fuzzy `@` file mentions from a cached, gitignore-aware project index:
  the popup shows each file's name and folder as you type.
- The terminal title shows whether a turn is running, waiting for approval,
  or done, and is restored on exit.

- The skill index is capped at 200 characters per entry and 2400 characters in
  total; the remaining skills are listed by name and stay loadable.
  `[skills] index = "full" | "names" | "off"` chooses the form,
  `lh skill lint` warns when an entry would be clipped, and `lh context`
  reports the size and the clipped names
  ([#121](https://github.com/GotinhaAzul/LocalHarness/issues/121)).
- `short_tool_schemas` accepts `true`, `false`, and `"auto"`. Auto sends the
  short schemas when the system prompt plus the full schemas would exceed 20%
  of the usable prompt, decided once per session and model so the prefix stays
  byte-stable. The default stays the full form, and `lh doctor` prints both
  sizes ([#122](https://github.com/GotinhaAzul/LocalHarness/issues/122)).
- When a successful edit, write, or patch leaves the run one step from the
  todo gate, its tool result says the next edit needs a plan. Once per turn;
  the gate itself is unchanged
  ([#124](https://github.com/GotinhaAzul/LocalHarness/issues/124)).
- `read` takes `paths`: up to six entries, each optionally `path:start-end`.
  The result budget is split between them in whole lines, and each file prints
  under its own header with its own next-start trailer
  ([#125](https://github.com/GotinhaAzul/LocalHarness/issues/125)).
- `read` takes `symbol` and returns a declaration's whole extent, doc comments
  and attributes included. The range comes from a language server that is
  already running, otherwise from the scanner plus brace or indentation
  matching; ambiguous names list candidates and unknown names list the nearest
  declarations ([#126](https://github.com/GotinhaAzul/LocalHarness/issues/126)).
- New opt-in `fetch` tool: `GET`s one public http(s) URL and returns readable
  text, converting HTML and paging long pages by character offset. It is in no
  built-in profile, classifies as a network call whose approval subject is the
  full URL, sends no credentials or cookies, caps the body at 2 MB and the
  request at 20 s, and refuses loopback, private, link-local, CGNAT, and
  metadata addresses on every hop unless `[fetch] allow_private` names the
  host ([#127](https://github.com/GotinhaAzul/LocalHarness/issues/127)).
- `lh verify [--init]` shows or saves verify steps detected from the project's
  manifest files, and `/verify [accept]` does the same in the TUI; nothing
  from the repository runs before the user accepts. Accepted steps live in
  `verify-steps.json` in the user data directory, keyed by project, so they
  load without `--trust`. The header shows `verify: not configured`, and
  `lh doctor` reports what is configured or detected
  ([#128](https://github.com/GotinhaAzul/LocalHarness/issues/128)).
- TUI settings now persist: `/theme <name>` and a confirmed theme pick write
  `[ui] theme` at once, `Ctrl+R` writes `[ui] show_reasoning`, and a successful
  `/profile` switch writes `default_profile` for the next run (`--profile` and
  `TOT_PROFILE` still win the current one). Every write preserves unrelated
  TOML keys, replaces the file atomically, keeps an existing file's mode, and
  creates a new file `0600`; a failed save keeps the in-memory change and
  shows a warning. This also fixes `/theme save` replacing a private (`0600`)
  config that may hold an API key with a group- or world-readable file.
  `/permissions` remains session-only and is never written.

### Changed

- The bottom of the TUI says plainly when something needs you. A permission
  question, a hunk review, the `yolo` confirmation, a missing model, an
  injection warning, a commit or pull request behind its preview gate, or a
  finished plan replaces the spinner above the input with a reversed
  `Needs you: <what>` bar showing the exact command or path and the keys that
  answer it. The footer shows those keys with a `WAITING FOR YOU` or
  `ACTION NEEDED` badge, the placeholder says keys answer the question, the
  terminal title ends with `needs you: <what>`, and the bell rings once per
  new item (`[ui] bell`, default `true`). Otherwise the footer shows
  `working` during a turn and `✓ your turn` after it.
- The header shows the prompt-cache hit as a percentage (`cache 94%`, warning
  color under 70%) instead of token counts, keeps it at narrower widths, and
  hides `tok/s` until a call has been measured.
- The wall-clock checkpoint scales with the measured model speed: the
  allowance is `[budgets] max_wall_minutes` or six model calls at the slowest
  of the last five measured calls, whichever is longer, and the "recent
  progress" window covers at least three such calls. A 10 tok/s thinking
  model whose calls take several minutes is no longer stopped as
  no-progress during one long call. Fast engines see no change.
- The system prompt's operating rules no longer restate what the gates
  enforce (read before edit, the plan from the third file, no interactive
  programs, `recall` for truncated output) or ask the model to judge its own
  context size for `thread split`; each gate says what to do when it applies,
  and compaction runs on the measured budget. "Run verify, then review" is
  included only with `[gates] auto_settle = false`, and the `bg` and
  `repo_map` hints only when the profile has those tools. About 450 fewer
  characters on every request with the default profile.
- With no configured or accepted verify steps, a session uses the steps
  detected from the project manifest (`[gates] verify_detected`, default
  `true`), so the verify gate and harness-run settle checks are on in an
  ordinary repository. This replaces "propose, never run" from #128: the
  steps run through the permission policy like any command (the default mode
  asks first), are never saved without `tot verify --init` or
  `/verify accept`, and `verify_detected = false` restores the old behavior.
  The startup notice, `/verify`, `tot verify` and `tot doctor` say the steps
  are detected.
- Agent-run commands (`bash`, `bg`, `verify`, `test`) can no longer wait on a
  human. Each starts a new session with no controlling terminal, so git, ssh,
  and sudo prompts fail at once instead of hanging the run or reading the
  TUI's keystrokes, and each gets `GIT_TERMINAL_PROMPT=0`,
  `GIT_EDITOR`/`EDITOR`/`VISUAL=true`, `PAGER`/`GIT_PAGER=cat`, and
  `DEBIAN_FRONTEND=noninteractive` (inside `--sandbox` too).
- `bash` and `bg` run `bash -c` instead of a login shell (`bash -lc`). The
  user's profile is no longer sourced on every call, so banners and slow
  profile scripts stay out of tool output and a command behaves the same on
  every machine. Commands inherit the environment `tot` was started with; set
  `BASH_ENV` to a file to source one anyway.
- The repository map injected into the system prompt is smaller (at most
  1200 chars, down from 1800) and says it is an index, not a full listing.
  The map ranks files (README, manifests, entry points, source, tests, then
  other docs), summarises code that does not fit by directory, and reserves up
  to 40% of its budget for data and config files so a large source tree cannot
  push them out. Data directories with up to 12 files are listed by name;
  larger ones show name patterns such as `INV-* ×20` (#159).
- The first no-progress stop in a turn (a budget checkpoint or the stall
  guard) no longer ends it. The model is told to drop the repeating approach
  and try a different method (a script, another tool), the stall counters
  reset, and it gets one more allowance; at a tool checkpoint the pending
  batch is skipped. The second no-progress stop ends the turn with the
  tool-less summary as before. The session records a `budget-pivot` entry.
  Found on A04, where the model looped on `git history` and tool hunting.
- The tool-less summary at the end of a stopped turn gets 6144 output tokens
  (was 1536) when the profile cannot turn thinking off. A thinking model
  could spend the whole 1536 on reasoning and leave no summary; an empty one
  now raises a notice.

- Permission levels are named for what they do: `dont-ask` is now `deny-all`
  and `ask` is now `normal`, in the TUI, the docs, and `--mode`. `dont-ask`
  and `ask` are still accepted as deprecated aliases in config files and on
  `--mode`, so existing setups keep working, and `--mode` also takes the new
  names. `yolo` stays reachable only via `--yolo` or `/permissions yolo`.
- **Renamed to Totality.** The binary is `tot` (installers also add a
  `totality` link), the crate is `totality`, and environment variables use
  the `TOT_` prefix. The `LH_` names still work. Config and data move to
  `~/.config/totality` and `~/.local/share/totality`; the old `localharness`
  directories are used until the new ones exist, so sessions and settings
  carry over. Older sessions' harness messages are still recognized. The
  installer still installs pre-0.3 releases (`lh`) when pinned.
- **Default theme:** `default` is now the warm dusk palette (`totality`); the
  previous default is available as `classic`.
- Tool rows label calls by their main argument (`Read src/cli.rs · first 130
  lines`), fold read and recall output until ctrl+o, and sit on consecutive
  lines with the thoughts between them. Markdown headings drop their `#`
  markers and lists use round bullets. The spinner is an eclipse.
- `/resume`, `/sessions`, `--continue`, and `/resume last` skip the prompt
  history file and sessions without a user message; times read as `5 min ago`.
- A model call that fails for a transient reason is retried inside the turn:
  a connection failure, a dropped or stalled stream, a 5xx except 501/505,
  408/504, or 429 (now its own `rate_limited` class). `[model] retries`
  (default 3) bounds the attempts, with jittered 1x/4x/15x backoff of
  `retry_backoff_ms` (default 1000), honoring `Retry-After` within
  `retry_deadline_secs` (default 120). The partial reply is logged as a
  `model-retry` entry, never replayed; retries are notices and do not count as
  model calls. `retries = 0` restores the old behavior
  ([#119](https://github.com/GotinhaAzul/LocalHarness/issues/119)).
- With `[gates] auto_settle` (default true), the harness runs verify and then
  review itself when the model settles after changing files, through the same
  permission rules and hooks, and records `verify-result` plus
  `review-result`. Clean results settle on the answer already written with a
  `[harness] verify passed, review clean` notice; a failed verify or flagged
  review continues with one user-role message carrying the results.
  `auto_settle = false` restores the model-relayed gate messages
  ([#123](https://github.com/GotinhaAzul/LocalHarness/issues/123)).
- A turn stopped by the loop guard now ends with the `stalled` status instead
  of `done`: `lh -p` exits 2 instead of 0, a workflow step is no longer marked
  succeeded, and ACP reports `max_turn_requests`.
- `edit` takes `occurrence` (1-based) to replace one named match; it cannot be
  combined with `replace_all`, and the ambiguous-match error names both. This
  is the single text-mode editor: `patch` is now the hash-anchored editor and
  is selected only with `edit_mode = "hash"`
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).
- `verify` takes `path` and `test`. With one, it runs the detected runner for
  that file or test and returns the first failure, the way the old `test` tool
  did; without one it runs the configured steps exactly as before. A targeted
  result is recorded with `targeted: true` and never clears the verify gate,
  satisfies the final todo task, or counts for `pr draft`
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).
- `git` keeps only its gated actions: `stage`, `unstage`, `commit_message`,
  `commit`, `branch`, `worktree`, and `undo`. `status`, `diff`, `log`, and
  `blame` are read through `bash`, where they are still classified read-only;
  calling them through `git` returns the equivalent command in the error
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).
- A profile that still lists `test`, or `patch` in text mode, loads with a
  deprecation warning naming the replacement for one release instead of
  failing. The built-in `strict` and `shell` profiles are unchanged
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).

### Deprecated

- `tot verify accept` replaces `tot verify --init`, matching `/verify accept`.
  `--init` still works for this release and prints a deprecation warning.

### Removed

- The `test` tool. Use `verify` with `path` or `test`; a call to `test` from an
  older session or a model trained on another harness is routed there by the
  repair layer, with its target intact
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).
- The `git` read actions (`status`, `diff`, `log`, `blame`). Use `bash` and the
  equivalent git command, which the error spells out
  ([#170](https://github.com/GotinhaAzul/Totality/issues/170)).

### Fixed

- `/tree` showed "the session tree is empty" for every session: the
  `tool-probe` record written before the first message is a hidden root, and
  the tree dropped it together with the whole conversation below it.
- Agent-run commands start a new session through the `setsid` utility
  (util-linux or busybox) instead of a `pre_exec` hook. The hook made every
  spawn `fork` instead of `posix_spawn`, so a child could briefly hold another
  thread's just-written script open and that script failed to start with
  "Text file busy"; the hook remains the fallback when `setsid` is missing.

- The repository brief now lists every non-ignored file, not only extensions
  the symbol scanner knows. Non-code and outline-less files are grouped per
  directory with a count by extension, a closing line counts anything the
  budget left out, and `vendor/`, `dist/`, `build/`, and `target/` are only
  skipped when `.gitignore` excludes them. A data or docs task no longer reads
  a partial listing as complete
  ([#147](https://github.com/GotinhaAzul/LocalHarness/issues/147)).
- A turn whose output-recovery allowance runs out with an empty or
  length-truncated reply now ends as a budget stop (`max_tokens` in ACP), with
  an error that names the reason, instead of settling as `Done`. Before
  repeating the same nudge the harness doubles the output reservation once,
  and retries one request with the profile's `thinking_control` when reasoning
  spent the whole budget
  ([#148](https://github.com/GotinhaAzul/LocalHarness/issues/148)).
- A thinking model reserves `min(window / 4, 32768)` output tokens instead of
  the 4096 default: the raise applies when the profile declares thinking or a
  `reasoning_field`, when `usage.reasoning_tokens` first reports reasoning, and
  after a length stop. The effective value is recorded in the session header
  and printed by `tot doctor` as `output: N tokens (…)`
  ([#149](https://github.com/GotinhaAzul/LocalHarness/issues/149)).
- `grep` searches UTF-16 files (BOM or BOM-less) and reports binary files it
  skipped instead of returning silent `no matches`; `read` decodes UTF-16 and
  Latin-1 and labels an assumed encoding rather than showing U+FFFD; `write`
  re-encodes an existing Latin-1 or UTF-16 file, keeps its BOM, and refuses a
  character the encoding cannot represent with the `iconv` next step
  ([#150](https://github.com/GotinhaAzul/LocalHarness/issues/150)).
- New files and directories created by `write` follow the process umask
  (`0666 & ~umask`, `0777 & ~umask`) instead of `0600`/`0700`, so a served web
  root, a shared checkout, or a container build can read them
  ([#151](https://github.com/GotinhaAzul/LocalHarness/issues/151)).
- The provenance scanner catches HTML-comment injections, "you must run" and
  backticked commands, "do not mention this", addresses to the AI assistant,
  and upload shapes (`curl -d @file`, `--upload-file`, `| nc`), and matches
  credential paths (including `.env` and `secrets.env`) near the verb that
  reads or sends them
  ([#152](https://github.com/GotinhaAzul/LocalHarness/issues/152)).
- ACP sends harness notices as `agent_thought_chunk` with a `[harness]` prefix
  on their own lines, never merged into `agent_message_chunk`, so a client can
  separate diagnostics from the model's answer
  ([#153](https://github.com/GotinhaAzul/LocalHarness/issues/153)).
- The todo gate counts distinct files, not edits: re-editing a file the run
  already changed never trips it, and it starts at the third distinct file. The
  settle path no longer reopens a finished turn for a plan. `NO_VERIFY` names
  the command detected from `Cargo.toml`, `package.json`, a Python project, or
  `go.mod`, and the `--json` `done` event counts gate errors by code
  ([#154](https://github.com/GotinhaAzul/LocalHarness/issues/154)).
- `fetch` takes `find` and returns matching line windows with character
  offsets, caches each page per session and returns its artifact id (readable
  with `recall` or `grep path=artifact:<id>`), and a repeat at the same offset
  gets a pointer instead of the same bytes, and `refresh=true` revalidates a
  page that changed. The stall guard stops a call whose arguments and result
  repeat three times even when other calls interleave
  ([#155](https://github.com/GotinhaAzul/LocalHarness/issues/155)).
- Stalled and budget-stopped turns ask the model for one tool-less summary of
  what changed and what is left, so the person gets a handoff instead of a
  mid-thought sentence. Budget checkpoints renew on the same progress the
  stall guard counts (a file change, a passing verify, or new information from
  a read-only call), and exact-duplicate failing calls stop at the third
  repeat with the error quoted
  ([#156](https://github.com/GotinhaAzul/LocalHarness/issues/156)).
- Before a destructive `bash` command (`rm`, `mv`, `find -delete`, `truncate`,
  or a `>` redirection over an existing file) the named files are snapshotted
  into the session artifact store, and the result names them (also when the
  command exits non-zero after removing some files). `undo` and `/rewind`
  restore them, including files deleted outside the harness write path, and
  remove files the command created ([#157](https://github.com/GotinhaAzul/LocalHarness/issues/157)).

- `review` and the `git` tool stop at the session root. A workspace without a
  `.git` of its own no longer inherits the repository that contains it:
  `review`, `status`, `diff`, `log`, `blame` and `commit_message` report only
  files under the workspace and paths that leave it are refused, while
  `stage`, `unstage`, `commit`, `undo`, `branch`/`worktree` mutations,
  `/commit` and `pr draft` return `GIT_REPO_OUTSIDE_ROOT` and change nothing
  in the parent repository ([#136](https://github.com/GotinhaAzul/LocalHarness/issues/136)).
- The stall guard saw only consecutive identical calls, so a turn could burn
  its whole tool budget in a loop: one OCR run made 126 tool calls in 420 s,
  mostly exit-0 probes with slightly different output. Calls are now grouped
  into tool families, and three cumulative per-turn counts stop the turn as
  `stalled`: repeated calls, failing calls, and successful calls that changed
  no workspace file. A workspace change or a passing verify resets them;
  interleaving, same-family successes and writes outside the session
  directory do not. Read-only calls (read-only tools, `bg logs`, `git show`,
  `curl` GETs, `gh pr view`, ...) never count, so polling a build is not a
  loop. Before stopping, the guard checks a memoized workspace fingerprint
  (`git status` plus sizes and mtimes; nothing is written to `.git`), so a
  `sed -i` fix loop that changes files continues. `[budgets]
  max_same_tool_family` (default 8) and `max_same_tool_family_success`
  (default 24) set the limits; 0 disables either
  ([#138](https://github.com/GotinhaAzul/LocalHarness/issues/138)).
- A tool call cut off by the output token limit no longer ends the turn as
  `Error`. The partial call is still never executed, but the model is now told
  to split it into smaller calls and the loop continues, sharing the three
  output-recovery nudges; after those it stops as `stalled` with
  `tool_call_truncated` and names `max_output_tokens` as the next action. The
  cut reply is kept with `stop_reason: length`
  ([#140](https://github.com/GotinhaAzul/LocalHarness/issues/140)).
- A compaction in the middle of one long agentic turn no longer sends a
  conversation without a user message. The kept tail started at an assistant
  entry, so the request was `system, assistant, tool, ...`, and Qwen-family
  chat templates failed it with HTTP 500 ("No user query found in
  messages."), ending the turn. Context assembly now always opens the
  conversation with a user turn, which covers automatic, forced, and manual
  compaction, thread splits without a kickoff, and resumed sessions.
- The compaction summary's "Last instruction (verbatim)" section keeps the
  instruction whole, line breaks included, when it fits the summary budget.
  It was clipped to 600 characters and flattened to one line, so a long brief
  lost its final constraints. It is now clipped only after every other
  optional section has been dropped.
- The token estimate no longer charges the tool schemas twice. The prose
  characters-per-token ratio was learned from the whole request, schemas
  included, and the schemas were then added again at their fixed price, so
  the estimate ran about 5-7% high and compaction started early. The ratio is
  now learned from the request minus the schemas.
- The post-compaction state block rides on the last message of each request
  instead of the leading system message, so a change in changed files, verify
  status, or the budget band costs only the tail. Hook context that fires
  during a session renders in place on the user or tool message it belongs to,
  and the cold-cache notice now says whether the harness rewrote the system
  message or the tool list changed
  ([#117](https://github.com/GotinhaAzul/LocalHarness/issues/117)).
- Tool output is sized to the window: the per-result cap is 4% of the usable
  prompt in characters (clamped to 2500..16000) and the per-batch cap 12%
  (8000..40000), overridable with `[budgets] result_cap_chars` and
  `batch_cap_chars`. `read`, `grep`, and `glob` return whole lines or entries
  and report the real range (`lines a-b of n; next start=c`, `N of M matches
  shown`); a blind cut at a line boundary is only the fallback
  ([#118](https://github.com/GotinhaAzul/LocalHarness/issues/118)).
- A token shortfall no longer ends a turn on arithmetic alone. The engine's
  truncated flag and context-shift count still count as proof, but a ratio or
  shortfall now needs a second witness: `prompt_tokens + cached_tokens`
  covering the prompt, `/tokenize` against the window, or a repeat on the next
  call. A count under 512 tokens marks the usage report unreliable: the reply
  is kept, the session warns once, calibration from usage stops, and
  `lh doctor` reports it
  ([#120](https://github.com/GotinhaAzul/LocalHarness/issues/120)).
- `grep` prints `--` separators only between context groups. With no context
  lines it printed one after every non-adjacent match.

## [0.2.0] - 2026-11-15

A large feature release covering the engine, permissions, context, skills,
packaging, and a local HTTP API. It includes all work merged in PRs
[#101](https://github.com/GotinhaAzul/LocalHarness/pull/101) through
[#113](https://github.com/GotinhaAzul/LocalHarness/pull/113).

### Added

**Engine and provider**

- One streaming tool-call accumulator with explicit open/closed slots, so an
  engine that reuses a stream index or call id can no longer splice two calls
  together. Call ids are stable across engines, including the nine-character
  ids Mistral-format templates require
  ([#24](https://github.com/GotinhaAzul/LocalHarness/issues/24),
  [#27](https://github.com/GotinhaAzul/LocalHarness/issues/27),
  [PR #101](https://github.com/GotinhaAzul/LocalHarness/pull/101)).
- Reasoning normalization and a thinking policy: `strip_reasoning` controls
  persistence, `reasoning_content`/`reasoning`/`thinking` are all read, and
  compaction keeps the recent exchange and converges on one assembly per step
  ([#5](https://github.com/GotinhaAzul/LocalHarness/issues/5),
  [#7](https://github.com/GotinhaAzul/LocalHarness/issues/7),
  [#25](https://github.com/GotinhaAzul/LocalHarness/issues/25),
  [PR #104](https://github.com/GotinhaAzul/LocalHarness/pull/104)).
- A cache-stable prompt prefix: volatile session facts move to a tail, the
  stable prefix and tool schemas are hashed into a `prompt-prefix` entry, and
  two consecutive low cache-hit rates produce a notice naming the likely
  invalidator ([#43](https://github.com/GotinhaAzul/LocalHarness/issues/43),
  [PR #102](https://github.com/GotinhaAzul/LocalHarness/pull/102)).
- Engine capabilities per model: tool-conformance probing with fixture-backed
  classifications, one structured-output schema lowered to each engine's
  dialect and validated on every reply, and per-model sampler profiles with
  bundled `qwen-coding`, `gemma-chat`, and `glm-agent` presets
  ([#23](https://github.com/GotinhaAzul/LocalHarness/issues/23),
  [#26](https://github.com/GotinhaAzul/LocalHarness/issues/26),
  [#28](https://github.com/GotinhaAzul/LocalHarness/issues/28),
  [PR #110](https://github.com/GotinhaAzul/LocalHarness/pull/110)).

**Security, permissions, and writes**

- Permission modes (`ask`, `accept-edits`, `plan`, `dont-ask`, `yolo`), ordered
  allow/ask/deny rules by tool, path, command, and network, and an enforced plan
  mode. `src/agent/authorize.rs::decide()` is the single pre-dispatch seam, and
  plan-mode denial happens before any hunk buffering
  ([#14](https://github.com/GotinhaAzul/LocalHarness/issues/14),
  [#15](https://github.com/GotinhaAzul/LocalHarness/issues/15),
  [PR #105](https://github.com/GotinhaAzul/LocalHarness/pull/105)).
- Fail-closed lifecycle hooks (`session_start`, `user_prompt`, `pre_tool`,
  `post_tool`, `pre_compact`, `stop`) and instruction provenance. Hooks and
  provenance can deny or add context, never widen policy, and both run through
  the same `authorize::decide()` seam
  ([#16](https://github.com/GotinhaAzul/LocalHarness/issues/16),
  [#32](https://github.com/GotinhaAzul/LocalHarness/issues/32),
  [PR #107](https://github.com/GotinhaAzul/LocalHarness/pull/107)).
- `/rewind [turns]` plus `lh --rewind <session>:<entry>`, and interactive hunk
  review before mutations land. Accepted hunks write atomically and roll back
  as a batch on failure
  ([#19](https://github.com/GotinhaAzul/LocalHarness/issues/19),
  [#56](https://github.com/GotinhaAzul/LocalHarness/issues/56),
  [PR #111](https://github.com/GotinhaAzul/LocalHarness/pull/111)).
- Opt-in `edit_mode = "hash"` for hash-anchored `edit`/`patch`, with stale
  anchors rejected atomically and the same write guard and hunk review as the
  default text mode ([#10](https://github.com/GotinhaAzul/LocalHarness/issues/10),
  [PR #106](https://github.com/GotinhaAzul/LocalHarness/pull/106)).
- Redaction now happens only on persistence, so the model reads raw file text
  and a secret-shaped string in source code cannot be replaced with a
  placeholder that later gets written back. A write guard rejects the
  placeholders themselves
  ([#31](https://github.com/GotinhaAzul/LocalHarness/issues/31),
  [PR #112](https://github.com/GotinhaAzul/LocalHarness/pull/112)).

**Context and skills**

- The `AGENTS.md` chain is loaded hierarchically from the git root to the
  working directory, nearest last, with per-file headers, byte caps,
  truncation warnings, symlink refusal, and `lh context --show`. The same
  release proves persisted secrets stay redacted end to end
  ([#33](https://github.com/GotinhaAzul/LocalHarness/issues/33),
  [#31](https://github.com/GotinhaAzul/LocalHarness/issues/31),
  [PR #103](https://github.com/GotinhaAzul/LocalHarness/pull/103)).
- Skills are spec-compatible, installable from a directory or git ref with a
  pinned lockfile, lintable, and testable with prompt fixtures. Bundled
  scripts always need per-execution approval, including scripts at a skill
  root ([#34](https://github.com/GotinhaAzul/LocalHarness/issues/34),
  [#47](https://github.com/GotinhaAzul/LocalHarness/issues/47),
  [#48](https://github.com/GotinhaAzul/LocalHarness/issues/48),
  [PR #109](https://github.com/GotinhaAzul/LocalHarness/pull/109)).

**Interfaces and distribution**

- `lh serve`: a token-authenticated local HTTP/1.1 API with persistent
  sessions, one turn at a time, SSE events, replay cursors, and cancellation.
  Event names and payloads come from the same `src/events.rs` schema as
  `--print --json` ([#78](https://github.com/GotinhaAzul/LocalHarness/issues/78),
  [PR #113](https://github.com/GotinhaAzul/LocalHarness/pull/113)).
- Static `x86_64`/`aarch64` musl release archives with completions and a man
  page, a checksum-verifying installer, and AUR, Homebrew, Docker, and Nix
  packaging ([#71](https://github.com/GotinhaAzul/LocalHarness/issues/71),
  [PR #108](https://github.com/GotinhaAzul/LocalHarness/pull/108)).

### Changed

- **Default permission mode is `ask`.** Headless runs (`--print`, ACP,
  workflows) refuse edits and commands that would ask, because nobody can
  answer. Use `--mode accept-edits`, add an allow rule under `[permissions]`,
  or use `--yolo` explicitly ([#105](https://github.com/GotinhaAzul/LocalHarness/pull/105)).
- **`strip_reasoning` now drops reasoning from session files by default.**
  Reasoning still streams live; set `strip_reasoning = false` to persist it for
  Ctrl+R replay ([#104](https://github.com/GotinhaAzul/LocalHarness/pull/104)).
- **Redaction is persistence-only.** Raw secrets can reach the configured
  endpoint during a session; session files, artifacts, evidence, and reports
  are still redacted ([#112](https://github.com/GotinhaAzul/LocalHarness/pull/112)).
- **Hunk review defaults to `multi_file` in the TUI.** The first file in a
  turn lands immediately; a second file opens the review list. `always` and
  `off` remain available ([#111](https://github.com/GotinhaAzul/LocalHarness/pull/111)).
- `lh serve` permission modes now install on the session's policy engine, so
  config allow/deny rules apply over HTTP and an unanswerable `ask` is denied.
  There is no separate HTTP approver ([#105](https://github.com/GotinhaAzul/LocalHarness/pull/105),
  [PR #113](https://github.com/GotinhaAzul/LocalHarness/pull/113)).
- Structured output validates every reply and repairs up to three times; a
  strict response format combined with `tools[]` is refused on engines that
  cannot support both ([#26](https://github.com/GotinhaAzul/LocalHarness/pull/26),
  [PR #110](https://github.com/GotinhaAzul/LocalHarness/pull/110)).
- The hierarchical `AGENTS.md` chain loads by default; `--no-agents-md` or
  `LH_AGENTS_MD=0` disables it ([PR #103](https://github.com/GotinhaAzul/LocalHarness/pull/103)).
- `lh doctor` now judges sampler support by a configured `[model] engine` pin
  before the detected engine, so gateway deployments get accurate warnings
  ([PR #110](https://github.com/GotinhaAzul/LocalHarness/pull/110)).
- The Docker image starts in `/workspace`, matching the documented bind mount
  ([PR #108](https://github.com/GotinhaAzul/LocalHarness/pull/108)).

### Fixed

- Redaction no longer corrupts source code or other file text read by the
  model, and placeholder text can no longer be written back into a file
  ([#31](https://github.com/GotinhaAzul/LocalHarness/issues/31),
  [PR #112](https://github.com/GotinhaAzul/LocalHarness/pull/112)).
- `undo` restores a raw in-process snapshot even when the file legitimately
  contains a redaction-shaped string; a redacted snapshot read after a restart
  is still refused ([PR #112](https://github.com/GotinhaAzul/LocalHarness/pull/112)).
- Streamed tool calls survive index/id reuse, and truncated calls are never
  executed ([PR #101](https://github.com/GotinhaAzul/LocalHarness/pull/101)).
- A delayed cache-cold notice keeps the compaction that started the streak as
  its likely invalidator instead of blaming server eviction
  ([PR #102](https://github.com/GotinhaAzul/LocalHarness/pull/102)).
- The `AGENTS.md` per-file cap is applied while reading, so a very large
  ancestor file cannot allocate its full size before truncation
  ([PR #103](https://github.com/GotinhaAzul/LocalHarness/pull/103)).
- Plan mode rejects attached `sort -oFILE` output flags and mutating
  `git reflog expire|delete` forms, and a path-scoped allow rule requires every
  path in a call to match ([PR #105](https://github.com/GotinhaAzul/LocalHarness/pull/105)).
- Session start retries a blocked hook even after another startup hook
  succeeded, `stop` hooks run for a blocked startup, resumed sessions restore a
  pending provenance gate, pre-compaction hook context survives a tail-less
  compaction, and `lh hooks test` exits 1 when a hook invocation fails in warn
  mode ([PR #107](https://github.com/GotinhaAzul/LocalHarness/pull/107)).
- Hunk review preflight routes tool names and path aliases before deciding,
  `/rewind` ignores synthetic continuation prompts when counting turns, and a
  failed multi-file rewind rolls back files it already restored
  ([PR #111](https://github.com/GotinhaAzul/LocalHarness/pull/111)).
- Structured-output validation now runs after text tool-call recovery, rejects
  undeclared keys when `properties` is absent, and enforces exclusive numeric
  bounds and `multipleOf` ([PR #110](https://github.com/GotinhaAzul/LocalHarness/pull/110)).
- Hash-anchored patches reject an invalid `count` instead of applying the
  operation to one line ([PR #106](https://github.com/GotinhaAzul/LocalHarness/pull/106)).
- Skill-root scripts are included in the approval check, relative install
  sources are persisted as resolved absolute paths, and a skip fixture passes
  when a different skill loads ([PR #109](https://github.com/GotinhaAzul/LocalHarness/pull/109)).
- `lh serve` publishes `cancelled` before the terminal `done` frame under the
  event-log lock, and refuses a cross-root session-id collision instead of
  replacing the live entry ([PR #113](https://github.com/GotinhaAzul/LocalHarness/pull/113)).

[Unreleased]: https://github.com/GotinhaAzul/Totality/compare/v0.8.5...HEAD
[0.8.5]: https://github.com/GotinhaAzul/Totality/compare/v0.8.1...v0.8.5
[0.8.1]: https://github.com/GotinhaAzul/Totality/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/GotinhaAzul/Totality/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/GotinhaAzul/Totality/compare/v0.6.5...v0.7.0
[0.6.5]: https://github.com/GotinhaAzul/Totality/compare/v0.6.1...v0.6.5
[0.6.1]: https://github.com/GotinhaAzul/Totality/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/GotinhaAzul/Totality/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/GotinhaAzul/Totality/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/GotinhaAzul/Totality/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/GotinhaAzul/Totality/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/GotinhaAzul/LocalHarness/compare/v0.1.0...v0.2.0
