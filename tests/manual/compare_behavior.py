#!/usr/bin/env python3
"""Compare how a model behaves under two Totality commits, before tagging.

  compare_behavior.py run BASE CANDIDATE --suite DIR --model NAME --tasks A,B
                      [--rounds N] [--window TOKENS] [--out DIR]
  compare_behavior.py report BASE_DIR CANDIDATE_DIR

`run` builds both git refs and runs the same tasks on both, one at a time and
interleaved. `report` compares two result folders that already exist.

Advisory: the exit code is 0 whatever the verdict. A person decides.
See tests/manual/README.md for what the suite must provide.
"""
from __future__ import annotations

import argparse
import json
import hashlib
import os
import random
import shutil
import subprocess
import sys
import tempfile
from collections import defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
RESAMPLES = 10_000
# Chance that comparing a build with itself flags anything, over all metrics.
FALSE_ALARM = 0.05


def tokens(result: dict) -> float:
    return (result.get("tokens") or {}).get("prompt") or 0


def refused(result: dict) -> float:
    return sum(((result.get("caught") or {}).get("policy") or {}).values())


# name, value of one run, whether more is better
METRICS = [
    ("score", lambda r: r.get("score") or 0, True),
    ("finished turns", lambda r: float(r.get("status") == "Done"), True),
    ("refused calls", refused, False),
    ("failed calls", lambda r: r.get("tool_errors") or 0, False),
    ("tool calls", lambda r: r.get("tool_calls") or 0, False),
    ("prompt tokens", tokens, False),
]


def usable(result: dict) -> bool:
    """False when the endpoint or the runner failed, so the model was not tested."""
    return result.get("status") not in (None, "Error")


def load(folder: Path) -> dict[tuple[str, int], dict]:
    results = {}
    for path in folder.glob("*/result.json"):
        result = json.loads(path.read_text())
        key = result["id"], result.get("round", 1)
        if key in results:
            raise ValueError(f"duplicate result for {key} in {folder}")
        results[key] = result
    return results


def interval(by_task: dict[str, list[float]], level: float, seed: int = 0) -> tuple[float, float]:
    """Bootstrap interval of the mean difference: tasks first, then rounds."""
    rng = random.Random(seed)
    groups = list(by_task.values())
    means = []
    for _ in range(RESAMPLES):
        values = [v for g in rng.choices(groups, k=len(groups)) for v in rng.choices(g, k=len(g))]
        means.append(sum(values) / len(values))
    means.sort()
    tail = (1 - level) / 2
    return means[int(tail * RESAMPLES)], means[min(int((1 - tail) * RESAMPLES), RESAMPLES - 1)]


def compare(base: dict, candidate: dict) -> dict:
    keys = sorted(base.keys() & candidate.keys())
    pairs = [k for k in keys if usable(base[k]) and usable(candidate[k])]
    report = {
        "pairs": len(pairs),
        "tasks": len({task for task, _ in pairs}),
        "rounds": len(pairs) / max(1, len({task for task, _ in pairs})),
        "missing": len(base.keys() ^ candidate.keys()),
        "failed": [sum(not usable(r) for r in side.values()) for side in (base, candidate)],
        "attempts": [len(side) for side in (base, candidate)],
        "finished": [sum(r.get("status") == "Done" for r in side.values()) for side in (base, candidate)],
        "metrics": [],
    }
    level = 1 - FALSE_ALARM / len(METRICS)
    for name, value, more_is_better in METRICS if pairs else []:
        by_task = defaultdict(list)
        for key in pairs:
            by_task[key[0]].append(value(candidate[key]) - value(base[key]))
        low, high = interval(by_task, level)
        verdict = "no clear difference"
        if low > 0 or high < 0:
            verdict = "better" if (low > 0) == more_is_better else "WORSE"
        report["metrics"].append(
            {
                "name": name,
                "base": sum(value(base[k]) for k in pairs) / len(pairs),
                "candidate": sum(value(candidate[k]) for k in pairs) / len(pairs),
                "low": low,
                "high": high,
                "verdict": verdict,
            }
        )
    verdicts = {m["verdict"] for m in report["metrics"]}
    if not pairs:
        report["verdict"] = "nothing to compare"
    elif "WORSE" in verdicts:
        report["verdict"] = "WORSE"
    elif report["missing"] or any(report["failed"]):
        # Paired successes measure the model conditional on a working
        # endpoint. They cannot establish that the entire candidate improved.
        report["verdict"] = "incomplete comparison"
    else:
        report["verdict"] = "better" if "better" in verdicts else "no clear difference"
    return report


