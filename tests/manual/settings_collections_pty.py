#!/usr/bin/env python3
"""Exercise the global collections editor on real Classic and native Tern PTYs.

Uses the existing private SettingsPane, a disposable HOME and a loopback model
fixture. Never reads a user's configuration or contacts a real provider.
"""
import argparse
import contextlib
import fcntl
import http.server
import json
from pathlib import Path
import sys
import tempfile
import threading
import tomllib
from settings_pty import Model, SettingsPane

SECRET = "TEST_ONLY_ARGS_KEEP_PRIVATE"
NEW_SECRET = "TEST_ONLY_ARGS_STILL_PRIVATE"
NOTE = "local profile created through Settings"


class Host(Model):
    def do_GET(self):
        self.server.paths.append(self.path)
        super().do_GET()

    def do_POST(self):
        self.server.paths.append(self.path)
        super().do_POST()


def until(p, text):
    p.wait(lambda: p.shown(text), text)


def open_settings(p):
    p.tx(b"/settings\r")
    until(p, "type to search")
    # Select the same tab and row a user opens, in both renderers.
    p.click_label("Files")
    until(p, "Manage collections")
    p.click_label("Manage collections")
    until(p, "Agent profiles")
    if p.native:
        assert "settings" in p.nodes and "editor" not in p.nodes


def enter_text(p, value):
    p.tx(b"\x15")  # Ctrl+U inside the text field, never in chat.
    p.paste(value)
    p.tx(b"\r")


def back(p, expect):
    p.tx(b"\x1b")
    until(p, expect)


def group(p, label, expect):
    p.click_label(label)
    until(p, expect)


def pick(p, label, expect):
    """Filter to one action, then use keyboard Enter (independent of list height)."""
    # These are one ordered terminal input sequence. Waiting for a painted
    # filter header would be unreliable in a narrow/vertically clipped pane.
    p.tx(label.encode() + b"\r")
    until(p, expect)


def stored(path):
    return tomllib.loads(path.read_text())


def capture(p, artifacts, mode, name):
    """Save only an actual current frame; no staged input or private config."""
    if artifacts is None:
        return
    dest = Path(artifacts)
    dest.mkdir(parents=True, exist_ok=True)
    if p.native:
        nodes = [{"id": key, "kind": kind, "text": props.get("text", ""), "aria": props.get("aria", "")}
                 for key, (kind, props) in p.nodes.items()
                 if props.get("text") or props.get("aria")]
        frame = json.dumps(nodes, ensure_ascii=False, indent=2)
        assert SECRET not in frame and NEW_SECRET not in frame
        (dest / f"{mode}-{name}-tsp.json").write_text(frame + "\n")
        return
    grid = "\n".join(p.screen.display)
    assert SECRET not in grid and NEW_SECRET not in grid
    (dest / f"{mode}-{name}.txt").write_text(grid + "\n")
    # Optional evidence rendering; CI does not need Pillow/font/image dependencies.
    from PIL import Image, ImageDraw, ImageFont
    fontdir = Path("/usr/share/fonts/truetype/dejavu")
    regular = ImageFont.truetype(str(fontdir / "DejaVuSansMono.ttf"), 16)
    bold = ImageFont.truetype(str(fontdir / "DejaVuSansMono-Bold.ttf"), 16)
    palette = {"black":"#16181b", "white":"#dfe2e7", "red":"#d75f5f",
               "green":"#80a66b", "brown":"#c5a260", "yellow":"#ddc279",
               "blue":"#7098cb", "magenta":"#b99aaa", "cyan":"#7ab3af"}
    def colour(value, default):
        if len(value) == 6 and all(c in "0123456789abcdefABCDEF" for c in value):
            return "#" + value
        return palette.get(value.removeprefix("bright"), default)
    cell_w, cell_h = 10, 22
    img = Image.new("RGB", (p.screen.columns * cell_w, p.screen.lines * cell_h), "#16181b")
    draw = ImageDraw.Draw(img)
    for y in range(p.screen.lines):
        for x in range(p.screen.columns):
            ch = p.screen.buffer[y][x]
            fg, bg = colour(ch.fg, "#dfe2e7"), colour(ch.bg, "#16181b")
            if ch.reverse:
                fg, bg = bg, fg
            left, top = x * cell_w, y * cell_h
            draw.rectangle((left,top,left+cell_w-1,top+cell_h-1), fill=bg)
            if ch.data.strip():
                draw.text((left,top), ch.data, fill=fg, font=bold if ch.bold else regular)
    img.save(dest / f"{mode}-{name}.png")


