# Model setup

Totality speaks the OpenAI chat-completions API. It does not download
models or start servers.

## Login and model selection

### Connect inside the harness

On a fresh installation, open **Settings → Model → Connect a provider**, or type
`/login setup`. No configuration file is required. Enter the server URL and,
if it requires a key, use the **masked credential field**. Test the connection,
choose a model and review the destination. Testing only lists models; it does
not send a prompt. Use HTTPS for a remote endpoint that needs a key. **Back** is selected by default;
**Connect and save** applies the choice. Canceling keeps the old configuration.

If `GET /v1/models` is unsupported (404/405/501) or returns an empty list,
the setup offers an explicitly **unverified** manual model ID. Authentication
errors, unreachable servers and malformed responses require a retry instead.
`/login` by itself shows connection status without changing it. `/model` opens
a filterable picker for the current endpoint; selecting a model there changes
only the current session. The guided connection saves a default without
replacing engine or model profiles. A retained key stays in its original
source; the wizard does not copy an environment or project key into global settings. CLI,
environment or trusted-project overrides can still take precedence at launch.

### Advanced: positional login

The positional form remains supported for existing workflows. Use guided
setup rather than typing a credential into the chat. For example:

```text
/login http://127.0.0.1:8080             auto-select the endpoint's only model
/login http://127.0.0.1:8080 qwen3       choose a model
/login https://example.org/v1 model -   explicitly clear the saved key
```

`/help login` documents the full positional syntax. It verifies the model
against the endpoint's listing; use the guided, unverified option if that
listing is unsupported. Headless clients can still use `--endpoint`, `--model`,
`TOT_ENDPOINT` and `TOT_MODEL`.

### Concurrent connection edits

Endpoint and key changes compare the saved global credential destinations and
trusted-project/environment overrides before and during the short config
transaction. A stale edit is rejected rather than saved under a different URL.
Reset also refuses to erase a different destination’s nonempty saved key.
Explicitly reconnect before clearing it; the guided connection can replace a
confirmed endpoint and credential together.
Provider preparation does not hold the config lock. In a Settings credential
field, Esc cancels an in-flight check and keeps the draft; retry explicitly.
A retained key remains in its source. A key rotated elsewhere on the same
endpoint can differ from the one in this running session; reconnect before
relying on the newly saved credential. External file editors do not cooperate
with Totality's sidecar lock, so avoid editing the same file concurrently.

## llama.cpp

Tool calling requires the Jinja chat template:

```sh
llama-server -m model.gguf --ctx-size 65536 --jinja --port 8080
```

If tools are rejected, the harness names `--jinja` in the error. It does not
silently drop tools and become a chat client.

Optional probes: `GET /props` (real context window, chat template) and
`POST /tokenize` (exact token counts). `--ctx-size` must be at least as large as
the model profile's `context_window`, or the provider rejects long prompts.

## Ollama

```sh
ollama serve
ollama pull qwen3
tot --endpoint http://127.0.0.1:11434 --model qwen3
```

`GET /api/show` supplies the model context length. Tool calling needs a recent
Ollama and a tool-capable model.

Ollama's default context is small (2k to 4k tokens depending on version) and it
truncates longer prompts from the front without an error, which drops the
system prompt and tool definitions. The harness detects this from the usage
report, works inside the smaller window, and tells you; the fix is a larger
context on the server:

```sh
OLLAMA_CONTEXT_LENGTH=32768 ollama serve
```

or `PARAMETER num_ctx 32768` in a Modelfile.

## vLLM

```sh
vllm serve <model> --enable-auto-tool-choice --tool-call-parser <parser>
tot --endpoint http://127.0.0.1:8000 --model <model>
```

Without both flags the server rejects tool definitions; the harness reports the
flags to add.

## LM Studio

Enable the local server and load a model. Use its `/v1` base URL if it is not
`http://127.0.0.1:8080`.

## A tailnet or another machine

Point `[model] endpoint` at the host, with or without the `/v1` suffix:

```toml
[model]
endpoint = "http://model-host:8088/v1"
model = "my-model"      # or "" to auto-select when /v1/models has one entry

[model_profile.remote]
match = ["my-model"]
context_window = 131072
tool_mode = "native"
reasoning_field = "reasoning_content"
```

