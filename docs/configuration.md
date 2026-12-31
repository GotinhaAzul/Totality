# Configuration

Precedence: CLI flags > trusted project config > global config > built-in
defaults. Environment variables fill the gaps.

## Paths

On Linux and other XDG systems the defaults are `$XDG_CONFIG_HOME` (default
`~/.config`) and `$XDG_DATA_HOME` (default `~/.local/share`). Each holds a
`totality/` directory, or an existing pre-0.3 `localharness/` one — see
[Data and config directories](#data-and-config-directories).

macOS has no XDG split: `dirs::config_dir()` and `dirs::data_dir()` both return
`~/Library/Application Support`, so the harness uses two subdirectories there.
Windows also has no XDG split, and `dirs` points both roots at roaming
`%APPDATA%`, so config stays roaming and data follows the machine-local
convention:

| Purpose | macOS default | Windows default |
|---|---|---|
| Config | `~/Library/Application Support/totality/config` | `%APPDATA%\totality` |
| Data | `~/Library/Application Support/totality/data` | `%LOCALAPPDATA%\totality` |

| Purpose | Default |
|---|---|
| Global config | `<config dir>/config.toml` |
| Profiles | `<config dir>/profiles/` |
| Skills | `<config dir>/skills/<name>/SKILL.md` |
| Skills lockfile | `<config dir>/skills.lock` |
| Skills trash | `<config dir>/skills-trash/` |
| Workflows | `<config dir>/workflows/` |
| External tools | `<config dir>/tools/*.toml` |
| MCP servers | `[mcp.<name>]` tables in `config.toml` ([docs/mcp.md](mcp.md)) |
| Themes | `<config dir>/themes/*.toml` |
| Data | `<data dir>/` |
| Sessions | `<data dir>/sessions/<project-id>/` |
| Engagements | `<data dir>/engagements/<name>/` |
| Project config | `<cwd>/.harness/` (requires `--trust`) |

On Linux, the full paths, with no override and no legacy directory present, are
`~/.config/totality/config.toml` and `~/.local/share/totality/`. On macOS they
are `~/Library/Application Support/totality/config/config.toml` and
`~/Library/Application Support/totality/data/`. On Windows they are
`%APPDATA%\totality\config.toml` and `%LOCALAPPDATA%\totality\`.

### Data and config directories

`TOT_CONFIG_DIR` and `TOT_DATA_DIR` set the roots outright; when unset, each
root is resolved on its own in this order:

1. `<platform base>/totality`, unless it does not exist and the legacy
   directory does.
2. `<platform base>/localharness`, when it exists as a directory and `totality`
   does not.

On Linux the platform bases are the XDG config and data roots, so a fresh
install uses `~/.config/totality` and `~/.local/share/totality`. On Windows
they are `%APPDATA%` and `%LOCALAPPDATA%`: new installs use
`%APPDATA%\totality` and `%LOCALAPPDATA%\totality`, and the legacy directories
are `%APPDATA%\localharness` and `%LOCALAPPDATA%\localharness`. On macOS the
base is `~/Library/Application Support`: new installs use
`totality/config` and `totality/data`, while an existing
`~/Library/Application Support/localharness` directory is used whole so its
`config.toml` and `sessions/` keep working. If both exist, `totality` wins; if
neither exists, it is created.

To migrate on Linux, stop every `tot` process, then either move the directories
or point the variables at the old paths:

```sh
# Stop `tot` first, then rename while the new name does not exist yet:
mv ~/.local/share/localharness ~/.local/share/totality
mv ~/.config/localharness ~/.config/totality

# Or leave them in place and pin the roots:
export TOT_DATA_DIR=~/.local/share/localharness
export TOT_CONFIG_DIR=~/.config/localharness
```

On Windows, move the two legacy directories separately, because config and
data live under different bases:

```powershell
Move-Item "$env:APPDATA\localharness" "$env:APPDATA\totality"
Move-Item "$env:LOCALAPPDATA\localharness" "$env:LOCALAPPDATA\totality"
```

On macOS the legacy directory already holds both config and data; leave it in
place (it is used until `totality` exists) or move it whole:

```sh
mv "$HOME/Library/Application Support/localharness" \
   "$HOME/Library/Application Support/totality"
```

If a `totality` directory already exists, merge the two by hand; `mv` would put
the old directory inside the existing one.

The pre-0.3 `LH_DATA_DIR` and `LH_CONFIG_DIR` names are still read when the
`TOT_` ones are unset. Scripts that need a fixed path should not assume either
directory name: `tot serve` prints its token file's path on the startup line,
and `TOT_DATA_DIR` pins the root outright.

## Native realtime: `[omni]`

These options are read from **global** config only. Trusting a repository does
not authorize transmitting microphone, voice reference, or media files.

| Key | Default | Meaning |
| --- | --- | --- |
| `protocol` | `"disabled"` | `"llama_cpp"` (turn-based), `"mini_cpm"` (Python FC duplex), `"mini_cpm_cpp"` (C++ worker FC, text output only) |
| `endpoint` | empty | Realtime gateway; empty uses the selected model endpoint |
| `api_key` | empty | Realtime gateway key, never displayed; a distinct endpoint does not inherit the chat API key |
| `output_audio` | true with native audio build, otherwise false | Request native speech plus text |
| `reference_audio` | empty | User-selected local PCM WAV for MiniCPM speech |
| `input_device`, `output_device` | empty | Exact OS/CPAL device name, empty selects OS default |
| `max_audio_seconds` | 30 | Maximum selected or captured media input, 1–120 |
| `allow_remote` | false | Allow native media to an explicitly approved remote TLS endpoint |
| `remote_endpoint` | empty | Exact approved TLS endpoint; must match effective realtime endpoint |

See [Native omni conversations](omni.md) for setup, supported protocols and
current limits. `tot doctor` does not negotiate a realtime conversation or
open devices; it shows compile-time audio support and the configured protocol.

## Example

```toml
default_profile = "coding"      # coding | full | security | minimal | strict | shell | custom
review = "off"                  # off | auto | multi_file | always (see below)

[model]
endpoint = "http://127.0.0.1:8080"
# The /v1 suffix is optional. Both forms work, including another machine:
# endpoint = "http://model-host:8088/v1"
model = ""                      # auto-select if /v1/models has one entry
api_key = ""
start_command = ""              # optional; run once if the endpoint is down
context_window = 32768
engine = "auto"                 # auto | llama.cpp | vllm | sglang | ollama | lmstudio | koboldcpp | tabbyapi | mlx | generic
temperature = 0.2
top_p = 0.95
# Optional global sampler defaults; a model profile overrides each field.
# min_p = 0.05
# repeat_penalty = 1.05
# dry_multiplier = 0.8
# dry_base = 1.75
# xtc_probability = 0.0
# seed = 0
# response_schema = ""          # path to a JSON Schema for the final answer
max_output_tokens = 4096
request_timeout_secs = 900
connect_timeout_secs = 5
first_token_timeout_secs = 120
cold_start_timeout_secs = 180   # separate budget for a sleeping llama.cpp model
stream_idle_timeout_secs = 120

[ui]
theme = "default"               # default | catppuccin-mocha | gruvbox-dark | light | high-contrast
color_mode = "auto"             # auto | truecolor | 256 | 16
show_reasoning = false          # Ctrl+T toggles and rewrites this key
mouse = true                    # wheel scrolls the conversation; Shift+drag selects text
bell = true                     # ring once when something new needs you
suggestions = true              # after a turn, suggest a setting that fixes what went wrong (once each)

[session]
dir = ""                        # default data dir's sessions/
no_session = false
redact = true                   # redact secret values before persistence
artifact_retention_days = 30

[budgets]
# One progress ledger classifies every tool result: `changed` (a file changed,
# or the workspace moved under an idle streak, as a `sed -i` does), `verified`
# (a project verify passed), `learned` (a success whose output was not seen
# this turn; the `[tool]` header line is ignored, so different arguments with
# the same answer are not news), or `failed-new` (an error not seen this turn,
# ignoring the call's own arguments echoed back, so `cat missing-3.txt` and
# `cat missing-4.txt` fail the same way). Anything else is idle.
#
# `idle_budget` idle calls within the last 2 x idle_budget calls since the last
# change or passing verify is a stall. The first stall in a turn asks the model
# to change approach and resets the count; the second ends the turn as
# `stalled`. The loop guard's exact repeats and cycles spend the whole budget
# at once. Distinct exploration (many reads, `python3 -c` probes with new
# output, a `bg logs` poll with growing output) is never idle, so it keeps
# running; the same command re-run between new probes still stalls.
idle_budget = 8                 # `stall_calls` is accepted as an alias
# Keep work going: compact and resume on a model cut-off or loop instead of
# immediately retrying with the same transcript. The existing tool loop
# guard stays active and the turn gets at most two recovery compactions.
# It won't resume a user cancellation, rejected hook, or exhausted budget.
keep_work_going = false
# Before an automatic compaction, ask the model for a short note on what it
# found out, and keep it in the summary marked as unverified. One extra short
# request per compaction; a note that loops or fails is dropped.
compaction_notes = true
# Checkpoints, not hard caps: one renews when the ledger saw a change, a
# passing verify, or a new result since the last one (a new error alone does
# not). A checkpoint with no progress pivots once like a stall, then ends the
# turn.
max_tool_calls = 120
max_model_calls = 40
max_wall_minutes = 30           # at least 6 model calls at the measured speed
verify_attempts = 2

[gates]
auto_settle = true              # the harness runs verify and review when the model settles
verify_detected = true          # no steps configured: use the ones detected from the manifest
todo_plan = "derive"            # derive | require | off: the plan gate at the third distinct file

[prompt]
identity = ""                   # replaces the built-in one-line identity
instructions = ""               # extra instructions appended to the prompt
file = ""                       # or a Markdown file, relative to the config dir
agents_md = true                # load the hierarchical AGENTS.md chain
attach_named_files = true       # attach files a prompt names without @ (up to 3)
state_block = "always"          # always | after_compaction | off: the [totality] state block at the end of requests

[lsp]
gate = "warn"                   # off | warn | block (see below)

[format]
on_edit = true                  # format edited files the project keeps formatted

[git]
commit = "ask"                  # ask: /commit confirm approves; allow: commit at once
pr = "ask"                      # ask: /pr confirm approves drafts and comments
subject_max = 72                # longest accepted commit subject

[permissions]
mode = "normal"                 # normal | accept-edits | plan | deny-all (skip-ask, yolo: flags only)

[[permissions.rules]]           # ordered; see "Permissions" below
id = "no-push"
tool = "bash"
command = '\bgit\s+push\b'
action = "deny"

[hooks]
timeout_secs = 5                # default deadline for one hook
max_output_bytes = 16384        # recorded output cap; larger output is archived

# One table per hook. `event` is required; see docs/hooks.md.
[hooks.guard]
event = "pre_tool"
command = ["/home/me/bin/policy-check"]   # direct exec, no shell
on_error = "block"                        # pre_tool default; warn elsewhere

# `coding` is the built-in default. `full` adds the security pack; `security`
# and `minimal` narrow it further. `strict` and `shell` are weak-model presets.
[profile.coding]
packs = ["core", "coding"]
model_profile = "auto"

[profile.full]
packs = ["core", "coding", "security"]
model_profile = "auto"

[profile.minimal]
tools = ["read", "bash", "verify"]

[profile.strict]
tools = ["read", "grep", "glob", "edit", "bash", "todo"]
model_profile = "strict"

[profile.shell]
tools = ["bash"]
model_profile = "shell"

[model_profile.default]
context_window = 32768
tool_mode = "repair"
strip_reasoning = true

[model_profile.strict]
tool_mode = "repair"
strip_reasoning = true
parallel_tool_calls = false
tool_choice = "auto"
one_call = true
short_tool_schemas = true

[model_profile.shell]
tool_mode = "repair"
strip_reasoning = true
parallel_tool_calls = false
short_tool_schemas = true

[model_profile.hash]
edit_mode = "hash"            # text (default) | hash; see below
tool_mode = "repair"
short_tool_schemas = true

[model_profile.qwen3]
match = ["qwen3"]
context_window = 65536
tool_mode = "native"
strip_reasoning = true
reasoning_field = "reasoning_content"
stop = ["<|im_end|>"]
extra_body = { chat_template_kwargs = { enable_thinking = true } }
```

`default_profile` picks the profile used at startup; `--profile` and
`TOT_PROFILE` still override it. The built-in default is `coding`. A successful
`/profile` switch writes this key.

`/theme <name>`, `Ctrl+T`, a successful `/profile` switch, and `/settings`
update the global config in place: the write is atomic, every unrelated key is
preserved, an existing file keeps its mode, and a new file is created `0600`
(a secret such as `model.api_key` always leaves the file `0600`). On Windows a
private DACL grants only the current user instead of a mode. A failed
write leaves the change active for the session and shows a warning.
`/permissions` remains session-only.

Changing an ordinary or image-describer endpoint through settings does not
forward a key saved for another API destination. Clear the old key first,
or pin the original vision endpoint if its key is inherited. An environment
or trusted-project key must be addressed at its source before changing its
inherited endpoint. The `/login` command replaces the ordinary connection
credentials but also protects a separately configured inherited vision key.

### `/settings`

`/settings` opens a full-screen view of every scalar key in this file. Tabs
across the top group them (Behavior, Model, Appearance, Budgets, Prompt,
Tools, Session, Files), the tab's sections are listed on the left, and the
keys with their current values sit on the right under section headings; the
line below says what the highlighted key does, when a change takes effect,
and why the saved value may not be the one in use (an environment variable or
the project config overriding it). Left/Right switch tabs, Tab jumps to the
next section, and typing searches every tab. Enter or click toggles a
boolean, opens a choice popup, or opens a dedicated text editor inside
Settings. Enter saves, Esc goes back, Ctrl+U clears the editor, Ctrl+R
restores the built-in default, and Shift+Enter inserts a newline. A failed
validation or save is shown inside Settings; the chat draft is untouched.
The same controls work in Classic and native Tern. Model changes retain
the session-switch behavior of `/model`; theme and tool-profile choices
retain their original behavior. Secrets show only whether they are set;
the replacement editor is masked and never preloads an existing key.
Input/output device popups offer Auto (the OS default) and uniquely named
devices reported by the compiled native audio backend. Device selection
does not start a stream; unavailable saved names are not silently replaced.

```text
/settings                      the list
/settings omni                 focus Realtime / Omni (Model tab)
/settings review               a focused value popup in Settings
/settings review auto          set and save
/settings budgets.idle_budget -   restore the built-in default (removes the key)
/settings budgets.keep_work_going true  compact and resume after a model cut-off or loop
/settings where                config files, directories, and collections
/settings collections          edit and review saved global definitions
```

A scalar change is validated against the same rules as loading the file, applied to
the running session (the runtime is rebuilt when the agent reads it), and
only then saved. Keys read only at startup (`session.*`, `ui.mouse`,
`model.start_command`) are saved and marked `next launch`. A row also says
when a `TOT_*` variable or a trusted project config overrides the saved
value. For global profiles, model profiles, hooks, MCP limits, permission rules,
and verification steps, use **Files → Manage collections**. Unlike scalars,
these changes are reviewed drafts, saved for the next configuration load.
See [collection fields and safety boundaries](settings-collections.md).

`model_profile = "auto"` matches by model-name prefix declared in `match`; the
`default` model profile is the fallback. `[model] context_window` is used only
when the model profile does not set one.

`vision = true` in a model profile sends images to that model as content parts;
`[vision]` configures the size cap, EXIF handling, remote endpoints, and an
optional model that describes images for text-only models. See
[images.md](images.md).

When `strip_reasoning = false`, Totality stores the provider's separate
reasoning field in the session and sends it back only inside the same
user turn (for example after a tool call). The next user turn does not send
old reasoning. Qwen3.5/3.6, GLM-4.5/4.6/4.7, MiniMax-M2, Kimi-K2-Thinking
and gpt-oss model IDs default to this behavior when the profile has not
chosen a setting. Set `strip_reasoning = true` to avoid storing or replaying
reasoning. `reasoning_field` overrides the default wire field
`reasoning_content` for endpoints that name it differently.

### Sampler profiles

Sampling is per model. Every field below is optional and overrides the same
global `[model]` value when set:

```toml
[model_profile.qwen-coding]
match = ["qwen3-coder", "qwen3.5-coder", "qwen2.5-coder"]
temperature = 0.7
top_p = 0.8
top_k = 20
min_p = 0.0
```

For the Qwen3 family, `qwen-thinking` uses temperature 0.6 and top-p 0.95
for coding with thinking; `qwen-coding` is the non-thinking sampler.
Neither presets DRY, repeat penalties, or a fixed seed. These profiles change
sampling, not the server's thinking mode; pin the matching preset when
switching modes on the same checkpoint. Top-k is sent only on supported
engines. See the [Qwen3 model card](https://huggingface.co/Qwen/Qwen3-8B)
and [Qwen3.5 coding guidance](https://huggingface.co/Qwen/Qwen3.5-35B-A3B).
The [Coder model card](https://huggingface.co/Qwen/Qwen3-Coder-30B-A3B-Instruct)
also suggests a repetition penalty; Totality leaves that opt-in for exact edits.

Bundled presets are `qwen-coding`, `qwen-thinking`, `gemma-chat`, and `glm-agent`. With
`model_profile = "auto"` (the default), selecting a matching model from
`/model` applies its preset; `/model <name> <preset>` pins one explicitly, and
`--model-profile qwen-coding` or a profile's `model_profile = "qwen-coding"`
does the same for the next start. A user-defined profile always beats a
bundled preset for the same model.

The harness sends only fields the detected engine accepts, under the name that
engine uses: `repeat_penalty` for llama.cpp/Ollama/LM Studio/KoboldCpp and
`repetition_penalty` for vLLM/SGLang/TabbyAPI. DRY and XTC go only to llama.cpp
and KoboldCpp; `min_p` is omitted for Ollama and the generic profile. `tot doctor`
warns about every omitted field and names it. Pin `[model] engine` when a
gateway hides the real server, otherwise detection is best-effort.
`extra_body` still merges last, so an engine-only sampler can be passed there.

The streaming repetition guard remains the last line of defense, not the first.

`--debug` records the exact request body in the diagnostic log
(`totality::provider::request`), with the configured bearer token redacted.

### Structured output

`response_schema` (or `--json-schema FILE`) points at a JSON Schema that
constrains the final answer:

```toml
[model]
response_schema = "schemas/reply.json"
```

The schemas must stay inside a small, lowerable subset. `oneOf`, `anyOf`,
`allOf`, `patternProperties`, remote `$ref`s, recursive `$ref`s, `not`,
conditionals, and unknown keywords are rejected before any request is sent, and
the error names the keyword. Local `$ref`s under `$defs`/`definitions` are
allowed when they are not recursive. Supported keywords: `type`, `properties`,
`required`, `additionalProperties`, `items`, `enum`, `const`, `minItems`,
`maxItems`, `minLength`, `maxLength`, `minimum`, `maximum`,
`exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, and `format` (annotation
only).

The same schema is lowered per engine:

| Engine | Wire shape |
|---|---|
| llama.cpp | GBNF `grammar` |
| vLLM | `structured_outputs: { json: <schema> }` |
| SGLang | `response_format` with `json_schema` |
| Ollama / LM Studio | `response_format` with `json_schema` |
| KoboldCpp | `/api/extra/json_to_grammar`, then `grammar` |
| MLX / TabbyAPI / unknown | no grammar backend: repair fallback |

A strict response format and `tools[]` cannot ride together on llama.cpp,
Ollama, LM Studio, TabbyAPI, MLX, or an unidentified engine. The harness
refuses that combination with an actionable error instead of entering the
reasoning loop documented in llama.cpp #30377. vLLM, SGLang, and KoboldCpp are
treated as supporting both.

When the engine has no grammar backend (MLX), the schema is not sent; the
harness adds a visible warning, still writes the schema into the prompt, and
validates every reply. A reply that is not valid JSON or does not match the
schema is repaired; after three failed repairs the turn ends with
`structured_output` and no invalid JSON is accepted as the final answer. The
same validation runs on every engine, including those with decode-time
grammars.

## Hunk review

`review` decides whether `edit`, `patch`, and `write` land immediately or wait
for the TUI's hunk list:

- `off` (default) writes immediately. The undo log and `/rewind` still cover
  every write.
- `auto` opens the review for a risky single-file change and when a
  turn is about to touch a second file. Risky means a lockfile, a config or
  credential file such as `.env`, a CI workflow under `.github/workflows/`, or
  new content that matches a secret pattern. A safe single-file source edit
  still lands immediately.
- `multi_file` opens the review when a turn is about to touch a second file.
  The first file still lands immediately.
- `always` reviews every mutation, including a single-file edit.

`/settings review <mode>` changes it from the TUI.

The `hunk-review` session entry records the rule that opened the review as
`trigger`: `risk:lockfile`, `risk:config`, `risk:ci_workflow`, `risk:secret`,
`multi_file`, or `always`.

In the review modal, `a` accepts the selected hunk, `r` rejects it, `e` opens
its replacement text in the prompt (Enter saves, Esc cancels), `A`/`R` accept
or reject all, Enter applies, and Esc rejects the whole batch. Accepted hunks
are written atomically: a failed write rolls back every file in the batch. A
rejected hunk is reported to the model with its file and line range, so it can
explain or try a different change instead of silently retrying. The decision
is recorded as a `hunk-review` session entry; `undo` still steps back over an
applied hunk.

Headless (`--print`), ACP, and workflow sessions have no interactive reviewer,
so review auto-accepts: the mutation lands immediately and no review entry is
recorded. That keeps scripts and CI non-blocking.

```toml
[vision]
model = ""            # describer for text-only models; empty disables
endpoint = ""         # empty uses [model] endpoint
allow_remote = false  # send images beyond loopback/private networks
max_bytes = 5242880
keep_exif = false
```

## Weak-model profiles

`strict` is the tested small-model configuration: `read`, `grep`, `glob`,
`edit`, `bash`, and `todo`, with flat schemas and short descriptions. Its
model profile sets `parallel_tool_calls = false` and `tool_choice = "auto"`
as request hints, and `one_call = true`. This permits a final text answer
without forcing another call. An explicit `tool_choice = "required"` is still
sent as configured; some local servers then require a tool even on the final
turn, which can keep the model repeating calls.

You do not have to pick `strict` yourself. At startup the harness sends one
forced tool call to check the server (cached per model and build). When it
fails and nothing is pinned, the session starts on the `strict` surface:
`rejected_400` and `empty_call` get the six tools, short schemas, no parallel
calls, `one_call`, and the repair protocol; `tools_dropped` and
`prose_fallback` get the same without `one_call`. The model's sampler profile
(a matching preset such as `qwen-coding`) is kept. A notice names the
evidence, the session records a `profile-change` entry with
`source = "tool-probe"`, and `tot doctor` prints the `surface:` line. Anything
you set wins: `--profile`, `TOT_PROFILE`, `default_profile`,
`--model-profile`, or a model profile of yours whose `match` covers the model.
The choice is made once per server, so the request prefix stays stable; a
`/model` switch to another server probes and decides again.

`one_call` is enforced at dispatch, not by prompt text. When a profile sets it,
the first tool call in an assistant message runs and every later call gets a
repairable `tool_call_invalid` result instead of running. After two rejected
calls in one turn the harness appends one compact reminder; after three it ends
the turn with `tool_call_invalid` rather than looping.

`shell` is experimental: only `bash` is exposed, for models that edit files
more reliably with commands than with JSON calls. The output contract is:

- One `bash` call is one command or one `&&` chain. Print what changed.
- Read with `sed -n 'START,ENDp' path` or `cat -n path`; include line ranges
  for a second read instead of dumping a whole large file.
- Edit with `sed -i`, a `printf`/here-document rewrite, or another installed
  tool. Do not rely on an editor tool; none is available in this profile.
- Test with the project's real command (`cargo test`, `pytest`, `npm test`)
  after editing, and report the command plus its exit status. A non-zero exit
  is a failure even when the output looks plausible.

`short_tool_schemas` accepts `"auto"` (the default), `true`, or `false`.
`"auto"` sends short schemas when the system prompt plus the full schemas would
take more than 20% of the usable prompt, which is the case for the coding
profile in a 32k window. The choice is made once per session and model. `true`
always sends the short form and `false` always the full one.

The short form shortens each tool description and removes property
descriptions, except those with an example value and those that say a path is
relative to the working directory. It changes only what the model sees; argument
validation still uses the full schema.

## Hash-anchored edits

`edit_mode = "hash"` is opt-in and defaults to `"text"`. It changes `read` and
selects `patch`: in text mode `patch` is not in the tool list at all, and
exact-text edits use `edit`. The bundled `hash` model profile sets it, or add it
to your own:

```toml
[model_profile.mine]
edit_mode = "hash"
```

Select it with `--model-profile mine`, or name it in a profile's
`model_profile`. In hash mode, `read` prints a snapshot tag and an 8-hex
content hash before every line:

```
[a.txt#0123456789ab]
1  85ed202b  alpha
2  954620a7  beta
```

A profile that still lists a tool that is now an argument of another one loads
with a deprecation warning for one release: `test` loads as `verify` with its
`path`/`test` target, and text-mode `patch` loads as `edit`.

`patch` takes the path with that tag (`PATH#SNAPSHOT` or the bracketed header
`[PATH#SNAPSHOT]` both work) and an `ops` array. Line numbers are 1-based
coordinates from the read, not coordinates after earlier operations.

```json
{
  "path": "a.txt#0123456789ab",
  "ops": [
    {"op": "PUT", "line": 2, "hash": "954620a7", "text": "BETA"},
    {"op": "CUT", "line": 4, "hash": "8a2f0c11", "count": 2},
    {"op": "REM", "line": 7, "hash": "c30a9d42"},
    {"op": "MV", "line": 9, "hash": "7e55b801", "to": 3, "to_hash": "4dc1e6aa"}
  ]
}
```

| Op | Meaning |
|---|---|
| `PUT` | Replace `count` lines (default 1) starting at `line` with `text`. An empty `text` deletes the range. |
| `CUT` | Delete `count` lines (default 1) starting at `line`. |
| `REM` | Delete exactly the one anchored line. |
| `MV` | Move the anchored block (`count`, default 1) to immediately after the `to` line, whose hash is `to_hash`. |

The snapshot covers the exact bytes, so a changed line ending is stale. Every
operation is checked against the snapshot and every referenced line hash before
anything is written. A stale snapshot, stale line hash, missing line, or
overlapping operation writes nothing: the result is `STALE_ANCHOR` (or
`invalid_args` for malformed operations) with fresh `[path#snapshot]` anchors
for the targeted lines. A successful patch returns fresh anchors for the
changed lines, so a follow-up patch can chain without a full re-read.

Line hashes are content hashes, not security hashes: duplicate lines share a
hash and are targeted by line number plus hash; whitespace-only lines hash
their spaces; CRLF files hash the text without `\r` and are rewritten with
their original endings. The same `read`-before-`write` requirement applies, and
hash patches pass through the LSP gate below.

## Git approval

The `git` tool's `commit` and the `pr` tool's `draft` and `comment` change
history or publish. With the default `normal`, the tool records a preview in the
session and stops; the user reviews it in the TUI and approves with
`/commit confirm` or `/pr confirm` (`/commit edit <message>` replaces the
message; `\n` starts a new line; `cancel` drops either). A commit is made only
while the staged diff still matches the preview. `allow` runs the action at
once and suits unattended runs; headless `--print` has no way to approve, so
`normal` leaves the preview unapplied there. When the session root sits inside
a larger git work tree instead of at its root, `/commit` and the `git` tool's
mutating actions refuse and change nothing.

Confirmation keeps the editor live while Git hooks, a push, or GitHub CLI
run. During the initial checks, Esc stops the confirmation and keeps the
preview; `/commit cancel` or `/pr cancel` drops it. Once dispatch starts the
operation cannot be recalled. A saved session consumes the approval *before*
the first side effect: if the connection drops or the process exits, inspect
Git or the PR before creating a fresh preview. Retrying the same confirmation
does not publish twice.

`git` action `rewrite_history` (removing files from all history) has no
`[git]` switch: it is a permission subject, `git rewrite_history -- <paths>`.
`normal` asks, `deny-all` denies, `--skip-ask` and `--yolo` run it, and
headless runs that cannot ask deny it. An operator who wants unattended rewrites adds a rule:

```toml
[[permissions.rules]]
id = "history-rewrite"
tool = "git"
command = '^git rewrite_history '
action = "allow"   # or "deny" to forbid it even under --skip-ask
```

`tot doctor` prints the state this resolves to.

## Permissions

Every tool call is checked against `[permissions]` before it runs. Policy is
read from the global config and, only when the project is trusted, from
`.harness/config.toml`; rules from both apply, global first. Skills, workflows,
and the model cannot change it.

**Modes** decide calls that no rule matches. Read-only calls (read-only tools,
allowlisted shell commands such as `ls`, `rg`, `git status`/`log`/`diff` with
no redirection or substitution, and read-only `git` tool actions) and harness
bookkeeping (`todo`, `thread`, `finding`) always run.

| Mode | File edits (`write`, `edit`, `patch`, `undo`) | Commands, network, MCP/external tools |
|---|---|---|
| `normal` (default) | ask | ask |
| `accept-edits` | run | ask |
| `plan` | refused (`plan_mode`) | refused unless read-only |
| `deny-all` | denied | denied |
| `skip-ask` | run | run |
| `yolo` | run | run |

In the TUI, `/permissions` opens a picker over the five levels (`normal`,
`accept-edits`, `deny-all`, `skip-ask`, `yolo`) with the current one marked,
and `/permissions <level>` sets one directly. The change lasts for the session
and never edits the config file. `skip-ask` and `yolo` ask for a one-key
confirmation, and the session records them just like their flags. Plan mode
keeps its own command, `/plan`.

`skip-ask` and `yolo` differ in what still stops a call:

| | `skip-ask` | `yolo` |
|---|---|---|
| Approvals | none | none |
| Deny rules | apply | ignored |
| Provenance approval (after an injection warning) | applies | off; the warning is still shown and the bypass is recorded |
| Destructive git guard in `bash`/`bg` (`reset --hard`, `push --force`, `rebase`, `filter-branch`, ...) | applies | off |
| Sandbox, path jail, engagement scope, `pre_tool` hooks | apply | apply |

The last row has its own switches (`--no-sandbox`, no `--path-jail`,
`/sec scope`, `[hooks]`); neither mode changes them. Neither mode is ever the
default or accepted in a config file or on `--mode`; `--skip-ask`, `--yolo`, or
`/permissions <level>` selects one for one session, and the session records
it. Deny rules apply in every other mode.

**Rules** are an ordered list. Every field a rule sets must match:

| Field | Matches |
|---|---|
| `tool` | tool name glob: `bash`, `write`, `github__*`, `*` |
| `path` | path glob relative to the working directory: `src/**`, `**/.env` |
| `command` | regex searched in the exact command (`bash`, `bg`); `git <action>` for the `git` tool; `gh pr <action>` for `pr` |
| `network` | `true` for calls classified as network access (`curl`, `ssh`, `git push`/`fetch`, package installs, `pr`) |
| `action` | `allow`, `ask`, or `deny` |
| `id` | name reported in a denial; `rule-<n>` when absent |

The last matching rule wins, with one exception: a `deny` holds against any
later `allow` or `ask` that is not strictly more specific (sets more of tool,
path, command, network). So a later `tool = "bash", command = "^cargo test"`
allow beats an earlier `tool = "bash"` ask, but a later broad `tool = "bash"`
allow does not undo a `git push` deny. The network classifier is a heuristic;
`--sandbox` is the hard network boundary.

A denied call returns `[DENIED]` with the rule id to the model and the turn
continues. In the TUI an `ask` shows the exact command or path, with a diff for
file edits, and a numbered list of answers in the footer: **yes** (this exact
call), **session: `<pattern>`** (allow a family of calls for the rest of the
session), **always** (when a rule is suggested, below), and **no**. Up/Down and
Enter pick. The selection starts on **no**, so a stray Enter denies rather
than approves. `Alt+y`/`Alt+n` allow or deny, `Alt+s` allows the session
pattern, and `Alt+a` saves the suggested rule; bare letters and digits always
go into the prompt, so a message that starts with a shortcut letter is never
mistaken for an answer. Typing a message adds **no + send message**, which becomes
Enter's default: the call is denied and your message goes into the tool result
the model sees, so it knows what to do instead. `Esc` denies and keeps the
draft. An exact approval covers exactly that command or path for the rest of
the session: approving `git push origin main` does not approve `git push origin
main --force`.

**Session patterns** are built from the call being asked about: a command's
leading words (`cargo test *` from `cargo test -p a`; a word starting with `-`
or containing a path ends the prefix), a fetch's site (`fetch
https://docs.rs/*`), or the directory a file change touches (`file changes
under src/ui/`). A command pattern never matches a command with shell
operators (`;`, `&`, `|`, `` ` ``, `$(`, `>`, `<`, newlines), and none is
offered for such a command, for `VAR=value cmd`, or for `./script`. Patterns
only turn an `ask` into an allow: deny rules, guards, and the other levels are
unchanged. They live in memory; `/permissions rules` lists them (numbered)
next to the saved rules, and `/permissions forget <n|all>` removes them
(`all` also drops this session's exact approvals). A policy rebuild (for
example `/trust confirm`) starts with no session patterns, the same
fail-closed default as exact approvals. Headless runs cannot ask, so
an `ask` is denied there; use `--mode accept-edits`, allow rules, `--skip-ask`,
or `--yolo`. A provenance approval cannot be given there either: the call is
denied and the model is told to stop and report it; only `--yolo` runs it.
ACP forwards the question to the editor.

