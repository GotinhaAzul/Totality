# Packaging and releases

Totality ships prebuilt binaries named `tot` for Linux x86_64/aarch64 (static
musl), macOS Apple silicon/Intel, and Windows x86_64. The 0.8 release path
also builds an opt-in GNU/Linux x86_64 native-audio binary, and enables
device audio in the native macOS and Windows builds. This guide covers the
release artifacts, the installers, the package recipes in `packaging/`, and
what CI verifies before and after a tag.

## Release artifacts

Pushing a tag `vX.Y.Z` whose version matches `Cargo.toml` runs
`.github/workflows/release.yml`. The release contains:

| Asset | Contents |
|---|---|
| `tot-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz` | static x86_64 Linux binary |
| `tot-vX.Y.Z-aarch64-unknown-linux-musl.tar.gz` | static aarch64 Linux binary |
| `tot-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz` | glibc Linux binary with native microphone/speaker support (ALSA runtime required) |
| `tot-vX.Y.Z-x86_64-apple-darwin.tar.gz` | Intel macOS binary |
| `tot-vX.Y.Z-aarch64-apple-darwin.tar.gz` | Apple silicon macOS binary |
| `tot-vX.Y.Z-x86_64-pc-windows-msvc.zip` | Windows x86_64 binary, PowerShell completion, man page |
| `SHA256SUMS` | SHA-256 of every tarball and zip |
| `install.sh` | Unix installer from this repository |
| `install.ps1` | Windows installer from this repository |
| `PKGBUILD-totality-bin`, `PKGBUILD-totality` | AUR recipes with checksums filled in |
| `totality.rb` | rendered Homebrew formula |

Each tarball contains the binary, completions, and the man page at its root:

```
tot
completions/tot.bash
completions/tot.zsh
completions/tot.fish
man/tot.1
LICENSE-MIT
LICENSE-APACHE
README.md
THIRD_PARTY_NOTICES.md
```

The Windows zip has the same layout with `tot.exe` and the PowerShell
completion:

```
tot.exe
completions/tot.ps1
man/tot.1
LICENSE-MIT
LICENSE-APACHE
README.md
THIRD_PARTY_NOTICES.md
```

Verify a download before running it:

```sh
sha256sum -c SHA256SUMS     # Linux
shasum -a 256 -c SHA256SUMS # macOS
```

`SHA256SUMS` is integrity data, not a signature. It protects against a corrupt
download and against a tampered mirror only as far as the checksum file itself
is authentic. macOS binaries are Developer ID signed and notarized when the
Apple release secrets are configured; Linux and Windows artifacts are not
signed yet. `install.ps1` can require an Authenticode signature with
`-RequireSignature`, but the release zip is currently unsigned.

## installer

`install.sh` detects the OS and architecture, downloads the matching tarball
and `SHA256SUMS`, verifies the checksum, and installs to `~/.local/bin`. It
never uses `sudo` and never runs a package manager. Download it and read it
before running; do not pipe it into a shell:

```sh
curl -fsSLO https://github.com/GotinhaAzul/Totality/releases/latest/download/install.sh
less install.sh
sh install.sh
```

| Environment | Meaning |
|---|---|
| `TOT_VERSION` | Release to install; defaults to `latest` via the GitHub API |
| `TOT_INSTALL_DIR` | Binary directory; defaults to `$HOME/.local/bin` |
| `TOT_INSTALL_BASE_URL` | Release download root; defaults to the GitHub release URL |
| `TOT_INSTALL_SOURCE_DIR` | Read artifacts from a local directory instead of downloading; set `TOT_VERSION` too, or put the version in a `VERSION` file there |
| `TOT_REPO` | `owner/name` to install from; defaults to `GotinhaAzul/Totality` |
| `TOT_TARGET` | Force a target triple instead of detecting one |
| `TOT_INSTALL_OMNI` | Set to `1` to opt into the GNU Linux x86_64 native-audio artifact; conflicts with explicit MUSL target |
| `TOT_NO_EXTRAS` | Set to `1` to skip completions and the man page |
| `XDG_DATA_HOME` | Completion and man-page root; defaults to `~/.local/share` |

