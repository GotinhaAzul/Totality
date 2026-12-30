#!/usr/bin/env python3
"""Drive the shipped CLI as a user, across Classic/VT and the Tern wire.

Real PTYs, disposable on-disk settings/sessions/workspaces, one loopback SSE
peer. Third-party dependency: pyte (Classic screen only). See tests/README.md.
"""
from __future__ import annotations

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
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import tomllib

import pyte

sys.path.insert(0, str(Path(__file__).resolve().parent / "manual"))
from tern_pty import KINDS, Pane, msg
from terminal_restore import assert_tty_restored

FIRST, SECOND = "journey-primary", "journey-secondary"
STREAM, CANCEL = "Stream one receipt", "Cancel this response"
RECOVER, RESUME = "After cancellation", "Recall the receipt"
DENY, ALLOW = "Decline a note", "Accept a note"
ERROR, RETRY = "Show a provider error", "Recover from the error"
PREFIX, SUFFIX = "NorthRiver", " SouthBay"
LATE = "NeverAcknowledgeThisTail"
ACK = "NextTurnReady"
WATCHDOG = 18


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def content(message):
    value = message.get("content", "")
    if isinstance(value, list):
        return "".join(part.get("text", "") for part in value if isinstance(part, dict))
    return value or ""


class Backend(http.server.ThreadingHTTPServer):
    """Records application turns, not startup probes; never leaves loopback."""

    daemon_threads = False  # join handlers before checking their errors
    allow_reuse_address = False

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.lock = threading.Lock()
        self.requests = []
        self.gates = {key: threading.Event() for key in (STREAM, CANCEL)}
        self.tail_attempted = threading.Event()
        self.errors = []

    def record(self, request):
        with self.lock:
            self.requests.append(request)

    def turns(self):
        with self.lock:
            return list(self.requests)

    def label(self, req):
        return next((content(m).splitlines()[0] for m in reversed(req["messages"])
                     if m["role"] == "user" and content(m)), "")

    def senders(self, label):
        return [r for r in self.turns() if self.label(r) == label]

    def handle_error(self, *args):
        # AssertionError in a handler would otherwise only print a traceback.
        self.errors.append(repr(sys.exc_info()[1]))


