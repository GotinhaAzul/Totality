#!/usr/bin/env python3
"""Exercise session handoff in a real PTY with isolated history and held HTTP."""
import fcntl
import http.server
import json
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
        with tempfile.TemporaryDirectory(prefix="tot-session-test-") as tmp:
            root = Path(tmp)
            pane = SetupPane(root, binary, server.server_port, frontend, "", persist_session=True)
            try:
                if frontend == "tern":
                    pane.hello()
                else:
                    pane.wait(lambda: MODEL in pane.text(), "startup")

                def files():
                    return [p for p in (root / "data").rglob("*.jsonl")
                            if p.name != "prompt_history.jsonl"
                            and p.read_text().startswith('{"v":')]

                def settled():
                    with server.lock:
                        return server.active == 0 and time.monotonic() - server.last >= .3

                def wait_text(marker):
                    repaint_at = 0.0

                    def seen():
                        nonlocal repaint_at
                        if marker in pane.text():
                            return True
                        if frontend == "classic" and time.monotonic() >= repaint_at:
                            repaint_at = time.monotonic() + .15
                            pane.tx(b"\x0c")
                        return False

                    pane.wait(seen, frontend + ": " + marker, timeout=5)

                # Deterministic offline user history, through the actual UI.
                pane.tx(b"USER-FIXTURE-ONE\r")
                pane.wait(lambda: any("USER-FIXTURE-ONE" in f.read_text() for f in files()),
                          "synthetic original user entry")
                pane.wait(settled, "initial turn settled")
                pane.drain(.3)
                original = next(f for f in files() if "USER-FIXTURE-ONE" in f.read_text())
                for pick in (False, True):
                    if pick:
                        pane.out = b""
                        pane.tx(b"/resume\r")
                        wait_text("USER-FIXTURE-ONE")
                    server.requested.clear()
                    server.release.clear()
                    server.hold.set()
                    pane.out = b""
                    pane.tx(b"\r" if pick else b"/new\r")
                    pane.wait(server.requested.is_set, "held HTTP during session change", timeout=8)
                    draft = "DRAFT-RESUME" if pick else "DRAFT-NEW"
                    pane.paste(draft)
                    wait_text(draft)
                    pane.tx(b"\r")
                    pane.drain(.1)
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == draft
                    # Losing this lock would allow a second writer to race
                    # the old session before the replacement is even usable.
                    live = next(f for f in files() if f != original) if pick else original
                    with Path(str(live) + ".lock").open("r+") as lock:
                        try:
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        except BlockingIOError:
                            pass
                        else:
                            raise AssertionError("current session writer released before commit")
                    assert not any("chat/completions" in p for _, p in server.requests)
                    pane.out = b""
                    server.hold.clear()
                    server.release.set()
                    wait_text("session:" if pick else "new session")
                    if pick:
                        wait_text("USER-FIXTURE-ONE")
                    pane.tx(b"\x15")
                    pane.drain(.1)
                    pane.wait(settled, "change settled")
                    print(f"{frontend}: {'explicit resume' if pick else 'new'}: "
                          "draft edited before HTTP, no premature send, transition acknowledged", flush=True)
                assert len(files()) == 2
                assert sum("USER-FIXTURE-ONE" in line for line in original.read_text().splitlines()) == 1
                for f in files():
                    for line in f.read_text().splitlines():
                        json.loads(line)
                        assert "DRAFT-NEW" not in line and "DRAFT-RESUME" not in line
            finally:
                server.hold.clear()
                server.release.set()
                pane.cleanup()
    finally:
        server.shutdown()
        server.server_close()
        worker.join(timeout=2)


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(90)
    try:
        for frontend in sys.argv[2:] or ("classic", "tern"):
            check(str(Path(sys.argv[1]).resolve()), frontend)
    finally:
        signal.alarm(0)
