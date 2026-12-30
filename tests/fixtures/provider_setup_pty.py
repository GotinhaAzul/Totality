#!/usr/bin/env python3
"""Classic PTY + negotiated Tern, two actual HTTP endpoints, no real models or keys."""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import threading
import time
import tomllib
import unicodedata

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "manual"))
from tern_pty import Model, Pane

OLD = "throwaway-original-provider-key"
NEW = "throwaway-replacement-provider-key"
PROMPT = "Explain the provider-fixture-persistence marker."
ENTER, ESC, DOWN, UP = b"\r", b"\x1b", b"\x1b[B", b"\x1b[A"


class Gateway(Model):
    def do_GET(self):
        auth = self.headers.get("Authorization", "")
        server = self.server
        server.calls.append((self.path, auth))
        server.pause_prepare()
        if not self.path.endswith("/models"):
            return self.reply({}, status=404)
        hold = server.hold
        if hold is not None:
            hold.wait(4)
        if server.auth and auth != "Bearer " + server.auth:
            # Deliberately echo the fake key; the UI must never render error bodies.
            return self.reply({"error": NEW}, status=401)
        if server.manual:
            return self.reply({}, status=404)
        if server.malformed:
            return self.reply({"data": "not-a-list"})
        return self.reply({"data": [{"id": name} for name in server.ids]})

    def do_POST(self):
        auth = self.headers.get("Authorization", "")
        self.server.calls.append((self.path, auth))
        self.server.pause_prepare()
        if not self.path.endswith("/chat/completions"):
            return self.reply({}, status=404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.chats.append((body, auth))
        sse = ('data: {"choices":[{"index":0,"delta":{"content":"Persisted fixture answered."}}]}\n\n'
               'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
               'data: [DONE]\n\n')
        return self.reply(sse.encode(), mime="text/event-stream")

    def reply(self, *args, **kwargs):
        # Cancellation is intentional: a completed, abandoned GET may see a closed socket.
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            super().reply(*args, **kwargs)


def gateway(stack, ids, auth):
    server = stack.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", 0), Gateway))
    server.ids, server.auth = ids, auth
    server.hold, server.hold_prepare = None, None
    server.manual, server.malformed, server.calls, server.chats = False, False, [], []
    server.preparing = threading.Event()
    def pause_prepare():
        hold = server.hold_prepare
        if hold is not None:
            server.preparing.set()
            hold.wait(4)
    server.pause_prepare = pause_prepare
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return server


def url(server):
    return f"http://127.0.0.1:{server.server_port}/v1"


# Reconstruct only the printing/cursor/erase sequences used by Ratatui here.
# Checking the *current* frame avoids accepting text from a dismissed popup.
TOKEN = re.compile(r'\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[([? >!0-9;:]*)([@-~])|\x1b[()][A-Z0-9]|\x1b.|.', re.S)


def screen(data):
    rows = [[" "] * 100 for _ in range(36)]
    x = y = 0
    for m in TOKEN.finditer(data.decode(errors="replace")):
        arg, code = m.groups()
        raw = m.group()
        if code:
            a = [int(s) if s.isdigit() else 0 for s in arg.lstrip("? >!").split(";")]
            n = a[0] or 1
            if code in "Hf":
                y, x = n-1, (a[1] or 1)-1 if len(a)>1 else 0
            elif code == "G": x = n-1
            elif code == "d": y = n-1
            elif code == "A": y -= n
            elif code == "B": y += n
            elif code == "C": x += n
            elif code == "D": x -= n
            elif code == "J" and a[0] in (2, 3): rows = [[" "] * 100 for _ in range(36)]
            elif code == "K" and 0<=y<36:
                start, stop = (x, 100) if a[0]==0 else (0, x+1) if a[0]==1 else (0, 100)
                for j in range(max(0, start), min(100, stop)): rows[y][j]=" "
            x, y = min(max(x, 0), 99), min(max(y, 0), 35)
        elif raw == "\r": x=0
        elif raw == "\n": y=min(35,y+1)
        elif raw == "\b": x=max(0,x-1)
        elif len(raw)==1 and raw.isprintable() and not unicodedata.combining(raw):
            if 0<=x<100: rows[y][x]=raw
            x+=2 if unicodedata.east_asian_width(raw) in ("W","F") else 1
    return ["".join(row) for row in rows]


class UI:
    def __init__(self, pane, mode):
        self.p, self.mode = pane, mode
        self.last = -1
        self._rows = []
        if mode == "tern":
            pane.hello()
        else:
            pane.wait(lambda: b"\x1b[?1049h" in pane.out, "Classic ready")

    def rows(self):
        if self.last != len(self.p.out):
            self._rows, self.last = screen(self.p.out), len(self.p.out)
        return self._rows

    def contains(self, text):
        if self.mode == "tern":
            return any(text in props.get("text", "") for _, props in self.p.nodes.values())
        return any(text in row for row in self.rows())

    def wait(self, text):
        self.p.wait(lambda: self.contains(text), text)

    def paste(self, text):
        self.p.tx(b"\x1b[200~" + text.encode() + b"\x1b[201~")

    def click(self, text):
        self.wait(text)
        if self.mode == "tern":
            id_, props = next((i,p) for i, (_, p) in self.p.nodes.items()
                              if text in p.get("text","") and "click" in p.get("actions", {}))
            self.p.ev({"ev":"action","id":id_,"act":props["actions"]["click"]})
        else:
            y, row = next((i,r) for i,r in enumerate(self.rows()) if text in r)
            x = row.index(text) + 1
            self.p.tx(f"\x1b[<0;{x};{y+1}M\x1b[<0;{x};{y+1}m".encode())

    def close(self):
        self.p.cleanup()


def first_use(binary, mode, factory_endpoint=False):
    """Empty global config; a loopback server reporting no models removes host assumptions."""
    with contextlib.ExitStack() as stack:
        empty = gateway(stack, [], None)
        service = gateway(stack, ["onboarding-fixture"], NEW)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="tot-first-use-")))
        (root / "workspace").mkdir()
        (root / "config").mkdir()
        file = root / "config/config.toml"
        # Only endpoint routing is pinned for deterministic CI. The factory variant
        # runs against the compiled-in loopback default without any connection flags.
        port = None if factory_endpoint else empty.server_port
        with contextlib.closing(UI(Pane(root, binary, port, mode, reuse=True, startup_model=None), mode)) as ui:
            ui.wait("/login setup")
            assert not file.exists(), "onboarding must not write configuration on startup"
            assert b"<api-key>" not in ui.p.out and b"[api-key]" not in ui.p.out
            ui.p.tx(b"/login setup" + ENTER)
            ui.wait("No change takes effect")
            ui.click("Endpoint:")
            ui.wait("Server URL")
            ui.p.tx(b"\x15"); ui.paste(url(service)); ui.p.tx(ENTER)
            ui.click("Credential:"); ui.click("Enter a new API key")
            ui.wait("characters stay hidden"); ui.paste(NEW); ui.wait("••••••••")
            assert NEW.encode() not in ui.p.out and not service.calls
            ui.p.tx(ENTER); ui.click("Test connection & choose model")
            ui.click("onboarding-fixture"); ui.click("Review connection")
            ui.wait("Connect and save")
            assert not file.exists()
            ui.click("Connect and save"); ui.wait("Connected and saved")
            assert NEW.encode() not in ui.p.out
            saved = tomllib.loads(file.read_text())["model"]
            assert (saved["endpoint"], saved["model"], saved["api_key"]) == (url(service), "onboarding-fixture", NEW)
        print(f"PASS {mode}: empty HOME → guided first provider; staging, masked key and confirmed private save", flush=True)


