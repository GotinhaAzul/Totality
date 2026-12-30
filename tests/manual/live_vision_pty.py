#!/usr/bin/env python3
"""Native consent and vision lifecycle through the actual Classic/Tern CLI.

A scripted loopback FC endpoint and a fixture executable named ffmpeg intercept
the X11 command *before* opening any display. The private ALSA configuration
exposes no capture devices. No camera, screen, mic, credentials or real model
are used. Requires pyte==0.8.2, aiohttp==3.11.13, and FFmpeg.
"""
import argparse
import asyncio
import codecs
import contextlib
import http.server
import json
import os
from pathlib import Path
import pty
import fcntl
import select
import shutil
import struct
import subprocess
import tempfile
import termios
import threading
import time

from aiohttp import web, WSMsgType
import pyte
from tern_pty import Model, Pane, SF, msg


class Backend:
    def __init__(self):
        self.sessions = []
        self.messages = []
        self.closed = 0
        self.release = False
        self.ready = threading.Event()
        self.loop = asyncio.new_event_loop()

    async def websocket(self, request):
        ws = web.WebSocketResponse(protocols=["map.realtime"])
        await ws.prepare(request)
        self.sessions.append(request.query.get("mode"))
        try:
            event = await ws.receive(timeout=5)
            if event.type != WSMsgType.TEXT:
                return ws
            init = json.loads(event.data)
            assert init["type"] == "session.init"
            assert init["payload"]["input_mode"] == "omni"
            while not self.release:
                try:
                    event = await asyncio.wait_for(ws.receive(), .05)
                    if event.type != WSMsgType.TEXT:
                        return ws
                    self.messages.append(json.loads(event.data))
                except asyncio.TimeoutError:
                    pass
            await ws.send_json({
                "type": "session.created", "session_id": "fixture",
                "model": "local-fixture", "mode": "omni",
                "session_config": {"fc_duplex": True, "input_mode": "omni",
                                   "generate_audio": False},
            })
            async for event in ws:
                if event.type == WSMsgType.TEXT:
                    self.messages.append(json.loads(event.data))
        finally:
            self.closed += 1
        return ws

    async def start(self):
        app = web.Application()
        app.router.add_get("/v1/realtime", self.websocket)
        self.runner = web.AppRunner(app)
        await self.runner.setup()
        site = web.TCPSite(self.runner, "127.0.0.1", 0)
        await site.start()
        self.port = site._server.sockets[0].getsockname()[1]
        self.ready.set()

    def __enter__(self):
        def run():
            asyncio.set_event_loop(self.loop)
            self.loop.run_until_complete(self.start())
            self.loop.run_forever()
            self.loop.run_until_complete(self.runner.cleanup())
            self.loop.close()
        self.thread = threading.Thread(target=run, daemon=True)
        self.thread.start()
        assert self.ready.wait(5), "loopback websocket setup"
        return self

    def __exit__(self, *_):
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join(10)
        assert not self.thread.is_alive()


