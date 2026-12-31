#!/usr/bin/env python3
"""Actual Linux PTY regression: Omni configuration is independent of model I/O.

Uses Python's standard library and the repository's TSP host, not a model,
physical audio device or personal configuration. The server holds responses
until the assertion finishes, so this is a causality test, not a speed test.
"""
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "manual"))
from tern_pty import Pane

MODEL = "local-fixture"
DRAFT = "OMNI-SETUP-DRAFT"
NEXT_KEY = "OMNI-KEY-AFTER-SELECTION"
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


class HeldModel(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def handle_request(self):
        with self.server.lock:
            self.server.active += 1
            self.server.last = time.monotonic()
            if self.server.hold.is_set():
                self.server.requests.append((self.command, self.path.split("?")[0]))
                self.server.requested.set()
        try:
            if self.server.hold.is_set():
                self.server.release.wait(25)
            path = self.path.split("?")[0]
            if path.endswith("/models"):
                payload = {"object": "list", "data": [{"id": MODEL, "max_model_len": 32768}]}
                status = 200
            elif path == "/props":
                payload = {"default_generation_settings": {"n_ctx": 32768}, "model_alias": MODEL}
                status = 200
            else:
                payload, status = {}, 404
            raw = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            with self.server.lock:
                self.server.active -= 1
                self.server.last = time.monotonic()

    do_GET = do_POST = handle_request


class SetupPane(Pane):
    """Same actual TSP codec as the repository's native-terminal test."""
    def __init__(self, root, binary, port, mode, config, *, persist_session=False):
        self.cwd = root / "workspace"
        self.cwd.mkdir()
        cfg = root / "config"
        cfg.mkdir()
        self.config = cfg / "config.toml"
        self.config.write_text(config)
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 110, 0, 0))
        self.was = termios.tcgetattr(self.slave)
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(root),
            "TERM": "xterm-256color", "TERM_PROGRAM": "tern", "TOTALITY_UI": mode,
            "TOT_CONFIG_DIR": str(cfg), "TOT_DATA_DIR": str(root / "data"),
            "TOT_SKIP_TOOL_PROBE": "1", "NO_COLOR": "1",
            "ALSA_CONFIG_PATH": "/dev/null", "PULSE_SERVER": "unix:/nonexistent-omni-test",
            "HTTP_PROXY": "http://127.0.0.1:9", "HTTPS_PROXY": "http://127.0.0.1:9",
            "ALL_PROXY": "http://127.0.0.1:9", "NO_PROXY": "127.0.0.1,localhost",
        }
        self.child = subprocess.Popen(
            [binary, "--endpoint", f"http://127.0.0.1:{port}/v1",
             "--model", MODEL, *([] if persist_session else ["--no-session"]), "--no-agents-md"],
            cwd=self.cwd, env=env, stdin=self.slave, stdout=self.slave,
            stderr=self.slave, start_new_session=True,
        )
        self.out = self.buf = b""
        self.nodes, self.kids = {}, {}
        self.seq = self.frames = 0
        self.defer_review_ack = self.defer_mode_ack = False
        self.mode = mode

    def text(self):
        return (json.dumps(self.nodes, ensure_ascii=False) if self.mode == "tern"
                else " ".join(CSI.sub(b" ", self.out).decode("utf-8", "replace").split()))

    def paste(self, text):
        self.tx(b"\x1b[200~" + text.encode() + b"\x1b[201~")

    def drain(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if select.select([self.master], [], [], .03)[0]:
                chunk = os.read(self.master, 65536)
                if not chunk:
                    return
                self.buf += chunk
                self.out += chunk
                self.parse()


def check_case(binary, mode, dedicated_remote):
    label = f"{mode}/{'dedicated remote' if dedicated_remote else 'inherited'}"
    config = '[omni]\nprotocol = "disabled"\noutput_audio = false\nmax_audio_seconds = 37\n'
    if dedicated_remote:
        config += 'endpoint = "https://voice.example.invalid/v1"\nallow_remote = false\n'
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HeldModel)
    server.lock = threading.Lock()
    server.hold, server.release, server.requested = (threading.Event() for _ in range(3))
    server.requests, server.active, server.last = [], 0, time.monotonic()
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        with tempfile.TemporaryDirectory(prefix="tot-omni-setup-e2e-") as tmp:
            pane = SetupPane(Path(tmp), binary, server.server_port, mode, config)
            try:
                if mode == "tern":
                    pane.hello()
                else:
                    pane.wait(lambda: MODEL in pane.text(), label + ": startup")
                pane.tx(b"/talk\r")
                if mode == "tern":
                    # The native conversation welcome exposes unconfigured
                    # voice as an explicit setup action now, rather than the
                    # old "not configured" subtitle. Assert the actual idle
                    # surface and disabled live-media route, not stale bytes.
                    def unconfigured_conversation():
                        voice_kind, voice = pane.nodes.get("talk-voice-setup", (None, {}))
                        setup_kind, setup = pane.nodes.get("talk-setup", (None, {}))
                        _, route = pane.nodes.get("talk-destination", (None, {}))
                        return (
                            "talk-welcome" in pane.nodes
                            and voice_kind == "button"
                            and voice.get("text") == "Set up voice"
                            and voice.get("actions", {}).get("click") == "talk-voice-setup"
                            and setup_kind == "button"
                            and setup.get("actions", {}).get("click") == "talk-setup"
                            and "live media off" in route.get("text", "")
                            and "ordinary chat" in route.get("text", "")
                            and "talk-mic" not in pane.nodes
                        )
                    pane.wait(unconfigured_conversation, label + ": unconfigured native conversation")
                else:
                    pane.wait(lambda: "not configured" in pane.text(), label + ": conversation")
                assert pane.config.read_text() == config
                pane.paste(DRAFT)
                pane.wait(lambda: DRAFT in pane.text(), label + ": unsent draft")
                pane.tx(b"\x1bs")
                pane.wait(lambda: "Omni setup" in pane.text() and "mini_cpm_cpp" in pane.text(),
                          label + ": actual Alt+S picker")
                assert pane.config.read_text() == config
                # Allow any startup metadata request to settle before arming
                # the gate. No request associated with selection is allowed.
                def settled():
                    with server.lock:
                        return server.active == 0 and time.monotonic() - server.last >= .2
                pane.wait(settled, label + ": startup settled")
                pane.tx(b"\x1b[B")
                pane.drain(.1)
                server.hold.set()
                pane.tx(b"\r")
                expected = tomllib.loads(config)
                expected["omni"]["protocol"] = "llama_cpp"

                def saved():
                    return tomllib.loads(pane.config.read_text()) == expected
                # A regression requests unrelated model metadata and blocks.
                # Detect the attempted request promptly rather than waiting
                # for an arbitrary performance threshold or server timeout.
                pane.wait(lambda: saved() or server.requested.is_set(),
                          label + ": save while ordinary backend is held", timeout=8)
                assert not server.requested.is_set(), (
                    label + ": protocol selection contacted ordinary backend " + repr(server.requests))
                assert saved(), label + ": explicit protocol wasn't persisted"
                if mode == "tern":
                    pane.wait(lambda: "editor" in pane.nodes, label + ": native editor restored")
                    assert pane.nodes["editor"][1]["text"] == DRAFT
                # The next event must be processed while the gate is still
                # closed; pasting one sentinel makes it observable in the real
                # terminal output as well as the acknowledged TSP document.
                pane.paste(NEXT_KEY)
                pane.wait(lambda: NEXT_KEY in pane.text() or server.requested.is_set(),
                          label + ": next key while backend held", timeout=8)
                assert not server.requested.is_set(), (label, server.requests)
                assert NEXT_KEY in pane.text()
                if mode == "tern":
                    assert pane.nodes["editor"][1]["text"] == DRAFT + NEXT_KEY
                assert saved(), label + ": unrelated config changed"
                if dedicated_remote:
                    pane.wait(lambda: "Captured media requires loopback" in pane.text()
                              or "TLS endpoint" in pane.text(),
                              label + ": unapproved remote media still refused")
                print(f"{label}: persisted, next key rendered, no ordinary model request", flush=True)
            finally:
                # Always unwind controls (even the RED baseline), without
                # leaving a suspended server or real terminal process.
                server.release.set()
                pane.cleanup()
    finally:
        server.release.set()
        server.shutdown()
        server.server_close()
        worker.join(timeout=2)


def timeout(_sig, _frame):
    raise TimeoutError("Omni PTY regression watchdog expired")


def main():
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(90)
    try:
        binary = str(Path(sys.argv[1]).resolve())
        for mode in ("classic", "tern"):
            for remote in (False, True):
                check_case(binary, mode, remote)
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    main()
