#!/usr/bin/env python3
"""Project changes keep the PTY/TSP editor alive until the held HTTP completes."""
import signal
import sys
from pathlib import Path

from plan_switch_held_backend import check, timeout


def project_cases(pane):
    workflows = pane.config.parent / "workflows"
    workflows.mkdir(exist_ok=True)
    (workflows / "demo.toml").write_text('name = "demo"\nprompt = "playbook.md"\n')
    (workflows / "playbook.md").write_text("fixture workspace playbook")
    pane.tx(b"/trust\r")
    pane.wait(lambda: "untrusted" in pane.text(), "status without confirmation")
    return [
        ("/workflow demo", "workflow demo started"),
        ("/trust confirm", "trusted for this session"),
    ]


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(70)
    try:
        for frontend in ("classic", "tern"):
            check(str(Path(sys.argv[1]).resolve()), frontend, project_cases)
    finally:
        signal.alarm(0)