**Repeated approvals become a rule.** The harness counts your approvals of
each exact `bash`/`bg` command per project (`approvals.json` in the data
directory). From the third ask on, the prompt shows a ready-made rule for that
exact command, and **always** (or `a`) allows the call and appends the rule to the global
config:

```toml
[[permissions.rules]]
id = "approved-1f3a9c2e"
tool = "bash"
command = '^cargo test$'
action = "allow"
```

The rule matches only that command (`cargo test --release` still asks), and
commands with `;`, `&`, `|`, `$(`, backticks, or redirection are never
offered one, since they could hide a second command.

**Why a call ran.** `/permissions why` lists the last calls that changed files
or ran commands, each with the layer that decided it: `rule <id>`,
`<mode> mode default`, `plan mode`, `session approval`, `you` (your answer, or
`you (saved rule <id>)`), `hook <name>`, `provenance`, `frontend` (the ACP
client), or `no one could answer` (headless). When several layers apply, the
last one to decide is shown.

The session header records the mode and a 16-digit hash of the rules
(`permissions.mode`, `permissions.rules_hash`). Rules are reloaded when the
config is (for example on `/trust confirm`); the change is recorded.

### Plan mode

`/plan` (or `--plan` at launch) enters plan mode: the model may investigate but
not change anything. Tools that can only mutate are removed from the tool set,
`bash` and `git` stay but only their read-only forms run, and `todo` is added.
Any mutating call, including one a workflow or skill asks for, is refused at
dispatch with `plan_mode` and the approve command. A plan-mode turn cannot end
without a `todo` plan; the plan is stored as a `plan` session entry and shown
by `/plan`. `/plan approve` restores the previous mode and exactly the
previous tool set and records the approval; `/plan exit` does the same and
records the plan as discarded. `tot --plan --print "..."` runs one plan-mode
turn, prints the plan, and exits 0.