The harness sends chat requests to `<endpoint>/v1/chat/completions` without
doubling an existing `/v1`, and keeps root probes (`/props`, `/tokenize`,
`/api/show`) on the server root. Non-local endpoints are allowed but print a
warning because prompts and tool output leave the machine; over a tailnet they
still leave the local host.

## Model profiles

Model quirks belong in TOML, not code:

```toml
[model_profile.gemma3]
context_window = 32768
strip_reasoning = true
tool_mode = "repair"        # native | repair | auto
```

- `tool_mode` decides what happens when a reply has no native tool call:
  `repair` and `auto` look for calls the model wrote as text and run them;
  `native` trusts the server's tool parser and treats such text as the answer.
  Recognized text formats: `<tool_call>` blocks (Hermes/Qwen JSON, Qwen3-Coder
  `<function=...><parameter=...>` XML, GLM `<arg_key>`/`<arg_value>`), bare
  `<function=name>` blocks, Mistral `[TOOL_CALLS]`, Llama `<|python_tag|>`,
  Gemma `tool_code` blocks, and fenced or bare JSON call objects. Fenced and
  bare JSON count only when they name an active tool and end the reply, so
  example JSON in an explanation is left alone. The first recovery in a turn
  prints a notice; if it keeps appearing, enable native tool calling on the
  server.
- `context_window` sets the prompt budget when probes are unavailable.
- `strip_reasoning` (default `true`) controls retention. Reasoning always
  streams live to the reasoning pane (Ctrl+T); with `true` it is dropped before
  the assistant entry is written, so session files stay small and a resumed
  session has no reasoning to replay. Set `false` to persist it and see it
  again in Ctrl+T after `--continue`. Reasoning is never sent back to the
  provider. `<think>`/`<thinking>` blocks that arrive in
  content (a server without a reasoning parser) are moved to reasoning, as is
  text before a lone `</think>` from templates that open the block in the
  prompt.
- `reasoning_field` names the streaming field to prefer. The decoder then
  falls back in this order: `reasoning_content`, `reasoning`, `thinking`
  (Ollama). Any other value prints a startup warning naming the accepted
  fields and the default order is used.
- Inline reasoning is normalized into the same stream as the reasoning
  fields: `<think>`/`<thinking>` blocks, text before a lone `</think>`, and
  gpt-oss harmony `<|channel|>analysis<|message|>…<|end|>` messages (the
  `<|channel|>final<|message|>` text becomes the answer). Assistant content is
  stripped of these blocks again when the context is assembled, so a session
  written by an older build cannot replay chain-of-thought into the prompt.
- `thinking = "auto" | "on" | "off"` (default `auto`) decides whether the model
  thinks. When the resolved policy is off, the table in `thinking_control` is
  deep-merged into `extra_body`; the engine's own switch goes there:

  ```toml
  [model_profile.qwen3]
  thinking = "auto"
  thinking_breaks_tools = true
  thinking_control = { chat_template_kwargs = { enable_thinking = false } }  # vLLM, SGLang, llama.cpp --jinja
  # thinking_control = { think = false }                                     # Ollama
  ```

  `auto` turns thinking off only when tools are active and
  `thinking_breaks_tools = true` (models documented to call tools only in
  non-thinking mode). `thinking = "off"` with no `thinking_control` refuses
  the turn with a `thinking_policy` error naming the key, instead of sending a
  request that silently keeps thinking.
- A reply with reasoning but no text and no tool call is not treated as an
  answer: the TUI shows a `reasoning_only` warning and the loop retries once
  with an empty-response nudge. Repeats usually mean the server's reasoning
  parser swallowed the answer or the tool call.
- `stop` adds stop sequences.
- `temperature`, `top_p`, `min_p`, `repeat_penalty`, `dry_multiplier`,
  `dry_base`, `xtc_probability`, and `seed` are per-model samplers. Each one
  overrides the same global `[model]` value. The bundled presets are
  `qwen-coding`, `gemma-chat`, and `glm-agent`; `model_profile = "auto"`
  applies one from the model name, `/model <name> <preset>` pins one for the
  session, and `--model-profile <name>` selects one at startup. Only fields
  the engine accepts are sent: `min_p` is omitted for Ollama, DRY/XTC only go
  to llama.cpp and KoboldCpp, and `tot doctor` warns about each omitted field.
  Set `[model] engine` when a gateway hides the real server.