Installed extras:

| Path | Purpose |
|---|---|
| `$XDG_DATA_HOME/bash-completion/completions/tot` | bash completion |
| `$XDG_DATA_HOME/zsh/site-functions/_tot` | zsh completion |
| `$XDG_DATA_HOME/fish/vendor_completions.d/tot.fish` | fish completion |
| `$XDG_DATA_HOME/man/man1/tot.1` | man page |

The installer picks `x86_64-unknown-linux-musl` or
`aarch64-unknown-linux-musl` on Linux and `x86_64-apple-darwin` or
`aarch64-apple-darwin` on macOS. It refuses any other OS or architecture with
the list of supported targets. `TOT_TARGET` overrides detection.

On macOS the extras still default to `~/.local/share`, which is user-writable
but not on zsh's or man's default search path. Add these lines to `~/.zshrc`
(or the equivalent for your shell) after installing:

```sh
fpath=("$HOME/.local/share/zsh/site-functions" $fpath)
export MANPATH="$HOME/.local/share/man:$MANPATH"
```

Homebrew users get the right locations automatically from the formula.

A checksum mismatch stops before anything is written and names both hashes. The
installer is tested offline against a fake release directory by
`tests/installer.rs` on Linux and macOS, and against real Linux artifacts in a
clean `debian:bookworm-slim` container by the release workflow.

## Windows installer

`install.ps1` is PowerShell 5.1 compatible. It downloads the
`x86_64-pc-windows-msvc` zip and `SHA256SUMS`, requires TLS 1.2, verifies the
zip with `Get-FileHash`, extracts it with `Expand-Archive`, and installs
`tot.exe`, `totality.exe`, and (unless `-NoExtras`) `tot.ps1` under
`%LOCALAPPDATA%\Programs\Totality`. It never changes PATH unless `-AddToPath`
is passed, and never uses `sudo`, a package manager, or a remote script pipe.

```powershell
Invoke-WebRequest https://github.com/GotinhaAzul/Totality/releases/latest/download/install.ps1 -OutFile install.ps1
Get-Content install.ps1
.\install.ps1
```

| Parameter / environment | Meaning |
|---|---|
| `-Version`, `TOT_VERSION` | Release to install; defaults to `latest` via the GitHub API |
| `-InstallDir`, `TOT_INSTALL_DIR` | Install directory; defaults to `%LOCALAPPDATA%\Programs\Totality` |
| `-Repo`, `TOT_REPO` | `owner/name` to install from; defaults to `GotinhaAzul/Totality` |
| `-BaseUrl`, `TOT_INSTALL_BASE_URL` | Release download root |
| `-SourceDir`, `TOT_INSTALL_SOURCE_DIR` | Read the zip and checksums from a local directory |
| `-AddToPath` | Append the install directory to the user PATH |
| `-RequireSignature` | Fail unless `tot.exe` has a valid Authenticode signature |
| `-NoExtras` | Do not install `tot.ps1` |

An unsigned `tot.exe` installs with a warning after the checksum matches; a
signature whose hash does not match the file is refused. The release workflow
runs `install.ps1` against the real Windows zip on `windows-latest`, but that
job has not run from this branch.

`uninstall.ps1` removes `tot.exe`, `totality.exe`, and `tot.ps1`, drops the
install directory from the user PATH, and leaves config and data alone. Pass
`-RemoveData` to also delete `%APPDATA%\totality` and
`%LOCALAPPDATA%\totality`, or `-KeepPath` to leave PATH unchanged.

## Completions and man page

Both are generated by clap so they cannot drift from the CLI:

```sh
tot completions bash > ~/.local/share/bash-completion/completions/tot
tot completions zsh > ~/.local/share/zsh/site-functions/_tot
tot completions fish > ~/.local/share/fish/vendor_completions.d/tot.fish
tot completions powershell > tot.ps1
tot man > tot.1
```