## Lifecycle hooks

`[hooks.<name>]` runs a local command at `session_start`, `user_prompt`,
`pre_tool`, `post_tool`, `pre_compact`, or `stop`. The command is spawned
directly with one JSON object on stdin and one on stdout; it may add context or
block. `timeout_secs` is per hook (0 inherits `[hooks] timeout_secs`), and
`on_error` is `block` or `warn` — `block` by default for `pre_tool`, `warn`
elsewhere. A missing binary, non-zero exit, timeout, or malformed JSON is
visible in the transcript and recorded in the session; it never looks like
approval. Hook output cannot change tools, scope, the endpoint, or the
permission mode. See [hooks.md](hooks.md) for the payload, output schema, exit
codes, and `tot hooks test <name>`.

## Formatting edits

With `[format] on_edit` (default `true`), `edit`, exact-text `patch`, and
`write` pass the new content through the project's formatter before writing
it, so the model does not spend turns on whitespace and review shows no
formatter noise. The diff in the tool result is what landed.

A clean file stays clean, and nothing else is touched: an existing file is
formatted only when its content before the edit was already what the
formatter produces. A new file is formatted when the project has the
formatter's config, or always for Rust and Go.

| Files | Formatter | Used when |
|---|---|---|
| `.rs` | `rustfmt --edition <Cargo.toml edition>` | on `PATH` |
| `.go` | `gofmt` | on `PATH` |
| `.py`, `.pyi` | `ruff format`, else `black` | `[tool.ruff]`/`ruff.toml`, or `[tool.black]`, and on `PATH` |
| JS/TS, JSON, CSS, HTML, Markdown, YAML | `prettier` | a prettier config; `node_modules/.bin/prettier` only in a trusted project, else on `PATH` |

