#!/usr/bin/env python3
"""A real PTY and acknowledged TSP host exercise approval while HTTP is held."""
import http.server
import signal
import sys
import tempfile
import threading
import time
from pathlib import Path

from omni_setup_held_backend import HeldModel, MODEL, SetupPane, timeout


def check(binary, frontend):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HeldModel)
    server.lock = threading.Lock()
    server.hold, server.release, server.requested = (threading.Event() for _ in range(3))
    server.requests, server.active, server.last = [], 0, time.monotonic()
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        with tempfile.TemporaryDirectory(prefix="tot-plan-switch-e2e-") as root:
            pane = SetupPane(Path(root), binary, server.server_port, frontend, "")
            try:
                if frontend == "tern":
                    pane.hello()
                else:
                    pane.wait(lambda: MODEL in pane.text(), "startup")
                def settled():
                    with server.lock:
                        return server.active == 0 and time.monotonic() - server.last >= .2
                pane.wait(settled, "startup settled")
                pane.tx(b"/approve\r")
                pane.wait(lambda: "unknown command /approve" in pane.text(), "retired alias")
                for i, (command, notice) in enumerate([
                    ("/plan", "plan mode: read-only tools"),
                    ("/plan approve", "plan approved: the previous mode"),
                    ("/plan", "plan mode: read-only tools"),
                    ("/plan exit", "plan discarded: the previous mode"),
                ]):
                    pane.out = b""
                    marker = f"HELD-PROVIDER-DRAFT-{i}"
                    server.requested.clear()
                    server.release.clear()
                    server.hold.set()
                    pane.tx(command.encode() + b"\r")
                    pane.wait(server.requested.is_set, command + ": real HTTP probe")
                    pane.paste(marker)
                    pane.wait(lambda: marker in pane.text(), command + ": draft visible before HTTP releases", timeout=4)
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == marker
                    pane.tx(b"\r")
                    pane.drain(.1)
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == marker
                    assert all(path != "/v1/chat/completions" for _, path in server.requests)
                    server.hold.clear()
                    pane.out = b""
                    server.release.set()
                    # Ratatui sends sparse diffs; a raw PTY observer cannot
                    # assume a complete phrase appears in any one delta.
                    # Redraw the unchanged view while awaiting the actual
                    # committed notice. No interaction with the model.
                    repaint_at = 0.0
                    def committed():
                        nonlocal repaint_at
                        if notice in pane.text():
                            return True
                        if frontend == "classic" and time.monotonic() >= repaint_at:
                            repaint_at = time.monotonic() + .15
                            pane.tx(b"\x0c")
                        return False
                    pane.wait(committed, command + ": transition completed")
                    pane.tx(b"\x15")
                    pane.drain(.1)
                    pane.wait(settled, command + ": backend settled")
                    assert pane.config.read_text() == "", "session-only plan must not persist config"
                    print(f"{frontend}: {command}: next key rendered before HTTP; transition committed", flush=True)
            finally:
                server.hold.clear()
                server.release.set()
                pane.cleanup()
    finally:
        server.release.set()
        server.shutdown()
        server.server_close()
        worker.join(timeout=2)


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(100)
    try:
        for frontend in ("classic", "tern"):
            check(str(Path(sys.argv[1]).resolve()), frontend)
    finally:
        signal.alarm(0)
