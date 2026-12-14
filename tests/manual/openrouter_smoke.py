#!/usr/bin/env python3
"""Exercise a real, zero-price OpenRouter route through Totality's CLI."""
import argparse
import getpass
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


MODEL = "meta/muse-ember-1.1:free"
ENDPOINT = "https://openrouter.ai/api/v1"
CONFIG = """
[profile.live-smoke]
tools = ["read", "edit", "verify"]

[budgets]
max_model_calls = 8
max_wall_minutes = 2

[[permissions.rules]]
tool = "verify"
action = "allow"

[gates]
auto_settle = true

[[verify.steps]]
name = "check-answer"
command = ["git", "grep", "-q", "-e", "^answer=42$", "--", "answer.txt"]
timeout_secs = 10
"""


def read_journal(data):
    paths = list(data.rglob("*.jsonl"))
    for path in paths:
        for line in path.read_text(encoding="utf-8").splitlines():
            row = json.loads(line)
            if row.get("type") == "custom" and row.get("data", {}).get("kind") == "verify-result":
                yield row["data"]


def usage_summary(events):
    observed = [row for row in events if row.get("type") == "usage"]
    # Exclude the first model response of each new CLI invocation from the
    # within-turn warm metric. Keep null distinct from actual zero.
    warm = observed[1:]
    counts = [row for row in warm if isinstance(row.get("cached_tokens"), int)
              and isinstance(row.get("prompt_tokens"), int) and row["prompt_tokens"] > 0]
    prompt = sum(row["prompt_tokens"] for row in counts)
    cached = sum(row["cached_tokens"] for row in counts)
    return {
        "requests_reporting_usage": len(observed),
        "warm_responses_reporting_cache": len(counts),
        "warm_responses_missing_cache": len(warm) - len(counts),
        "warm_prompt_tokens_measured": prompt,
        "warm_cached_tokens_measured": cached,
        "warm_cache_pct": round(100 * cached / prompt, 2) if prompt else None,
        "first_token_ms": [row.get("first_token_ms") for row in observed],
    }


PREFIX_LINE = re.compile(
    r"common_messages=(\d+) previous_messages=(\d+) current_messages=(\d+)"
    r" tools_changed=(true|false) had_previous=(true|false)"
)


def read_prefix_events(data):
    log = data / "totality.log"
    if not log.is_file():
        return []
    return [
        {
            "common_messages": int(same),
            "previous_messages": int(old),
            "current_messages": int(new),
            "tools_changed": tools == "true",
            "had_previous": had_previous == "true",
        }
        for same, old, new, tools, had_previous in PREFIX_LINE.findall(
            log.read_text(encoding="utf-8", errors="replace")
        )
    ]


def run():
    parse = argparse.ArgumentParser(description=__doc__)
    parse.add_argument("--tot", default="tot", help="Totality binary path or command")
    args = parse.parse_args()
    binary = shutil.which(args.tot)
    if not binary or not shutil.which("git"):
        parse.error("Totality and Git are required")
    key = os.environ.get("OPENROUTER_API_KEY") or getpass.getpass("OpenRouter key (hidden): ")
    if not key.strip():
        parse.error("Empty key")
    with tempfile.TemporaryDirectory(prefix="tot-openrouter-smoke-") as work:
        root = Path(work)
        fixture = root / "fixture"
        fixture.mkdir()
        config = root / "config"
        config.mkdir()
        data = root / "data"
        (config / "config.toml").write_text(CONFIG, encoding="utf-8")
        answer = fixture / "answer.txt"
        answer.write_bytes(b"answer=40\n")
        env = dict(os.environ)
        for name in list(env):
            if name.startswith(("TOT_", "LH_")) or name == "OPENROUTER_API_KEY":
                del env[name]
        env.update(TOT_API_KEY=key, TOT_CONFIG_DIR=str(config), TOT_DATA_DIR=str(data),
                   TOT_HOME=str(root), TOT_TRACE_PROMPT_PREFIX="1",
                   GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        # Git setup never needs the API credential.
        git_env = {k: v for k, v in env.items() if k != "TOT_API_KEY"}
        for argv in (["init", "-q"], ["add", "answer.txt"]):
            subprocess.run(["git", *argv], cwd=fixture, env=git_env, check=True)
        reports = []
        for label, target, resume in [("red", 41, False), ("resumed_green", 42, True)]:
            before = len(list(read_journal(data)))
            before_prefix = len(read_prefix_events(data))
            cmd = [
                str(Path(binary).resolve()), "--endpoint", ENDPOINT, "--model", MODEL,
                "--profile", "live-smoke", "--mode", "accept-edits", "--path-jail",
                "--no-agents-md", "--json",
            ]
            if resume:
                cmd.append("--continue")
            cmd.extend(["--print", (
                f"Read answer.txt, then use edit to change its only line to answer={target}. "
                "Call verify. Do not change anything else. If verification fails, "
                "stop and report that it failed; do not repair the failure in this turn."
            )])
            started = time.monotonic()
            result = subprocess.run(cmd, cwd=fixture, env=env, capture_output=True,
                                    text=True, encoding="utf-8", timeout=150)
            events = []
            for line in result.stdout.splitlines():
                try:
                    event = json.loads(line)
                    if isinstance(event, dict):
                        events.append(event)
                except ValueError:
                    pass
            status = next((row.get("status") for row in reversed(events)
                           if row.get("type") == "done"), None)
            expected_bytes = f"answer={target}\n".encode()
            expected_pass = resume
            checks = list(read_journal(data))[before:]
            matches_file = answer.read_bytes() == expected_bytes
            check_matches = bool(checks) and checks[-1].get("passed") is expected_pass
            report = {"stage": label, "exit_code": result.returncode, "status": status,
                      "file_matches": matches_file, "recorded_verify_matches": check_matches,
                      "elapsed_ms": round((time.monotonic() - started) * 1000),
                      "usage": usage_summary(events),
                      "wire_prefix_samples": read_prefix_events(data)[before_prefix:],
                      "error_codes": sorted({
                          row["code"] for row in events
                          if row.get("type") == "error" and isinstance(row.get("code"), str)
                          and re.fullmatch(r"[a-zA-Z0-9_]{1,64}", row["code"])
                      })}
            reports.append(report)
            # A provider/config failure is not a harness verification result.
            if not (matches_file and check_matches and (status == "Done") is resume
                    and status in {"Done", "Blocked"}):
                break
        ok = len(reports) == 2 and all(
            row["file_matches"] and row["recorded_verify_matches"]
            and row["status"] == expected
            for row, expected in zip(reports, ["Blocked", "Done"])
        )
        print(json.dumps({"model": MODEL, "passed": ok, "runs": reports}, indent=2))
        return 0 if ok else 1


if __name__ == "__main__":
    try:
        sys.exit(run())
    except subprocess.TimeoutExpired:
        sys.exit("Timed out without completing the live smoke test.")