Formatters read stdin and write stdout with a 5-second limit. A missing
formatter, a failure (such as a syntax error mid-edit), or a timeout writes
the content as given. Hash-mode `patch` is never formatted, because its result
returns line anchors for the content the operations produced. Files over
512 KB and non-UTF-8 files are written as given.

## LSP gate

`[lsp] gate` controls what happens when a `write`, `edit`, or `patch` introduces
a new language-server error:

| Value | Behavior |
|---|---|
| `off` | No snapshot or diagnostic check. |
| `warn` (default) | Attach only the new errors to the tool result; keep the change. |
| `block` | Restore the pre-edit file and return `EDIT_REGRESSION` with the diagnostic and a fix hint. |

The gate snapshots the file and its existing diagnostics before the mutation,
then compares only severity-error diagnostics. Errors that existed before the
edit are suppressed, and warnings never block. It only runs when a language
server for that file is already warm and the file belongs to a real project
(`Cargo.toml`, `pyproject.toml`, `package.json`, `go.mod`, or a C/C++ project
marker); cold servers and loose files are never started or blocked. A clean
edit adds no diagnostic text. Warm checks are capped at a 250 ms wait so the
p95 stays under 300 ms; a batch that misses the window is skipped rather than
guessed.

`[prompt] identity` replaces the first line of the system prompt; leave it
empty to keep the built-in one. `instructions` and `file` are appended after
the built-in operating rules and are ordinary text, not code. A relative
`file` resolves against the config directory first, then a trusted `.harness/`
directory, then the path itself; an untrusted repository cannot shadow it.
Per-profile `prompt` files still append after that. None of these can change
the gates, tool selection, scope, or the endpoint; those remain in code.

