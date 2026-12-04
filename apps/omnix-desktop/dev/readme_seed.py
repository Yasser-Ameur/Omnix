"""The README media's one session: the real `omnix serve` over a scripted model.

Shared by shoot_readme_hero.py and shoot_readme_demo.py. It writes a small
Python project (`atlas`, a Markdown notes search CLI) into a scratch folder,
starts a Chat Completions endpoint on loopback that answers from SCRIPTS
below (it reads the conversation only to know which step it is on, never to
decide what to say), and runs `omnix serve` with OMNIX_HOME, OMNIX_USER_HOME,
HOME and USERPROFILE all inside that scratch folder, so no real home, key or
session is read or shown. The files the agent reads and patches are real, and
the transcript, diff and cost are the server's own; only the model's replies
are scripted. Captions must say so.

The binary is OMNIX_BIN, else the omnix on PATH, else the repo's
target/debug/omnix(.exe) (`cargo build -p omnix-app`). The scratch root is
OMNIX_MEDIA_SCRATCH, else <system temp>/omnix-media.
"""
import difflib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
UI_DIR = HERE.parent / "ui"
MODEL = "qwen3-coder:30b"

# ---------------------------------------------------------------- the project

FILES = {
    "pyproject.toml": """\
[project]
name = "atlas-notes"
version = "0.4.1"
description = "Index a folder of Markdown notes and search it from the terminal"
requires-python = ">=3.10"

[project.scripts]
atlas = "atlas.cli:main"

[tool.pytest.ini_options]
pythonpath = ["src"]
addopts = "-p no:cacheprovider"
""",
    "README.md": """\
# atlas

Index a folder of Markdown notes and search it from the terminal.

    atlas index ~/notes
    atlas search "raft leader election"
""",
    "src/atlas/__init__.py": '__version__ = "0.4.1"\n',
    "src/atlas/index.py": '''\
"""Reads a folder of Markdown notes into memory."""
import re
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

WORD = re.compile(r"[a-z0-9]+")


def tokenize(text: str) -> list[str]:
    return WORD.findall(text.lower())


@dataclass
class Note:
    path: str
    lines: list[str]
    tokens: list[str] = field(init=False)
    counts: Counter = field(init=False)

    def __post_init__(self):
        self.tokens = tokenize("\\n".join(self.lines))
        self.counts = Counter(self.tokens)

    def first_match(self, terms: list[str]) -> tuple[int, str]:
        for number, line in enumerate(self.lines, 1):
            if set(tokenize(line)) & set(terms):
                return number, line.strip()
        return 1, self.lines[0].strip() if self.lines else ""


@dataclass(frozen=True)
class Hit:
    path: str
    score: float
    line: int
    preview: str


@dataclass
class Index:
    notes: list[Note]


def build(root: Path) -> Index:
    notes = []
    for path in sorted(root.rglob("*.md")):
        if ".obsidian" in path.parts:
            continue
        text = path.read_text(encoding="utf-8")
        notes.append(Note(path.relative_to(root).as_posix(), text.splitlines()))
    return Index(notes)
''',
    "src/atlas/search.py": '''\
from .index import Hit, Index, tokenize


def search(index: Index, query: str) -> list[Hit]:
    terms = tokenize(query)
    hits = []
    for note in index.notes:
        matched = sum(note.counts[t] for t in terms)
        if not matched:
            continue
        score = matched / (1 + len(note.tokens)) ** 0.5
        line, preview = note.first_match(terms)
        hits.append(Hit(note.path, round(score, 3), line, preview))
    return hits
''',
    "src/atlas/cli.py": '''\
"""The `atlas` command."""
import argparse
from pathlib import Path

from .index import build
from .search import search


def main(argv=None):
    parser = argparse.ArgumentParser(prog="atlas")
    sub = parser.add_subparsers(dest="command", required=True)
    find = sub.add_parser("search", help="search the notes")
    find.add_argument("query")
    find.add_argument("--root", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)

    index = build(args.root)
    for hit in search(index, args.query):
        print(f"{hit.path}:{hit.line}  {hit.preview}")


if __name__ == "__main__":
    main()
''',
    "tests/test_search.py": '''\
from atlas.index import Index, Note
from atlas.search import search


def notes(**files):
    return Index([Note(path, text.splitlines()) for path, text in files.items()])


def test_finds_a_term_and_its_line():
    index = notes(**{"raft.md": "# Raft\\nleader election by term"})
    [hit] = search(index, "election")
    assert (hit.path, hit.line) == ("raft.md", 2)


def test_no_match_is_no_hit():
    assert search(notes(**{"a.md": "nothing here"}), "raft") == []
''',
}