class VisionPane(Pane):
    def __init__(self, root, binary, port, realtime, mode):
        self.native = mode == "tern"
        self.screen = pyte.Screen(100, 36)
        self.stream = pyte.Stream(self.screen)
        self.decoder = codecs.getincrementaldecoder("utf8")(errors="replace")
        self.hold_ack = False
        self.cwd = root / "workspace"
        self.cwd.mkdir()
        cfg = root / "config"
        cfg.mkdir()
        (cfg / "config.toml").write_text(f'[model]\ncontext_window=131072\n'
            f'[omni]\nprotocol="mini_cpm"\nendpoint="http://127.0.0.1:{realtime}/v1"\n'
            'output_audio=false\nmax_audio_seconds=2\ninput_device="fixture-missing"\n')
        (root / "alsa.conf").write_text('pcm.fixture_unused { type null }\n')
        bin_dir = root / "bin"
        bin_dir.mkdir()
        real = shutil.which("ffmpeg")
        assert real, "FFmpeg is required for the fixture"
        script = bin_dir / "ffmpeg"
        script.write_text("#!/usr/bin/env python3\n"
            "import os, pathlib, sys, time\n"
            f"r = pathlib.Path({str(root)!r})\n"
            "args = sys.argv[1:]\n"
            "assert args[:8] == ['-nostdin','-loglevel','error','-f','x11grab','-framerate','4','-i'], args\n"
            "assert args[8] == ':97', args\n"
            "(r/'ffmpeg.pid').write_text(str(os.getpid()))\n"
            "mode = (r/'fixture-mode').read_text()\n"
            "if mode == 'hold':\n    time.sleep(30)\n"
            "elif mode == 'invalid':\n    sys.stdout.buffer.write(b'not png frame'); sys.stdout.flush(); time.sleep(30)\n"
            "else:\n"
            f"    os.execv({real!r}, [{real!r}, '-nostdin','-loglevel','error','-re','-f','lavfi','-i','testsrc=size=160x100:rate=4'] + args[9:])\n")
        script.chmod(0o700)
        self.root = root
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 100, 0, 0))
        self.was = termios.tcgetattr(self.slave)
        env = {k:v for k,v in os.environ.items() if not k.startswith(("TOT_","LH_","XDG_"))
               and k not in ("TMUX","ZELLIJ","STY","TERN_TSP","WAYLAND_DISPLAY","DISPLAY")}
        env.update(HOME=str(root), TERM="xterm-256color", TERM_PROGRAM="tern",
                   TOTALITY_UI=mode, TOT_CONFIG_DIR=str(cfg), TOT_DATA_DIR=str(root/"data"),
                   NO_COLOR="1", DISPLAY=":97", XDG_SESSION_TYPE="x11",
                   ALSA_CONFIG_PATH=str(root/"alsa.conf"),
                   PATH=str(bin_dir)+os.pathsep+env["PATH"])
        self.child = subprocess.Popen([binary,"--endpoint",f"http://127.0.0.1:{port}/v1",
            "--model","local-fixture","--no-session","--no-agents-md"],
            cwd=self.cwd,env=env,stdin=self.slave,stdout=self.slave,stderr=self.slave,start_new_session=True)
        self.buf = self.out = b""
        self.nodes, self.kids = {}, {}
        self.seq = self.frames = 0
        self.defer_review_ack = self.defer_mode_ack = False

    def ev(self, data):
        if self.hold_ack and data["ev"] == "ack":
            return
        super().ev(data)

    def parse(self):
        if self.native:
            super().parse()
        else:
            self.stream.feed(self.decoder.decode(self.buf))
            self.buf = b""

    def shown(self, text):
        if self.native:
            return any(text in json.dumps(p, ensure_ascii=False) for _, p in self.nodes.values())
        return text in "\n".join(self.screen.display)

    def picker(self):
        return "picker.rows" in self.nodes if self.native else self.shown("Share with")

    def settle(self, seconds=.25):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            if select.select([self.master], [], [], .02)[0]:
                chunk = os.read(self.master, 65536)
                self.buf += chunk
                self.out += chunk
                self.parse()

    def pid(self):
        p = self.root/"ffmpeg.pid"
        return int(p.read_text()) if p.exists() and p.read_text().strip() else None

    def reaped(self, pid):
        return not Path(f"/proc/{pid}").exists()


