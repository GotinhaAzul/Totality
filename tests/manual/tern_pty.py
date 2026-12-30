#!/usr/bin/env python3
"""Exercise the real tot binary over a PTY and a local scripted model (POSIX).
No model weights or credentials. --serve starts just that model for native
Tern captures. Never contacts the network beyond the loopback interface.
"""
import argparse
import contextlib
import errno
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time

from terminal_restore import assert_tty_restored

ST = b"\x1b\\"
APC = b"\x1b_tsp;"
SF = "totality"
CLASSIC_SCREEN = b"\x1b[?1049h"
SYNC_BEGIN = b"\x1b[?2026h"
SYNC_END = b"\x1b[?2026l"
KINDS = ["col", "row", "card", "text", "button", "editor", "tool", "spinner", "message", "md", "avatar",
         "section", "list", "item", "suggestions", "shimmer", "elapsed", "icon", "diff", "code", "rule", "overlay"]


def msg(verb, data):
    return APC + verb.encode() + b";" + json.dumps(data).encode() + ST

def classic_frame_ready(output):
    """Entering the alternate screen is not the same as drawing its UI."""
    _, entered, screen = output.partition(CLASSIC_SCREEN)
    _, began, frame = screen.partition(SYNC_BEGIN)
    return bool(entered and began and SYNC_END in frame)



class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, payload, mime="application/json", status=200):
        if not isinstance(payload, bytes):
            payload = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        if self.path.endswith("/models"):
            self.reply({"object": "list", "data": [{"id": "local-fixture", "object": "model"}]})
        else:
            self.reply({}, status=404)

    def do_POST(self):
        if not self.path.endswith("/chat/completions"):
            return self.reply({}, status=404)
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        msgs = body["messages"]
        last = str(msgs[-1].get("content", "")).lower()
        if msgs[-1]["role"] == "user" and "explain" in last:
            # A read-only Markdown answer for native captures: no tool call.
            text = ("The workspace is a **tiny fixture**. It holds:\n\n"
                    "- `fixture-one.txt` once a write is approved\n"
                    "- nothing else, so every change is easy to review\n\n"
                    "```sh\nls -la\n```\n\n"
                    "> Approvals stay in the dock until you answer them.")
            deltas = [{"content": text[i:i + 40]} for i in range(0, len(text), 40)]
            finish = "stop"
        elif msgs[-1]["role"] == "user" and "check" in last:
            # A slow, harmless command so a capture shows live work.
            cmd = "for step in lint build test; do echo \"$step: ok\"; sleep 1; done"
            fn = {"name": "bash", "arguments": json.dumps({"command": cmd})}
            deltas = [{"content": "Running the checks."}, {"tool_calls": [{"index": 0, "id": "c-checks", "type": "function", "function": fn}]}]
            finish = "tool_calls"
        elif msgs[-1]["role"] == "tool":
            deltas = [{"content": "Tool decision received. "}, {"content": "The turn is complete."}]
            finish = "stop"
        else:
            # Only one harmless write within the harness's temporary directory.
            suffix = "two" if "second" in str(msgs[-1]["content"]).lower() else "one"
            fn = {"name": "write", "arguments": json.dumps({"path": "fixture-" + suffix + ".txt", "content": "from local fixture"})}
            deltas = [{"content": "I will prepare the fixture."}, {"tool_calls": [{"index": 0, "id": "c-" + suffix, "type": "function", "function": fn}]}]
            finish = "tool_calls"
        payload = "".join("data: " + json.dumps({"choices": [{"index": 0, "delta": d}]}) + "\n\n" for d in deltas)
        payload += "data: " + json.dumps({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}) + "\n\ndata: [DONE]\n\n"
        self.reply(payload.encode(), "text/event-stream")


