# Issue 226 — native Windows support

## Goal

Ship a full-functionality native Windows build of Totality without changing
Linux or macOS behavior: platform layer, Git-Bash shell semantics, paths and
ACLs, process trees, TUI console, AppContainer sandbox, packaging, CI, docs,
and tests.

## Status

- Foundation is merged on `feat/windows` (worktree
  `~/Base/work/2026-12-06-totality-windows`):
  - `src/platform/{fs,process,program,shell,signal,console,testkit}.rs`
  - target-gated `nix`; `windows-sys`, `getrandom`, `url`
  - `%APPDATA%` config / `%LOCALAPPDATA%` data, private DACLs, atomic replace
  - case-insensitive path jail and permission globs, `/`-normalized display
  - Git Bash discovery, PATHEXT/`.cmd`/`.ps1` launchers, CRLF preservation
  - `cargo xwin check` and `cargo xwin clippy -D warnings` pass
  - Linux `cargo test`, `cargo clippy -D warnings` pass
  - Windows shell wrappers classified in the network and destructive-git gates
  - `bash` schema now says `bash -c` (snapshots regenerated)
- Merged into `feat/windows`:
  - `feat/windows-packaging` — CI, release zip, install.ps1/uninstall.ps1, docs
  - `feat/windows-tests` — test-suite port, Windows fixtures, Wine runner notes
  - `feat/windows-runtime` — TUI/serve/session/LSP/MCP/skills polish
- Still separate: `feat/windows-sandbox` — AppContainer profile/ACL/temp/job
  groundwork, but launch is not wired and `wrap` fails closed. It is not
  merged because it adds no working sandbox yet.

## Verified

- Linux: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --locked` (1435 passed, 0 failed, 2 ignored), the restrictive
  umask write tests, `skill lint --all` (0 errors), and a release build.
- Windows cross-compile: `cargo xwin check/clippy --all-targets` with
  `-D warnings`; release `tot.exe` built with cargo-xwin and run under Wine
  (`--version`, `doctor --json`, `completions powershell`, serve token).
- Wine test run:
  `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine cargo xwin test --target x86_64-pc-windows-msvc --lib --tests`
  gives 1128 lib tests plus 310 integration tests, 0 failed, 2 ignored.
  Wine has no Git Bash or git, so shell/repository tests self-skip there; the
  DACL, path, CRLF, session, policy, workflow, repo-map, serve, LSP URL, and
  skill tests run.

## Next

1. Merge the remaining tests workstream.
2. Re-run Linux tests and Windows cross-checks after the merge.
3. Resolve the AppContainer verification gap: the backend is not included;
   `--sandbox` fails closed. A `CreateProcessW`/`STARTUPINFOEX` trampoline and
   a real Windows 10/11 spike remain.
4. Final report: what is verified on Linux and under Wine, and what needs a
   real Windows host.
