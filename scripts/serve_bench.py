"""Times `omnix serve`'s constant requests over fresh connections.

Starts the given `omnix` binary on a throwaway home seeded with synthetic
sessions, sends each route `--calls` times on a new TCP connection per call,
prints each route's median and minimum in milliseconds, then stops the
server it started. Usage:

    python scripts/serve_bench.py target/release/omnix.exe --sessions 16

`--deltas N` adds one session whose reply streamed N one-character deltas,
logged one row each, or with `--coalesce` as the server logs them (at
most 4096 characters a row), and times opening it (`GET /sessions/{id}`).
"""

import argparse
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def seed(home: Path, sessions: int, turns: int) -> list[str]:
    ids = []
    for n in range(sessions):
        sid = f"6a000000{n:08x}"
        ids.append(sid)
        run = home / "runs" / sid
        run.mkdir(parents=True)
        lines = [
            {"v": 1, "id": sid, "capability": "default", "provider": "",
             "model": "pending", "started_at": "2026-01-01T00:00:00Z"},
        ]
        items = [("session", {"cwd": str(home), "tools": [], "parent": None,
                              "kind": "session"})]
        for t in range(turns):
            items += [
                ("user", {"text": f"question {t} " + "x" * 200}),
                ("route", {"provider": "anthropic", "model": "m", "effort": None}),
                ("tool.call", {"id": f"c{t}", "name": "read_file",
                               "input": {"path": "a.txt"}}),
                ("tool.result", {"id": f"c{t}", "content": "y" * 400}),
                ("assistant", {"content": [{"type": "text", "text": "z" * 300}]}),
                ("usage", {"input": 100, "output": 50, "cost_usd": 0.01}),
                ("turn.done", {"stop": {"type": "end"}, "ts": "2026-01-01T00:01:00Z"}),
            ]
        for seq, (kind, data) in enumerate(items, 1):
            lines.append({"item": kind, "data": data, "seq": seq})
        text = "".join(json.dumps(line) + "\n" for line in lines)
        (run / "log.jsonl").write_text(text, encoding="utf-8")
    return ids


def seed_deltas(home: Path, deltas: int, coalesce: bool) -> str:
    sid = "6b00000000000000"
    run = home / "runs" / sid
    run.mkdir(parents=True)
    lines = [{"v": 1, "id": sid, "capability": "default", "provider": "",
              "model": "pending", "started_at": "2026-01-01T00:00:00Z"}]
    items = [("session", {"cwd": str(home), "kind": "session"}),
             ("user", {"text": "write a lot"})]
    reply = "".join(chr(97 + n % 26) for n in range(deltas))
    step = 4096 if coalesce else 1
    items += [("text.delta", {"text": reply[i:i + step]})
              for i in range(0, deltas, step)]
    items += [("assistant", {"content": [{"type": "text", "text": reply}]}),
              ("turn.done", {"stop": {"type": "end"}, "ts": "t"})]
    for seq, (kind, data) in enumerate(items, 1):
        lines.append({"item": kind, "data": data, "seq": seq})
    text = "".join(json.dumps(line) + "\n" for line in lines)
    (run / "log.jsonl").write_text(text, encoding="utf-8")
    return sid


def call(port: int, token: str, path: str) -> float:
    start = time.perf_counter()
    with socket.create_connection(("127.0.0.1", port)) as s:
        s.sendall(
            f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            f"Authorization: Bearer {token}\r\n\r\n".encode()
        )
        body = b""
        while chunk := s.recv(65536):
            body += chunk
    elapsed = (time.perf_counter() - start) * 1000
    if not body.startswith(b"HTTP/1.1 200"):
        raise SystemExit(f"{path}: {body[:80]!r}")
    return elapsed


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--sessions", type=int, default=16)
    parser.add_argument("--turns", type=int, default=12)
    parser.add_argument("--calls", type=int, default=20)
    parser.add_argument("--deltas", type=int, default=0)
    parser.add_argument("--coalesce", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        ids = seed(home, args.sessions, args.turns)
        long = seed_deltas(home, args.deltas, args.coalesce) if args.deltas else None
        env = dict(os.environ, OMNIX_HOME=str(home), OMNIX_USER_HOME=str(home))
        server = subprocess.Popen(
            [str(Path(args.binary).resolve()), "serve", "--port", "0"], env=env, cwd=tmp,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            boot = home / "serve.json"
            for _ in range(200):
                if boot.exists() and boot.stat().st_size:
                    break
                time.sleep(0.05)
            info = json.loads(boot.read_text())
            port, token = info["port"], info["token"]
            routes = ["/health", "/sessions", "/routes", f"/sessions/{ids[0]}/log"]
            if long:
                routes.append(f"/sessions/{long}")
            for path in routes:
                call(port, token, path)
                times = [call(port, token, path) for _ in range(args.calls)]
                print(f"{path:<44} median {statistics.median(times):7.2f} ms"
                      f"  min {min(times):6.2f} ms")
        finally:
            server.kill()
            server.wait()
    return 0


if __name__ == "__main__":
    sys.exit(main())
