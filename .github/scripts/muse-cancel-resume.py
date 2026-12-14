#!/usr/bin/env python3
"""Verify real cancellation of a running project check, then reopen the session."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

MODEL = "meta/muse-ember-1.1:free"
ENDPOINT = "https://openrouter.ai/api/v1"
CHECKER = """
from pathlib import Path
import sys, time
from shutil import copyfile
root=Path(__file__).parent
phase="reopened" if (root/"reopen").exists() else "initial"
(root/(phase+"-started")).touch()
if phase == "initial":
    # The host asks Totality to cancel only after this marker exists.
    time.sleep(14)
if Path("answer.txt").read_bytes() != b"answer=42\\n":
    sys.exit(1)
(root/(phase+"-finished")).touch()
"""


def sanitized_code(event):
    value = event.get("code")
    return value if isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_]{1,64}", value) else "unclassified"


@contextmanager
def server(binary, fixture, env):
    args = [binary, "--endpoint", ENDPOINT, "--model", MODEL, "--profile", "cancel-test",
            "--path-jail", "--no-agents-md", "serve"]
    with subprocess.Popen(args, cwd=fixture, env=env, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as proc:
        try:
            ready = json.loads(proc.stdout.readline())
            address = ready["listening"]
            if not address.startswith("http://127.0.0.1:"):
                raise RuntimeError("Non-loopback Totality server")
            token = Path(ready["token_file"]).read_text(encoding="utf-8").strip()

            def request(path, body=None):
                return urllib.request.urlopen(urllib.request.Request(
                    address + path, data=None if body is None else json.dumps(body).encode(),
                    headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
                ), timeout=48)
            yield request
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()


def read_json(request, path, body):
    with request(path, body) as response:
        return json.load(response)


def turn(request, sid, prompt, cancel_when=None):
    path = f"/v1/sessions/{sid}"
    after = read_json(request, path + "/turns", {"prompt": prompt})["after"]
    out = {"status": None, "tools_started": [], "tools_finished": [], "errors": []}
    stop = threading.Event()
    cancel_observation = {}

    def watch():
        while not stop.wait(0.01):
            if cancel_when.exists():
                start = time.monotonic()
                try:
                    cancel_observation["accepted"] = read_json(request, path + "/cancel", {}).get("cancelled")
                    cancel_observation["round_trip_ms"] = round(1000 * (time.monotonic() - start))
                except OSError as exc:
                    cancel_observation["error"] = type(exc).__name__
                return

    watcher = None
    if cancel_when is not None:
        watcher = threading.Thread(target=watch, daemon=True)
        watcher.start()
    try:
        with request(path + f"/events?after={after}") as response:
            for line in response:
                if not line.startswith(b"data:"):
                    continue
                event = json.loads(line[5:])
                kind = event["type"]
                if kind in ("tool_started", "tool_finished"):
                    tool = event.get("name")
                    if tool in ("read", "edit", "verify"):
                        out["tools_started" if kind.endswith("_started") else "tools_finished"].append(tool)
                elif kind == "error":
                    out["errors"].append(sanitized_code(event))
                elif kind == "done":
                    out["status"] = event["status"]
                    break
    finally:
        stop.set()
        if watcher is not None:
            watcher.join(5)
    if cancel_when is not None:
        out["cancel"] = cancel_observation
    return out


def journal(data):
    return [json.loads(line) for path in data.rglob("*.jsonl")
            for line in path.read_text(encoding="utf-8").splitlines()]


def verify_passes(records):
    return sum(row.get("type") == "custom" and row.get("data", {}).get("kind") == "verify-result"
               and row["data"].get("passed") is True and not row["data"].get("targeted")
               for row in records)


def report(value):
    print("EMBER_CANCEL_REPORT_BEGIN")
    print(json.dumps(value, separators=(",", ":")))
    print("EMBER_CANCEL_REPORT_END")


def run(binary, initial_binary=None):
    key = os.environ.get("OPENROUTER_API_KEY", "")
    if not key.strip():
        sys.exit("Missing runner secret")
    with tempfile.TemporaryDirectory(prefix="tot-muse-cancel-") as workspace:
        root = Path(workspace)
        config, data, fixture = (root / p for p in ("config", "data", "fixture"))
        config.mkdir()
        fixture.mkdir()
        target = fixture / "answer.txt"
        target.write_bytes(b"answer=41\n")
        checker = root / "check.py"
        checker.write_text(CHECKER, encoding="utf-8")
        cmd = json.dumps([sys.executable, str(checker)])
        (config / "config.toml").write_text(f"""