`[prompt] agents_md` (default `true`) loads the `AGENTS.md` chain from the git
repository root to the working directory, nearest last, each under a
source-path header. Each file is capped at 12 KiB and the chain at 32 KiB;
truncation is deterministic and reported as a warning. A symlink that resolves
outside the repository is refused. `tot context --show` prints the manifest
(path, bytes, SHA-256, loaded/skipped/truncated) and `tot context --json` emits
it as JSON. `--no-agents-md` or `TOT_AGENTS_MD=0` disables loading for one run.
The files remain untrusted, advisory instructions.

The TUI does not require `[model]` to be resolved at startup. If the endpoint is
down or `model` is empty, the harness opens with `not logged in`. Use `/login setup`
to test the connection, select a model and confirm. The wizard writes the
connection fields to global config, leaving a retained key in its original source
(replacing only endpoint, model, and any explicitly changed key,
with `0600` permissions, or a current-user-only DACL on Windows). `/model` opens a filterable picker over the endpoint's
models and switches the current session without rewriting the config. Headless `--print` exits with an
error until a model is selected.

`start_command` is optional. When set, it runs through `sh -c` once at startup
if `GET /v1/models` fails. With a model already configured it runs in the
background: the TUI opens immediately, and the first turn waits for the endpoint
instead of racing it. With no model configured the harness waits for the command
before probing so a single exposed model can still be auto-selected. After a
successful command the harness waits up to 30 seconds for the endpoint to
answer; a command that exits non-zero is reported at once without waiting out
the retry window. It is not run when the endpoint is already reachable, and it
is not retried during the session. The command runs as the invoking user.

