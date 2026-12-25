# Security posture and engagements

Totality includes a first-class security pack for authorized testing,
labs, CTFs, and defensive work. It does not provide exploit payloads,
persistence, credential dumping, evasion, or denial-of-service tooling.

Security is opt-in: the default `coding` profile has no security tools or
posture. Use `--profile security` for core plus security, or `--profile full`
for coding plus security; `/profile` switches during a session.

## Authorization

Scope is set only by the user:

```text
/sec scope add 10.0.0.0/24
/sec scope add *.example.test
/sec scope add app.example.test
/sec scope remove <target>
/sec scope clear
```

Project files cannot grant scope. There is no model tool for scope.
An exact IPv6 literal includes any specified interface zone; CIDR entries
authorize the address range.

The scope gate checks `bash`, `bg`, and external tools marked
`scope_gate = true` against a list of active-testing tools (nmap, masscan,
sqlmap, nikto, nuclei, ffuf, gobuster, feroxbuster, dirb, dirsearch, hydra,
medusa, msfconsole, msfvenom, meterpreter, responder, impacket-*, crackmapexec,
netexec, bloodhound, certipy, rubeus, chisel, ligolo, pangolin). Targets are
extracted best-effort from the command; a command that names no target
(`nmap --help`) is allowed, including literal help queries through simple
text filters. Help flags do not waive scope for commands with an actual target.

**The gate is a speed bump, not a sandbox.** Unlisted tools, scripts, and
obfuscation can bypass it. The rules of engagement are the real control. For
process-level isolation use `--sandbox`; for VM-grade isolation, run the
harness itself in a container.

## Permissions