class Pane:
    def __init__(self, path, binary, port, mode, editor=None, reuse=False, color=False, startup_model="local-fixture"):
        self.cwd = path / "workspace"
        cfg = path / "config"
        if not reuse:
            self.cwd.mkdir()
            cfg.mkdir()
            (cfg / "config.toml").write_text('[[permissions.rules]]\nid = "fixture-write"\ntool = "write"\naction = "ask"\n')
        self.master, slave = pty.openpty()
        self.slave = slave
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 100, 0, 0))
        self.was = termios.tcgetattr(slave)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("TOT_", "LH_", "XDG_")) and k not in ("TMUX", "ZELLIJ", "STY", "TERN_TSP")}
        env.update(HOME=str(path), TERM="xterm-256color", TERM_PROGRAM="tern", TOTALITY_UI=mode, TOT_CONFIG_DIR=str(cfg), TOT_DATA_DIR=str(path / "data"), NO_COLOR="1")
        if color:
            env.pop("NO_COLOR", None)
            env["COLORTERM"] = "truecolor"
        if editor is not None:
            env.update(EDITOR=str(editor), VISUAL=str(editor))
        connection = [] if port is None else ["--endpoint", f"http://127.0.0.1:{port}/v1"]
        if port is not None and startup_model is not None:
            connection += ["--model", startup_model]
        self.child = subprocess.Popen([binary, *connection, "--no-session", "--no-agents-md"],
                                      cwd=self.cwd, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
        self.buf = b""
        self.out = b""
        self.nodes = {}
        self.kids = {}
        self.seq = 0
        self.frames = 0
        self.defer_review_ack = False
        self.defer_mode_ack = False

    def cleanup(self):
        if self.child.poll() is None:
            self.child.send_signal(signal.SIGTERM)
            try:
                self.child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait()
        os.close(self.master)
        os.close(self.slave)

    def tx(self, data):
        os.write(self.master, data)

    def ev(self, data):
        self.tx(msg("e", dict(sf=SF, **data)))

    def add(self, tree):
        i = tree["id"]
        assert i not in self.nodes, "duplicate id: " + i
        assert tree["k"] in KINDS
        self.nodes[i] = (tree["k"], dict(tree.get("p", {})))
        self.kids[i] = []
        for child in tree.get("c", []):
            self.add(child)
            self.kids[i].append(child["id"])

    def drop(self, i):
        for child in self.kids.pop(i, []):
            self.drop(child)
        del self.nodes[i]

    def remove_ref(self, i):
        for children in self.kids.values():
            if i in children:
                children.remove(i)
                return

    def place(self, i, parent, before):
        children = self.kids.setdefault(parent, [])
        children.insert(children.index(before) if before is not None else len(children), i)

    def parse(self):
        while APC in self.buf:
            start = self.buf.index(APC) + len(APC)
            if ST not in self.buf[start:]:
                return
            end = self.buf.index(ST, start)
            packet = self.buf[start:end]
            self.buf = self.buf[end + len(ST):]
            verb, body = packet.split(b";", 1)
            data = json.loads(body)
            if verb == b"q":
                continue
            if verb != b"f":
                continue
            assert data["sf"] == SF and data["s"] > self.seq
            self.seq = data["s"]
            self.frames += 1
            for op in data["ops"]:
                cmd, *a = op
                if cmd == "add":
                    assert a[0] == a[3]["id"]
                    self.add(a[3]); self.place(*a[:3])
                elif cmd == "del":
                    self.remove_ref(a[0]); self.drop(a[0])
                elif cmd == "move":
                    self.remove_ref(a[0]); self.place(*a)
                elif cmd == "set":
                    self.nodes[a[0]][1].update(a[1])
                elif cmd == "text":
                    assert a[1] == "append"
                    self.nodes[a[0]][1]["text"] += a[2]
                elif cmd == "focus":
                    assert a[0] is None or a[0] in self.nodes
                else:
                    raise AssertionError(op)
            if not ((self.defer_review_ack and "review" in self.nodes)
                    or (self.defer_mode_ack and "mode-confirm" in self.nodes)):
                self.ev({"ev": "ack", "s": self.seq})

    def wait(self, predicate, title, timeout=12):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if predicate():
                return
            if self.child.poll() is not None:
                raise AssertionError(f"{title}: exited {self.child.returncode}; tail={self.out[-1500:]!r}")
            if select.select([self.master], [], [], 0.05)[0]:
                chunk = os.read(self.master, 65536)
                self.buf += chunk
                self.out += chunk
                self.parse()
        raise AssertionError(f"{title}: nodes={list(self.nodes)}, tail={self.out[-1500:]!r}")

    def wait_for_exit(self, title, timeout=8):
        # A PTY has a finite kernel output queue. The child may need to flush
        # its last frame or restore sequences before its actual exit. Continue
        # reading, but do NOT emit a new key or TSP ACK after Ctrl+D: that
        # could end up in the restored shell.
        until = time.monotonic() + timeout
        while True:
            exited = self.child.poll() is not None
            if time.monotonic() >= until:
                raise AssertionError(
                    f"{title}: process exit/output drain did not finish; "
                    f"exit={self.child.poll()}; tail={self.out[-1500:]!r}"
                )
            if select.select([self.master], [], [], 0 if exited else 0.04)[0]:
                try:
                    chunk = os.read(self.master, 65536)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    chunk = b""
                self.out += chunk
                if chunk:
                    continue
            if exited:
                return
            # Poll again even when this read met a closed PTY.
            if self.child.poll() is not None:
                continue

    def hello(self):
        self.wait(lambda: b"tsp;q;" in self.out, "negotiation")
        data = msg("r", {"r": "hello", "v": 1, "term": "tern", "kinds": KINDS,
                         "features": ["dock", "styles", "font"], "credits": 2, "apc": 65536, "cols": 100})
        for i in range(0, len(data), 5):
            self.tx(data[i:i + 5])
        self.tx(b"\x1b[?62;c")
        self.wait(lambda: "editor" in self.nodes, "native editor")
        assert "welcome" in self.nodes

    def answer(self, suffix):
        key = next(k for k in self.nodes if k.startswith("ask") and k.endswith("." + suffix))
        self.ev({"id": key, "ev": "action", "act": "answer"})
        return key


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?")
    parser.add_argument("--serve", action="store_true")
    parser.add_argument("--port", type=int, default=0)
    args = parser.parse_args()
    with http.server.ThreadingHTTPServer(("127.0.0.1", args.port), Model) as server:
        port = server.server_port
        if args.serve:
            print(f"http://127.0.0.1:{port}/v1 · model: local-fixture", flush=True)
            return server.serve_forever()
        if not args.binary:
            parser.error("provide the path to tot, or --serve")
        binary = str(Path(args.binary).resolve())
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for mode in ("native", "editor", "fragment", "da1", "no-dock", "classic"):
            with tempfile.TemporaryDirectory() as repo:
                editor = None
                if mode == "editor":
                    editor = Path(repo) / "fixture-editor"
                    editor.write_text('#!/bin/sh\nprintf EditedByFixture > "$1"\n')
                    editor.chmod(0o700)
                p = Pane(Path(repo), binary, port, "classic" if mode == "classic" else "tern", editor)
                with contextlib.ExitStack() as stack:
                    stack.callback(p.cleanup)
                    if mode == "native":
                        p.hello()
                        assert p.nodes["welcome"][0] == "card" and "composer" in p.kids["dock"]
                        # Confirming unrestricted mode requires a warning the host
                        # has actually acknowledged. A buffered y is not consent.
                        p.ev({"ev":"action", "id":"mode", "act":"permissions"})
                        p.wait(lambda: "picker.rows" in p.nodes, "native permissions picker")
                        yolo = next(k for k in p.kids["picker.rows"] if p.nodes[k][1].get("label") == "yolo")
                        p.defer_mode_ack = True
                        p.tx(msg("e", {"sf":SF,"ev":"action","id":yolo,"act":"choose"}) + b"y")
                        p.wait(lambda: "mode-confirm" in p.nodes or p.nodes.get("mode", (None, {}))[1].get("text") == "Unrestricted", "permission warning")
                        assert "mode-confirm" in p.nodes, "buffered y enabled unrestricted mode"
                        p.tx(b"y")
                        deadline = time.monotonic() + .25
                        while time.monotonic() < deadline:
                            if select.select([p.master], [], [], .03)[0]:
                                chunk = os.read(p.master, 65536)
                                p.buf += chunk; p.out += chunk; p.parse()
                        assert "mode-confirm" in p.nodes, "unacknowledged warning confirmed"
                        p.defer_mode_ack = False
                        p.ev({"ev":"ack","s":p.seq}); p.tx(b"y")
                        p.wait(lambda: "mode-confirm" not in p.nodes and p.nodes.get("mode", (None, {}))[1].get("text") == "Unrestricted", "explicit acknowledged confirmation")
                        p.tx(b"/permissions normal\r")
                        p.wait(lambda: p.nodes.get("mode", (None, {}))[1].get("text") == "Asks first", "restore normal permissions")
                        assert p.nodes["composer"][1]["composerPart"] == "composer"
                        p.tx(b"/mod")
                        p.wait(lambda: "completions" in p.nodes, "floating completion")
                        candidate = next(k for k in p.kids["completions"] if p.nodes[k][1].get("label") == "/model")
                        assert "layer" in p.nodes and "completions" in p.kids["complete"]
                        p.ev({"ev":"action", "id":candidate, "act":"complete"})
                        p.wait(lambda: p.nodes["editor"][1].get("text") == "/model " and candidate not in p.nodes, "click completes without sending")
                        p.tx(b"\x15")
                        p.wait(lambda: p.nodes["editor"][1].get("text") == "", "clear completed draft")
                        # A stylesheet warning is cosmetic, not a lost document.
                        p.ev({"ev":"error", "sheet":"totality", "msg":"unsupported cosmetic declaration"})
                        # A viewport change / reduced motion never destroys the editor.
                        p.ev({"ev":"resize", "cols":38})
                        p.ev({"ev":"motion", "reduce":True})
                        p.wait(lambda: p.nodes["orbit"][1]["role"] == "tot.orbit-still", "reduce motion")
                        p.defer_review_ack = True
                        p.ev({"ev":"send", "id":"editor", "text":"Prepare first file"})
                        p.wait(lambda: "review" in p.nodes, "real write asks")
                        assert "fixture-one.txt" in p.nodes["review.subject"][1]["text"]
                        assert p.kids["answers"][0].endswith(".once")
                        selected = [k for k in p.kids["answers"] if p.nodes[k][1].get("mark") == "pick"]
                        assert len(selected) == 1 and selected[0].endswith(".no"), selected
                        assert "file changes in this project" in p.nodes["review.scope"][1]["text"]
                        # Input that predates the receipt for this exact review cannot approve it.
                        p.answer("once")
                        p.tx(b"\x1by")   # Alt+Y, the ordinary keyboard shortcut
                        p.defer_review_ack = False
                        p.ev({"ev":"ack","s":p.seq})
                        stale = p.answer("no")
                        p.wait(lambda: "editor" in p.nodes and "working" not in p.nodes, "denied turn settled")
                        assert not (p.cwd / "fixture-one.txt").exists()
                        p.tx(b"Prepare second file\r")
                        p.wait(lambda: "review" in p.nodes, "second gate")
                        p.ev({"ev":"action", "id":stale, "act":"answer"})
                        p.ev({"ev":"send", "id":"editor", "text":"/permissions yolo"})
                        p.answer("once")
                        p.wait(lambda: "editor" in p.nodes and "working" not in p.nodes, "allowed turn settled")
                        assert (p.cwd / "fixture-two.txt").read_text() == "from local fixture"
                        assert any("The turn is complete" in str(props.get("text", "")) for _, props in p.nodes.values())
                        p.ev({"ev":"action","id":"history","act":"history"})
                        p.wait(lambda: "picker" in p.nodes,"native prompt history")
                        rows = p.kids.get("picker.rows", p.kids["picker"])
                        key = next(key for key in rows if "Prepare second file" in (p.nodes[key][1].get("text"), p.nodes[key][1].get("label")))
                        p.ev({"ev":"action", "id":key, "act":"choose"})
                        p.wait(lambda: "editor" in p.nodes and p.nodes["editor"][1]["text"] == "Prepare second file", "history restores an editable draft")
                        assert "working" not in p.nodes
                        p.tx(b"\x1btTAIL")  # a single read includes keys *after* the switch
                        p.wait(lambda: b"\x1b[?1049h" in p.out, "live handoff to the classic UI")
                        p.wait(lambda: b"Prepare second file" in p.out.split(b"\x1b[?1049h",1)[-1], "draft preserved across native handoff")
                        p.wait(lambda: b"TAIL" in p.out.split(b"\x1b[?1049h", 1)[-1], "typeahead survives Alt+T")
                        p.tx(b"\x15") # clear the restored draft before normal exit
                    elif mode == "editor":
                        p.hello()
                        # Ctrl+G opens the editor once; it is not just an Alt+T alias.
                        p.tx(b"\x07")
                        p.wait(lambda: b"EditedByFixture" in p.out, "first Ctrl+G invokes external editor")
                        p.tx(b"\x15")
                    elif mode == "fragment":
                        p.hello()
                        # An interrupted bracketed paste must not swallow future
                        # classic input or turn its unfinished body into keys.
                        p.tx(b"\x1bt\x1b[200~UnfinishedFixture")
                        p.wait(lambda: b"\x1b[?1049h" in p.out, "classic after partial paste")
                        time.sleep(0.45)
                        p.tx(b"AfterHandoff")
                        p.wait(lambda: b"AfterHandoff" in p.out.split(b"\x1b[?1049h", 1)[-1], "type after abandoned paste")
                        assert b"UnfinishedFixture" not in p.out.split(b"\x1b[?1049h", 1)[-1]
                        p.tx(b"\x15")
                    else:
                        if mode in ("da1", "no-dock"):
                            p.wait(lambda: b"tsp;q;" in p.out, "probe")
                            if mode == "no-dock":
                                p.tx(msg("r", {"r":"hello","v":1,"term":"tern","kinds":KINDS,"features":[]}))
                            p.tx(b"\x1b[?62;c")
                        p.wait(lambda: classic_frame_ready(p.out), "first complete Classic frame")
                        assert APC + b"o;" not in p.out
                        if mode == "classic":
                            assert APC not in p.out
                    p.tx(b"\x04")
                    p.wait_for_exit(mode + ": graceful exit while draining the PTY")
                    assert p.child.returncode == 0
                    assert_tty_restored(p.slave, p.was, mode)
                    print(f"PASS {mode}: {p.frames} native frames; tty restored")


if __name__ == "__main__":
    main()