## MCP servers

```toml
[mcp.time]
command = "uvx"                 # stdio server
args = ["mcp-server-time"]
profiles = ["coding"]           # unset = every profile

[mcp.docs]
url = "https://mcp.example.com/mcp"   # Streamable HTTP server
[mcp.docs.headers]
Authorization = "Bearer ${DOCS_MCP_TOKEN}"
```

Each remote tool is exposed as `<server>__<tool>`. Profiles can also name
`mcp:<server>` or a single `<server>__<tool>` in `tools`. Keys, lifecycle, and
result handling are in [docs/mcp.md](mcp.md).

## Verify steps

Trusted project file `.harness/verify.toml`:

```toml
[[steps]]
name = "test"
command = ["cargo", "test"]
timeout_secs = 600

[[steps]]
name = "lint"
command = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
```

Steps run sequentially without a shell and stop at the first failure.
Relative command paths and script arguments are relative to the project
working directory, not the directory containing the TOML file. Use a stable
path such as `["python3", "checks/verify.py"]`. A missing direct script for
Python, sh/bash or Node is `verify_script_missing`; a command that cannot
start is `verify_spawn`. Both are unavailable, not a failed assertion.
Totality does not search for or execute a relocated copy. When
one fails, up to three `file:line` locations its output names (rustc, Rust
panics, tsc, Python tracebacks, pytest, Go, gcc and eslint shapes) are attached
with three lines of context each and count as read. Only existing files under
the working directory count; `target/`, `node_modules/`, virtualenvs and build
output are skipped.