On Windows, dot-source `tot.ps1` from your PowerShell profile (the installer
puts it in `%LOCALAPPDATA%\Programs\Totality`):

```powershell
. "$env:LOCALAPPDATA\Programs\Totality\tot.ps1"
```

`clap_complete` and `clap_mangen` are build dependencies of that output only;
they add no runtime behavior. Both are MIT OR Apache-2.0, matching `deny.toml`.

## Arch Linux (AUR)

Two recipes live under `packaging/aur/`:

- `totality-bin/` installs the prebuilt static binary. It is the fast path
  and works on x86_64 and Arch Linux ARM aarch64.
- `totality/` builds from the tagged source with the distribution Rust
  toolchain and runs `cargo test` in `check()`.

The release workflow renders each `PKGBUILD` with the tag's `pkgver` and
checksums and attaches it to the release. A maintainer still has to copy the
rendered file to the AUR and regenerate `.SRCINFO`:

```sh
makepkg --printsrcinfo > .SRCINFO
makepkg -si
tot --version
```

The local recipe has not been built by this repository's CI; the AUR publish
step is manual.

## Nix

`flake.nix` at the repository root builds the crate with `buildRustPackage`,
installs completions and `tot.1` in `postInstall`, and exposes a dev shell:

```sh
nix build
./result/bin/tot --version

nix develop          # rustc, cargo, clippy, rustfmt, cargo-audit, cargo-deny, shellcheck
nix profile install .
```

The flake tracks `nixos-unstable`. A `flake.lock` is not committed yet; the
first `nix build` writes one and it should be committed.

## Homebrew

`packaging/homebrew/totality.rb.in` is a formula template. The release
workflow renders it with real checksums and attaches `totality.rb`; a tap
maintainer can also do it by hand:

```sh
sh packaging/homebrew/render.sh 0.5.0 SHA256SUMS > totality.rb
```

The formula installs the prebuilt binary for Linux or macOS, selecting the
architecture it runs on, plus completions and the man page. The formula is not
in a tap and `brew install` has not been exercised by this repository's CI, so
treat it as a reviewed recipe rather than a supported channel until that run
exists.

## macOS

macOS support has these known boundaries:

| Area | Status |
|---|---|
| Build and tests | `macos-15` (arm64) and `macos-15-intel` jobs in `ci.yml` |
| Core loop (`read`, `edit`, `write`, `bash`, `bg`, `verify`, `test`, `git`, LSP, sessions, rewind, redaction, `serve`, `acp`) | Runs natively; no Linux-only APIs in these paths |
| Shell | The system `/bin/bash` 3.2; shipped scripts are POSIX sh |
| Config root | `~/Library/Application Support/totality/config` |
| Data root | `~/Library/Application Support/totality/data` |
| `--sandbox` | No macOS backend; fails closed and requires `--no-sandbox` (the Windows AppContainer backend is not included yet) |
| Release artifacts | `aarch64-apple-darwin` and `x86_64-apple-darwin` tarballs, per architecture |
| Signing | Optional Developer ID signing and notarization when the release secrets are set; unsigned artifacts otherwise |

The two macOS roots are distinct, unlike `dirs::config_dir()` and
`dirs::data_dir()` which both return `~/Library/Application Support`. An
existing pre-0.3 `~/Library/Application Support/localharness` directory is used
whole until `totality` exists, so config and sessions survive the upgrade.

### Signing and Gatekeeper

