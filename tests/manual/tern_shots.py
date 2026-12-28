#!/usr/bin/env python3
"""Photograph the real tot binary in the real Tern renderer, headless.

Every scene gets its own `tern serve`, temporary home, daemon socket and
workspace, so a running Tern and its sessions are never touched. The model is
the scripted loopback fixture of tern_pty.py. Scenes run side by side.

    python3 tests/manual/tern_shots.py target/debug/tot --out /tmp/shots
"""
import argparse
import concurrent.futures
import contextlib
import http.server
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time

import tern_pty

REPLY = """The parser drops the last line when a file has no trailing newline.

**What changed**

- `parse_lines` now flushes its buffer at end of input
- a regression test covers the missing newline

| Case | Before | After |
|---|---|---|
| trailing newline | 3 lines | 3 lines |
| no trailing newline | 2 lines | 3 lines |

```rust
if !buffer.is_empty() {
    lines.push(std::mem::take(&mut buffer));
}
```

Run `cargo test parser` to check it yourself."""
SOURCE = """pub fn parse_lines(input: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut buffer = String::new();
    for ch in input.chars() {
        if ch == '\\n' {
            lines.push(std::mem::take(&mut buffer));
        } else {
            buffer.push(ch);
        }
    }
    lines
}
"""


class Model(tern_pty.Model):
    """`fix`: a read, a search, a gated edit, a command and a Markdown reply."""

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        msgs = body.get("messages", [])
        if not msgs:  # tokenizer and engine probes
            return self.reply({}, status=404)
        user = max((i for i, m in enumerate(msgs) if m["role"] == "user"), default=0)
        done = sum(m["role"] == "tool" for m in msgs[user:])
        last = str(msgs[user].get("content", "")).lower()
        call = lambda name, **args: (name, args)
        steps = [
            ("I'll look at the parser first.", call("read", path="src/parser.rs")),
            ("", call("grep", pattern="parse_lines", path="src")),
            ("The buffer is never flushed at the end of input.",
             call("edit", path="src/parser.rs", old="    }\n    lines\n",
                  new="    }\n    if !buffer.is_empty() {\n        lines.push(buffer);\n    }\n    lines\n")),
            ("", call("bash", command="sh check.sh")),
        ]
        text, tool = steps[done] if "fix" in last and done < len(steps) else (REPLY, None)
        deltas = [{"content": text[i:i + 24]} for i in range(0, len(text), 24)]
        if tool:
            deltas.append({"tool_calls": [{"index": 0, "id": f"c{user}-{done}", "type": "function",
                                           "function": {"name": tool[0], "arguments": json.dumps(tool[1])}}]})
        chunks = [{"choices": [{"index": 0, "delta": d}]} for d in deltas]
        chunks.append({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if tool else "stop"}]})
        self.reply(("".join("data: " + json.dumps(c) + "\n\n" for c in chunks) + "data: [DONE]\n\n").encode(),
                   "text/event-stream")


