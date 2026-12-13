#!/usr/bin/env python3
"""Sample real Totality wire/cache around an automatically observed compaction."""
import getpass
import json
import os
from pathlib import Path
import random
import re
import shutil
import hashlib
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request

MODEL = "meta/muse-ember-1.1:free"
ENDPOINT = "https://openrouter.ai/api/v1"
ROUTE = "meta"
CONFIG = """
[model]
engine = "generic"
context_window = 10000
max_output_tokens = 192
request_timeout_secs = 35
first_token_timeout_secs = 20
stream_idle_timeout_secs = 20
temperature = 0.0

[profile.cache-study]
tools = ["read"]
model_profile = "cache-study"

[model_profile.cache-study]
context_window = 10000
tool_mode = "native"
extra_body = { provider = { only = ["meta"], allow_fallbacks = false } }

[budgets]
max_model_calls = 3
max_wall_minutes = 1
"""
TRACE = re.compile(
    r"common_messages=(\d+) previous_messages=(\d+) current_messages=(\d+)"
    r" tools_changed=(true|false) had_previous=(true|false)"
)


def payload(seed, count):
    r = random.Random(seed)
    adjectives = ["amber", "indigo", "linen", "cedar", "opal", "ivory", "slate", "glass"]
    nouns = ["ledger", "spool", "lantern", "drawer", "frame", "bracket", "panel", "casing"]
    return "\n".join(
        f"Workshop record {i:04}: {r.choice(adjectives)} {r.choice(nouns)}, batch {r.randrange(100, 1000)}, inspection clear."
        for i in range(count)
    )


def read_trace(path):
    if not path.exists():
        return []
    return [
        {"common": int(common), "previous": int(before), "current": int(after),
         "tools_changed": tools == "true", "had_previous": previous == "true"}
        for common, before, after, tools, previous in TRACE.findall(
            path.read_text(encoding="utf-8", errors="replace")
        )
    ]


def safe_code(event):
    code = event.get("code")
    return code if isinstance(code, str) and re.fullmatch(r"[A-Za-z0-9_]{1,64}", code) else "unclassified"


def totals(turns):
    records = [m for turn in turns for m in turn["usage"]]
    measured = [m for m in records if isinstance(m["cached"], int)
                and isinstance(m["prompt"], int) and m["prompt"] > 0]
    cached = sum(m["cached"] for m in measured)
    prompt = sum(m["prompt"] for m in measured)
    return {"samples": len(measured), "without_cache_metric": len(records) - len(measured),
            "cached": cached, "prompt": prompt,
            "weighted_pct": round(100 * cached / prompt, 2) if prompt else None}


