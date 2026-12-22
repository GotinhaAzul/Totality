#!/usr/bin/env python3
"""Check a *real* Totality welcome layout, not a browser approximation.

Point this at the control socket of a dedicated Tern test window with tot
already focused (docs/tern.md). Read-only: never types or submits a prompt.
"""
import argparse
import json
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--control", required=True, help="dedicated Tern test-window socket")
    parser.add_argument("--size", required=True, help="expected CSS viewport, e.g. 420x820")
    parser.add_argument("--tern", default="tern")
    args = parser.parse_args()
    width, height = map(int, args.size.split("x"))

    def query(command, *values):
        cp = subprocess.run([args.tern, "ctl", "--control", args.control, command, *values],
                            check=True, capture_output=True, text=True)
        reply = json.loads(cp.stdout)
        if not reply.get("ok"):
            raise RuntimeError(reply.get("error", "Tern control command failed"))
        return reply

    def rect(selector):
        nodes = query("tree", selector)["nodes"]
        assert len(nodes) == 1, f"expected one visible {selector}, got {len(nodes)}"
        return nodes[0]["rect"]

    def role(value):
        return '[data-role="tot.' + value + '"]'

    actual = query("stats")["viewport"][:2]
    assert actual == [width, height], (actual, (width, height))
    compact = bool(query("tree", role("controls-compact"))["nodes"])
    hero = rect(role("hero") + "," + role("hero-still"))
    composer = rect(role("composer"))
    bar = rect(role("controls-compact" if compact else "controls"))
    assert abs(hero[0] - composer[0]) <= 1.5 and abs(hero[2] - composer[2]) <= 1.5, (hero, composer)
    nodes = query("tree", role("model") + "," + role("control") + "," + role("submit"))["nodes"]
    assert len(nodes) >= 4, "model, sessions, history and send must be visible"
    for i, node in enumerate(nodes):
        x, y, w, h = node["rect"]
        assert h >= (44 if compact else 32), (node["text"], "short target", h)
        assert (bar[0] - 1 <= x and x + w <= bar[0] + bar[2] + 1
                and bar[1] - 1 <= y and y + h <= bar[1] + bar[3] + 1), (bar, node["rect"])
        for other in nodes[i+1:]:
            xx, yy, ww, hh = other["rect"]
            assert (min(x+w, xx+ww) - max(x, xx) <= 1 or min(y+h, yy+hh) - max(y, yy) <= 1), (
                node.get("text"), other.get("text"), "overlap")
    print(json.dumps({"viewport": actual, "rail": composer[2], "compact": compact, "controls": len(nodes)}))


if __name__ == "__main__":
    main()