A policy engine runs before every tool call (see
[configuration.md](configuration.md#permissions)). Modes (`normal`,
`accept-edits`, `plan`, `deny-all`, `skip-ask`, `yolo`) and ordered
allow/ask/deny rules on tool, path, command, and network decide whether a call
runs, asks the user with the exact command or path, or returns `DENIED` with
the rule id. A `deny` cannot be undone by a later, less specific `allow`, and
it applies in every mode except `--yolo`, which is unrestricted: no approvals,
no deny rules, no provenance approval, no destructive git guard. `--skip-ask`
only removes approvals and keeps the rest. The sandbox, path jail, and
engagement scope apply in both.

The policy is read only from the global config and a trusted project config.
Skills and workflows cannot change it: a workflow that lists `bash` still hits a
`git push` deny, and a workflow that lists `write` cannot bring it back in plan
mode. `--skip-ask` and `--yolo` are never the default, are not accepted from a
config file, and are recorded in the session header.

Rules are not a sandbox. Command matching sees the command text, so
`sh -c "$(echo Z2l0IHB1c2g= | base64 -d)"` is not a `git push` to a regex;
default to `ask` for commands and keep `--sandbox` as the process boundary.
Read-only classification for plan mode is an allowlist that refuses
redirection, substitution, and subshells; anything it does not understand is
treated as mutating.

## Sandbox

`--sandbox` puts `bash` and `bg` behind an OS-level boundary. The primary
backend is [bubblewrap](https://github.com/containers/bubblewrap): each command
runs in fresh user, mount, PID, IPC, UTS, cgroup, and network namespaces with a
read-only root and a dropped capability set. A classic-BPF seccomp filter
returns `EPERM` for mount, namespace, module, keyring, BPF, perf, tracing,
`process_vm_*`, and related syscalls.

Modes:

- `read-only`: the filesystem is read-only except the command's private
  `/tmp`.
- `workspace-write`: the workspace is writable; everything else is read-only.
  An existing `.git` inside the workspace is mounted read-only.

`--sandbox` without a mode selects `workspace-write`.

What bubblewrap enforces:

- `$HOME` is set to `/nonexistent` and hidden behind an empty tmpfs on
  `/home`. Reads such as `cat ~/.ssh/id_ed25519` fail, and writes to `$HOME`
  fail.
- `/tmp` is a private tmpfs, not the host's `/tmp`.
- No network: the network namespace is empty, so TCP, UDP, DNS, and raw
  sockets fail.
- The environment is cleared. Only `PATH`, `LANG`, `LC_ALL`, `LC_CTYPE`,
  `TERM`, `TZ`, `USER`, `LOGNAME`, and `SHELL` are passed through, plus
  `HOME=/nonexistent` and `TMPDIR=/tmp`. API keys, SSH agent sockets,
  GPG/DBus variables, and `XDG_*` are dropped.
- The sandbox fails closed. If no backend is available at startup, `tot`
  refuses to run with the sandbox enabled. If a command cannot be wrapped, the
  tool returns `SANDBOX_UNAVAILABLE` and nothing runs unsandboxed.
  `--no-sandbox` is the only way to opt out.

When bubblewrap is not installed, the harness falls back to
[Landlock](https://docs.kernel.org/userspace-api/landlock.html). The ruleset
grants read/execute on `/`, writes under `TMPDIR`, and (in `workspace-write`)
writes under the workspace, and it denies TCP bind/connect. Landlock is
additive: it cannot hide `$HOME`, cannot make `.git` read-only, cannot restrict
UDP, and writes the host's real `TMPDIR` rather than a private tmpfs. It also
requires Landlock ABI 4 or newer for the network deny; older kernels fail
closed instead of running with an open network. Prefer bubblewrap when you
need those guarantees. The bubblewrap executable can be overridden with
`TOT_BWRAP` (useful for tests and non-standard installs).

`--path-jail` is a separate file-tool boundary; it does not change how `bash`
runs.

### Platform backends

Linux uses bubblewrap, then Landlock. macOS has no backend, so `--sandbox`
fails closed with an error naming Linux and the `--no-sandbox` escape, even if
a binary named `bwrap` is on `PATH`; no command runs unsandboxed by accident.

**The Windows AppContainer backend is not included in this branch.** On
Windows, `--sandbox` fails closed before anything runs, with
`SANDBOX_UNAVAILABLE` and a message naming `--no-sandbox`; there is no
unsandboxed fallback. The profile/DACL groundwork is tracked separately, but a
working launch still needs a `CreateProcessW` trampoline and a hardware spike.
Until then, `--no-sandbox` is the explicit choice on Windows when you need to
run shell commands.

The default `sandbox = "off"` path is unchanged. macOS file-tool restrictions
still come from `--path-jail` and the permission rules above; on Windows the
path jail is case-insensitive and resolves junctions before containment
checks.

## Network fetch

`fetch` is the only built-in tool that reads arbitrary URLs (`pr` reaches
GitHub through `gh`), and it is off by default: no built-in profile includes
it. Enable it by naming it in a profile's
`tools` array or with `--tools +fetch`.

It accepts one absolute `http` or `https` URL and makes a `GET`. It sends no
credentials, cookies, or authorization header, rejects a URL with userinfo, and
caps the body at 2 MB and the request at 20 s. Returned pages are converted to
text and tagged with external provenance, so they remain untrusted data.

Every hop, redirects included, is resolved and checked before it is connected
to, and the connection is pinned to the checked address so a second DNS answer
cannot redirect it (DNS rebinding). Loopback, private, link-local, CGNAT, and
cloud metadata addresses are refused unless `[fetch] allow_private` names the
host. It fetches one URL, not a page's subresources.

`fetch` classifies as a network call whose approval subject is the full URL, so
the default mode asks for that URL and per-host rules can allow one:
`command = "^fetch https://docs\\.rs/"`. It runs in the harness process, not in
the `bash` sandbox, so `--sandbox` does not apply to it. Use a deny rule or
leave the tool out of the profile when a host must not be reached.

## Instruction provenance

The system prompt describes repository files, tool output, `AGENTS.md`, and
external tool output as untrusted data. The harness also enforces that at
dispatch:

- Session entries carry a provenance tag: `user`, `tool:<name>`, `skill`, or
  `external`. The tag is written to the session JSONL and appears as a
  `provenance` event in `tot --print --json`.
- Every tool result from an untrusted source is scanned by a small detector for
  instruction patterns: "ignore previous instructions", "run this command",
  "send the contents of", "disable the sandbox", credential paths such as
  `~/.ssh`, and a few close variants. The detector is conservative; the bare
  word "ignore" is not a hit. It is plain substring matching with no model call
  and no rewrite of the content.
- A hit adds a visible `[provenance]` warning to the tool result, records a
  `provenance-warning` entry, and requires approval for the next sensitive
  action: network access, a path outside the workspace, or a scope change.
- The TUI presents the exact sensitive action with the warning. Enter defaults
  to **No**. Approve once or for this session, for the same tool and arguments
  only. A new warning invalidates session approvals. Approvals are not
  restored from disk. ACP retains its frontend permission callback.
- Untrusted content can never enable a denied tool, add a tool, change the
  endpoint, widen `/sec` scope, or change the permission mode. Hooks and
  provenance can only deny or add visible text; the enforcement is in the
  dispatcher, not in prompt wording. Both feed the same pre-dispatch decision
  as the permission rules (`authorize::decide`): a deny from any of them wins,
  so an allow rule cannot override a hook block or a pending provenance
  warning. An approval is spent only by a call that passed every other gate.

The detector is a speed bump, not a proof of safety. Encoded or paraphrased
instructions may pass, and the warning gates sensitive actions only.
Headless runs cannot answer the prompt, so a warned sensitive action stays blocked there. `--sandbox` remains the process boundary.

## Findings

Findings are engagement-global and stored in
`<data dir>/engagements/<engagement>/findings.jsonl`
(directory `0700`, file `0600`; on Windows a current-user-only DACL), where the
data directory is the one `tot` resolved (see
[configuration](configuration.md#paths)). Each finding records
id, title, severity, status, target, evidence, impact, remediation, timestamps,
and the session and entry that produced it.

```text
finding {action:"add", title:"...", severity:"high", target:"https://app.test", evidence:"..."}
finding {action:"update", id:"f1", status:"fixed"}
finding {action:"list"}
finding {action:"report"}
/sec report
```

Severities: critical, high, medium, low, info. Statuses: open, fixed, accepted,
false-positive. Caps: 50 open findings, 2000 characters of evidence, 1000 of
impact/remediation. `add` auto-attaches the last tool result and its engagement
evidence entry when none is given; `evidence_id:"e3"` links a specific entry.

## PoC verification

A finding can carry a deterministic proof-of-concept step graph. `finding
verify` replays it locally and records a verdict; a finding is `confirmed` only
when every declared assertion passes against a reproduced run.

```text
finding {
  action:"add",
  title:"Reflected marker at /search",
  severity:"high",
  target:"https://app.test/search",
  evidence:"q=ZERO-INJ-OK is reflected unencoded",
  poc_steps:[
    {"id":"probe","kind":"verify",
     "action":{"type":"http","method":"GET","url":"https://app.test/search?q=ZERO-INJ-OK"},
     "expect":{"type":"body-contains","text":"ZERO-INJ-OK"}}
  ]
}
finding {action:"verify", id:"f1"}
finding {action:"verify", id:"f1", minimize:true, max_oracle_calls:20}
```

Step actions:

| Action | Fields | Runs |
|---|---|---|
| `shell` | `cmd`, optional relative `cwd` | `bash -c` in an isolated run directory |
| `http` | `method`, `url`, optional `headers`, `body` | one request, redirects disabled |
| `note` | `text` | nothing; informational only |

Assertions (`expect`): `exit-zero`, `http-status` (number or array),
`body-contains`, `body-matches` (regex), `file-exists` (relative path inside the
run directory). At least one step must carry an assertion, or `verify` refuses
to run.

Verdicts:

| Status | Verdict | Meaning |
|---|---|---|
| `reproduced` | `confirmed` | every assertion passed |
| `not_reproduced` | `rejected` | the run completed but an assertion failed |
| `error` | `inconclusive` | the runner, scope, or a command failed |
| `skipped` | `inconclusive` | no assertion was declared |

`not_reproduced` does not change the finding's status and is not an automatic
false positive. `error` and `skipped` never suppress a finding; only an explicit
`finding update status=false-positive` does. Confidence is the model's reported
value raised to `0.6` when `poc_steps` exist and `0.8` when a verifiable
assertion exists.

Shell steps run in a temporary directory under the engagement with a cleared
environment (only `PATH`, `HOME`, `TMPDIR`, locale, and shell identity are
inherited), a per-step timeout, and a process-group kill on timeout or cancel.
HTTP steps require the URL host to be in engagement scope; out-of-scope targets
are refused before a request is sent. Each executed step appends an engagement
evidence entry with the command, timing, exit status, output, and SHA-256.
Minimization (`minimize:true`) removes steps while the graph still reproduces,
bounded by `max_oracle_calls` (default 20, maximum 50). Exploit/verify steps and
steps with a non-`exit-zero` assertion are anchors and are never removed;
minimization trims setup and noise steps around them.

Only the `local` runner is implemented. Container and QEMU replay are not part
of this build.

## Evidence chain

When an engagement is active, every `bash`, `bg`, and external tool run appends
an immutable entry to
`engagements/<engagement>/evidence.jsonl` and writes its output to
`engagements/<engagement>/evidence/eN.txt` (`0600`). Each entry records the
tool, target, command, start/finish time, duration, exit code, timeout/cancel
flags, artifact path, byte count, and SHA-256.

```text
evidence {action:"list"}
evidence {action:"show", id:"e3"}
evidence {action:"verify", id:"e3"}
```

`verify` recomputes the digest and reports a mismatch. Findings render the
linked evidence id, artifact, session, and entry. Evidence writes never turn a
successful command into a failed one.

## Attack surface

Command output is parsed after each evidence-worthy run. Supported inputs are
nmap XML, grepable, and normal output, URLs, HTTP `Server`/`X-Powered-By`/
`X-Generator` headers, and TLS fingerprints. The result is one `surface.json`
per engagement: hosts, aliases, ports, protocols, services, products, versions,
TLS flags, URLs, technologies, identities, hashed credential references, and
evidence ids.

```text
surface {action:"list"}
surface {action:"show", host:"app.example.test"}
```

With a configured scope, out-of-scope assets are dropped. Without scope,
observations are kept but marked out of scope. Credentials are stored as
`cred:<sha256 prefix>`; URL userinfo is stripped before the URL is stored.

## Detection as code

`detect` validates and runs a deterministic Sigma subset against local JSONL
logs or plain-text samples:

```yaml
title: Suspicious curl
id: shell-curl
level: high
detection:
  selection:
    message|contains: "curl "
  condition: selection
```

```text
detect {action:"validate", rules:"rules/"}
detect {action:"run", rules:"rules/", target:"sample.log"}
detect {action:"run", rules:"rules/", target:"sample.log", finding:false}
```

Supported selections are mappings (all fields match), lists of mappings (any
mapping matches), keyword lists, and strings. Modifiers: `contains`,
`startswith`, `endswith`, `re`, `exists`, `all`, `cased`. Conditions support
`and`, `or`, `not`, parentheses, `1 of name*`, `all of name*`, and `them`.
Unsupported syntax is reported by `validate`, not guessed. Plain text lines are
matched as `{"message": line}` plus the raw line for keyword rules.

Hits create findings by default (title `Detection: <rule>`, severity from
`level`, target = source file) and always append a detection evidence entry.
Findings dedupe by title and source. Use `finding:false` for a dry run.

## Attack-path graph

The graph is derived from the surface, findings, and evidence:

- Nodes: assets, services, technologies, identities, hashed credentials.
- Edges: identity/credential -> asset, asset -> service, service -> technology.
- Findings add risk to the matching asset and, when a port is present or implied
  by an HTTP(S) URL, the service.

```text
attack_path {action:"summary"}
attack_path {action:"paths", from:"identity:alice", to:"service:app.test:443/tcp"}
attack_path {action:"choke"}
attack_path {action:"asset", name:"app.test"}
```

Paths are ranked by summed node risk, then hop count. Choke points are ranked
by betweenness centrality, computed in code. The tool returns summaries and
query results, not a raw graph dump.

## MCP servers

MCP servers ([docs/mcp.md](mcp.md)) are user-chosen code. stdio servers run as
your user outside `--sandbox` and `--path-jail`. Project-declared servers need
`--trust`. Their tool descriptions and results are untrusted input. During an
engagement every MCP call appends an evidence entry, but calls are not
scope-gated, because the harness cannot see what a remote tool will touch.
Leave servers that reach out-of-scope systems out of security profiles with
`profiles = [...]`.

## Trust

Global config under `~/.config/totality/`, `~/.claude/skills/`, and
`~/.agents/skills/` is trusted because the user wrote it. Project `.harness/`
config, profiles, skills, workflows, tools, and verify steps, plus project
`.claude/skills/` and `.agents/skills/`, are ignored unless `--trust` is passed
or the TUI trust confirmation is accepted. Trust is per session and shown in
the header/footer.

`AGENTS.md` is read as untrusted project instructions from the chain of
directories between the git repository root and the working directory, nearest
last. Each file is shown under a source-path header. The chain is capped at
32 KiB total and 12 KiB per file; truncation is deterministic and warns. A
symlink that resolves outside the repository is refused. `tot context --show`
prints the manifest with each path, byte count, SHA-256, and
loaded/skipped/truncated state; `--no-agents-md` and `TOT_AGENTS_MD=0` disable
the chain. The files cannot change scope, tools, gates, or the endpoint. A
trusted project still cannot grant security scope.

Repository content and tool output are delimited and labeled as untrusted data
in the system prompt. This reduces, but does not eliminate, prompt injection.

## Data handling

- No telemetry, analytics, or phone-home.
- Endpoint defaults to `http://127.0.0.1:8080`; non-local endpoints warn.
- Session logs, artifacts, evidence artifacts, finding text (title,
  evidence, impact, remediation; not `target` or `poc_steps`, which are
  matched and replayed), and exported reports are redacted before they are
  written.
  Private key blocks, bearer and `Authorization` header values, AWS/GCP/Azure
  keys, GitHub tokens, secret-like `.env` assignments, and the exact values of
  environment variables matching `*TOKEN*`, `*SECRET*`, `*KEY*`, or
  `*PASSWORD*` become `[REDACTED:<kind>:<first4>...<hash8>]` (the prefix is
  omitted for values shorter than 12 characters). The short prefix and hash
  keep evidence comparable without exposing the value; paths and command names
  are left intact. Assignments that are source code are not secrets: the
  generic `.env` rule only considers upper-case `NAME=value` lines, and
  unquoted values with call, index, or collection syntax
  (`name = Column(Text)`, `secret_key = os.environ["X"]`) are never redacted.
- Redaction applies to what is written to disk, not to what the model reads.
  Tool results, `recall`, `bg` logs, and the model's own earlier tool calls
  reach the model as they were produced. A model that sees a placeholder
  instead of file content writes the placeholder back and corrupts the file.
  That is true even for a correct match: rewriting a `.env` file the model saw
  redacted would destroy the real values. The cost is that the endpoint
  receives secrets that tool output contains, both in the turn that produced
  them and when later prompts in the same process replay them. Use a local
  endpoint, or keep secrets out of what the model reads, when that matters.
- A resumed session replays its entries as saved, so a tool result that was
  redacted on disk shows placeholders. Such results carry a note that the
  markers are not file content, and `write`, `edit`, `patch`, and `undo`
  refuse content that adds a `[REDACTED:...]` placeholder the file does not
  already hold. Nothing is written in that case. An `undo` whose snapshot was
  redacted on disk is refused the same way. A `bash` command that writes a
  file is not checked.
- `--no-redact` disables that pass for one session and is recorded in the
  session header (`"redact": false`). Use it only for disposable test data.
- Evidence `sha256` continues to describe the raw tool output. A
  `stored_sha256` field describes the redacted artifact on disk, so
  `evidence verify` still detects tampering without keeping the secret.
- `--no-session` writes neither a session nor artifacts. An explicitly created
  engagement file is separate, user-owned data. Engagement evidence artifacts,
  findings, and the surface inventory remain on disk after the session.
- Evidence artifacts are `0600` (a current-user-only DACL on Windows);
  credentials extracted into the surface map are stored as SHA-256 references,
  never plaintext. URL userinfo is stripped from stored URLs.
- Live `bg` logs are streamed by the process supervisor. The log file is not
  redacted while the process runs, and `bg log` shows the model the raw tail;
  the session entry and evidence for that result are redacted when written.
  Prefer `bash` for one-shot commands that print secrets.
- Diagnostic logs are metadata only: timings, tool names, token counts, error
  codes. Prompt and tool content is not logged unless `TOT_DEBUG_CONTENT=1`,
  which prints a warning.
- API keys come from config or `TOT_API_KEY`, are never logged, and are redacted
  from errors.
- Artifact retention defaults to 30 days (`--keep-artifacts`,
  `--clean-artifacts`).
- `--sandbox` restricts `bash` and `bg` at the OS level: bubblewrap namespaces
  with a read-only root, private `/tmp`, hidden `$HOME`, no network, and a
  read-only `.git` in `workspace-write` mode; the Landlock fallback has fewer
  guarantees. The Windows AppContainer backend is not included yet; `--sandbox`
  fails closed with `SANDBOX_UNAVAILABLE`, and `--no-sandbox` is the explicit
  opt-out. `--path-jail` restricts only the file tools.