NOTES = {
    "notes/raft.md": "# Raft\nLeader election by term, then log replication.\n",
    "notes/paxos.md": "# Paxos\nA leader is an optimisation; election is not part of the safety proof.\n",
    "notes/reading-list.md": "# Reading list\n- In Search of an Understandable Consensus Algorithm (raft)\n",
}

# ---------------------------------------------------------------- the script

PROMPT = (
    "Rank the hits from atlas search by score, best first, ties by path. "
    "Add a --limit flag that defaults to 10, and cover both with tests."
)
TITLE = "Rank search hits by score"

AFTER = {
    "src/atlas/search.py": FILES["src/atlas/search.py"]
    .replace("def search(index: Index, query: str) -> list[Hit]:",
             "def search(index: Index, query: str, limit: int = 10) -> list[Hit]:")
    .replace("    return hits\n",
             "    hits.sort(key=lambda hit: (-hit.score, hit.path))\n    return hits[:limit]\n"),
    "src/atlas/cli.py": FILES["src/atlas/cli.py"]
    .replace('    find.add_argument("--root", type=Path, default=Path.cwd())\n',
             '    find.add_argument("--root", type=Path, default=Path.cwd())\n'
             '    find.add_argument("--limit", type=int, default=10, help="most hits to print (default 10)")\n')
    .replace("search(index, args.query):", "search(index, args.query, limit=args.limit):"),
    "tests/test_search.py": FILES["tests/test_search.py"] + (
        "\n\ndef test_hits_rank_by_score_then_path_up_to_limit():\n"
        '    index = notes(**{"b.md": "raft", "a.md": "raft", "c.md": "raft raft"})\n'
        '    assert [h.path for h in search(index, "raft")] == ["c.md", "a.md", "b.md"]\n'
        '    assert [h.path for h in search(index, "raft", limit=2)] == ["c.md", "a.md"]\n'),
}


def _update(path):
    """One `*** Update File` section whose single hunk runs from the file's
    first line, so the diff on screen numbers each line as the file does."""
    old, new = FILES[path].splitlines(), AFTER[path].splitlines()
    out = [f"*** Update File: {path}", "@@"]
    for tag, i1, i2, j1, j2 in difflib.SequenceMatcher(None, old, new).get_opcodes():
        if tag == "equal":
            out += [" " + line for line in old[i1:i2]]
        else:
            out += ["-" + line for line in old[i1:i2]] + ["+" + line for line in new[j1:j2]]
    return out


PATCH = "\n".join(["*** Begin Patch", *(l for p in AFTER for l in _update(p)), "*** End Patch"])

ANSWER = (
    "`search()` now sorts hits by score, highest first, breaks ties by path, and "
    "returns at most `limit` of them (default 10). `atlas search` takes `--limit` "
    "and passes it through.\n\n"
    "`test_hits_rank_by_score_then_path_up_to_limit` covers both, and all three tests pass."
)

# One script per session, keyed by its prompt. Each step is a tool call, or
# ("text", answer) to end the turn; the number is how long the model takes,
# so items land seconds apart, as a real run's do.
SCRIPTS = {
    PROMPT: [
        (2.2, "read_file", {"path": "src/atlas/search.py"}),
        (1.4, "read_file", {"path": "src/atlas/cli.py"}),
        (1.6, "read_file", {"path": "tests/test_search.py"}),
        (4.8, "apply_patch", {"patch": PATCH}),
        (1.5, "run_command", {"command": ["python", "-m", "pytest", "-q"], "timeout_secs": 60}),
        (3.1, "text", ANSWER),
    ],
    "Why does atlas index skip my notes under .obsidian?": [
        (1.8, "read_file", {"path": "src/atlas/index.py"}),
        (2.6, "text",
         ("`build()` skips any path with `.obsidian` in its parts (`src/atlas/index.py`, line 48). "
          "That folder holds Obsidian's settings and plugin data, not notes, so it is left out on purpose.")),
    ],
    "Which Python versions does atlas support?": [
        (1.2, "read_file", {"path": "pyproject.toml"}),
        (1.9, "text", "Python 3.10 and newer: `requires-python = \">=3.10\"` in `pyproject.toml`."),
    ],
}
# The older sessions, sent first so the sidebar reads as a project in use.
EARLIER = [
    "Which Python versions does atlas support?",
    "Why does atlas index skip my notes under .obsidian?",
]