`release.yml` imports a Developer ID certificate, signs the binary with the
hardened runtime, and notarizes it when the `APPLE_CERTIFICATE`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`,
`APPLE_APP_PASSWORD`, and `APPLE_TEAM_ID` secrets are configured. Without
them the artifact is unsigned.

Unsigned release binaries are still the documented path. `curl` and Homebrew do
not set the `com.apple.quarantine` attribute, so a binary installed by
`install.sh` or the formula starts without a Gatekeeper override. A tarball
downloaded through a browser is quarantined; remove the attribute explicitly
only if you trust the checksum and the source:

```sh
xattr -d com.apple.quarantine "$(command -v tot)"
```

Contributors building from source with `cargo build --release` are not
quarantined either. A bare CLI binary cannot carry a stapled ticket; the
notarization ticket is held by Apple and checked online, so the signed binary
does not need `stapler`.

## Docker

The image is built from `packaging/docker/Dockerfile`. Build from the
repository root:

```sh
docker build -f packaging/docker/Dockerfile -t totality .
docker run --rm -it -v "$PWD:/workspace" totality
```

The final stage is `gcr.io/distroless/static-debian12:nonroot`: no shell, no
package manager, and a non-root user. The binary is static musl, so it does not
need the distroless userland. Mount the workspace and, if needed, config and
data:

```sh
docker run --rm -it \
  -v "$PWD:/workspace" \
  -v "$HOME/.config/totality:/config" \
  -v "$HOME/.local/share/totality:/data" \
  -e TOT_CONFIG_DIR=/config \
  -e TOT_DATA_DIR=/data \
  --network host \
  totality
```

`HOME` is `/home/nonroot`, so the two variables pin the container's config and
data roots to the mounted directories instead of resolving them from `HOME`.
Mount whichever host directories `tot` uses there: on an install upgraded from
a pre-0.3 release that is `~/.config/localharness` and
`~/.local/share/localharness`, and the variables keep the container path the
same either way ([configuration](configuration.md#paths)). The TUI needs a
terminal (`-it`); use `--print` for one-shot headless runs.

## What is and is not exercised

| Check | Where |
|---|---|
| Completion and man-page generation | `tests/completions.rs` |
| Installer happy path and checksum refusal | `tests/installer.rs` (offline, Linux and macOS) |
| Installer on real Linux artifacts in a clean container | `verify-installer` in `release.yml` |
| Static x86_64 and aarch64 Linux builds | `release-build` on main/dispatch in `ci.yml`, `build` matrix in `release.yml` |
| Native arm64 and Intel macOS builds | `macos` jobs and `release-build` (pushes to `main`) in `ci.yml`, `build` matrix in `release.yml` |
| Windows x86_64 compile, fmt, clippy, library unit tests | `windows` job in `ci.yml` also runs focused CLI smoke tests. `release-build` builds the binary on pushes to `main` and manual dispatch |
| Windows release zip and `install.ps1` | `build` matrix and `verify-installer-windows` in `release.yml`; not yet run from this branch |
| Docker image builds, runs, and has no shell | `docker` in `release.yml` |
| Shell syntax and shellcheck | `packaging` job in `ci.yml` |
| A real tag release and GitHub upload | Not run from this branch |
| Pushing the Docker image to a registry | Not implemented; build locally |
| AUR publish and `makepkg` build | Manual, not exercised |
| Homebrew tap install | Manual, not exercised |
| Notarized macOS artifact | Requires Apple Developer secrets; steps are skipped otherwise |
| `nix build` | Not exercised; no Nix in CI |

## Native-audio packages

The default Linux binary and `totality-bin` AUR package remain static MUSL.
They do not link a microphone/playback driver. The native GNU Linux x86_64
artifact is built on Ubuntu 24.04 and needs a compatible glibc and ALSA
runtime. Opt in using `TOT_INSTALL_OMNI=1 sh install.sh` after reading it.
On Arch/Omarchy install the distribution's ALSA runtime (`alsa-lib`) if
missing; the installer never installs packages. The AUR source recipe
builds `--features omni-audio` with ALSA, and aarch64 GNU users may build from
source with that feature. The portable Docker image remains headless.

The native macOS and Windows release build paths also enable
`omni-audio`. Device access still depends on the OS and explicit user
interaction. Native-audio CI compiles and lints the feature on Linux,
macOS and Windows and tests media/protocol/UI paths without physical
devices. Before publication the GNU installer path verifies the artifact's
checksum and `doctor --json` compile-time `native_audio` flag separately
from the original portable installer checks. These workflow checks do not
prove microphone hardware access or real model speech quality.