class Host:
    def __init__(self, root, binary, port, out, size, theme, trust):
        self.root, self.out, self.sock = root, out, str(root / "c")
        ws = root / "acme-parser"
        (ws / "src").mkdir(parents=True)
        (ws / "src/parser.rs").write_text(SOURCE)
        (ws / "check.sh").write_text('for t in empty newline tail; do echo "test parser::$t ... ok"; sleep 1; done\n')
        for name in ("cfg", "run", "home", "tot"):
            (root / name).mkdir(mode=0o700)
        (root / "cfg/settings.json").write_text("{}")
        (root / "tot/config.toml").write_text(
            '[[permissions.rules]]\nid = "review-edits"\ntool = "edit"\naction = "ask"\n'
            '[[permissions.rules]]\nid = "fixture-shell"\ntool = "bash"\naction = "allow"\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("TERN", "TOT", "XDG_", "LH_"))
               and k not in ("TMUX", "ZELLIJ", "STY", "TERM_PROGRAM", "NO_COLOR")}
        env.update(TERN_CONFIG_DIR=str(root / "cfg"), TERN_DAEMON_SOCKET=str(root / "d"), HOME=str(root / "home"),
                   XDG_RUNTIME_DIR=str(root / "run"), XDG_STATE_HOME=str(root / "state"), SHELL="/bin/sh",
                   TOT_CONFIG_DIR=str(root / "tot"), TOT_DATA_DIR=str(root / "data"), PS1="$ ")
        self.log = open(root / "log", "w")
        self.child = subprocess.Popen(["tern", "serve", "--control", self.sock, "--out", str(out), str(ws)],
                                      cwd=ws, env=env, stdout=self.log, stderr=self.log)
        self.until(lambda: os.path.exists(self.sock), "control socket")
        self.ctl("resize", *map(str, size))
        self.ctl("appearance", theme)
        self.until(lambda: self.ctl("state")["focused"]["prompt"], "shell prompt")
        flags = " --trust" if trust else ""
        self.type(f"{binary} --endpoint http://127.0.0.1:{port}/v1 --model local-fixture --no-agents-md{flags}")
        self.ctl("key", "Enter")
        self.see("editor")

    def ctl(self, *words):
        cp = subprocess.run(["tern", "ctl", "--control", self.sock, *words], capture_output=True, text=True, timeout=30)
        reply = json.loads(cp.stdout or "{}")
        if not reply.get("ok"):
            raise RuntimeError(f"{words}: {reply.get('error') or cp.stderr}")
        return reply

    def type(self, text):
        self.ctl("type", json.dumps(text))

    def nodes(self, role):
        return self.ctl("tree", f'[data-role="tot.{role}"]')["nodes"]

    def until(self, test, what, limit=20):
        end = time.monotonic() + limit
        while time.monotonic() < end:
            with contextlib.suppress(RuntimeError, KeyError):
                if test():
                    return
            time.sleep(0.05)
        raise AssertionError("timed out: " + what)

    def see(self, role):
        self.until(lambda: self.nodes(role), role)

    def gone(self, role):
        self.until(lambda: not self.nodes(role), "no " + role)

    def ask(self, text):
        self.type(text)
        self.ctl("key", "Enter")

    def shot(self, name):
        self.ctl("shot", name)

    def close(self):
        with contextlib.suppress(Exception):
            self.ctl("quit")
        try:
            self.child.wait(5)
        except subprocess.TimeoutExpired:
            self.child.kill()
        self.log.close()


def tour(h, tag):
    h.shot(tag + "-1-welcome")
    h.type("/")
    h.see("complete")
    h.shot(tag + "-2-complete")
    h.ctl("key", "Escape")
    h.gone("complete")
    h.ctl("click", '[data-id$="mode"]')
    h.see("list")
    h.shot(tag + "-2-permissions")
    h.ctl("key", "Escape")
    h.gone("list")
    h.ask("Fix the parser: it drops the last line")
    h.see("review")
    h.shot(tag + "-3-review")
    h.ctl("key", "Alt+y")
    h.until(lambda: "check.sh" in str(h.nodes("review")), "command approval")
    h.ctl("key", "Alt+y")
    h.gone("review")
    time.sleep(1.3)
    h.shot(tag + "-4-working")
    h.gone("working")
    h.shot(tag + "-5-done")
    h.ctl("click", '[data-id$="history"]')
    h.see("list")
    h.shot(tag + "-6-history")


SCENES = {
    "light": ((1200, 800), "light", True),
    "dark": ((1200, 800), "dark", True),
    "narrow": ((420, 820), "dark", False),
    "untrusted": ((1200, 800), "light", False),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary")
    parser.add_argument("--out", required=True)
    parser.add_argument("--scene", action="append", choices=SCENES, help="default: all")
    args = parser.parse_args()
    binary, out = Path(args.binary).resolve(), Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)

    def scene(tag):
        size, theme, trust = SCENES[tag]
        # A short path: Unix socket names are limited to about 100 bytes.
        root = Path(tempfile.mkdtemp(prefix="tt-", dir="/tmp"))
        host = None
        try:
            host = Host(root, binary, port, root / "shots", size, theme, trust)
            tour(host, tag)
            return tag, None
        except Exception as error:  # report every scene, then fail
            with contextlib.suppress(Exception):
                host.shot(tag + "-failed")
            return tag, repr(error)
        finally:
            if host:
                host.close()
            for png in root.glob("shots/**/*.png"):
                shutil.copy(png, out / png.name)
            shutil.rmtree(root, ignore_errors=True)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        port = server.server_port
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            results = list(pool.map(scene, args.scene or SCENES))
        server.shutdown()
    for tag, error in results:
        print(("FAIL " if error else "PASS ") + tag, error or "")
    raise SystemExit(any(error for _, error in results))


if __name__ == "__main__":
    main()