def lane(directory, binary, server, mode, artifacts=None):
    root = Path(directory)
    (root / "workspace").mkdir()
    (root / "config").mkdir()
    config = root / "config" / "config.toml"
    marker = root / "would-have-run"
    script = root / "hook.py"
    script.write_text("from pathlib import Path\nPath(" + repr(str(marker)) + ").touch()\n")
    # Fixtures use TOML literal strings in private, automatically named temp dirs.
    config.write_text(
        "# retain this comment\n[ui]\nbell = false # UI note\n"
        "[hooks.fixture]\nevent = 'pre_tool'\n"
        f"command = ['{sys.executable}', '{script}', '{SECRET}']\n"
        "[mcp.sleeping]\nenabled=false\n"
        f"url = 'http://127.0.0.1:{server.server_port}/mcp'\n"
        f"headers = {{ Authorization = '{SECRET}' }}\n"
    )
    initial = config.read_bytes()
    p = SettingsPane(root, binary, server.server_port, mode, reuse=True)
    with contextlib.ExitStack() as st:
        st.callback(p.cleanup)
        p.ready()
        open_settings(p)
        group(p, "Agent profiles", "Add entry")
        p.click_label("Add entry")
        until(p, "name")
        enter_text(p, "invalid/name")
        until(p, "Invalid or reserved name")
        assert config.read_bytes() == initial
        enter_text(p, "qa-profile")
        until(p, "description")
        p.click_label("description")
        until(p, "qa-profile · description")
        enter_text(p, NOTE)
        until(p, "Review changes")
        pick(p, "tools", "qa-profile · tools")
        enter_text(p, "read")
        until(p, "Review changes")
        pick(p, "Review changes", "Confirm save")
        p.wait(lambda: p.shown(NOTE), "visible review of the exact description")
        assert config.read_bytes() == initial
        # First Enter in Review is the safe, non-writing Back action.
        p.tx(b"\r")
        until(p, "Review changes")
        assert config.read_bytes() == initial
        pick(p, "Review changes", "Confirm save")
        # A separate process holds the cooperative lock during the click:
        # confirmation must return a visible error without changing the file.
        with (config.parent / "config.toml.edit.lock").open("a+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            p.click_label("Confirm save")
            until(p, "another config transaction")
            assert config.read_bytes() == initial
        p.click_label("Confirm save")
        p.wait(lambda: stored(config).get("profile", {}).get("qa-profile", {}).get("description") == NOTE,
               "persist profile to global source")
        until(p, "Saved for the next")
        assert b"# retain this comment" in config.read_bytes() and b"# UI note" in config.read_bytes()
        p.click_label("qa-profile")
        until(p, "Review changes")
        pick(p, "tools", "qa-profile · tools")
        enter_text(p, "grep")
        until(p, "Review changes")
        pick(p, "Review changes", "Confirm save")
        p.wait(lambda: p.shown("tools[1]") and p.shown("“read” → “grep”"),
               "review identifies old and new tools even when counts match")
        assert not p.shown("1 item → 1 item") and not p.shown("1 items → 1 items")
        if p.native:
            assert not p.shown("Tab next section"), "no tabs exist in nested review"
        capture(p, artifacts, mode, "review-tool-swap")
        back(p, "Review changes")
        back(p, "Add entry")
        assert stored(config)["profile"]["qa-profile"]["tools"] == ["read"]
        back(p, "Lifecycle hooks")
        group(p, "Lifecycle hooks", "fixture")
        p.click_label("fixture")
        until(p, "command")
        pick(p, "command", "fixture · command")
        assert not p.shown(SECRET)
        p.paste("echo\n" + NEW_SECRET)
        p.tx(b"\r")
        until(p, "Review changes")
        pick(p, "Review changes", "Confirm save")
        assert SECRET.encode() not in p.out and NEW_SECRET.encode() not in p.out
        before_cancel = config.read_bytes()
        back(p, "Review changes")
        back(p, "Add entry")
        assert config.read_bytes() == before_cancel and NEW_SECRET.encode() not in before_cancel
        back(p, "Agent profiles")
        group(p, "Agent profiles", "qa-profile")
        p.click_label("qa-profile")
        until(p, "description")
        p.click_label("description")
        until(p, "qa-profile · description")
        enter_text(p, "stale replacement")
        until(p, "Review changes")
        pick(p, "Review changes", "Confirm save")
        with config.open("ab") as f:
            f.write(b"\n# concurrent external edit\n")
        after_other_writer = config.read_bytes()
        p.click_label("Confirm save")
        until(p, "Global config changed")
        assert config.read_bytes() == after_other_writer
        assert not marker.exists(), "browsing/staging/saving ran a hook"
        assert not any("/mcp" in path for path in server.paths), "settings contacted disabled MCP"
        assert SECRET.encode() not in p.out and NEW_SECRET.encode() not in p.out
        if p.native:
            assert b"\x1b[?1049h" not in p.out, "Tern fell back to Classic"
    p = SettingsPane(root, binary, server.server_port, mode, reuse=True)
    with contextlib.ExitStack() as st:
        st.callback(p.cleanup)
        p.ready()
        p.tx(b"/settings collections\r")
        until(p, "Agent profiles")
        group(p, "Agent profiles", "qa-profile")
        p.click_label("qa-profile")
        until(p, "description")
        assert p.shown(NOTE)
        pick(p, "Remove saved entry", "Confirm removal")
        assert "qa-profile" in stored(config)["profile"]
        p.click_label("Confirm removal")
        p.wait(lambda: "qa-profile" not in stored(config).get("profile", {}), "remove after review")
        assert b"# concurrent external edit" in config.read_bytes()
        assert stored(config)["hooks"]["fixture"]["command"][-1] == SECRET and not marker.exists()
        assert SECRET.encode() not in p.out
    print(f"PASS {mode}: Settings → Files, invalid/cancel/confirm, private arguments, busy lock, stale save, restart + remove")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary")
    ap.add_argument("--artifacts", type=Path, help="Optional actual PTY/TSP evidence (PNG requires Pillow and DejaVu Sans Mono)")
    args=ap.parse_args()
    binary = str(Path(args.binary).resolve())
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Host) as host:
        host.paths = []
        threading.Thread(target=host.serve_forever, daemon=True).start()
        for mode in ("classic", "tern"):
            with tempfile.TemporaryDirectory(prefix="tot-collection-") as root:
                lane(root, binary, host, mode, args.artifacts)


if __name__ == "__main__":
    main()
