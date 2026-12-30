#!/usr/bin/env python3
"""Exercise contained settings via the actual tot entry point on a PTY.

Requires pyte==0.8.2 for Classic cell inspection; the Tern lane negotiates
and acknowledges the native TSP protocol using the existing test host.
Text-only builds explicitly report unavailable device enumeration; no
microphone/speaker is opened, no real model/credentials are needed.
"""
import argparse
import codecs
import contextlib
import http.server
from pathlib import Path
import tempfile
import threading
import tomllib

import pyte

from tern_pty import Model, Pane


class SettingsPane(Pane):
    def __init__(self, *args, **kwargs):
        self.screen = pyte.Screen(100, 36)
        self.stream = pyte.Stream(self.screen)
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        self.native = args[3] == "tern"
        super().__init__(*args, **kwargs)

    def parse(self):
        if self.native:
            super().parse()
        else:
            self.stream.feed(self.decoder.decode(self.buf))
            self.buf = b""

    def shown(self, text):
        if self.native:
            return any(text in str(p.get("text", "")) or text in str(p.get("aria", ""))
                       for _, p in self.nodes.values())
        return text in "\n".join(self.screen.display)

    def ready(self):
        if self.native:
            self.hello()
        else:
            self.wait(lambda: b"\x1b[?1049h" in self.out, "Classic alternate screen")

    def click_label(self, text):
        if self.native:
            node = next(k for k, (_, p) in self.nodes.items()
                        if p.get("actions", {}).get("click") == "settings-action"
                        and text in p.get("text", ""))
            self.ev({"id": node, "ev": "action", "act": "settings-action"})
        else:
            y, row = next((i, row) for i, row in enumerate(self.screen.display) if text in row)
            x = row.index(text)
            self.tx(f"\x1b[<0;{x + 1};{y + 1}M".encode())

    def paste(self, text):
        self.tx(b"\x1b[200~" + text.encode() + b"\x1b[201~")

    def close_settings(self):
        if self.native:
            self.click_label("Close Settings")
            self.wait(lambda: "editor" in self.nodes and "settings" not in self.nodes,
                      "return to native chat")
        else:
            self.tx(b"\x1b")
            self.wait(lambda: not self.shown("Where config lives") and
                      not self.shown("Settings"), "return to Classic chat")

    def exit_clean(self):
        self.tx(b"\x04")
        self.child.wait(timeout=8)
        assert self.child.returncode == 0


def lane(root, binary, port, mode):
    cfg = root / "config/config.toml"
    p = SettingsPane(root, binary, port, mode)
    with contextlib.ExitStack() as cleanup:
        cleanup.callback(p.cleanup)
        p.ready()
        # Direct slash opens the focused popup, never the prompt editor.
        p.tx(b"/settings omni.input_device\r")
        p.wait(lambda: p.shown("Settings · omni.input_device") and p.shown("Auto"), "automatic system input device")
        if mode == "tern":
            assert "settings" in p.nodes and "editor" not in p.nodes
        # No hardware assumption: feature-disabled/empty/actual names all
        # retain the real Auto choice. Cancel first, with no config mutation.
        before = cfg.read_bytes()
        p.tx(b"\x1b")
        p.wait(lambda: p.shown("Input device") and not p.shown("Settings · omni.input_device"), "Esc back to Settings")
        assert cfg.read_bytes() == before
        # Use an actual click to open Input device and save Auto.
        p.click_label("Input device")
        p.wait(lambda: p.shown("Settings · omni.input_device") and p.shown("Auto"), "mouse opened input picker")
        p.click_label("Auto")
        p.wait(lambda: tomllib.loads(cfg.read_text()).get("omni", {}).get("input_device") == "",
               "saved Auto input")
        p.wait(lambda: p.shown("Input device") and not p.shown("Settings · omni.input_device"), "save returns to settings")
        # Switch to another scalar without leaving the settings screen.
        p.tx(b"omni.output_device")
        p.wait(lambda: p.shown("Output device"), "search output device")
        p.tx(b"\r")
        p.wait(lambda: p.shown("Settings · omni.output_device") and p.shown("Auto"), "output popup")
        p.tx(b"\r")
        p.wait(lambda: tomllib.loads(cfg.read_text()).get("omni", {}).get("output_device") == "",
               "saved Auto output")
        p.wait(lambda: not p.shown("Settings · omni.output_device"), "back from output")
        p.tx(b"session.dir")
        p.wait(lambda: p.shown("Session dir") or p.shown("Dir"), "search session directory")
        p.tx(b"\r")
        p.wait(lambda: p.shown("Settings · session.dir"), "text editor")
        p.tx(b"\x15")
        value = str(root / "custom session path")
        p.paste(value)
        p.tx(b"\r")
        p.wait(lambda: tomllib.loads(cfg.read_text()).get("session", {}).get("dir") == value,
               "saved untruncated text")
        p.wait(lambda: p.shown("saved") and not p.shown("Settings · session.dir"), "inline save feedback")
        # Inspect a validation failure in place, without replacing chat draft.
        p.tx(b"budgets.idle_budget")
        p.wait(lambda: p.shown("Idle budget"), "search numeric field")
        p.tx(b"\r")
        p.wait(lambda: p.shown("Settings · budgets.idle_budget"), "numeric editor")
        p.tx(b"\x15")
        p.paste("not-a-number")
        p.tx(b"\r")
        p.wait(lambda: p.shown("not a whole number"), "inline error")
        assert "idle_budget" not in tomllib.loads(cfg.read_text()).get("budgets", {})
        p.tx(b"\x1b")
        p.wait(lambda: p.shown("Idle budget") and not p.shown("Settings · budgets.idle_budget"), "cancel edit to settings")
        p.close_settings()
        if mode == "tern":
            assert b"\x1b[?1049h" not in p.out, "unexpected Classic handoff"
        p.exit_clean()
    p = SettingsPane(root, binary, port, mode, reuse=True)
    with contextlib.ExitStack() as cleanup:
        cleanup.callback(p.cleanup)
        p.ready()
        p.tx(b"/settings session.dir\r")
        p.wait(lambda: p.shown("custom session path"), "persisted value after restart")
        p.tx(b"\x1b")
        p.wait(lambda: p.shown("Dir") and not p.shown("Settings · session.dir"), "return to settings after restart")
        p.close_settings()
        p.exit_clean()
    print(f"PASS {mode}: device menu, click/keyboard, inline text/error, Esc, restart")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for mode in ("classic", "tern"):
            with tempfile.TemporaryDirectory(prefix="tot-settings-pty-") as directory:
                lane(Path(directory), binary, server.server_port, mode)


if __name__ == "__main__":
    main()
