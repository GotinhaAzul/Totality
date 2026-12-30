#!/usr/bin/env python3
"""Direct Settings and /login credential-binding regression; stdlib, loopback-only."""
import argparse
import contextlib
import http.server
import json
from pathlib import Path
import sys
import tempfile
import threading
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "manual"))
from tern_pty import Model, Pane

MARKER = "disposable-endpoint-binding-fixture"


class Gateway(Model):
    def record(self):
        self.server.hits.append(self.headers.get("Authorization") == "Bearer " + MARKER)

    def do_GET(self):
        self.record()
        super().do_GET()

    def do_POST(self):
        self.record()
        super().do_POST()


def server(stack):
    gateway = stack.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", 0), Gateway))
    gateway.hits = []
    threading.Thread(target=gateway.serve_forever, daemon=True).start()
    stack.callback(gateway.shutdown)
    return gateway


def url(gateway):
    return f"http://127.0.0.1:{gateway.server_port}/v1"


def lane(binary, frontend, scenario, red):
    with contextlib.ExitStack() as stack:
        original, other = server(stack), server(stack)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="tot-endpoint-binding-")))
        (root / "workspace").mkdir()
        (root / "config").mkdir()
        cfg = root / "config/config.toml"
        text = f'[model]\nendpoint = "{url(original)}"\nmodel = "local-fixture"\n'
        if scenario == "model":
            text += f'api_key = "{MARKER}"\n'
        else:
            text += f'[vision]\nmodel = "fixture-vision"\napi_key = "{MARKER}"\n'
            if scenario == "vision-explicit":
                text += f'endpoint = "{url(original)}"\n'
        cfg.write_text(text)
        pane = Pane(root, binary, original.server_port, frontend, reuse=True)
        stack.callback(pane.cleanup)
        if frontend == "tern":
            pane.hello()
        else:
            pane.wait(lambda: b"\x1b[?1049h" in pane.out, "Classic screen")
        # A direct command does not require the new settings editor.
        section = "vision" if scenario == "vision-explicit" else "model"
        key = f"{section}.endpoint"
        command = f"/login {url(other)} local-fixture" if scenario == "vision-login" else f"/settings {key} {url(other)}"
        before = len(pane.out)
        pane.tx(command.encode() + b"\r")
        read = lambda: tomllib.loads(cfg.read_text())
        def saved():
            return read().get(section, {}).get("endpoint") == url(other)
        def refused():
            if frontend == "tern":
                return any("Clear " in str(p) and "api_key" in str(p) for _, p in pane.nodes.values())
            new = pane.out[before:]
            return b"Clear" in new and b"api_key" in new
        pane.wait(lambda: saved() or refused(), "endpoint change completed or refused")
        if red:
            assert saved(), "expected prior-version endpoint mutation"
            if scenario == "model":
                assert any(other.hits), "expected fixture bearer forwarded"
            print(f"EXPECTED RED {frontend} {scenario}: changed persisted endpoint")
            return
        assert refused() and not saved(), f"key not bound: {frontend} {scenario}"
        assert cfg.read_text() == text and not other.hits
        assert MARKER.encode() not in pane.out
        if scenario == "model":
            # Equivalent spellings of the same gateway are allowed.
            pane.tx(f"/settings model.endpoint {url(original)}/\r".encode())
            pane.wait(lambda: read()["model"].get("endpoint") == url(original) + "/", "canonical alias saved")
            assert read()["model"]["api_key"] == MARKER and not other.hits
            pane.tx(b"/settings model.api_key -\r")
            pane.wait(lambda: not read()["model"].get("api_key"), "ordinary key cleared")
            pane.tx(f"/settings model.endpoint {url(other)}\r".encode())
            pane.wait(lambda: saved() and bool(other.hits), "new endpoint after explicit clear")
            assert not any(other.hits)
        print(f"PASS {frontend} {scenario}: refused before a request; same gateway/clear checked where applicable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--expect-red", action="store_true")
    args = parser.parse_args()
    for frontend in ("classic", "tern"):
        for scenario in ("model", "vision-inherited", "vision-explicit", "vision-login"):
            lane(str(Path(args.binary).resolve()), frontend, scenario, args.expect_red)


if __name__ == "__main__":
    main()