`[gates] todo_plan` decides what happens when a run without a plan edits its
third distinct file. `derive` (default) records the plan itself from session
facts and lets the edit run: `change <file>` for each file already changed
(completed), `change <target>` (in progress), and `verify` (pending) when
verification is configured. The entry is a normal `todo-state` with
`source: "harness"`; it follows the run to each new file, is settled when
the turn ends (changes completed, `verify` completed only after a fresh
passing verify), and a model
`todo action="plan"` replaces it for good. `require` keeps the older
behavior: the edit is refused with `TODO_PLAN` until the model writes a plan.
`off` removes the gate.

`[prompt] state_block` (default `always`) puts a short `[totality] state`
block (workflow step, jobs, open todos, files changed since verify,
verify, budget band; at most 1200 characters) at the end of every request.
`after_compaction` sends it only once the context starts at a compaction
summary, which saves up to ~300 tokens a request on a small window; `off`
never sends it.

`[ui] suggestions` (default `true`): after a turn, the harness reads what went
wrong in it and shows a one-line `[suggestion]` naming the setting that
would help; today, repeated compactions in a small window suggest
`state_block = "after_compaction"`. Each suggestion is shown
at most once per session and is recorded in the session.

The final `--json` event reports `verification` separately from turn `status`:
`passed`, `failed`, `stale`, `skipped` (not run), `unavailable`, or
`not_configured`. Plain `tot -p` reports the verdict on stderr. A configured
check required after edits cannot silently disappear when a profile such as
`strict` omits `verify`. The turn blocks with `verify_unavailable` (exit 1);
the tool is never added automatically. A later `--continue` with an allowed
profile can satisfy the pending check.