def lane(root, binary, ordinary, mode, expect_red):
    with Backend() as server:
        p = VisionPane(root, binary, ordinary, server.port, mode)
        with contextlib.ExitStack() as cleanup:
            cleanup.callback(p.cleanup)
            if p.native:
                p.hello()
            else:
                p.wait(lambda: b"\x1b[?1049h" in p.out, "Classic launch")
            p.tx(b"/talk\r")
            p.wait(lambda: p.shown("CONVERSATION") or "talk-title" in p.nodes, "conversation")
            p.tx(b"retained draft")
            p.settle()
            # Alt+V and Enter are already queued before the destination picker
            # exists. A host with no frame ACK must be equally inert.
            if p.native:
                p.hold_ack = True
            p.tx(b"\x1bv\r")
            p.settle(.6)
            if expect_red:
                assert server.sessions or not p.picker(), "RED unexpectedly guarded"
                print(mode, "RED: unshown confirmation consumed")
                return
            assert p.picker(), "typeahead consumed unshown consent"
            assert not server.sessions and p.pid() is None
            if p.native:
                assert p.shown("share with microphone") and not p.shown(" save protocol")
                assert p.shown(f"http://127.0.0.1:{server.port}")
                old = next(k for k in p.kids["picker.rows"] if p.nodes[k][1].get("label","").startswith("camera"))
                # Separate Enter while the picker frame remains unacknowledged.
                p.tx(b"\r")
                p.ev({"ev":"action","act":"choose","id":old})
                p.settle()
                assert p.picker() and not server.sessions
                p.hold_ack = False
                p.ev({"ev":"ack","s":p.seq})
            # Close/reopen and compare stale native click IDs to the current
            # picker. Escape keeps the draft; no request is issued.
            p.tx(b"\x1b")
            p.wait(lambda:not p.picker(),"picker cancelled")
            p.tx(b"\x1bv")
            p.wait(p.picker, "fresh picker")
            if p.native:
                fresh = next(k for k in p.kids["picker.rows"] if p.nodes[k][1].get("label","").startswith("camera"))
                assert fresh != old
                p.ev({"ev":"action","act":"choose","id":old})
                p.settle()
                assert p.nodes["picker.rows"][1].get("selected") != fresh
            # Select another row and Enter in one batch: require its own
            # frame. Return explicitly to Screen in the next batch.
            p.tx(b"\x1b[B\r")
            p.settle(.4)
            assert p.picker() and not server.sessions
            p.tx(b"\x1b[A")
            p.settle(.3)
            p.tx(b"\r")
            p.wait(lambda:len(server.sessions)==1, "explicitly confirmed source")
            assert p.pid() is None, "capture before FC readiness"
            p.tx(b"\x03")
            p.wait(lambda:server.closed==1, "cancel before readiness")
            assert p.pid() is None and not any(m.get("type")=="input.append" for m in server.messages)
            p.settle(.4)

            # Readiness opens only a fixture producer. A held first frame
            # cannot start the mic; cancellation must reap its exact PID.
            server.release = True
            for phase in ("hold","invalid","lavfi"):
                (root/"fixture-mode").write_text(phase)
                (root/"ffmpeg.pid").unlink(missing_ok=True)
                expected = len(server.sessions)+1
                p.tx(b"\x1bv")
                p.wait(p.picker,"new consent for "+phase)
                p.settle(.15)
                p.tx(b"\r")
                try:
                    p.wait(lambda:len(server.sessions)==expected and p.pid() is not None,
                           "fixture FFmpeg child "+phase)
                except AssertionError as error:
                    screen = json.dumps(p.nodes) if p.native else "\n".join(p.screen.display)
                    raise AssertionError(
                        f"{phase}: sessions={server.sessions!r}, closed={server.closed}, "
                        f"expected={expected}, pid={p.pid()}\n{screen}"
                    ) from error
                pid=p.pid()
                if phase=="hold":
                    assert not any(m.get("type")=="input.append" for m in server.messages)
                    p.tx(b"\x03")
                # Invalid frame fails before mic; actual lavfi opens a
                # validated frame, but the private named PCM is unavailable.
                p.wait(lambda:p.reaped(pid) and server.closed==expected,
                       "reaped without media "+phase)
                assert not any(m.get("type")=="input.append" for m in server.messages)
                p.settle(.3)
            assert b"ALSA lib" not in p.out, "isolated missing-device probe printed raw host diagnostics"
            assert p.shown("retained draft"), "draft must remain visible after last cancellation"
            p.tx(b"\x1bc")
            p.wait(lambda:"editor" in p.nodes if p.native else not p.shown("CONVERSATION"),
                   "return to ordinary chat")
            p.wait(lambda:p.shown("retained draft"),"draft survives return")
            assert not p.native or b"\x1b[?1049h" not in p.out
            p.tx(b"\x15")
            p.wait(lambda:not p.shown("retained draft"),"clear verified draft explicitly")
            p.tx(b"\x04")
            p.child.wait(timeout=8)
            assert p.child.returncode == 0
            print(mode, "GREEN: consent, pre-ready cancel, held/malformed/real lavfi child reaped")


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--expect-red",action="store_true")
    args=parser.parse_args()
    binary=str(Path(args.binary).resolve())
    with http.server.ThreadingHTTPServer(("127.0.0.1",0),Model) as ordinary:
        thread=threading.Thread(target=ordinary.serve_forever,daemon=True)
        thread.start()
        for mode in ("classic","tern"):
            with tempfile.TemporaryDirectory() as root:
                lane(Path(root),binary,ordinary.server_port,mode,args.expect_red)


if __name__=="__main__":
    main()
