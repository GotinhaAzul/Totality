#!/usr/bin/env python3
"""Classic/Tern real PTY: explicit login and scalar rebuild must not await HTTP."""
import http.server
import signal
import sys
import tempfile
import threading
import time
import tomllib
from pathlib import Path

from omni_setup_held_backend import HeldModel, MODEL, SetupPane, timeout

SECRET = "fixture-only-key"
ROTATE = "fixture-rotation-key"
PEER = "fixture-other-instance-key"


class HeldAuthModel(HeldModel):
    def handle_request(self):
        # Store only classifications of the disposable fixture keys.
        self.server.auth.append(
            {f"Bearer {SECRET}": "initial", f"Bearer {ROTATE}": "rotation",
             f"Bearer {PEER}": "other"}.get(self.headers.get("Authorization"), "none")
        )
        super().handle_request()

    do_GET = do_POST = handle_request


def server_fixture():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HeldAuthModel)
    server.lock = threading.Lock()
    server.hold, server.release, server.requested = (threading.Event() for _ in range(3))
    server.requests, server.active, server.last = [], 0, time.monotonic()
    server.auth = []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def check(binary, frontend):
    original, a = server_fixture()
    target, b = server_fixture()
    try:
        with tempfile.TemporaryDirectory(prefix="tot-login-setting-e2e-") as root:
            pane = SetupPane(Path(root), binary, original.server_port, frontend, '[ui]\nbell = false\n')
            try:
                if frontend == "tern":
                    pane.hello()
                else:
                    pane.wait(lambda: MODEL in pane.text(), "startup")
                def settled(server):
                    with server.lock:
                        return server.active == 0 and time.monotonic() - server.last >= .2
                pane.wait(lambda: settled(original), "startup settled")
                endpoint = f"http://127.0.0.1:{target.server_port}/v1"
                for i, (command, notice) in enumerate([
                    (f"/login {endpoint} {MODEL} {SECRET}", "logged in ·"),
                    ("/settings budgets.idle_budget 13", "budgets.idle_budget = 13 (saved"),
                ]):
                    before = pane.config.read_bytes()
                    target.requested.clear()
                    target.hold.set()
                    target.release.clear()
                    marker = f"HELD-EDIT-DRAFT-{i}"
                    pane.tx(command.encode() + b"\r")
                    pane.wait(target.requested.is_set, f"{frontend} actual HTTP probe")
                    # No commit while the candidate endpoint is held.
                    assert pane.config.read_bytes() == before
                    pane.paste(marker)
                    pane.wait(lambda: marker in pane.text(), f"{frontend} next key before HTTP release", timeout=4)
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == marker
                    pane.tx(b"\r")
                    pane.drain(.1)
                    assert pane.config.read_bytes() == before
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == marker
                    assert not any(path.endswith("/chat/completions") for _, path in target.requests)
                    target.hold.clear()
                    pane.out = b""
                    target.release.set()
                    repaint_at = 0.0
                    def committed():
                        nonlocal repaint_at
                        if notice in pane.text():
                            return True
                        if frontend == "classic" and time.monotonic() >= repaint_at:
                            repaint_at = time.monotonic() + .15
                            pane.tx(b"\x0c")
                        return False
                    pane.wait(committed, f"{frontend} commit receipt")
                    saved = tomllib.loads(pane.config.read_text())
                    assert saved["ui"]["bell"] is False
                    assert saved["model"]["endpoint"] == endpoint
                    assert saved["model"]["api_key"] == SECRET
                    assert saved["model"]["model"] == MODEL
                    if i:
                        assert saved["budgets"]["idle_budget"] == 13
                    if frontend == "tern":
                        assert pane.nodes["editor"][1]["text"] == marker
                    assert SECRET not in pane.text(), "secret reflected after connection commit"
                    pane.tx(b"\x15")
                    pane.drain(.1)
                    pane.wait(lambda: settled(target), "target settled")
                    print(f"{frontend}: {'setting' if i else 'explicit login'}: draft live before HTTP release, saved only after", flush=True)

                # An independently saved connection can change both host and
                # key while this other candidate is checking its destination.
                # Preserve that newer binding, and keep the active runtime old.
                target.requested.clear()
                target.release.clear()
                target.hold.set()
                auth_start = len(target.auth)
                pane.tx(f"/login {endpoint} {MODEL} {ROTATE}\r".encode())
                pane.wait(target.requested.is_set, "rotation actually reached the original host")
                external = pane.config.read_text().replace(
                    endpoint, f"http://127.0.0.1:{original.server_port}/v1"
                ).replace(SECRET, PEER)
                pane.config.write_text(external)
                pane.out = b""
                target.hold.clear()
                target.release.set()
                repaint_at = 0.0
                def rejected():
                    nonlocal repaint_at
                    if "not applied, not saved" in pane.text():
                        return True
                    if frontend == "classic" and time.monotonic() >= repaint_at:
                        repaint_at = time.monotonic() + .15
                        pane.tx(b"\x0c")
                    return False
                pane.wait(rejected, f"{frontend} stale destination refused")
                assert pane.config.read_text() == external
                assert target.auth[auth_start:] and set(target.auth[auth_start:]) == {"rotation"}
                assert ROTATE not in pane.text() and PEER not in pane.text()
                pane.out = b""
                pane.tx(b"/login\r")
                pane.wait(lambda: endpoint in pane.text(), f"{frontend} active runtime remains at prior host")
                assert pane.config.read_text() == external
                print(f"{frontend}: login host/key CAS preserved different-instance change", flush=True)
            finally:
                target.hold.clear()
                target.release.set()
                pane.cleanup()
    finally:
        for server, thread in ((original, a), (target, b)):
            server.hold.clear()
            server.release.set()
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(90)
    try:
        for frontend in ("classic", "tern"):
            check(str(Path(sys.argv[1]).resolve()), frontend)
    finally:
        signal.alarm(0)