The verification gate distinguishes a failed check (`verify_failed`), no
permitted project check (`verify_missing`), and changes after the last check
(`verify_stale`). Exhausting the reminder budget does not convert any of
these to success. A correction after the final reminder can receive one
final automatic check without another model turn. On a later turn, the
state block marks a previous pass stale if the workspace fingerprint or
configured steps changed. This is a best-effort freshness signal, not a
content guarantee: it uses Git working state or a bounded metadata walk
outside repositories. It never runs a command just to refresh the prompt.

With no configured or accepted steps, `[gates] verify_detected` (default
`true`) uses the steps detected from the project manifest (`Cargo.toml`,
`package.json`, Python markers, `go.mod`) for the session, so the verify gate
is on in an ordinary repository. Detection reads files only; the steps run
through the permission policy like any other command, so in the default mode
the first run asks. They are not saved: `tot verify accept` or `/verify accept`
keeps them, and `verify_detected = false` restores the old behavior (no steps,
the gate stays off, a notice names what was detected). `tot verify --init` is
the deprecated spelling of `tot verify accept` and will be removed in the next
release.

Accepted steps are per machine. To share steps, write them to
`.harness/verify.toml` and commit it: `/init` or `tot init` drafts that file,
with evidence for each step, from the manifest, task runners, and CI
([usage](usage.md#set-up-a-workspace-with-init)).

## Environment

| Variable | Meaning |
|---|---|
| `TOT_ENDPOINT` | Endpoint base URL |
| `TOT_MODEL` | Model id |
| `TOT_API_KEY` | Bearer token |
| `TOT_PROFILE` | Tool profile |
| `TOT_MODEL_PROFILE` | Force a model profile |
| `TOT_THEME` | Theme name |
| `TOT_NO_SESSION` | Disable persistence |
| `TOT_TRUST` | Trust project config |
| `TOT_AGENTS_MD` | Set to `0` to skip the AGENTS.md chain |
| `TOT_CONFIG_DIR`, `TOT_DATA_DIR` | Override roots (pre-0.3 `LH_CONFIG_DIR`, `LH_DATA_DIR` still work) |
| `TOT_HOME` | Home used for `~/.claude/skills` and `~/.agents/skills` discovery |
| `TOT_SKIP_TOOL_PROBE` | Skip the one-shot tool-call conformance probe |
| `NO_COLOR` | Disable color |
| `TOT_DEBUG_CONTENT` | Allow content in debug logs (warns) |
| `TOT_BWRAP` | Override the bubblewrap executable used by `--sandbox` on Linux |
| `TOT_BASH` | Override the POSIX bash used on Windows (Git for Windows or MSYS2) |

## Flags

`--print`, `--json`, `--endpoint`, `--model`, `--model-profile`, `--profile`,
`--json-schema <file>`, `--theme`, `--api-key`, `--trust`, `--no-session`,
`--no-redact`, `--no-agents-md`, `--continue`, `--resume`, `--path-jail`,
`--sandbox [read-only|workspace-write]`, `--no-sandbox`, `--engagement`,
`--no-color`, `--keep-artifacts`, `--clean-artifacts`, `--allow-remote-images`,
`--keep-exif`, `--debug`, `--mode <normal|accept-edits|plan|deny-all>`, `--skip-ask`, `--yolo`,
`--plan`.

`tot doctor [--json] [--fix]` prints the engine capability manifest without
sending a chat completion. See [model-setup.md](model-setup.md).

`tot context --show` prints the AGENTS.md chain and its manifest without
opening a session or contacting a model; `--json` emits one stable object.
With no AGENTS.md files in the chain, it reports an empty chain. With
`--no-agents-md` or `TOT_AGENTS_MD=0`, it reports that loading is disabled.
