# Test suite notes

The suite runs on Linux, macOS, and Windows. Tests isolate their state in
temporary directories and never touch the runner's real profile.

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
- `tests/installer_windows.rs` — parses `install.ps1` without executing it;
  skips while the script is absent.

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