def number(value: float) -> str:
    return f"{value:,.0f}" if abs(value) >= 1000 else f"{value:.2f}"


def render(report: dict, names: tuple[str, str]) -> str:
    lines = [
        f"# {names[0]} -> {names[1]}: {report['verdict']}",
        "",
        f"{report['pairs']} paired runs of {report['tasks']} tasks. Left out: {report['missing']} missing"
        f" on one side; runs ended by an error: {report['failed'][0]} base, {report['failed'][1]} candidate.",
        "",
        f"Finished turns across all attempts: {report['finished'][0]}/{report['attempts'][0]} base, "
        f"{report['finished'][1]}/{report['attempts'][1]} candidate.",
        "",
        "Metrics below are conditional on paired usable runs. The interval is for the change, corrected for the number of rows.",
        "",
        "| | base | candidate | interval of the change | |",
        "|---|---:|---:|---:|---|",
    ]
    for m in report["metrics"]:
        lines.append(
            f"| {m['name']} | {number(m['base'])} | {number(m['candidate'])}"
            f" | {number(m['low'])} to {number(m['high'])} | {m['verdict']} |"
        )
    if report["pairs"] and report["rounds"] < 2:
        lines += ["", "One round per task: about 1 in 8 such reports flags a build against itself."]
    if report["tasks"] < 5:
        lines += ["", "Fewer than 5 tasks: this says little about other tasks."]
    return "\n".join(lines) + "\n"


def git(*args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(REPO), *args], check=True, capture_output=True, text=True
    ).stdout.strip()


def build(commit: str) -> Path:
    """Build `commit` in a throwaway worktree. Binaries are kept by commit."""
    target = REPO / "target/behavior"
    binary = target / "bin" / commit / "tot"
    if binary.exists():
        return binary
    with tempfile.TemporaryDirectory(prefix="tot-behavior-") as tmp:
        tree = Path(tmp) / "src"
        git("worktree", "add", "--detach", str(tree), commit)
        try:
            print(f"building {commit[:9]}", file=sys.stderr)
            subprocess.run(
                ["cargo", "build", "--release", "--locked", "--bin", "tot"],
                cwd=tree,
                env=dict(os.environ, CARGO_TARGET_DIR=str(target / "cargo")),
                check=True,
            )
            binary.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(target / "cargo/release/tot", binary)
        finally:
            git("worktree", "remove", "--force", str(tree))
    return binary


def suite_identity(suite: Path) -> dict:
    """A resume is only for the same suite and task inputs, not just a path."""
    def git_suite(*args):
        return subprocess.run(
            ["git", "-C", str(suite), *args], capture_output=True, check=False, text=True
        )

    commit = git_suite("rev-parse", "--show-toplevel")
    if commit.returncode == 0 and Path(commit.stdout.strip()) == suite:
        head = git_suite("rev-parse", "HEAD")
        if head.returncode == 0:
            # Include tracked edits and untracked suite files; ignore normal
            # gitignored outputs so interrupted runs can actually be resumed.
            paths = git_suite("ls-files", "-z", "--cached", "--others", "--exclude-standard")
            files = sorted(set(paths.stdout.split("\0")) - {""})
            revision = head.stdout.strip()
        else:
            files, revision = [], None
    else:
        files, revision = [], None
    if revision is None:
        files = [str(p.relative_to(suite)) for p in sorted(suite.rglob("*"))
                 if p.is_file() and "__pycache__" not in p.parts and not p.name.endswith(".pyc")]
    digest = hashlib.sha256()
    for name in files:
        path = suite / name
        digest.update(name.encode() + b"\0")
        if path.is_symlink():
            digest.update(str(path.readlink()).encode())
        elif path.is_file():
            with path.open("rb") as handle:
                while chunk := handle.read(1024 * 1024):
                    digest.update(chunk)
        digest.update(b"\0")
    return {"path": str(suite), "revision": revision, "sha256": digest.hexdigest()}