- `extra_body` merges server-specific fields into every request, for example
  `chat_template_kwargs`.
- `parallel_tool_calls` is recorded for compatibility; tools run sequentially.

## Structured output

Point `[model] response_schema` at a JSON Schema file, or pass `--json-schema
<file>` for one run:

```toml
[model]
response_schema = "schemas/reply.json"
```

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["answer"],
  "properties": {
    "answer": {"type": "string", "minLength": 1}
  }
}
```

The adapter validates the schema before sending: `oneOf`, `anyOf`, `allOf`,
`patternProperties`, remote refs, recursive refs, `not`, conditionals, and
unknown keywords are refused with the keyword named. Local non-recursive
`$ref`s under `$defs`/`definitions` work.

Each engine gets its own dialect: GBNF for llama.cpp, `structured_outputs` for
vLLM, `response_format` for SGLang/Ollama/LM Studio, and
`/api/extra/json_to_grammar` for KoboldCpp. MLX, TabbyAPI, and an unidentified
engine have no grammar backend; the harness says so, writes the schema into the
prompt, validates every reply, and repairs mismatches. After three failed
repairs the turn ends with `structured_output`; an invalid document is never
returned as the final answer.

A strict response format is refused together with `tools[]` on engines that do
not support both (llama.cpp, Ollama, LM Studio, TabbyAPI, MLX, generic). Remove
the tools for that run or remove the schema. `tot doctor` reports the detected
`structured_output` dialect (`json_schema`, `grammar`, `none`, or `unknown`).

## Context and token accounting

Reasoning tokens are reported separately in the header meter (`think N`):
the server's `usage.completion_tokens_details.reasoning_tokens` when present,
otherwise an estimate from the reasoning text with the calibrated
characters-per-token ratio. The headless `--json` `usage` event carries the
same `reasoning_tokens` field.

An engine can report three different context sizes, and they are not
interchangeable:

- **trained** — the model's trained maximum (`n_ctx_train`, LM Studio's
  `max_context_length`). Usually the largest number.
- **allocated** — what the server reserved (`--ctx-size`, `num_ctx`,
  `max_model_len`, `OLLAMA_CONTEXT_LENGTH`).
- **per-slot** — what one request may use when the server splits the
  allocation across parallel slots (`--parallel`, llama.cpp `/slots`).

The harness budgets against the smallest reported value:
`effective = min(trained, allocated, per_slot)`. With `llama-server --parallel
2 --ctx-size 8192`, `/props` reports 4096 per slot, so the effective window is
4096, not 8192. With Ollama, the trained maximum can be 131072 while the served
runner was allocated 4096; the effective window is 4096. When nothing is
reported the harness falls back to configuration, never to a fabricated value.
The one exception is Ollama's documented historical default: if Ollama is
detected with neither a loaded runner context nor a `num_ctx` parameter, the
harness assumes 4096 and says so (with the `OLLAMA_CONTEXT_LENGTH` fix) instead
of silently truncating prompts.

The session header records all four values (`trained`, `allocated`, `per_slot`,
`effective`) and the source of each probe, so a later session can explain why a
window was chosen. Older session files without that field load unchanged.

```
usable_prompt = effective_window - max_output_tokens - safety_margin
```

`max_output_tokens` is capped at a quarter of the window (a 4096-token server
reserves 1024 for output). On a thinking model — `thinking = "on"`, a
configured `reasoning_field`, or a reply that reported `reasoning_tokens` — the
reservation is raised automatically to `min(window / 4, 32768)`, because
reasoning counts against the same cap. A `length` stop retries once with double
the cap (and once with `thinking_control` applied) before the model is nudged.
`tot doctor` prints the effective value as `output: N tokens (…)`, and the
session header records it. The safety margin is 5% of the window, minimum 512
tokens. Compaction starts at
80% of the usable prompt, or when the provider returns a context-length error.
Prompt token counts from `usage` correct the character-based estimate after each
call; `/tokenize` calibrates it when available.

### Prefix cache and speed

The prompt is assembled append-only: system prompt, then history in order, with
the volatile state block last. Between compactions each call shares its whole
prefix with the previous one, so engines with prompt caching (llama.cpp by
default, vLLM with `--enable-prefix-caching`) only process the new tail.
Compaction rewrites history once and costs one full prompt pass.

The header shows generation speed and, when the engine reports it, the share of
the prompt served from cache (`31 tok/s · cache 94%`). The debug panel (`/debug`)
adds prompt processing time and time to first token for the last call. Sources:
`usage.prompt_tokens_details.cached_tokens` (vLLM, newer llama.cpp) or
llama.cpp's `timings`; time to first token is measured by the harness and works
with every engine. All of it is stored with each reply in the session file. A
low cache share between compactions means something else is evicting the
cache: another client on the same llama.cpp slot, or too few `--parallel`
slots.

## Checking the engine: `tot doctor`

`tot doctor` fingerprints the configured engine from metadata endpoints only.
It never sends a chat completion and never loads a model. It prints the
manifest below; `tot doctor --json` prints the same manifest as stable, pretty
JSON. Fix lines name the exact server flag to change.

Probes are tried in this order and stop at the first match:

1. llama.cpp `GET /props`
2. Ollama `POST /api/show`
3. vLLM: `max_model_len` in the selected `/v1/models` entry and `GET /health`
4. SGLang `GET /server_info`
5. LM Studio `GET /api/v1/models`
6. KoboldCpp `GET /api/extra/version`
7. TabbyAPI `GET /v1/model`
8. `generic` — conservative defaults, with every failed probe listed

`POST /tokenize` is probed last to record whether exact token counts are
available. A manifest is cached per `(API base, model, build)` under the data
directory.

### Tool-call conformance probe

Selecting a model (or switching models) sends one tiny, forced tool call with a
one-field schema and classifies the result as `native_ok`, `prose_fallback`,
`rejected_400`, `tools_dropped`, or `empty_call`. A known-good result is cached
per `(API base, model, build)` and skipped next time; a failed classification is
retried on the next start because server flags change. `tot doctor` only reads
the cached result and never sends a chat completion itself.

Anything other than `native_ok` switches the effective mode to `repair` and
records a warning; the system prompt then names the `<tool_call>` JSON block
the repair layer executes. A server that rejects tool definitions
(`rejected_400`) also stops receiving them, so the next request is not rejected
the same way. The chosen mode appears as `tool_probe` in `tot doctor`, as a
`tool-probe` custom entry in the session, and as `tools:native`/`tools:repair`
in the TUI header. Set `TOT_SKIP_TOOL_PROBE=1` to skip the probe (diagnostics and
scripted tests).

### Manifest fields

| Field | Meaning |
|---|---|
| `engine` | `llama.cpp`, `ollama`, `vllm`, `sglang`, `lmstudio`, `koboldcpp`, `tabbyapi`, or `generic`. |
| `build` | Server build/version string when reported. |
| `model` | The selected model id. |
| `context` | `trained`, `allocated`, `per_slot`, `effective`, plus `trained_source`, `allocated_source`, `per_slot_source`. `effective` is zero when nothing was reported. |
| `tool_dialect` | `native`, `repair`, `none`, or `unknown`, from server metadata (Ollama capabilities, llama.cpp chat template). |
| `tool_parser` | Parser name the server reports, if any. |
| `tool_probe` | Last forced-tool conformance result (`native_ok`, `prose_fallback`, `rejected_400`, `tools_dropped`, `empty_call`), its effective `mode`, model, build, message, and check time; `null` when none is cached. |
| `reasoning_field` | Streaming reasoning field the server reports, if any. |
| `structured_output` | `json_schema`, `grammar`, `none`, or `unknown`, from the engine fingerprint: llama.cpp/KoboldCpp report `grammar`, vLLM/SGLang/Ollama/LM Studio `json_schema`, MLX/TabbyAPI `none`. |
| `cache_mode` | Engine cache mode, if reported (for example TabbyAPI's `cache_mode`). |
| `slots` | Parallel slot count, if reported (llama.cpp `/props`). |
| `tokenizer_route` | `"/tokenize"` when exact tokenization works, else `null`. |
| `embeddings` / `rerank` | `true` only when the engine's metadata says so. |
| `probes_ok` | Metadata probes that answered. |
| `probes_failed` | Metadata probes that failed or did not identify an engine. |
| `warnings` | Context mismatch, Ollama default, unknown tool support, unrecognized engine. |
| `fixes` | Exact commands or config changes; `tot doctor --fix` prints them after the manifest. When the configured window is larger than the server's effective window, the first line names the flag that raises the server limit. |

### `--json` schema

```json
{
  "engine": "llama.cpp",
  "build": "b6040",
  "model": "qwen3",
  "context": {
    "trained": 131072,
    "allocated": 8192,
    "per_slot": 4096,
    "effective": 4096,
    "trained_source": "/v1/models meta.n_ctx_train",
    "allocated_source": "llama.cpp /props n_ctx × slots",
    "per_slot_source": "llama.cpp /props n_ctx (per slot)"
  },
  "tool_dialect": "native",
  "tool_parser": null,
  "tool_probe": null,
  "reasoning_field": null,
  "structured_output": "unknown",
  "cache_mode": null,
  "slots": 2,
  "tokenizer_route": "/tokenize",
  "embeddings": false,
  "rerank": false,
  "probes_ok": ["llama.cpp /props", "POST /tokenize"],
  "probes_failed": [],
  "warnings": [
    "configured context_window 65536 exceeds the server's effective window 4096; prompts will be clamped to the server limit"
  ],
  "fixes": [
    "llama.cpp --ctx-size 65536 (or raise the profile's context_window to the server limit)",
    "llama.cpp: llama-server -m <model> --jinja --ctx-size 65536 --port 8080"
  ]
}
```

Optional values are `null` rather than omitted, and every field is always
present, so the JSON can be consumed by scripts. `context.effective == 0` means
the server reported nothing; the harness falls back to the configured
`context_window`.

## Troubleshooting

- **`tools` rejected (400)**: enable native tool calling (`--jinja`, vLLM flags).
- **`stream_options` rejected**: the harness retries once without it.
- **llama.cpp did not wake**: when `/props` reports `is_sleeping`, Totality
  wakes the selected model with an empty `/tokenize` request. This runs no
  inference and has a separate `[model] cold_start_timeout_secs` budget
  (180 seconds by default). First-token and stream timeouts still apply
  to the completion after wake. Other engines are unchanged.
- **no first token**: the server may be loading the model. Raise
  `first_token_timeout_secs` or retry.
- **context too small**: raise the engine context or set
  `[model] context_window`; `/compact` forces a deterministic summary.
- **model not found**: `/model` lists installed models; switch with
  `/model <name>` or open `/login setup` to change providers.
- **not logged in**: start the inference server, then use `/login setup`; headless
  `--print` needs `--model` or a configured model.
- **checked edits show no diagnostics**: install the language server for the
  file type and open it inside a project with a marker (`Cargo.toml`,
  `pyproject.toml`, `package.json`, `go.mod`, `compile_commands.json`). Loose
  files and cold servers are skipped rather than failing an edit. A failed
  automatic start is remembered for the session; call `lsp` with
  `action="diagnostics"` once to warm the server and re-enable automatic checks.
- **reasoning shows nothing**: the model may not emit a reasoning field; set
  `reasoning_field` for that server.
- **"recovered N tool call(s) the model wrote as text"**: the server is not
  parsing tool calls. Start llama.cpp with `--jinja` (and a template that
  supports tools), use a tool-capable Ollama model, or start vLLM with
  `--enable-auto-tool-choice --tool-call-parser <parser>`. The harness keeps
  working meanwhile.
- **"server silently truncated the prompt"**: the engine's context is smaller
  than the prompt. Raise it (`OLLAMA_CONTEXT_LENGTH`, Modelfile `num_ctx`,
  llama.cpp `-c`). Until then the harness compacts to the observed window.
- **"output token limit"**: a reply was cut at the effective output
  reservation (default 4096; `min(window/4, 32768)` for a thinking model). The
  first cut retries with a larger reservation, the next with thinking off when
  the profile has a `thinking_control`; after that a cut tool call is not run
  and the model is asked for smaller calls. If the output-recovery allowance
  runs out with an empty reply the turn ends as a budget stop, never `Done`;
  raise `[model] max_output_tokens` if it repeats.
- **"repetition guard"**: the model fell into a loop and was stopped early:
  an exact loop in either stream, or a near-loop in reasoning (the last 600
  words reuse almost the same word trigrams). Apply a sampler preset (`qwen-coding`, `gemma-chat`, `glm-agent`),
  lower `temperature`, or set `min_p`/`repeat_penalty`/DRY values in the model
  profile. `tot doctor` reports fields the engine omits.
