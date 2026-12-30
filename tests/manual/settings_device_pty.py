#!/usr/bin/env python3
"""Linux-only CPAL enumeration/selection proof using private ALSA null PCMs.

Build tot with --features omni-audio. No model inference, audio streams,
physical devices or system ALSA configuration changes. CPAL may open virtual
PCM handles to probe supported formats; this test never starts capture or
playback. Requires pyte==0.8.2 for Classic cell inspection.
"""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import tomllib

from settings_pty import SettingsPane
from tern_pty import Model


def alsa_config(path, available=True):
    # CPAL's ALSA backend enumerates the actual built-in PCM aliases. These
    # point at isolated null endpoints only, never the user's audio hardware.
    config = 'pcm.!default { type null }\n'
    if available:
        config += 'pcm.pulse { type null }\npcm.pipewire { type null }\n'
    # Deliberately do not declare the other builtin aliases: no device is
    # offered merely because CPAL tried a name.
    path.write_text(config)


def launch(root, binary, mode, port, reuse):
    pane = SettingsPane(root, binary, port, mode, reuse=reuse, color=(mode == "classic"))
    pane.ready()
    return pane


def run_lane(root, binary, mode, port):
    cfg = root / "config/config.toml"
    alsa = root / "asound.conf"
    alsa_config(alsa)
    os.environ["ALSA_CONFIG_PATH"] = str(alsa)
    # The child's stdout is JSON even when ALSA writes diagnostics to its
    # stderr. It does not open any harness config or connection.
    unused = root / "unused-config"
    env = dict(os.environ, TOT_CONFIG_DIR=str(unused))
    probe = subprocess.run([binary, "audio-devices", "input"], env=env,
                           capture_output=True, timeout=6, check=True)
    devices = json.loads(probe.stdout)
    assert {"default", "pulse", "pipewire"} <= {d["name"] for d in devices}
    assert all(set(d) == {"name", "is_default"} for d in devices)
    assert not unused.exists(), "device child must not discover harness config"
    p = launch(root, binary, mode, port, False)
    with contextlib.ExitStack() as stack:
        stack.callback(p.cleanup)
        for direction, device in (("input", "pulse"), ("output", "pipewire")):
            key = f"omni.{direction}_device"
            p.tx(f"/settings {key}\r".encode())
            p.wait(lambda: p.shown("Settings · " + key) and p.shown(device)
                   and not p.shown("ALSA lib") and not p.shown("Unknown PCM")
                   and not p.shown("Max audio seconds"),
                   f"CPAL enumerated {direction} {device} and repainted terminal diagnostics")
            assert p.shown("Auto")
            assert b"ALSA lib" not in p.out and b"Unknown PCM" not in p.out, "backend stderr leaked into frontend PTY"
            p.click_label(device)
            p.wait(lambda: tomllib.loads(cfg.read_text()).get("omni", {}).get(f"{direction}_device") == device,
                   f"saved actual CPAL {direction} name")
            p.wait(lambda: not p.shown("Settings · " + key), "back to settings")
            p.close_settings()
        p.exit_clean()
    # Remove the aliases from the private fixture and restart. Saved names
    # must not be silently changed to another device. Auto is still offered.
    alsa_config(alsa, available=False)
    p = launch(root, binary, mode, port, True)
    with contextlib.ExitStack() as stack:
        stack.callback(p.cleanup)
        before = cfg.read_bytes()
        for direction, device in (("input", "pulse"), ("output", "pipewire")):
            key = f"omni.{direction}_device"
            p.tx(f"/settings {key}\r".encode())
            p.wait(lambda: p.shown("Saved device is unavailable") and p.shown("Auto")
                   and not p.shown("ALSA lib") and not p.shown("Unknown PCM"),
                   f"missing {direction} is reported on repainted terminal")
            assert tomllib.loads(cfg.read_text())["omni"][f"{direction}_device"] == device
            assert b"ALSA lib" not in p.out and b"Unknown PCM" not in p.out, "backend stderr leaked into frontend PTY"
            p.tx(b"\x1b")
            p.wait(lambda: not p.shown("Settings · " + key), "cancel device picker")
            assert cfg.read_bytes() == before
            p.close_settings()
        p.exit_clean()
    print(f"PASS {mode}: CPAL virtual input/output names selected; unavailable names preserved on restart")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    previous = os.environ.get("ALSA_CONFIG_PATH")
    try:
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            for mode in ("classic", "tern"):
                with tempfile.TemporaryDirectory(prefix="tot-native-device-picker-") as d:
                    run_lane(Path(d), binary, mode, server.server_port)
    finally:
        if previous is None:
            os.environ.pop("ALSA_CONFIG_PATH", None)
        else:
            os.environ["ALSA_CONFIG_PATH"] = previous


if __name__ == "__main__":
    main()
