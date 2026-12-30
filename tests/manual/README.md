# Live OpenRouter smoke

Build the candidate (`cargo build --locked`), then run:

```sh
python3 tests/manual/openrouter_smoke.py --tot target/debug/tot
```

Enter an OpenRouter key at the hidden prompt or inject `OPENROUTER_API_KEY`
from a secret manager. Never pass it as a CLI argument. The model and HTTPS
endpoint are fixed to the free Muse Ember 1.1 route. The smoke runs only in a
temporary synthetic workspace, exposing read, edit and a single fixed Git
verification; it does not publish anything or use your usual Totality config.
The first CLI run edits a file and must be blocked by a failing verification.
The second uses `--continue`, fixes the file and must finish with a fresh
passing verification. The JSON report is safe to share; it contains statuses,
file/proof assertions and aggregated usage, not prompts, replies or secrets.

Within each turn, the warm cache percentage is the sum of reported cached
tokens divided by the sum of corresponding prompt tokens after the first
response. Missing metrics stay missing. This smoke is not a 99% target
benchmark: two short turns and server-side routing/eviction can determine the
result. A cache A/B needs the same provider route, model, task history, prompt
template, and a completed workload, and should report that ratio together
with latency and task success.

`TOT_TRACE_PROMPT_PREFIX=1` enables the metadata-only diagnostic in the
Totality log: count of equal leading wire messages and whether tools changed.
It does not log fingerprints or message bodies, and it does not show what
the provider actually cached. Do not add `--debug` simply to use this trace.

# Behavior against the last release

CI checks what the code does. It cannot tell that a model now needs more calls,
or that more of its calls are refused, after a prompt, schema or compaction
change. Before tagging, compare the candidate with the last release:

```sh
python3 tests/manual/compare_behavior.py run v0.7.0 main \
  --suite ~/benchmark --model MODEL --tasks A,B,C,D,E,F --window 32768 \
  --out /tmp/behavior-v0.7.1
```

It builds both refs, runs every task on both builds one at a time in
alternating order, and writes `report.md` with the commit of each build. Run it
again with the same `--out` to resume. To compare result folders you already
have, use `compare_behavior.py report BASE_DIR CANDIDATE_DIR`.

**Reading it.** Each row is a mean per run with an interval for the change. A
row is flagged only when its interval excludes zero; the intervals are widened
so that a build compared with itself is flagged about 1 time in 20. Any row
that got worse makes the report `WORSE`, even if the score went up. "No clear
difference" means this many runs could not show one, not that there is none:
add tasks or rounds. Use at least two rounds and tasks that edit files. Include
a small window, since `short_tool_schemas = "auto"` changes behavior there.

The result is advisory. The script exits 0 whatever it finds.

**The suite** is any folder with a `runner/run.py` that accepts `--model`,
`--ids`, `--rounds`, `--out`, `--no-score` and, if you pass it, `--window`; runs
the binary named by `TOT_BIN`; skips rounds that already have a result; and
writes one `<run>/result.json` per task and round with `id`, `round`, `score`
(0 to 1), `status`, `tool_calls`, `tool_errors`, `caught.policy` (refusals by
code) and `tokens.prompt`. Totality does not ship one.


### Settings PTY regression

Run `python3 -m pip install pyte==0.8.2` in a disposable virtual environment,
then `cargo build --locked --bin tot` and
`python3 tests/manual/settings_pty.py target/debug/tot`. The test exercises
the actual CLI in Classic and acknowledged native TSP, using only a
temporary config and a loopback fixture. It checks device Auto choices,
click/keyboard, validation, cancel, save and restart; it does not open
an audio device or require physical devices. The Ubuntu CI lane runs it
against the text-only build.


For native Linux device enumeration, build with
`cargo build --locked --features omni-audio --bin tot` and run
`python3 tests/manual/settings_device_pty.py target/debug/tot`.
This lane uses a private ALSA configuration with null PCM endpoints: it
selects the names actually enumerated by CPAL, saves both directions,
removes those endpoints, and restarts to verify unavailable names are
reported and preserved. It does not start capture or playback, use physical
devices, or modify system ALSA settings. Linux native-audio CI runs it.

### Live vision consent and producer lifetime (Linux native)

`python3 tests/manual/live_vision_pty.py target/debug/tot` requires
`pyte==0.8.2`, `aiohttp==3.11.13`, FFmpeg, and a build with `omni-audio`.
It uses actual CLI keyboard input, Classic PTY cells and native Tern TSP
frames with withheld acknowledgements. A scripted loopback FC endpoint
and a private FFmpeg executable intercept the X11 command, with no display,
camera, or physical audio device available. The producer is held before its
first frame, emits an invalid frame, or executes real FFmpeg with lavfi.
The test checks fresh visible consent, cancellation and exact child reaping;
it does not claim physical-device capture or model qualification.

### Global collections editor (Classic and native Tern)

Run `python tests/manual/settings_collections_pty.py target/debug/tot` in the
same test environment as `settings_pty.py` (Python 3.11+, pyte 0.8.2). This
drives **Settings → Files → Manage collections**, stages and cancels a masked
hook change, verifies review-before-save and stale-write rejection, restarts
the real CLI and removes the saved profile. All sources and services are local
fixtures; the test asserts that the inactive MCP server was never contacted.

### Concurrent credential destination transactions

Run `python3 tests/manual/settings_credential_cas.py target/debug/tot` on Linux
with the existing pinned pyte dependency. Two real Classic or Tern processes
share one disposable global file but have independent homes and data directories.
A third launch proves the persisted model destination with loopback HTTP. Tests
cover stale model/vision/Omni key drafts, a held provider rebuild racing a second
field save, stale reset, Esc and Ctrl+C cancellation/retry, and the guided
provider's tested snapshot.
Only fixture keys and loopback endpoints are used; no physical media or model
weights. `--expect-red` is a separate predecessor control for the original
model key leak, not part of the green CI run.