def run(binary):
    arm = os.environ.get("EMBER_AB_ARM", "baseline")
    if arm not in {"baseline", "stable-system"}:
        raise ValueError("Unknown comparison arm")
    nonce = os.environ.get("GITHUB_SHA", "local-test")[:12] + "-" + arm
    data_seed = int.from_bytes(hashlib.sha256(nonce.encode()).digest()[:4], "big")
    key = os.environ.get("OPENROUTER_API_KEY") or getpass.getpass("OpenRouter API key (hidden): ")
    if not key.strip():
        raise SystemExit("Missing key")
    with tempfile.TemporaryDirectory(prefix="tot-muse-cache-") as tmp:
        root = Path(tmp)
        cfg = root / "config"
        cfg.mkdir()
        data = root / "data"
        fixture = root / "fixture"
        fixture.mkdir()
        (cfg / "config.toml").write_text(CONFIG, encoding="utf-8")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("TOT_", "LH_"))
               and k != "OPENROUTER_API_KEY"}
        env.update(TOT_API_KEY=key, TOT_HOME=str(root), TOT_CONFIG_DIR=str(cfg),
                   TOT_DATA_DIR=str(data), TOT_TRACE_PROMPT_PREFIX="1")
        if arm == "stable-system":
            env["TOT_COMPACTION_SUMMARY_IN_USER"] = "1"
        command = [binary, "--endpoint", ENDPOINT, "--model", MODEL,
                   "--profile", "cache-study", "--path-jail", "--no-agents-md", "serve"]
        with subprocess.Popen(command, cwd=fixture, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True) as proc:
            try:
                line = proc.stdout.readline()
                ready = json.loads(line)
                address = ready["listening"]
                if not address.startswith("http://127.0.0.1:"):
                    raise RuntimeError("Expected loopback Totality server")
                token = Path(ready["token_file"]).read_text(encoding="utf-8").strip()

                def request(path, body=None):
                    return urllib.request.urlopen(urllib.request.Request(
                        address + path,
                        data=None if body is None else json.dumps(body).encode(),
                        headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
                    ), timeout=52)

                with request("/v1/sessions", {"permission_mode": "deny-all"}) as response:
                    sid = json.load(response)["id"]

                turns = []
                def turn(label, prompt, expected):
                    entrypoint = f"/v1/sessions/{sid}"
                    with request(entrypoint + "/turns", {"prompt": prompt}) as response:
                        after = json.load(response)["after"]
                    out = {"phase": label, "status": None, "compactions": [],
                           "usage": [], "errors": [], "expected_answer": False}
                    accepted = ""
                    with request(entrypoint + f"/events?after={after}") as response:
                        for line in response:
                            if not line.startswith(b"data:"):
                                continue
                            event = json.loads(line[5:])
                            kind = event["type"]
                            if kind == "compacted":
                                out["compactions"].append(event["tokens_before"])
                            elif kind == "usage":
                                out["usage"].append({
                                    "prompt": event.get("prompt_tokens"), "cached": event.get("cached_tokens"),
                                    "ttft_ms": event.get("first_token_ms"),
                                })
                            elif kind == "error":
                                out["errors"].append(safe_code(event))
                            elif kind == "text":
                                accepted += event["text"]
                            elif kind == "discard":
                                count = event["chars"]
                                if count:
                                    accepted = accepted[:-count]
                            elif kind == "done":
                                out["status"] = event["status"]
                                break
                    out["expected_answer"] = accepted.strip() == expected
                    turns.append(out)
                    return out

                # Short follow-ups measure a long, unchanged prefix without
                # hiding the boundary in an average. Only synthetic data leaves the runner.
                code = "MAPLE-731"
                seed = f"Calibration code is MAPLE-731. Fixture run {nonce}. Store the code for later. Reply only ACK.\n\n" + payload(data_seed, 215)
                check = "From this session, answer with just the calibration code. No tools."
                ok = turn("cold_seed", seed, "ACK")["status"] == "Done"
                for _ in range(4):
                    if not ok or any(t["compactions"] for t in turns):
                        break
                    ok = turn("pre_warm", check, code)["status"] == "Done"
                for i in range(6):
                    if not ok or any(t["compactions"] for t in turns):
                        break
                    note = "Calibration code remains MAPLE-731. Keep it. Reply only ACK.\n\n" + payload(data_seed + i + 1, 95)
                    ok = turn("fill_to_boundary", note, "ACK")["status"] == "Done"
                if ok and any(t["compactions"] for t in turns):
                    for _ in range(4):
                        if not ok:
                            break
                        ok = turn("post_warm", check, code)["status"] == "Done"

                first_boundary = next((i for i, t in enumerate(turns) if t["compactions"]), None)
                report = {
                    "arm": arm, "model": MODEL, "provider_allowlist": [ROUTE], "provider_fallback": False,
                    "pre_warm": totals([t for t in turns if t["phase"] == "pre_warm" and not t["compactions"]]),
                    "compaction_boundary": totals([] if first_boundary is None else [turns[first_boundary]]),
                    "post_warm": totals([t for t in turns if t["phase"] == "post_warm" and not t["compactions"]]),
                    "turns": turns,
                    "wire_prefix": read_trace(data / "totality.log"),
                    "completed_plan": bool(ok and first_boundary is not None
                                           and sum(t["phase"] == "post_warm" for t in turns) == 4),
                }
                print("EMBER_CACHE_REPORT_BEGIN")
                print(json.dumps(report, separators=(",", ":")))
                print("EMBER_CACHE_REPORT_END")
                return 0 if report["completed_plan"] else 1
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()


if __name__ == "__main__":
    target = shutil.which(sys.argv[1] if len(sys.argv) > 1 else "tot")
    if not target:
        sys.exit("Totality binary not found")
    try:
        sys.exit(run(str(Path(target).resolve())))
    except (OSError, ValueError, KeyError, RuntimeError) as exc:
        sys.exit(f"Study could not finish: {type(exc).__name__}")