class Handler(http.server.BaseHTTPRequestHandler):
    timeout = WATCHDOG + 8

    def log_message(self, *_):
        pass

    def reply(self, payload, status=200):
        raw = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.path.split("?")[0].endswith("/models"):
            self.reply({"object": "list", "data": [
                {"id": name, "object": "model", "max_model_len": 32768}
                for name in (FIRST, SECOND)]})
        else:
            self.reply({}, 404)

    def do_POST(self):
        try:
            self.post()
        except (BrokenPipeError, ConnectionResetError):
            # Expected when the client cancels before the fixture releases.
            pass

    def post(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(n) or b"{}")
        if not self.path.endswith("/chat/completions") or not body.get("messages"):
            return self.reply({}, 404)
        label = self.server.label(body)
        if label not in (STREAM, CANCEL, RECOVER, RESUME, DENY, ALLOW, ERROR, RETRY):
            return self.reply({"error": {"message": "unknown fixture turn"}}, 400)
        self.server.record(body)
        if label == ERROR:
            return self.reply({"error": {"message": "ReceiptRouteUnavailable", "type": "invalid_request_error"}}, 400)
        check(body.get("stream") is True, "application unexpectedly used non-streamed inference")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def frame(delta, reason=None):
            chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.flush()

        finish = "stop"
        if label in (STREAM, CANCEL):
            frame({"content": PREFIX if label == STREAM else "InFlightSegment"})
            check(self.server.gates[label].wait(WATCHDOG + 8), "fixture gate never released")
            try:
                frame({"content": SUFFIX if label == STREAM else LATE})
            finally:
                if label == CANCEL:
                    self.server.tail_attempted.set()
        elif label in (DENY, ALLOW) and body["messages"][-1]["role"] != "tool":
            name = "accepted" if label == ALLOW else "declined"
            # Streaming function arguments split across frames, including path.
            call = {"name": "write", "arguments": '{"path":"'}
            frame({"tool_calls": [{"index": 0, "id": f"call-{name}", "type": "function", "function": call}]})
            tail = f'{name}.txt","content":"one note"}}'
            frame({"tool_calls": [{"index": 0, "function": {"arguments": tail}}]})
            finish = "tool_calls"
        else:
            frame({"content": {RECOVER: ACK, RESUME: "ReceiptRecalled",
                               DENY: "DeclineRecorded", ALLOW: "AcceptRecorded",
                               RETRY: "ProviderRecovered"}[label]})
        frame({}, finish)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class Terminal(Pane):
    """Pane's real TSP parser, plus an actual VT screen and persistent profile."""

    rows, cols = 40, 110

    def __init__(self, root, binary, port, mode, resume, hold_credit):
        self.mode, self.cwd = mode, root / "project"
        self.screen = pyte.Screen(self.cols, self.rows)
        self.vt = pyte.ByteStream(self.screen)
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ,
                    struct.pack("HHHH", self.rows, self.cols, 0, 0))
        self.was = termios.tcgetattr(self.slave)
        self.out = self.buf = b""
        self.nodes, self.kids = {}, {}
        self.frames = self.seq = self.last_ack = 0
        self.hold_credit = hold_credit
        self.credits = 1 if hold_credit else 2
        self.defer_review_ack = self.defer_mode_ack = False
        self.forbidden = None
        self.guard_raw_tail = b""
        self.closing = False
        # Allowlist, don't inherit real provider tokens, hooks, proxies, or XDG paths.
        env = dict(PATH=os.environ.get("PATH", os.defpath), HOME=str(root),
                   TERM="xterm-256color", LANG="C.UTF-8", TERM_PROGRAM="tern",
                   TOTALITY_UI=mode, NO_COLOR="1", TOT_SKIP_TOOL_PROBE="1",
                   TOT_CONFIG_DIR=str(root / "config"), TOT_DATA_DIR=str(root / "data"),
                   HTTP_PROXY="http://127.0.0.1:9", HTTPS_PROXY="http://127.0.0.1:9",
                   ALL_PROXY="http://127.0.0.1:9", NO_PROXY="localhost,127.0.0.1")
        args = [binary, "--no-agents-md", "--path-jail"]
        if port is not None:
            args += ["--endpoint", f"http://127.0.0.1:{port}/v1", "--model", FIRST]
        if resume:
            args.append("--continue")
        try:
            self.child = subprocess.Popen(args, cwd=self.cwd, env=env,
                                          stdin=self.slave, stdout=self.slave,
                                          stderr=self.slave, start_new_session=True)
        except BaseException:
            os.close(self.master)
            os.close(self.slave)
            raise

    def ev(self, data):
        if data.get("ev") == "ack":
            # No input may be sent to the PTY after the exit key. Drain the
            # program's final output without ACKing a surface being closed.
            if self.closing:
                return
            # Pane invokes this once after *each* applied TSP frame, even when
            # multiple frames arrived in a single PTY read.
            self.reject_visible_marker()
            check(self.seq - self.last_ack <= self.credits,
                  "Tern sent more frames than the host granted")
            if self.hold_credit:
                return
            self.last_ack = data["s"]
        super().ev(data)

    def pump(self, timeout):
        if not select.select([self.master], [], [], timeout)[0]:
            return
        try:
            chunk = os.read(self.master, 65536)
        except OSError as e:
            if e.errno != errno.EIO:
                raise
            return
        if self.mode == "classic":
            if self.forbidden is None:
                self.vt.feed(chunk)
            else:
                # Detect an emitted marker split across PTY reads, even
                # if the application immediately redraws that row.
                data = self.guard_raw_tail + chunk
                token = self.forbidden.encode()
                check(token not in data, "late server suffix entered the VT stream")
                self.guard_raw_tail = data[-len(token):]
                # Independently inspect the emulated screen after each
                # synchronized update (and after the final fragment).
                end_sync = b"\x1b[?2026l"
                pieces = chunk.split(end_sync)
                for i, piece in enumerate(pieces):
                    self.vt.feed(piece + (end_sync if i + 1 < len(pieces) else b""))
                    self.reject_visible_marker()
        else:
            self.out = (self.out + chunk)[-4096:]
            self.buf += chunk
            self.parse()
            check(len(self.buf) <= 2 * 65536, "unterminated or oversized Tern packet")

    def wait(self, pred, step, timeout=WATCHDOG):
        until = time.monotonic() + timeout
        while not pred():
            if self.child.poll() is not None or time.monotonic() >= until:
                raise AssertionError(f"{self.mode}: {step}, exit={self.child.poll()}\n{self.text()[-2700:]}")
            self.pump(0.04)

    def classic_busy(self):
        active = ("Enter steer", "Alt+J next turn", "Alt+J queue next turn",
                  "THIS TURN", "Esc stop · Alt+C chat", "Esc stop · Tab actions",
                  "WAITING FOR YOU")
        return any(hint in row for row in self.screen.display[-6:] for hint in active)

    def wait_idle(self):
        if self.mode == "tern":
            self.wait(lambda: "editor" in self.nodes and "working" not in self.nodes,
                      "idle Tern editor")
        else:
            # A response token may already be on screen while the model's
            # turn is still active. The actual Classic activity footer owns
            # these key hints, which disappear only after the turn settles.
            self.wait(lambda: not self.classic_busy(), "idle Classic composer")

    def text(self):
        if self.mode == "classic":
            return "\n".join(self.screen.display)
        return "\n".join(str(v) for _, props in self.nodes.values()
                         for k, v in props.items() if k in ("text", "label", "value", "placeholder"))

    def reject_visible_marker(self):
        if self.forbidden is not None:
            check(self.forbidden not in self.text(), f"late server suffix rendered by {self.mode}")

    def see(self, text):
        self.wait(lambda: text in self.text(), f"visible: {text}")

    def ready(self, expected_model):
        if self.mode == "tern":
            self.wait(lambda: b"tsp;q;" in self.out, "TSP query")
            self.tx(msg("r", {"r": "hello", "v": 1, "term": "tern", "kinds": KINDS,
                             "features": ["dock", "styles", "font"], "credits": self.credits,
                             "apc": 65536, "cols": self.cols}) + b"\x1b[?62;c")
            self.wait(lambda: "editor" in self.nodes, "TSP editor")
        else:
            self.see(expected_model)

    def submit(self, text):
        self.wait_idle()
        if self.mode == "tern":
            if text.startswith("/"):
                # Edit then press real Enter: "send" is not a slash-command shortcut.
                self.ev({"id": "editor", "ev": "edit", "from": 0, "to": 0, "len": 0,
                         "cursor": len(text.encode("utf-16-le")) // 2, "text": text})
                self.wait(lambda: self.nodes.get("editor", (None, {}))[1].get("text") == text,
                          "slash draft awaiting user confirmation")
                self.tx(b"\r")
            else:
                self.ev({"id": "editor", "ev": "send", "text": text})
        else:
            self.tx(text.encode() + b"\r")

    def finish(self):
        # Ctrl+D is deliberately ignored by the app during an active turn.
        # Issue it exactly once, only after the interface shows idle. Continue
        # draining the PTY; an undrained kernel output queue must not block
        # the application's final frame, summary or terminal restoration.
        self.wait_idle()
        self.closing = True
        self.tx(b"\x04")
        until = time.monotonic() + WATCHDOG
        while self.child.poll() is None:
            check(time.monotonic() < until,
                  f"{self.mode}: exit did not finish after the idle Ctrl+D\n{self.text()[-2700:]}")
            self.pump(0.04)
        check(self.child.returncode == 0, f"{self.mode}: failed exit: {self.child.returncode}")
        assert_tty_restored(self.slave, self.was, self.mode)


def messages(request, role):
    return [content(m) for m in request["messages"] if m["role"] == role]


def session_entries(root):
    paths = [p for p in (root / "data" / "sessions").glob("*/*.jsonl") if p.name != "prompt_history.jsonl"]
    check(len(paths) == 1, f"expected one session, found {paths}")
    return [json.loads(line) for line in paths[0].read_text().splitlines()]


@contextlib.contextmanager
def frontend(root, binary, port, mode, *, resume=False, expected_model=FIRST, hold_credit=False):
    terminal = Terminal(root, binary, port, mode, resume, hold_credit)
    try:
        terminal.ready(expected_model)
        yield terminal
        terminal.finish()
    finally:
        terminal.cleanup()


def conversation(root, binary, peer, mode):
    with frontend(root, binary, peer.server_port, mode) as ui:
        ui.submit("/login")
        ui.see(f"127.0.0.1:{peer.server_port}")
        ui.submit("/model " + SECOND)
        ui.see("model: " + SECOND)
        ui.submit(STREAM)
        ui.see(PREFIX)
        check(SUFFIX not in ui.text(), "showed unreceived response")
        peer.gates[STREAM].set()
        ui.see(PREFIX + SUFFIX)
        ui.submit(CANCEL)
        ui.see("InFlightSegment")
        ui.tx(b"\x03")  # interrupt a turn, not the process
        ui.see("turn cancelled")
        ui.forbidden = LATE
        ui.submit(RECOVER)
        ui.see(ACK)
        # Crucially the stale stream is still held while the next turn finishes.
        peer.gates[CANCEL].set()
        check(peer.tail_attempted.wait(WATCHDOG), "fixture did not attempt delivery of the stale suffix")
        # A fresh, unique local result obliges us to keep consuming screen
        # updates after the late write, not merely inspect a pre-release view.
        ui.submit("/model " + SECOND)
        ui.see("model: " + SECOND + " (unchanged)")
    check(all(len(peer.senders(label)) == 1 for label in (STREAM, CANCEL, RECOVER)),
          "an accepted prompt was dropped or replayed")
    check(all(r["model"] == SECOND for r in peer.turns()), "model switch did not affect actual inference")
    journal = session_entries(root)
    users = [e["data"]["content"] for e in journal if e["type"] == "user"]
    answers = [e["data"].get("content") for e in journal if e["type"] == "assistant"]
    check(users == [STREAM, CANCEL, RECOVER], "wrong user journal order")
    check(answers.count(PREFIX + SUFFIX) == 1 and answers.count(ACK) == 1,
          "lost/duplicate streamed answer in journal")
    check(LATE not in json.dumps(journal), "late stream leaked into journal")

    opposite = "tern" if mode == "classic" else "classic"
    with frontend(root, binary, peer.server_port, opposite, resume=True) as ui:
        ui.see(ACK)  # resumed UI, before sending anything to the provider
        ui.submit(RESUME)
        ui.see("ReceiptRecalled")
    recalled = peer.senders(RESUME)
    check(len(recalled) == 1, "resume resubmitted the continuation")
    user_context = [m.splitlines()[0] for m in messages(recalled[0], "user")]
    assistant_context = messages(recalled[0], "assistant")
    for expected in [STREAM, RECOVER, RESUME]:
        check(user_context.count(expected) == 1, f"missing/duplicate resumed user context: {expected}")
    check(assistant_context.count(PREFIX + SUFFIX) == 1 and assistant_context.count(ACK) == 1,
          "provider did not receive the completed turns after restart")
    check(LATE not in json.dumps(recalled[0]), "cancelled tail reached the next process")
    check(len([e for e in session_entries(root) if e["type"] == "session"]) == 1, "unexpected fresh session")


def tool_decisions(root, binary, peer, mode):
    with frontend(root, binary, peer.server_port, mode) as ui:
        for prompt, file, decision, reply in [(DENY, "declined", "no", "DeclineRecorded"),
                                               (ALLOW, "accepted", "once", "AcceptRecorded")]:
            dest = ui.cwd / f"{file}.txt"
            ui.submit(prompt)
            if mode == "tern":
                ui.wait(lambda: "review" in ui.nodes, "review rendered")
            else:
                ui.wait(lambda: any(dest.name in row and "approv" in row.lower()
                                    for row in ui.screen.display), "visible approval for " + dest.name)
            ui.see(dest.name)
            check(not dest.exists(), "write executed before decision")
            if mode == "tern":
                ui.answer(decision)
            else:
                ui.tx(b"\x1bn" if decision == "no" else b"\x1by")
            ui.see(reply)
            calls = peer.senders(prompt)
            check(len(calls) == 2, "expected request and exactly one post-decision continuation")
            # Some adapters normalize external IDs. The provider must see the
            # *matching* call/result, with the same intended path and contents.
            trailing = calls[-1]["messages"][-2:]
            check([m["role"] for m in trailing] == ["assistant", "tool"], "missing tool continuation")
            actions = trailing[0].get("tool_calls", [])
            check(len(actions) == 1 and actions[0]["id"] == trailing[1].get("tool_call_id"),
                  "tool result does not reference the assistant's call")
            action = actions[0]["function"]
            check(action["name"] == "write" and json.loads(action["arguments"]) ==
                  {"path": dest.name, "content": "one note"}, "fragmented arguments did not round trip")
            check(dest.name in content(trailing[1]), "provider receipt names the wrong file")
            if decision == "no":
                check(not dest.exists(), "rejected write modified workspace")
            else:
                check(dest.read_bytes() == b"one note", "approved edit did not reach requested file")
        ui.submit(ERROR)
        ui.see("ReceiptRouteUnavailable")
        ui.submit(RETRY)
        ui.see("ProviderRecovered")
    journal = session_entries(root)
    receipts = [e["data"] for e in journal if e["type"] == "tool_result"]
    check(len(receipts) == 2, f"unexpected tool receipt count: {len(receipts)}")
    check([r["is_error"] for r in receipts] == [True, False], "denial and success not distinguished in ledger")
    check(not (root / "project" / "declined.txt").exists(), "rejected file appeared later")
    check(len(peer.senders(RETRY)) == 1, "post-error prompt replayed")
    check(any(e["type"] == "error" and "ReceiptRouteUnavailable" in e["data"]["message"]
              for e in journal), "specific provider failure missing from journal")


def offline_settings_login(root, binary, peer, mode):
    # Reserve a non-listening loopback port: guaranteed ECONNREFUSED, no race
    # with an arbitrary unused port, DNS, live model host or timed test hook.
    with socket.socket() as offline:
        offline.bind(("127.0.0.1", 0))
        port = offline.getsockname()[1]
        with frontend(root, binary, port, mode) as ui:
            ui.submit("/login")
            ui.see(f"127.0.0.1:{port}")
            ui.submit("/settings ui.bell false")
            ui.see("ui.bell = false (saved")
            config = root / "config" / "config.toml"
            before = config.read_bytes()
            ui.submit("/settings ui.bell neither")
            ui.see("ui.bell: use true or false")
            check(before == config.read_bytes(), "invalid setting altered the saved profile")
            new = f"http://127.0.0.1:{peer.server_port}/v1"
            ui.submit(f"/login {new} {SECOND}")
            ui.see(f"logged in · {SECOND} · saved")
            ui.submit(RETRY)
            ui.see("ProviderRecovered")
    # Do not supply CLI overrides for this new process. It can only find the
    # fixture and selected model by loading the connection saved by /login.
    with frontend(root, binary, None, mode, expected_model=SECOND) as ui:
        ui.submit(RESUME)
        ui.see("ReceiptRecalled")
    sent = peer.turns()
    check([peer.label(req) for req in sent] == [RETRY, RESUME]
          and all(req["model"] == SECOND for req in sent),
          "saved endpoint/model not effective in both processes")
    settings = tomllib.loads(config.read_text())
    check(settings["ui"]["bell"] is False, "saved setting lost during login/restart")
    check(settings["permissions"]["rules"][0]["id"] == "fixture-note",
          "saving settings/login discarded unrelated user configuration")


def exit_after_held_stream(root, binary, peer, mode):
    # Reproduce the exit race causally: the first streamed token is visible,
    # but the backend cannot complete until the host waits for the idle
    # composer. A driver that sends Ctrl+D too early must not pass.
    released = False
    quit_count = 0
    with frontend(root, binary, peer.server_port, mode) as ui:
        ui.submit(STREAM)
        ui.see(PREFIX)
        check(not peer.gates[STREAM].is_set(), "stream completed before the idle barrier")
        if mode == "classic":
            check(ui.classic_busy(), "expected active Classic composer")
        else:
            check("working" in ui.nodes, "expected active Tern turn")
        pump = ui.pump
        tx = ui.tx

        def release_while_waiting(timeout):
            nonlocal released
            if not released:
                check(not ui.closing, "driver attempted to quit while upstream was held")
                released = True
                peer.gates[STREAM].set()
            pump(timeout)

        def checked_tx(data):
            nonlocal quit_count
            if data == b"\x04":
                check(released, "quit was sent before waiting for idle")
                quit_count += 1
            tx(data)

        # Observe and release the fixture in the driver's normal read loop;
        # nothing changes inside the actual child or its persisted state.
        ui.pump = release_while_waiting
        ui.tx = checked_tx
    check(released and quit_count == 1, "expected one idle exit, not repeated Ctrl+D")
    answers = [row["data"]["content"] for row in session_entries(root) if row["type"] == "assistant"]
    check(answers == [PREFIX + SUFFIX], "full answer was not persisted before exit")


def tern_credit(root, binary, peer, mode):
    with frontend(root, binary, peer.server_port, mode, hold_credit=True) as ui:
        check(ui.seq == 1 and ui.last_ack == 0, "expected one frame in flight")
        ui.submit(STREAM)
        ui.wait(lambda: len(peer.senders(STREAM)) == 1, "request despite exhausted frame credit")
        peer.gates[STREAM].set()

        def committed():
            # Partial final lines are possible while the child appends. Require
            # a *complete* matching assistant record as the causal barrier.
            for path in (root / "data" / "sessions").glob("*/*.jsonl"):
                if path.name == "prompt_history.jsonl":
                    continue
                for line in path.read_bytes().splitlines(keepends=True):
                    if line.endswith(b"\n"):
                        entry = json.loads(line)
                        if entry["type"] == "assistant" and entry["data"]["content"] == PREFIX + SUFFIX:
                            return True
            return False

        ui.wait(committed, "completed model turn persisted while Tern was backpressured")
        check(ui.seq == 1 and PREFIX not in ui.text(), "host displayed an uncredited update")
        ui.hold_credit = False
        ui.ev({"ev": "ack", "s": ui.seq})
        ui.see(PREFIX + SUFFIX)
        ui.submit(RECOVER)
        ui.see(ACK)
    check([peer.label(req) for req in peer.turns()] == [STREAM, RECOVER],
          "releasing Tern frame credit replayed or lost a turn")


def run(binary, case, mode):
    with tempfile.TemporaryDirectory(prefix="tot-system-journey-") as tmp:
        root = Path(tmp)
        (root / "project").mkdir()
        (root / "config").mkdir()
        (root / "config" / "config.toml").write_text(
            '[[permissions.rules]]\nid = "fixture-note"\ntool = "write"\naction = "ask"\n')
        with Backend() as peer:
            thread = threading.Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
            thread.start()
            try:
                case(root, binary, peer, mode)
            except Exception as e:
                e.add_note(f"Recorded fixture turns: {[peer.label(req) for req in peer.turns()]}; errors: {peer.errors}")
                raise
            finally:
                for gate in peer.gates.values():
                    gate.set()
                peer.shutdown()
                thread.join()
        check(not peer.errors, f"fixture server failed: {peer.errors}")
        print(f"PASS {case.__name__} ({mode})", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    frontends = ("classic", "tern")
    flows = {conversation: frontends, tool_decisions: frontends, offline_settings_login: frontends,
             exit_after_held_stream: frontends, tern_credit: ("tern",)}
    parser.add_argument("--case", choices=[f.__name__ for f in flows])
    parser.add_argument("--ui", choices=frontends)
    args = parser.parse_args()
    selected = [(flow, mode) for flow, modes in flows.items() for mode in modes
                if (not args.case or args.case == flow.__name__) and (not args.ui or args.ui == mode)]
    if not selected:
        parser.error("this case does not support the selected frontend")
    for flow, mode in selected:
        run(str(args.binary.resolve()), flow, mode)
