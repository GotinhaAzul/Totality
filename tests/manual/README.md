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
