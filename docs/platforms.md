# Platforms

Totality runs on Linux, macOS, and Windows x86_64. Linux and macOS ship
`.tar.gz` artifacts; Windows gets a `x86_64-pc-windows-msvc` zip and the
`install.ps1` installer. This page is the platform contract: what is shared,
where the Windows implementation differs, and what has not been verified yet.

The Windows port is new on this branch. The crate compiles for
`x86_64-pc-windows-msvc`, the platform layer has unit coverage, and the
workflows define a Windows CI job and installer check. **Neither workflow has
run in CI from this branch, and the Windows sandbox has not been exercised on
Windows hardware.** Treat Windows as buildable and documented, not as a
certified release channel, until those jobs are green.

## Prerequisites

| Need | Why |
|---|---|
| Windows 10 or 11, x86_64 | The release target is `x86_64-pc-windows-msvc` |
| [Git for Windows](https://git-scm.com/download/win) | Provides `bash.exe`, which `bash`, `bg`, `verify`, tests, skill scripts, and PoC replay need |
| PowerShell 5.1 or 7 | Runs `install.ps1` and `uninstall.ps1` |
| Rust 1.88 or newer | Only when building from source |

MSYS2 is also accepted as the POSIX shell. A shell is not required for `read`,
`write`, `edit`, `patch`, `undo`, `grep`, `glob`, `git`, sessions, the TUI, ACP,
or `serve`; without one, shell-backed tools return `SHELL_REQUIRED` and every
other tool keeps working.

## Parity matrix

| Area | Linux | macOS | Windows x86_64 |
|---|---|---|---|
| TUI | Native | Native | Native; Windows Terminal or conhost |
| `--print`, `--json` | Yes | Yes | Yes |
| `tot acp` | Yes | Yes | Yes |
| `tot serve` | Yes | Yes | Yes (loopback TCP) |
| File tools (`read`, `write`, `edit`, `patch`, `undo`, `grep`, `glob`) | Yes | Yes | Yes |
| `git`, repo map, LSP, `verify`, `test` | Yes | Yes | Yes; `bash` steps need Git Bash |
| `bash`, `bg`, external tools | Yes | Yes | Needs Git for Windows or MSYS2 bash |
| Sessions, rewind, artifacts | Yes | Yes | Yes; private DACLs instead of modes |
| `--path-jail` | Yes | Yes | Yes; case-insensitive path identity |
| `--sandbox` | bubblewrap, then Landlock | Fails closed | Fails closed; AppContainer backend not included yet |
| Completions | bash, zsh, fish, PowerShell | Same | PowerShell (`tot.ps1`); the other scripts also work under Git Bash |
| Man page | `tot man` | `tot man` | `tot man`; rendered roff, no `man` command |
| Installer | `install.sh` | `install.sh` | `install.ps1` |
| Release artifact | `.tar.gz` (static musl) | `.tar.gz` | `.zip` |

Linux behavior is unchanged by the Windows work. The Linux and macOS jobs in
`ci.yml` and their release artifacts are the same as before this branch.

## Shell discovery

There is one command language on every platform: POSIX `bash`. On Windows that
means Git for Windows Bash or MSYS2, not `cmd.exe`, not PowerShell, and not the
WSL launcher. Keeping one shell is what lets the destructive-git guard, the
read-only/command classifier, undo snapshots, scope gates, and PoC replay work
without a second parser.

`bash` is resolved in this order:

1. `TOT_BASH` (or the pre-0.3 `LH_BASH`), used only if `bash --version` works.
2. The Git installation that owns `git --exec-path`, looking for
   `<root>\bin\bash.exe` and `<root>\usr\bin\bash.exe`.
3. `where bash`, skipping anything under `\System32\`; that path is the WSL
   launcher, which would interpret `/home/...` against a Windows working
   directory.
4. `%ProgramFiles%\Git`, `%ProgramFiles(x86)%\Git`,
   `%LOCALAPPDATA%\Programs\Git`, Scoop's Git directories, `C:\msys64`, and
   `C:\cygwin64`.

Each candidate is checked by running `bash --version` once and cached for the
process. On Unix the order is `TOT_BASH`, `/bin/bash`, `/usr/bin/bash`,
`/usr/local/bin/bash`, then `bash` on `PATH`.

Agent-run commands get a non-interactive environment: a null stdin so a program
cannot read the TUI's console, `CREATE_NO_WINDOW`, and a new process group. A
command tree is stopped with `taskkill /T /F`, because Windows has no Unix
process groups or signals. A future AppContainer backend will add a Job Object
for the processes it launches, so a sandboxed tree is terminated as one unit.

## Config and data paths

| Purpose | Default |
|---|---|
| Config | `%APPDATA%\totality\` (`config.toml`, `profiles/`, `skills/`, `workflows/`, `tools/`, `themes/`) |
| Data | `%LOCALAPPDATA%\totality\` (`sessions/`, `artifacts/`, `engagements/`, `serve/`) |
| Pre-0.3 config | `%APPDATA%\localharness\` |
| Pre-0.3 data | `%LOCALAPPDATA%\localharness\` |

Windows has no XDG split and `dirs::config_dir()`/`dirs::data_dir()` both point
at the roaming `%APPDATA%`, so config stays in roaming `%APPDATA%\totality`
and sessions stay in machine-local `%LOCALAPPDATA%\totality`. `TOT_CONFIG_DIR`
and `TOT_DATA_DIR` replace the roots outright; `TOT_HOME` selects the home used
for `.claude/skills` and `.agents/skills` (normally `%USERPROFILE%`).

The legacy rule is the same as on Linux and macOS: a pre-0.3 `localharness`
directory is used while only it exists. Move it under the new name, or pin the
two variables, to keep old sessions.

Windows paths are shown to the model with `/` separators and without the
`\\?\` verbatim prefix. Path identity for the path jail and permission globs is
case-insensitive and junction-aware. A path is still stored internally as a
Windows path for file operations.

`write` keeps an existing file's newline convention: a CRLF file stays CRLF
even though the model writes LF text, and a new file is written with LF. `edit`
and `patch` follow the same rule. A repository with `core.autocrlf=true` is
therefore not silently rewritten to LF.

## Privacy and DACLs

Unix uses `0700` directories and `0600` files. Windows has no mode bits, so the
platform layer applies a protected DACL that grants access only to the current
user. It is applied to the global config file, sessions, artifacts, the
`tot serve` token, engagement ledgers, and other sensitive writes. A DACL
failure on a sensitive file is an error; a disposable cache may treat it as
best effort.

The base directories are not marked hidden or read-only. Do not put secrets in
a world-readable parent directory: the DACL protects the files `tot` creates,
not files another program creates beside them.

## Sandbox

**The Windows AppContainer backend is not included in this branch.** Running
`bash` or `bg` with `--sandbox` on Windows fails closed before anything runs,
with `SANDBOX_UNAVAILABLE` and a message naming `--no-sandbox`. There is no
silent unsandboxed fallback.

The intended contract, once the backend lands, is the same as on Linux:

- `read-only` grants read/execute and no writes except a private temporary
  directory.
- `workspace-write` adds writes under the workspace and keeps everything else
  read-only.
- If the AppContainer cannot be created or applied, the command is refused and
  nothing runs unsandboxed. The explicit opt-out is `--no-sandbox`.
- `--path-jail` is a separate file-tool boundary and applies with or without
  the sandbox.

The profile, DACL, and temporary-directory groundwork is tracked on the
`feat/windows-sandbox` worktree; a working launch needs a `CreateProcessW`
trampoline with `STARTUPINFOEX`/`SECURITY_CAPABILITIES`, which has not been
proven on Windows hardware. Bubblewrap and Landlock remain the Linux backends;
macOS has none and requires `--no-sandbox`.

## Terminals and input

`tot` enables the UTF-8 code page and `ENABLE_VIRTUAL_TERMINAL_PROCESSING`
before drawing, so Windows Terminal and conhost can render the TUI. Colors
follow the same `color_mode`/`NO_COLOR` rules as elsewhere. `/copy` tries the
Win32 clipboard before OSC 52, because conhost ignores OSC 52. Bracketed paste
and the TUI key handling are shared with Linux and macOS.

Ctrl+C in the TUI is a key event (cancel, then quit). Outside the TUI,
`tot serve` listens for Ctrl+Break and console-close events instead of SIGINT
and SIGTERM.

## Scripts, hooks, MCP, and external tools

- `shell = true` external tools and all `bash`/`bg` calls use the discovered
  POSIX bash, so write POSIX shell, not `cmd` syntax.
- `command` entries in hooks and external-tool manifests use the platform
  launcher: `.cmd`/`.bat` go through `cmd /d /s /c`, `.ps1` through
  `powershell.exe -NoProfile -ExecutionPolicy Bypass -File`, and executables
  run directly. A bare name is resolved on `PATH` with `PATHEXT`.
- MCP stdio servers use the same launcher, so `npx` and other `.cmd` shims work
  without naming `cmd.exe` yourself.
- Skill scripts that use `#!/bin/sh` need Git Bash on `PATH`; skills that only
  provide instructions do not.

## Build and test

Build natively in a "x64 Native Tools Command Prompt for VS" or a normal shell
with the MSVC toolchain installed:

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --release --locked
.\target\release\tot.exe --version
```

Check the Windows target from Linux without a Windows machine:

```sh
cargo xwin check --target x86_64-pc-windows-msvc --all-targets
```

The Windows CI job runs `cargo fmt --check`, `cargo clippy --all-targets --
-D warnings`, `cargo check --all-targets --locked`, and `cargo build --release
--locked`, and prints `git --version` and `bash --version`. The integration
suite is still being ported: the Linux-only tests (`installer`, `rewind`, ACP,
`serve`, TUI screen checks) are gated or absent on Windows. That is why the job
uses a clearly named compile step instead of `cargo test --locked`. A green
`cargo check` is not a green test suite; do not present it as one.

Local Windows test runs can use `cargo test --lib` for the platform-neutral
unit tests. Run the full suite on Linux and macOS, where it is currently
supported.

## Install and uninstall

Download the release zip and `install.ps1`, read the script, then run it:

```powershell
.\install.ps1
```

It verifies the release `SHA256SUMS` with `Get-FileHash`, extracts the zip,
and installs `tot.exe`, `totality.exe`, and (unless `-NoExtras`) `tot.ps1`
under `%LOCALAPPDATA%\Programs\Totality`. PATH is unchanged unless you pass
`-AddToPath`. `-RequireSignature` makes the optional Authenticode check
mandatory; without it an unsigned binary is installed with a warning after the
checksum matches. `-Version`, `-InstallDir`, `-Repo`, `-BaseUrl`, and
`-SourceDir` mirror the Unix installer's environment variables.

Uninstall with `.\uninstall.ps1`; it removes the binaries and the install
directory's user PATH entry. `-RemoveData` also deletes `%APPDATA%\totality`
and `%LOCALAPPDATA%\totality`; `-KeepPath` leaves PATH alone.

See [packaging](packaging.md) for the release zip layout and signing status.

## Known gaps

- The Windows CI job, the Windows installer check, and this packaging have not
  run in CI from this branch.
- The AppContainer sandbox backend is not included in this branch; `--sandbox`
  fails closed. Profile/DACL groundwork exists on `feat/windows-sandbox`, but a
  working launch needs a `CreateProcessW` trampoline and a hardware spike.
- Only `x86_64-pc-windows-msvc` is built. ARM64 Windows runs the x64 binary
  under emulation; there is no native ARM64 artifact.
- The release zip is not Authenticode-signed. The installer can verify a
  signature when one exists, but the release workflow does not yet sign.
- MSI, winget, Chocolatey, and Scoop manifests are not provided.
- The integration test suite is still being ported to Windows.