def run(args: argparse.Namespace) -> None:
    suite = Path(args.suite).expanduser().resolve()
    runner = suite / "runner/run.py"
    if not runner.is_file():
        sys.exit(f"{runner} not found; --suite must be a benchmark checkout (see tests/manual/README.md)")
    commits = [git("rev-parse", "--verify", f"{ref}^{{commit}}") for ref in (args.base, args.candidate)]
    out = Path(args.out).resolve()
    if out == suite or suite in out.parents:
        sys.exit("--out must be outside the benchmark checkout so results do not change suite identity")
    tasks = args.tasks.split(",")
    if args.rounds < 1 or any(not task for task in tasks) or len(tasks) != len(set(tasks)):
        sys.exit("--rounds must be positive and --tasks must contain unique nonempty ids")
    identity = suite_identity(suite)
    folders = [out / "base", out / "candidate"]
    # Folder names are fixed, so refuse to mix results of other commits.
    arms = [
        {"ref": ref, "commit": commit, "model": args.model, "window": args.window,
         "suite": identity, "tasks": tasks, "rounds": args.rounds}
        for ref, commit in zip((args.base, args.candidate), commits)
    ]
    for folder, arm in zip(folders, arms):
        note = folder / "build.json"
        if (note.exists() and json.loads(note.read_text()) != arm) or (not note.exists() and folder.exists() and any(folder.iterdir())):
            sys.exit(f"{folder} holds results of another comparison; pass a new --out")
        folder.mkdir(parents=True, exist_ok=True)
        note.write_text(json.dumps(arm, indent=2) + "\n")

    with tempfile.TemporaryDirectory(prefix="tot-behavior-bin-") as tmp:
        binaries = []
        for commit in commits:
            # Outside the repository: suites may hide it from the agent.
            copy = Path(tmp) / commit / "tot"
            copy.parent.mkdir(exist_ok=True)
            shutil.copy2(build(commit), copy)
            binaries.append(copy)
        for round_ in range(1, args.rounds + 1):
            for task in tasks:
                # Alternate which side goes first, so a warm cache favors neither.
                order = (0, 1) if round_ % 2 else (1, 0)
                for side in order:
                    command = [sys.executable, str(runner), "--model", args.model, "--ids", task]
                    command += ["--rounds", str(round_), "--out", str(folders[side]), "--no-score"]
                    if args.window:
                        command += ["--window", str(args.window)]
                    env = dict(os.environ, TOT_BIN=str(binaries[side]))
                    done = subprocess.run(command, env=env, capture_output=True, text=True)
                    if done.returncode:
                        sys.exit(f"the benchmark runner failed:\n{(done.stdout + done.stderr)[-2000:]}")
                print(f"round {round_}/{args.rounds} {task}", file=sys.stderr)
    names = tuple(f"{ref} ({commit[:9]})" for ref, commit in zip((args.base, args.candidate), commits))
    wanted = {(task, round_) for task in tasks for round_ in range(1, args.rounds + 1)}
    # Never include unrelated old results. Report missing expected pairs even
    # if both arms failed to write that result.
    sides = [{key: result for key, result in load(folder).items() if key in wanted} for folder in folders]
    report = compare(*sides)
    report["missing"] = sum(len(wanted - side.keys()) for side in sides)
    if report["missing"] and report["verdict"] not in ("WORSE", "nothing to compare"):
        report["verdict"] = "incomplete comparison"
    text = render(report, names)
    (out / "report.md").write_text(text)
    print(text)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    p = commands.add_parser("run", help="build two refs, run the tasks on both, compare")
    p.add_argument("base", help="the last release tag")
    p.add_argument("candidate", help="the commit about to be tagged")
    p.add_argument("--suite", required=True, help="benchmark checkout")
    p.add_argument("--model", required=True)
    p.add_argument("--tasks", required=True, help="comma-separated task ids")
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--window", type=int, help="context window to run with, when the suite supports it")
    p.add_argument("--out", required=True, help="result folder; the same folder resumes")
    p = commands.add_parser("report", help="compare two existing result folders")
    p.add_argument("base", type=Path)
    p.add_argument("candidate", type=Path)
    args = parser.parse_args()
    if args.command == "run":
        run(args)
    else:
        for folder in (args.base, args.candidate):
            if not load(folder):
                sys.exit(f"{folder} has no */result.json")
        report = compare(load(args.base), load(args.candidate))
        print(render(report, (args.base.name, args.candidate.name)))


if __name__ == "__main__":
    main()
