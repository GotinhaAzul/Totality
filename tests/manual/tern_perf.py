#!/usr/bin/env python3
"""Measure what the native Tern view costs on the wire, over a real PTY.

Reports, for one tot binary: key-to-frame latency with a long transcript, the
bytes and frames of a streamed reply, frames sent while a tool merely runs, and
idle CPU. The host acknowledges at once, so this times Totality, not Tern.

    python3 tests/manual/tern_perf.py target/release/tot
"""
import argparse
import http.server
import json
from pathlib import Path
import statistics
import tempfile
import threading
import time

import tern_pty

WORDS = "The parser keeps a buffer, and `flush` writes it once the **input** ends. "


class Model(tern_pty.Model):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        if not body.get("messages"):  # tokenizer and engine probes
            return self.reply({}, status=404)
        last = body["messages"][-1]
        text = str(last.get("content", ""))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def delta(value, finish=None):
            chunk = {"choices": [{"index": 0, "delta": value, "finish_reason": finish}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.flush()

        if last["role"] == "user" and "sleep" in text:
            call = {"name": "bash", "arguments": json.dumps({"command": "sleep 3"})}
            delta({"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": call}]})
            delta({}, "tool_calls")
        else:
            paced = "stream" in text
            for i in range(600 if paced else 150):
                delta({"content": WORDS if i % 8 else "\n\n" + WORDS})
                if paced:
                    time.sleep(0.005)
            delta({}, "stop")
        self.wfile.write(b"data: [DONE]\n\n")


def cpu(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / 100


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary")
    args = parser.parse_args()
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server, tempfile.TemporaryDirectory() as tmp:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        pane = tern_pty.Pane(Path(tmp), str(Path(args.binary).resolve()), server.server_port, "tern")
        try:
            out = {}
            began = time.monotonic()
            pane.hello()
            out["first_frame_ms"] = round((time.monotonic() - began) * 1000)

            def turn(prompt):
                bytes0, frames0 = len(pane.out), pane.frames
                pane.tx(prompt.encode() + b"\r")
                pane.wait(lambda: "working" in pane.nodes, prompt)
                if prompt == "sleep":
                    pane.wait(lambda: "review" in pane.nodes, "approval")
                    pane.tx(b"\x1by")
                    frames0, bytes0 = pane.frames, len(pane.out)
                pane.wait(lambda: "working" not in pane.nodes, prompt, 40)
                return len(pane.out) - bytes0, pane.frames - frames0

            for n in range(12):
                turn(f"fill {n}")
            size, frames = turn("stream")
            out.update(stream_kib=round(size / 1024), stream_frames=frames)
            size, frames = turn("sleep")
            out.update(sleeping_tool_kib=round(size / 1024), sleeping_tool_frames=frames)

            took = []
            for n in range(120):
                want = pane.frames + 1
                start = time.perf_counter()
                pane.tx(b"x")
                pane.wait(lambda: pane.frames >= want, "keystroke")
                took.append((time.perf_counter() - start) * 1000)
                time.sleep(0.0037 * (n % 7))  # never in step with a timer
            out.update(key_ms_median=round(statistics.median(took), 2),
                       key_ms_p95=round(sorted(took)[int(len(took) * 0.95)], 2))
            time.sleep(0.5)
            before = cpu(pane.child.pid)
            time.sleep(6)
            out["idle_cpu_percent"] = round((cpu(pane.child.pid) - before) / 6 * 100, 2)
            print(json.dumps(out, indent=1))
        finally:
            pane.cleanup()
            server.shutdown()


if __name__ == "__main__":
    main()