def lane(binary, mode, contained=False):
    with contextlib.ExitStack() as stack:
        old = gateway(stack,["local-fixture"],OLD)
        target = gateway(stack,["alpha","beta"],NEW)
        root=Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="totality-provider-ui-")))
        (root/"workspace").mkdir(); (root/"config").mkdir()
        file=root/"config/config.toml"
        original=(f'[model]\nendpoint = "{url(old)}"\nmodel = "local-fixture"\napi_key = "{OLD}"\nengine = "auto"\n'
                  '[ui]\nmouse = true\ntheme = "default"\n[model_profile.preserved]\ncontext_window = 32768\n')
        file.write_text(original)
        with contextlib.closing(UI(Pane(root,binary,None,mode,reuse=True),mode)) as ui:
            p=ui.p
            if mode=="classic":
                p.tx(b"/settings\r")  # actual settings entry, not a test-only setter
                ui.wait("Settings")
                p.tx(b"Connect a provider")
                ui.wait("Connect a provider")
                p.tx(ENTER)
            else:
                p.tx(b"/login setup\r")
            ui.wait("No change takes effect")
            if mode=="tern": assert "editor" not in p.nodes and "welcome" not in p.nodes
            assert not target.calls
            ui.click("Endpoint:")
            ui.wait("Server URL")
            p.tx(b"\x15");ui.paste("ftp://wrong.test");p.tx(ENTER)
            ui.wait("HTTP or HTTPS")
            p.tx(b"\x15");ui.paste(url(target));p.tx(ENTER)
            ui.wait("Credential: No API key")
            assert not target.calls and file.read_text()==original

            # Hold the response; Esc must still work and stale completion must not install it.
            target.hold=threading.Event()
            ui.click("Test connection & choose model")
            ui.wait("Listing models at")
            p.wait(lambda:bool(target.calls),"explicit listing reached target")
            start=time.monotonic();p.tx(ESC); ui.wait("No change takes effect")
            list_cancel_ms=(time.monotonic()-start)*1000
            assert list_cancel_ms < 2000, "cancel waited for the 3s listing deadline"
            target.hold.set();target.hold=None
            assert file.read_text()==original
            ui.click("Test connection & choose model")
            ui.wait("Authentication rejected")
            ui.click("Credential:")
            ui.click("Enter a new API key")
            ui.wait("characters stay hidden")
            ui.paste(NEW);ui.wait("••••••••")
            assert NEW.encode() not in p.out and OLD.encode() not in p.out
            p.tx(ENTER);ui.wait("Credential: New key")
            target.malformed=True
            ui.click("Test connection & choose model")
            ui.wait("invalid model listing")
            assert file.read_text() == original
            target.malformed=False
            target.manual=True
            ui.click("Test connection & choose model")
            ui.wait("No models advertised")
            ui.paste("manual-model");p.tx(ENTER);ui.wait("ID entered manually")
            assert file.read_text()==original
            target.manual=False
            ui.click("Test & choose model:")
            ui.wait("2/2 models")
            if mode=="tern":
                stale=next(i for i,(_,pp) in p.nodes.items() if pp.get("text","").endswith("alpha"))
            p.tx(b"bet");ui.wait("1/2 models")
            if mode=="tern":
                p.ev({"ev":"action","id":stale,"act":"provider-select"})
            ui.click("beta");ui.wait("Review connection")
            ui.click("Review connection");ui.wait("Connect and save")
            p.tx(ENTER);ui.wait("No change takes effect")   # the safe default is Back
            assert file.read_text()==original
            ui.click("Review connection")
            target.hold_prepare = threading.Event()
            ui.click("Connect and save")
            ui.wait("Preparing the connection")
            p.wait(target.preparing.is_set, "deferred prepare reached the mock")
            start=time.monotonic();p.tx(ESC);ui.wait("Connect and save")
            prepare_cancel_ms=(time.monotonic()-start)*1000
            assert prepare_cancel_ms < 2000, "cancel waited for backend preparation"
            target.hold_prepare.set();target.hold_prepare=None
            assert file.read_text()==original
            ui.click("Connect and save")
            ui.wait("Connected and saved")
            cfg=tomllib.loads(file.read_text())
            assert cfg["model"]=={"endpoint":url(target),"api_key":NEW,"model":"beta","engine":"auto"}
            assert cfg["model_profile"]["preserved"]["context_window"]==32768 and cfg["ui"]["mouse"]
            assert file.stat().st_mode & 0o077 == 0
            assert not any(auth=="Bearer "+OLD for _,auth in target.calls)
            assert NEW.encode() not in p.out and OLD.encode() not in p.out
            p.tx(ENTER)
            if mode=="classic":ui.wait("Connect a provider")
            if mode=="tern" and contained:
                ui.wait("Connect a provider")
                assert "settings" in p.nodes and "editor" not in p.nodes
                ui.click("Connect a provider");ui.wait("No change takes effect")
                ui.click("Back");ui.wait("Connect a provider")
                assert "settings" in p.nodes and "editor" not in p.nodes
        # No endpoint, model, or key flags: send a real chat request after restart.
        with contextlib.closing(UI(Pane(root,binary,None,mode,reuse=True),mode)) as ui:
            p=ui.p
            p.tx(PROMPT.encode()+ENTER)
            def actual():
                return any(body.get("model")=="beta" and auth=="Bearer "+NEW and
                           any(PROMPT in str(m.get("content")) for m in body.get("messages",[]))
                           for body,auth in target.chats)
            p.wait(actual,"real persisted chat request")
            assert not any(auth=="Bearer "+OLD for _,auth in target.calls)
            assert not any(PROMPT in str(body) for body,_ in old.chats)
        print(f"PASS {mode}: entry, draft, cancel, rejection, masking, manual ID, filter, mouse/action, confirmed save & actual restart; "
              f"held listing/prepare cancel {list_cancel_ms:.0f}/{prepare_cancel_ms:.0f} ms",flush=True)


if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__);ap.add_argument("binary")
    ap.add_argument("--mode",choices=["classic","tern"])
    ap.add_argument("--contained",action="store_true",help="require native Settings → provider → Settings as well")
    ap.add_argument("--first-use-only", action="store_true", help="run only blank-home onboarding")
    ap.add_argument("--factory-endpoint", action="store_true", help="use the factory loopback endpoint in the first-use check")
    args=ap.parse_args()
    for mode in ([args.mode] if args.mode else ["classic","tern"]):
        binary = str(Path(args.binary).resolve())
        first_use(binary, mode, factory_endpoint=args.factory_endpoint)
        if not args.first_use_only:
            lane(binary,mode,args.contained)
