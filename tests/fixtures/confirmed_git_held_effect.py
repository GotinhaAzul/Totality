"""Classic/Tern: held git/gh must not freeze input or replay an approval."""
import http.server
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

from omni_setup_held_backend import HeldModel, MODEL, SetupPane, timeout


def executable(path, source):
    path.write_text(source)
    path.chmod(0o700)


def check(binary, port, frontend, action):
    with tempfile.TemporaryDirectory(prefix="tot-exact-confirm-") as tmp:
        root = Path(tmp)
        fake = root / "bin"
        fake.mkdir()
        expected = "commit" if action == "commit" else "comment"
        # Only read-only Git is delegated to the real program. No commit,
        # push, comment, concrete user repository, or GitHub connection.
        real_git = shutil.which("git")
        if not real_git:
            raise RuntimeError("missing fixture prerequisite: git")
        executable(fake / "git", """#!/bin/sh
case "$1" in
commit) exec "$HOME/effect" commit;;
diff|rev-parse|status|symbolic-ref|branch|log|show|remote|config|ls-files|worktree)
    if [ "$1" = diff ] && [ -f "$HOME/preflight" ]; then
      touch "$HOME/check-started"
      while [ ! -f "$HOME/continue-check" ]; do sleep .05; done
    fi
    exec """ + shlex.quote(real_git) + """ "$@";;
*) exit 92;;
esac
""")
        executable(fake / "gh", """#!/bin/sh
[ "$1" = pr ] && [ "$2" = comment ] || exit 93
exec "$HOME/effect" comment
""")
        executable(root / "effect", """#!/bin/sh
cat >/dev/null
echo "$1" >> "$HOME/calls"
while [ ! -f "$HOME/release" ]; do sleep .05; done
echo FIXTURE-EFFECT-DONE
[ ! -f "$HOME/fail" ]
""")
        # A normal on-disk pending PR, resumed by the real binary.
        endpoint = f"http://127.0.0.1:{port}/v1"
        journal = root / "fixture.jsonl"
        entries = [
            ("s0", None, "session", dict(cwd=str(root / "workspace"), endpoint=endpoint, model=MODEL, profile="default", app="tot")),
            ("e1", "s0", "custom", dict(kind="git-pending", action="pr", op="comment", number="42", body="fixture", url="https://github.com/example/fixture/pull/42")),
        ]
        if action == "commit":
            entries = entries[:1]
        journal.write_text("".join(json.dumps(dict(v=1, seq=i, id=k, parent=p, ts="2026-01-01T00:00:00Z", type=t, data=d)) + "\n" for i,(k,p,t,d) in enumerate(entries)))
        wrapper = root / "tot"
        executable(wrapper, """#!/usr/bin/env python3
import os,sys
args=sys.argv[1:]
idx=args.index("--no-session")
args[idx:idx+1]=["--resume", """ + repr(str(journal)) + """]
os.environ["PATH"] = """ + repr(str(fake) + ":") + """ + os.environ["PATH"]
os.execv(""" + repr(binary) + """, ["tot",*args])
""")
        pane = SetupPane(root, str(wrapper), port, frontend, "")
        def line(command):
            pane.tx(command.encode() + b"\r")
        def visible(needle, seconds=8):
            last = [0.0]
            def matches():
                if needle in pane.text():
                    return True
                if frontend == "classic" and time.monotonic() - last[0] > .18:
                    last[0] = time.monotonic()
                    pane.tx(b"\x0c")
                return False
            pane.wait(matches, needle, timeout=seconds)
        def fresh():
            pane.out = b""
        try:
            if frontend == "tern":
                pane.hello()
            else:
                visible(MODEL)
            if action == "commit":
                git_env = dict(HOME=tmp, PATH="/usr/bin:/bin", GIT_CONFIG_NOSYSTEM="1")
                def fixture_git(*args):
                    subprocess.run([real_git, *args], cwd=pane.cwd, env=git_env, check=True, stdout=subprocess.DEVNULL)
                fixture_git("init", "-q")
                (pane.cwd / "one.txt").write_text("one\n")
                fixture_git("add", "--", "one.txt")
                line("/commit edit Add fixture file")
                visible("Add fixture file")
                # Avoid matching the echoed command before the preview is saved.
                pane.wait(lambda: '"git-pending"' in journal.read_text() and '"Add fixture file"' in journal.read_text(), "captured exact commit preview")
            if action == "commit":
                line("/commit confirm extra")
                pane.drain(.2)
            if action == "pr":
                (root / "fail").touch()  # ambiguous remote outcome, NOT retryable
            assert not (root/"calls").exists()
            fresh()
            line("/" + action + " confirm")
            pane.wait((root / "calls").exists, "mock effect started")
            assert any(json.loads(entry).get("data", {}).get("outcome") == "dispatched" for entry in journal.read_text().splitlines()), "saved approval must be consumed before an effect can start"
            pane.paste("HELD-EFFECT-DRAFT")
            visible("HELD-EFFECT-DRAFT", 3)
            if frontend == "tern":
                assert pane.nodes["editor"][1]["text"] == "HELD-EFFECT-DRAFT"
            pane.tx(b"\r")  # held draft not submitted/erased
            visible("HELD-EFFECT-DRAFT")
            pane.tx(b"\x15")  # clear draft
            line("/" + action + " confirm")
            pane.drain(.15)
            assert (root/"calls").read_text().splitlines() == [expected]
            pane.tx(b"\x15")
            fresh()
            (root/"release").touch()
            visible("FIXTURE-EFFECT-DONE" if action == "commit" else "new preview")
            pane.tx(b"\x15")
            pane.drain(.15)
            fresh()
            line("/" + action + " confirm")
            visible("waiting for approval")
            assert (root/"calls").read_text().splitlines() == [expected]
            # On commit, hold *before* the side effect and drop the pending approval
            # while Git is still held. No late continuation may commit.
            if action == "commit":
                fresh()
                line("/commit edit Add second fixture")
                pane.wait(lambda: '"Add second fixture"' in journal.read_text(), "second preview")
                (root/"preflight").touch()
                line("/commit confirm")
                pane.wait((root/"check-started").exists, "read-only preflight started")
                pane.tx(b"\x1b")
                pane.drain(.15)
                line("/commit cancel")
                pane.wait(lambda: any(json.loads(entry).get("data", {}).get("outcome") == "cancelled" for entry in journal.read_text().splitlines()), "preview dropped before preflight returns")
                (root/"continue-check").touch()
                pane.drain(.35)
                assert (root/"calls").read_text().splitlines() == [expected]
            print(frontend, action, "live draft, exact one mock effect, no replay", flush=True)
        finally:
            (root/"release").touch()
            (root/"continue-check").touch()
            pane.cleanup()


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(155)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HeldModel)
    server.lock = threading.Lock()
    server.hold, server.release, server.requested = (threading.Event() for _ in range(3))
    server.requests, server.active, server.last = [], 0, time.monotonic()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        for frontend in ([sys.argv[2]] if len(sys.argv) > 2 else ["classic", "tern"]):
            for act in ([sys.argv[3]] if len(sys.argv) > 3 else ["commit", "pr"]):
                check(str(Path(sys.argv[1]).resolve()), server.server_port, frontend, act)
    finally:
        server.release.set()
        server.shutdown()
        server.server_close()
        signal.alarm(0)