def _sse(chunks):
    return "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"


def _text_of(content):
    if isinstance(content, str):
        return content
    return " ".join(part.get("text", "") for part in content or [] if isinstance(part, dict))


class ScriptedModel(BaseHTTPRequestHandler):
    """A Chat Completions endpoint that plays SCRIPTS, one step per request."""

    speed = 1.0

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        messages = body.get("messages", [])
        users = [i for i, m in enumerate(messages) if m.get("role") == "user"]
        last = users[-1] if users else 0
        said = " ".join(_text_of(m.get("content")) for m in messages if m.get("role") == "user")
        script = next((s for p, s in SCRIPTS.items() if p in said), None)
        step = sum(1 for m in messages[last:] if m.get("role") == "assistant")
        if script is None or step >= len(script):
            delay, name, args = 0.5, "text", "Done."
        else:
            delay, name, args = script[step]
        time.sleep(delay * type(self).speed)
        prompt_tokens = 2400 + 900 * step
        usage = {"choices": [], "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 60 + 40 * step}}
        if name == "text":
            chunks = [{"choices": [{"delta": {"content": args}}]},
                      {"choices": [{"delta": {}, "finish_reason": "stop"}]}, usage]
        else:
            chunks = [
                {"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": f"call_{len(messages)}_{step}",
                     "function": {"name": name, "arguments": json.dumps(args)}}]}}]},
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
                usage,
            ]
        data = _sse(chunks).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def _free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _binary():
    named = os.environ.get("OMNIX_BIN")
    if named:
        return Path(named)
    on_path = shutil.which("omnix")
    if on_path:
        return Path(on_path)
    return HERE.parent.parent.parent / "target" / "debug" / ("omnix.exe" if os.name == "nt" else "omnix")


def _git(ws, *args, date):
    env = dict(os.environ, GIT_AUTHOR_DATE=date, GIT_COMMITTER_DATE=date)
    subprocess.run(
        ["git", "-c", "user.name=Ada Park", "-c", "user.email=ada@atlas.dev", "-c", "core.autocrlf=false", *args],
        cwd=ws, env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )


class Seed:
    """The scratch home, the scripted model, `omnix serve` and the ui/ server."""

    def __init__(self, name, speed=1.0):
        base = Path(os.environ.get("OMNIX_MEDIA_SCRATCH", Path(tempfile.gettempdir()) / "omnix-media"))
        self.root = base / "home" / name
        if self.root.exists():
            # git writes its objects read only; clear the bit and retry.
            shutil.rmtree(self.root, onexc=lambda fn, path, _: (os.chmod(path, 0o700), fn(path)))
        self.home = self.root / "omnix"
        self.user = self.root / "user"
        self.ws = self.user / "code" / "atlas"
        ScriptedModel.speed = speed
        self.procs = []

    def __enter__(self):
        for d in (self.home, self.user):
            d.mkdir(parents=True)
        for rel, text in {**FILES, **NOTES}.items():
            path = self.ws / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8", newline="\n")
        _git(self.ws, "init", "-q", "-b", "main", date="2026-11-30T16:12:00+01:00")
        _git(self.ws, "add", "-A", date="2026-11-30T16:12:00+01:00")
        _git(self.ws, "commit", "-q", "-m", "search: score hits by term frequency", date="2026-11-30T16:12:00+01:00")

        self.llm = ThreadingHTTPServer(("127.0.0.1", 0), ScriptedModel)
        threading.Thread(target=self.llm.serve_forever, daemon=True).start()
        ui_port = _free_port()
        self.origin = f"http://127.0.0.1:{ui_port}"
        (self.home / "config.toml").write_text(
            f'[providers.local]\nbase_url = "http://127.0.0.1:{self.llm.server_address[1]}/v1"\n\n'
            f'[routes.default]\ncandidates = [{{ provider = "local", model = "{MODEL}" }}]\n\n'
            f'[server]\norigins = ["{self.origin}"]\n',
            encoding="utf-8",
        )
        # A bare environment: nothing of the caller's (keys, tokens, their
        # names) reaches the server or the commands it runs. `python` is this
        # interpreter, never a store stub; APPDATA stays so its user site
        # (where pytest may live) still imports.
        keep = ("SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "APPDATA",
                "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS", "LANG")
        env = {k: v for k, v in os.environ.items() if k.upper() in keep}
        tmp = self.root / "tmp"
        tmp.mkdir()
        system = [os.path.join(env["SYSTEMROOT"], "System32")] if "SYSTEMROOT" in env else ["/usr/bin", "/bin"]
        git = shutil.which("git")
        env.update(
            OMNIX_HOME=str(self.home), OMNIX_USER_HOME=str(self.user), HOME=str(self.user),
            USERPROFILE=str(self.user), TEMP=str(tmp), TMP=str(tmp), PYTHONDONTWRITEBYTECODE="1",
            PATH=os.pathsep.join([str(Path(sys.executable).parent), *([str(Path(git).parent)] if git else []), *system]),
        )
        self.log = open(self.root / "serve.log", "w")
        self.procs.append(subprocess.Popen([str(_binary()), "serve", "--port", "0"], env=env, cwd=self.ws,
                                           stdout=self.log, stderr=subprocess.STDOUT))
        self.procs.append(subprocess.Popen(
            [sys.executable, "-m", "http.server", str(ui_port), "--bind", "127.0.0.1"],
            cwd=UI_DIR, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        deadline = time.time() + 20
        while not (self.home / "serve.json").exists():
            if time.time() > deadline:
                raise RuntimeError(f"omnix serve never wrote serve.json; see {self.root / 'serve.log'}")
            time.sleep(0.1)
        time.sleep(0.3)
        serve = json.loads((self.home / "serve.json").read_text())
        self.port, self.token = serve["port"], serve["token"]
        self.url = f"{self.origin}/index.html?port={self.port}&token={self.token}"
        return self

    def __exit__(self, *exc):
        for proc in self.procs:
            proc.terminate()
            proc.wait(timeout=10)
        self.llm.shutdown()
        self.log.close()

    def call(self, method, path, body=None):
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=60) as response:
            return json.loads(response.read() or b"null")

    def items(self, sid):
        return self.call("GET", f"/sessions/{sid}")

    def start(self, prompt):
        sid = self.call("POST", "/sessions", {"capability": "default", "cwd": str(self.ws), "tools": ["run_command"]})["id"]
        self.call("POST", f"/sessions/{sid}/turns", {"text": prompt, "mode": "default"})
        return sid

    def wait_for(self, sid, item, count=1, timeout=60):
        """Until the log holds `count` items of kind `item`."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            if sum(1 for i in self.items(sid) if i.get("item") == item) >= count:
                return
            time.sleep(0.2)
        raise TimeoutError(f"{sid} never logged {count} {item}")

    def approve_parked(self, sid):
        """Allow every call the session is parked on; True when one was."""
        items = self.items(sid)
        decided = {i["data"].get("tool_call_id") for i in items if i.get("item") == "decision"}
        parked = [i["data"] for i in items if i.get("item") == "approval.needed"
                  and i["data"]["tool_call_id"] not in decided]
        turn = sum(1 for i in items if i.get("item") == "user")
        for call in parked:
            self.call("POST", f"/sessions/{sid}/decisions",
                      {"turn": turn, "tool_call_id": call["tool_call_id"], "allow": True, "remember": False})
        return bool(parked)

    def run_through(self, sid, timeout=90):
        """Approve whatever parks until the turn ends."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            self.approve_parked(sid)
            items = self.items(sid)
            if any(i.get("item") in ("turn.end", "done") for i in items) or self._idle(sid):
                return
            time.sleep(0.3)
        raise TimeoutError(f"{sid} never finished its turn")

    def _idle(self, sid):
        rows = self.call("GET", "/sessions")
        rows = rows.get("sessions", rows) if isinstance(rows, dict) else rows
        row = next((r for r in rows if r.get("id") == sid), {})
        return row.get("state") in ("idle", "done") and any(
            i.get("item") == "usage" for i in self.items(sid))

    def rename(self, sid, title):
        self.call("POST", f"/sessions/{sid}/rename", {"title": title})

    def seed_earlier(self):
        for prompt in EARLIER:
            sid = self.start(prompt)
            self.run_through(sid)
            time.sleep(1.0)
