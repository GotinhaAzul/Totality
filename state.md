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
- In parallel worktrees:
  - `feat/windows-sandbox` — AppContainer backend
  - `feat/windows-packaging` — CI, release zip, install.ps1, docs
  - `feat/windows-tests` — test-suite port and Windows-only tests
  - `feat/windows-runtime` — TUI/serve/session/LSP/MCP/skills polish

## Next

1. Review and merge each workstream branch into `feat/windows`.
2. Re-run Linux tests and Windows cross-checks after every merge.
3. Resolve the AppContainer verification gap (no Windows host here; Wine cannot
   validate AppContainer/DACL behavior).
4. Final report: what is verified on Linux and by cross-compilation, and what
   needs a real Windows 10/11 run.