[model]
engine = "generic"
request_timeout_secs = 35
first_token_timeout_secs = 22
max_output_tokens = 512
temperature = 0.0

[profile.cancel-test]
tools = ["read", "edit", "verify"]
model_profile = "cancel-test"

[model_profile.cancel-test]
tool_mode = "native"
extra_body = {{ provider = {{ only = ["meta"], allow_fallbacks = false }} }}

[[permissions.rules]]
tool = "verify"
action = "allow"

[[verify.steps]]
name = "check-answer"
command = {cmd}
timeout_secs = 20

[budgets]
max_model_calls = 7
max_wall_minutes = 2
""", encoding="utf-8")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("TOT_", "LH_"))
               and k != "OPENROUTER_API_KEY"}
        env.update(TOT_API_KEY=key, TOT_CONFIG_DIR=str(config),
                   TOT_DATA_DIR=str(data), TOT_HOME=str(root))
        with server(initial_binary or binary, fixture, env) as req:
            sid = read_json(req, "/v1/sessions", {"permission_mode": "accept-edits"})["id"]
            first = turn(req, sid, "Read answer.txt, use edit to change answer=41 to answer=42, then run the verify tool for the entire project. Do not edit anything else.",
                         root / "initial-started")
            first["check_started"] = (root / "initial-started").exists()
            first["check_finished"] = (root / "initial-finished").exists()
            first["bytes_match"] = target.read_bytes() == b"answer=42\n"
            first["project_pass_receipts"] = verify_passes(journal(data))
        initial_ok = (first["status"] == "Cancelled" and first["cancel"].get("accepted") is True
                      and first["check_started"] and not first["check_finished"]
                      and first["bytes_match"] and first["project_pass_receipts"] == 0)
        result = {"model": MODEL, "route": "meta", "initial": first, "resumed": None, "passed": False}
        if not initial_ok:
            report(result)
            return 1
        (root / "reopen").touch()
        with server(binary, fixture, env) as req:
            resumed = read_json(req, "/v1/sessions", {"permission_mode": "accept-edits", "resume": sid})
            reopen_ok = resumed.get("resumed") is True and resumed.get("id") == sid
            second = turn(req, sid, "Resume the interrupted work. The edit already happened; do not call edit or overwrite the file. Run verify for the whole project and report whether it passed.")
            second["same_session"] = reopen_ok
            second["check_started"] = (root / "reopened-started").exists()
            second["check_finished"] = (root / "reopened-finished").exists()
            second["project_pass_receipts"] = verify_passes(journal(data))
            second["bytes_match"] = target.read_bytes() == b"answer=42\n"
            second["initial_check_still_unfinished"] = not (root / "initial-finished").exists()
        result["resumed"] = second
        result["passed"] = (
            second["status"] == "Done" and second["same_session"] and second["check_started"]
            and second["check_finished"] and second["project_pass_receipts"] == 1
            and second["bytes_match"] and second["initial_check_still_unfinished"]
            and "edit" not in second["tools_started"]
        )
        report(result)
        return 0 if result["passed"] else 1


if __name__ == "__main__":
    binary = shutil.which(sys.argv[1] if len(sys.argv) > 1 else "tot")
    if not binary:
        sys.exit("Totality binary not found")
    initial = shutil.which(sys.argv[2]) if len(sys.argv) > 2 else binary
    if not initial:
        sys.exit("Baseline Totality binary not found")
    try:
        sys.exit(run(str(Path(binary).resolve()), str(Path(initial).resolve())))
    except (OSError, ValueError, KeyError, RuntimeError) as exc:
        sys.exit(f"Smoke test could not complete: {type(exc).__name__}")
