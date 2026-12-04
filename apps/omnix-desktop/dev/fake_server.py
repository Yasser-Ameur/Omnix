#!/usr/bin/env python3
"""A fake `omnix serve` for browser testing the desktop UI with no provider
keys and no built `omnix` binary: implements the routes and event shapes in
`docs/omnix.md` 4.10 well enough for `ui/index.html` to exercise the transcript, the
route rail, the approval card and both themes. Not the real server: no
router, no cost table, canned data only.

Usage: python fake_server.py [port] [idle_timeout_seconds]
Prints the URL to open, e.g.:
  http://127.0.0.1:8000/index.html?port=31400&token=devtoken

`idle_timeout_seconds` (default 30, the real default this file always used)
is a flag for watching reconnects: a short value, e.g. `2`,
closes a quiet `/events` connection fast enough to watch `api.js`'s reconnect
happen in the browser in a couple of seconds instead of waiting out the
default 30s. `omnix serve` itself never does this (see `api.js`'s own
comment on `openEvents`, and `apps/omnix/src/serve.rs`'s `HEARTBEAT`); this
flag exists only to stand in for a real network drop.
"""
import base64
import binascii
import json
import queue
import re
import sys
import threading
import time
import unicodedata
import urllib.parse
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import fake_plugins
import fake_settings
import fake_worktrees

TOKEN = "devtoken"
IDLE_TIMEOUT = 30.0  # overridden by the CLI's second argument, see main()

SESSION_ID = "ses_dev0001"
CAPABILITY = "triage"

# One canned turn: a route decision, streamed text, a tool call and its
# result, then a parked approval. Posting a decision resumes it with a
# `turn.done` and a `usage` event, mirroring what a live session would send.
CANNED_ROUTE = {
    "provider": "anthropic",
    "model": "claude-sonnet-5",
    "effort": "medium",
    "skipped": [
        {"provider": "openai", "model": "gpt-5", "reason": "cooldown"},
        {"provider": "local", "model": "gpt-oss-20b", "reason": "quality floor"},
    ],
    # With no `context_window` here, the usage
    # popover (`popovers.js`'s `openUsagePopover`) always fell back to
    # "unknown" and an empty bar in dev, so it could never be looked at while
    # building it. 200000 is Sonnet 5's published window.
    "context_window": 200000,
}

# The effort values each provider takes, mirroring
# `apps/omnix/src/serve.rs`'s own `efforts_for` so the composer's picker has
# real pills to build against in dev, not an empty list for every candidate.
PROVIDER_EFFORTS = {
    "anthropic": ["low", "medium", "high"],
    "openai": ["low", "medium", "high"],
    "claude_code": ["low", "medium", "high", "xhigh", "max"],
}

# The picker's own candidate list (`GET /routes`): the same three models
# `CANNED_ROUTE`'s own `skipped` already named, so picking one in the
# popover and seeing it "win" reads as a real route decision rather than an
# arbitrary label.
CANNED_CANDIDATES = [
    {"provider": "anthropic", "model": "claude-sonnet-5", "effort": "medium"},
    {"provider": "openai", "model": "gpt-5", "effort": "high"},
    {"provider": "local", "model": "gpt-oss-20b", "effort": None},
]
# `GET /routes`' `models`, the catalog of every provider the
# route uses (`crates/omnix/src/providers/catalog.rs`), so the picker draws
# its provider groups, windows and prices in dev as the real server sends
# them. A short slice of each provider's list, not the whole catalog.
def _model(provider, model, alias, window, efforts, price):
    # Fable on the plan may bill usage credits.
    return {
        "credits": provider == "claude_code" and model.startswith("claude-fable"),
        "provider": provider,
        "model": model,
        "alias": alias,
        "context_window": window,
        "efforts": efforts,
        "price": None if price is None else {"input": price[0], "output": price[1]},
    }


API_EFFORTS = ["low", "medium", "high"]
CANNED_MODELS = [
    _model("anthropic", "claude-sonnet-5-5", "sonnet", 1_000_000, API_EFFORTS, (2.0, 10.0)),
    _model("anthropic", "claude-opus-5-5", "opus", 1_000_000, API_EFFORTS, (4.0, 20.0)),
    _model("anthropic", "claude-fable-5-1", "fable", 1_000_000, API_EFFORTS, (10.0, 50.0)),
    _model("anthropic", "claude-haiku-4-5", "haiku", 200_000, [], (1.0, 5.0)),
    _model("anthropic", "claude-sonnet-5", None, 1_000_000, API_EFFORTS, (2.0, 10.0)),
    _model("claude_code", "claude-opus-5-5", "opus", 1_000_000, ["low", "medium", "high", "xhigh", "max"], (4.0, 20.0)),
    _model("claude_code", "claude-fable-5-1", "fable", 1_000_000, ["low", "medium", "high", "xhigh", "max"], (10.0, 50.0)),
    _model("openai", "gpt-6-astra", None, 1_050_000, API_EFFORTS, (10.0, 50.0)),
    _model("openai", "gpt-6-luna", None, 1_050_000, API_EFFORTS, (0.1, 0.5)),
    _model("local", "gpt-oss-20b", None, None, [], None),
    _model("local", "qwen3:8b", None, None, [], None),
]
CANNED_TEXT = "Reading the failing test to see what changed. "
# A real tool call's `path` is absolute and often deep, so the canned one
# is a long absolute path under the session's own cwd
# (`C:/work/example-project`, `Session.__init__`'s default): the transcript
# shows it relative to the cwd and keeps the absolute path in a title
# attribute.
CANNED_TOOL_INPUT = {
    "path": "C:/work/example-project/crates/very/deeply/nested/module/path/src/lib.rs",
    "pattern": "fn parse",
}
CANNED_TOOL_RESULT = "src/lib.rs:42: fn parse(input: &str) -> Result<Value> {"
# A real diff carries context around a
# change, not just the changed lines; this canned one has six unchanged
# lines each side of the one line that changed, enough to prove the Review
# pane trims to three lines of context per hunk instead of showing the
# whole file (or nothing at all, which a patch without context lines would
# give).
CANNED_PATCH_INPUT = {
    "path": "src/lib.rs",
    "diff": (
        "--- a/src/lib.rs\n"
        "+++ b/src/lib.rs\n"
        " use std::fmt;\n"
        " \n"
        " #[derive(Debug)]\n"
        " pub struct Value {\n"
        "     inner: String,\n"
        " }\n"
        "-fn parse(input: &str) -> Result<Value> {\n"
        "+fn parse_v2(input: &str) -> Result<Value> {\n"
        "     Value::try_from(input)\n"
        " }\n"
        " \n"
        " impl fmt::Display for Value {\n"
        "     fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {\n"
    ),
}
# A delegated `Edit` call carries no diff of
# its own, only `old_string`/`new_string`; the desktop builds one client
# side (`ui/js/diff.js`), so this canned input is deliberately given no
# `diff` field, the same shape a real delegated Edit row would have.
CANNED_EDIT_INPUT = {
    "file_path": "src/parse.rs",
    "old_string": "fn helper() {\n    old_body()\n}",
    "new_string": "fn helper() {\n    new_body()\n    extra_line()\n}",
}
# Long enough to exercise the same 60 character, first line cut the real
# server's `GET /sessions` row applies (`session_title` in `apps/omnix/src/
# serve.rs`): a `user` item lands with this text once
# the canned turn starts, so the sidebar and thread header have a title to
# show instead of falling back to the capability, and the fallback itself
# stays visible in the moment before that (a freshly created session with no
# turn yet).
# A turn whose text starts with this plays a prompt a UserPromptSubmit hook
# blocked.
BLOCKED_PREFIX = "/blocked"
CANNED_USER_TEXT = (
    "The failing test expects fn parse to accept a second, optional argument\n"
    "second line never shows, only the first line is the title"
)
# A delegated `Agent` tool call opens a group
# in the transcript; three delegated rows land inside it before its own
# `tool.result` arrives two seconds later, proving the fold/unfold, the
# Background tasks card's in progress state (row count, ticking elapsed) and
# its move to Done once the result lands.
CANNED_AGENT_INPUT = {
    "description": "Audit the retry helper",
    "prompt": "Check crates/omnix/src/retry.rs for a missing backoff before a 429 retry.",
    "run_in_background": True,
}


def is_subscription_provider(provider):
    """`claude_code` and `codex` spend the user's plan, never a dollar the
    price table would name (`crates/omnix/src/prices.rs`'s own function this
    mirrors, `docs/omnix.md` 4.3): a canned turn whose
    route names one of these gets `cost_usd: null` and `billing: "plan"`
    instead of the dollar amount a key-priced provider carries."""
    return provider in ("claude_code", "codex")


def usage_payload(route, input_tokens, output_tokens, cache_read, cost_usd):
    """One `usage` item's data (`docs/omnix.md` 4.10's event table):
    the five token fields always, plus either a real
    `cost_usd` or, for a subscription route, `cost_usd: null` and
    `billing: "plan"`, mirroring `usage_json` in `apps/omnix/src/turn.rs`
    exactly, so a client built against this fixture sees the same two shapes
    the real server can send."""
    payload = {
        "input": input_tokens,
        "output": output_tokens,
        "cache_read": cache_read,
        "cache_write": 0,
        "reasoning": 0,
        "cost_usd": None if is_subscription_provider(route["provider"]) else cost_usd,
    }
    if is_subscription_provider(route["provider"]):
        payload["billing"] = "plan"
    return payload


# Every subscriber of `GET /events`, the whole server firehose
# (`docs/omnix.md` 4.10): a queue of session rows, mirroring
# `Sessions`' broadcast channel in `apps/omnix/src/session.rs`.
firehose_subscribers = []


class Session:
    def __init__(self, sid=None, cwd="C:/work/example-project", kind="session", parent=None, tokens=0, agent=None):
        self.sid = sid
        self.log = []  # list of {"item": kind, "data": {...}}
        self.subscribers = []  # list of Queue
        self.cwd = cwd
        # The Background tasks panel's row fields (`session_row` below): a
        # child agent or command row names its parent session; a top level
        # session's `parent` is always null.
        self.kind = kind
        self.parent = parent
        self.tokens = tokens
        # A reconnect (api.js's own backoff
        # loop, or simply re-opening /events by hand) must not re-run the
        # canned turn: that would be indistinguishable here from a second,
        # unrelated turn starting, and would duplicate the whole conversation
        # instead of proving the reconnect itself. The canned turn starts once
        # per session, on its first subscriber only; a reconnect (or a
        # second manual GET) just replays the same log and keeps following
        # it, which is what a real server's `/events` already does.
        self.turn_started = False
        # `/events` checks and sets `turn_started` under this lock, so two
        # quick first subscribers never both start the canned turn.
        self.start_lock = threading.Lock()
        # The log ends mid turn as a killed server left it, and
        # the row reads idle, as a restarted real server reads `running`
        # from memory.
        self.killed = False
        # A turn started with UNDO_SLOW_PREFIX holds its undo or
        # redo until `POST /dev/undo_release` sets `undo_release` (or
        # UNDO_SLOW_SECS pass, so a test that never releases cannot wedge
        # the server), and `undoing` is true while one runs.
        self.slow_undo = False
        self.undoing = False
        self.undo_release = threading.Event()
        # Set by a Stop, cleared by the next `POST .../turns`;
        # `publish` drops everything while it holds.
        self.halted = False
        # A title set through `POST /sessions/{id}/rename`,
        # which wins over the first message's derived one (the real server
        # keeps it in a `title` file beside the log).
        self.title_override = None
        # The session's own mode (`POST .../sandbox`).
        self.sandbox = "workspace-write"
        # Each `/events` open's `after` (its `Last-Event-ID`
        # or `?after=`), which `GET /dev/stream_opens` hands a test.
        self.stream_opens = []
        # The flags beside the log (`flags.json`), `read`
        # None for a session from before read state, as the real server
        # reads one; the usage limit wait's end while the turn waits.
        self.archived = False
        self.pinned = False
        self.read = None
        self.waiting_until = None
        # A session made through `POST /sessions` reports its
        # times as the real server does, unix seconds in a string
        # (`ids::now_string`); fixtures may carry ISO text instead.
        self.started_unix = None
        self.log.append(
            {
                "item": "header",
                "capability": CAPABILITY,
                "started_at": "2026-09-26T00:00:00Z",
            }
        )
        # The real server writes this item at creation (serve.rs); a client
        # groups sessions by its cwd, so the fake carries a placeholder one.
        session_data = {"cwd": self.cwd, "tools": []}
        # A typed child's agent, as `Sessions::create_session`
        # writes it; the row reads its name back.
        if agent is not None:
            session_data["agent"] = agent
        self.log.append({"item": "session", "data": session_data})

    def publish(self, kind, data, lagged=False):
        # A stopped turn writes nothing more; the canned turn's
        # thread and a pending steer's timer run on, unheard.
        if self.halted:
            return
        item = {"item": kind, "data": data}
        # An item's `seq` is its place in the log, the
        # header 0 and never sent with one.
        seq = len(self.log)
        self.log.append(item)
        # `lagged`: logged but not sent, as
        # a stream too slow for the broadcast misses it; `lag_mark` then
        # sends the `stream.lagged` that names the gap.
        if not lagged:
            for q in self.subscribers:
                q.put((seq, item))
        broadcast_changed(self.sid)

    def lag_mark(self, first, last):
        gap = {"item": "stream.lagged", "data": {"from": first - 1, "to": last}}
        for q in self.subscribers:
            q.put((None, gap))

    def drop_streams(self):
        """Closes every open stream, a network drop's stand in."""
        for q in self.subscribers:
            q.put(None)

    def subscribe(self, after=0):
        """The log above `after`, every row as written, then live; for 0 the
        whole log as `GET /sessions/{id}` returns it (`merged`), a run of
        deltas one frame carrying its last row's `seq`, as the real server
        replays it."""
        q = queue.Queue()
        if after == 0:
            for seq, item in merged_with_ends(self.log):
                q.put((seq, item))
        else:
            for seq, item in enumerate(self.log):
                if seq > after:
                    q.put((seq, item))
        self.subscribers.append(q)
        return q


sessions = {SESSION_ID: Session(SESSION_ID)}

# What `GET /account` answers (`apps/omnix/src/account.rs`), a
# Max plan on the claude CLI by default; `POST /dev/account` overrides it.
account_providers = [{"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True}]

# A scripted shell, not a real pty (this fixture is
# Python's stdlib `http.server`, which has no ConPTY/pty binding to spawn a
# real one cross platform the way `apps/omnix/src/terminal.rs`'s
# `portable-pty` does). Good enough for the dev harness's own screenshot
# proof and for exercising `ui/js/terminal.js`'s parser end to end: a canned
# banner plus a colored `git log` line on open (16 colour SGR, bold), then a
# plain character echo of whatever `POST .../input` sends, a fake prompt
# after each Enter, and open/close/resize tracked for real so two tabs and a
# resize both show correctly. Ids are prefixed `term-fake-`, the terminal fixtures' own
# id prefix.
terminals = {}
_terminal_counter = 0


class FakeTerminal:
    def __init__(self, tid, shell, cwd):
        self.id = tid
        self.shell = shell
        self.cwd = cwd
        self.cols = 80
        self.rows = 24
        self.queue = queue.Queue()
        self.closed = False
        self.line = ""
        self.push(BANNER.format(shell=shell, cwd=cwd))
        self.prompt()

    def push(self, text):
        self.queue.put({"type": "output", "data": {"data": base64.b64encode(text.encode()).decode()}})

    def prompt(self):
        self.push(f"\r\n\x1b[1;34m{self.cwd}\x1b[0m$ ")

    def feed_input(self, raw_bytes):
        text = raw_bytes.decode("utf-8", errors="replace")
        # A `!` line's marker script (`ui/js/shell.js`), answered
        # as a shell prints it: the echo, then the joined begin marker, the
        # command's output and the end marker with its code.
        marked = SHELL_MARKER.search(text)
        body = SHELL_BODY.search(text)
        if marked and body:
            nonce = marked.group(1)
            output, code = fake_command(body.group(1))
            self.push(text.replace("\r", "\r\n"))
            self.push(f"OMNIX-BEGIN-{nonce}\r\n{output}OMNIX-END-{nonce}:{code}\r\n")
            self.prompt()
            return
        for ch in text:
            if ch in ("\r", "\n"):
                self.push("\r\n")
                self.run_line(self.line)
                self.line = ""
                self.prompt()
            elif ch == "\x7f":
                if self.line:
                    self.line = self.line[:-1]
                    self.push("\b \b")
            else:
                self.line += ch
                self.push(ch)

    def run_line(self, line):
        stripped = line.strip()
        if not stripped:
            return
        if stripped.startswith("git log"):
            self.push(GIT_LOG_SAMPLE)
        elif "ForegroundColor Green" in stripped or stripped.startswith("echo"):
            self.push("\x1b[32mok\x1b[0m\r\n")
        else:
            self.push(f"{stripped}\r\n")

    def resize(self, cols, rows):
        self.cols = cols
        self.rows = rows

    def close(self):
        if self.closed:
            return
        self.closed = True
        self.queue.put({"type": "closed", "data": {}})


BANNER = "\x1b[2mfake shell for the dev harness ({shell}, {cwd})\x1b[0m"

# The begin marker as each shell family's script writes it split
# (`'OMNIX-BEG''IN-n'`, `'OMNIX-BEG'+'IN-n'`, `OMNIX-BEG^IN-n`), and the
# command inside the script's group.
SHELL_MARKER = re.compile(r"OMNIX-BEG(?:''|'\+'|\^)IN-([0-9a-f]+)")
SHELL_BODY = re.compile(r"[{(]\r([\s\S]*?)\r[})]")


def fake_command(command):
    """What the fake shell prints for one `!` line and its exit code:
    `echo X` and `Write-Output X` print X, `exit N` prints nothing and ends
    with N, anything else prints itself and ends with 0."""
    line = command.strip()
    m = re.fullmatch(r"exit (\d+)", line)
    if m:
        return "", int(m.group(1))
    m = re.fullmatch(r"(?:echo|Write-Output) (.*)", line)
    if m:
        return f"{m.group(1)}\r\n", 0
    return f"{line}\r\n", 0


# The `shell` items a session whose cwd holds `shell-replay`
# starts with, as if the terminal client ran two `!` lines in it: one that
# passed and one that failed, so a replay draws both cards.
SHELL_REPLAY = [
    {"command": "echo hi", "output": "hi\n", "exit_code": 0},
    {
        "command": "cargo test",
        "output": "".join(f"test case_{n} ... ok\n" for n in range(1, 14)) + "test case_14 ... FAILED\n",
        "exit_code": 101,
    },
]


def shell_card(body):
    """`POST /sessions/{id}/shell`'s checks (`tui_routes::shell`): the item
    to log, or the 400's reason."""
    if not isinstance(body, dict):
        return None, "the body must be a JSON object"
    command = body.get("command")
    if not isinstance(command, str) or not command.strip():
        return None, "command is required"
    output = body.get("output")
    if not isinstance(output, str):
        return None, "output must be a string"
    code = body.get("exit_code")
    if code is not None and (isinstance(code, bool) or not isinstance(code, int)):
        return None, "exit_code must be an integer or null"
    interrupted = body.get("interrupted")
    if interrupted is not None and not isinstance(interrupted, bool):
        return None, "interrupted must be a boolean"
    item = {"command": command, "output": output[-16 * 1024:], "exit_code": code}
    if interrupted:
        item["interrupted"] = True
    return item, None
GIT_LOG_SAMPLE = (
    "\r\n\x1b[33mfeat(ui-terminal): add the terminal pane\x1b[0m\r\n"
    "\x1b[33mdocs(readme): describe the terminal pane\x1b[0m\r\n"
    "\x1b[33mfix(rightcol): tab strip overflow\x1b[0m\r\n"
)

# The real server's own limits and store
# (`apps/omnix/src/serve.rs`, `docs/omnix.md` 4.10), in memory here,
# keyed by the stored file name `GET /sessions/{id}/attachments/{file}`
# serves.
MAX_ATTACHMENTS = 5
MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024
IMAGE_SIGNATURES = {
    "image/png": lambda b: b.startswith(b"\x89PNG\r\n\x1a\n"),
    "image/jpeg": lambda b: b.startswith(b"\xff\xd8\xff"),
    "image/gif": lambda b: b.startswith(b"GIF8"),
    "image/webp": lambda b: b[:4] == b"RIFF" and b[8:12] == b"WEBP",
}
TEXT_EXTENSIONS = set(
    "txt md json jsonl toml yaml yml csv log ini cfg xml html css rs py js mjs cjs ts tsx jsx "
    "go java kt c h cc cpp hpp cs rb php swift dart lua sh ps1 bat sql".split()
)
stored_attachments = {}  # (sid, file) -> (mime, bytes)
PLAIN_NAME = re.compile(r"^[A-Za-z0-9_\-][A-Za-z0-9._\-]*$")


def safe_name(name):
    base = re.split(r"[\\/]", name)[-1]
    cleaned = re.sub(r"[^A-Za-z0-9._\-]", "_", base).lstrip(".")
    return cleaned[-80:] or "file"


def accept_attachments(body):
    """`(uploads, None)` or `(None, reason)`, the same rules and reasons the
    real server's `parse_attachments` gives."""
    listed = body.get("attachments")
    if listed is None:
        return [], None
    if not isinstance(listed, list):
        return None, "attachments must be a list"
    if len(listed) > MAX_ATTACHMENTS:
        return None, f"at most {MAX_ATTACHMENTS} attachments per turn, this one has {len(listed)}"
    uploads = []
    for a in listed:
        name = a.get("name") or ""
        if not name:
            return None, "an attachment has no name"
        try:
            raw = base64.b64decode(a.get("data") or "", validate=True)
        except (binascii.Error, ValueError):
            return None, f"{name}: data is not base64"
        if len(raw) > MAX_ATTACHMENT_BYTES:
            return None, f"{name}: over the 10 MB limit"
        mime = (a.get("mime") or "").lower()
        if mime in IMAGE_SIGNATURES:
            if not IMAGE_SIGNATURES[mime](raw):
                return None, f"{name}: the bytes are not a valid {mime} file"
        elif not (mime.startswith("text/") or mime == "application/json"):
            if name.rsplit(".", 1)[-1].lower() not in TEXT_EXTENSIONS:
                named = mime or "an unknown type"
                return None, f"{name}: {named} is not accepted, only png, jpeg, gif and webp images or text files"
            mime = "text/plain"
        uploads.append((name, mime, raw))
    return uploads, None


def store_attachments(sid, turn, uploads):
    logged = []
    for n, (name, mime, raw) in enumerate(uploads, start=1):
        file = f"{turn}-{n}-{safe_name(name)}"
        stored_attachments[(sid, file)] = (mime, raw)
        logged.append(
            {"name": name, "mime": mime, "path": f"C:/fake-home/runs/{sid}/attachments/{file}", "bytes": len(raw)}
        )
    return logged


def session_usage_totals(log):
    """The real server's own sums (`Sessions::row` in `apps/omnix/src/
    session.rs`): `tokens` is every `usage` item's input
    plus output only, never cache or reasoning folded in; `cache_read` a
    separate sum of the same items' own field; `cost_usd` the sum of every
    `usage` item's own `cost_usd`, or `None` when none of them carried one (a
    session run entirely on a subscription route, `usage_payload` above).
    A fork counts only what it logged after its last `fork`
    marker: the copied usage was paid once, by the source."""
    kinds = [i.get("item") for i in log]
    own = log[len(kinds) - kinds[::-1].index("fork"):] if "fork" in kinds else log
    usage_items = [i["data"] for i in own if i.get("item") == "usage"]
    tokens = sum(u.get("input", 0) + u.get("output", 0) for u in usage_items)
    cache_read = sum(u.get("cache_read", 0) for u in usage_items)
    costs = [u["cost_usd"] for u in usage_items if u.get("cost_usd") is not None]
    cost_usd = sum(costs) if costs else None
    return tokens, cache_read, cost_usd


def session_row(sid, session):
    """The same shape `GET /sessions` returns for one id, and `session.
    changed` carries whole (`Sessions::row` in `apps/omnix/src/session.rs`).

    The Background tasks panel reads `kind`, `parent`, `state`, `tokens`,
    `tool_calls`, `activity`, `ended_at`, `model` and `started_at`, beside
    id, cwd, capability, cost_usd, title, awaiting, running and mode. The
    row also has `cache_read` and `turns`, and sums `tokens` and `cost_usd`
    from the log's usage items as the real row does
    (`session_usage_totals`)."""
    running = session.turn_started and not session.killed and not session_settled(session.log)
    awaiting = session_awaiting(session.log)
    state = session_state(session.log, running, awaiting)
    # A running turn waiting out a usage limit reads so.
    waiting_until = session.waiting_until if running else None
    if waiting_until is not None:
        state = "waiting"
    attention = max(
        (n for n, i in enumerate(session.log) if i.get("item") in ("turn.done", "approval.needed")),
        default=None,
    )
    unread = session.read is not None and attention is not None and attention > session.read
    tokens, cache_read, cost_usd = session_usage_totals(session.log)
    turns = sum(1 for i in session.log if i.get("item") == "turn.done")
    # The row remembers the last `route` item's model
    # and effort (`docs/omnix.md` 4.10), the same way
    # the real server's `Sessions::row` does, instead of a flat placeholder
    # that never moved when a turn actually picked something else.
    last_route = next(
        (i["data"] for i in reversed(session.log) if i.get("item") == "route"), None
    )
    return {
        "id": sid,
        "capability": CAPABILITY,
        "model": last_route["model"] if last_route else "claude-sonnet-5",
        "provider": last_route.get("provider") if last_route else "anthropic",
        "effort": last_route.get("effort") if last_route else None,
        # A session with no `usage` item yet (SESSION_ID_2, the child agent
        # row: both only ever publish `route` and `tool.call`) falls back to
        # a fixed placeholder dollar figure, 0.0041, so
        # their cards keep a number to render instead of turning blank.
        "cost_usd": cost_usd if cost_usd is not None else 0.0041,
        "started_at": "2026-09-26T00:00:00Z" if session.started_unix is None else str(session.started_unix),
        "title": session.title_override or session_title(session.log),
        "awaiting": awaiting,
        "running": running,
        "cwd": next(
            (i["data"].get("cwd") for i in session.log if i.get("item") == "session"), None
        ),
        "kind": session.kind,
        "agent": next(
            (
                (i["data"].get("agent") or {}).get("name")
                for i in session.log
                if i.get("item") == "session"
            ),
            None,
        ),
        "parent": session.parent,
        "state": state,
        "tokens": tokens if tokens else session.tokens,
        "cache_read": cache_read,
        "tool_calls": session_tool_calls(session.log),
        "turns": turns,
        "activity": session_activity(session.log, state),
        "ended_at": None if (running or awaiting) else (
            "2026-09-26T00:05:00Z" if session.started_unix is None else str(session.started_unix + 300)
        ),
        "mode": "default",
        # The real row's `{mode, enforcement, reason}`, as a
        # Windows server reports it.
        "sandbox": sandbox_row(session.sandbox),
        # Each provider's latest `rate_limit` item.
        "rate_limits": {
            i["data"]["provider"]: i["data"]
            for i in session.log
            if i.get("item") == "rate_limit" and i["data"].get("provider")
        },
        # `worktree`, `best_of` and `goal`.
        **fake_worktrees.row_fields(session),
        # Session flags and read state (`docs/omnix.md` 4.10).
        "archived": session.archived,
        "pinned": session.pinned,
        "unread": unread,
        "waiting_until": waiting_until,
        # A folder named `resume-warn` is a stale plan
        # session, its warning long past.
        "resume_warn_at": 1 if "resume-warn" in (session.cwd or "") else None,
    }


# `GET /search` over the fixtures' logs with the real
# route's rules (`apps/omnix/src/search.rs`): the words of `user`,
# `assistant`, `tool.call` and `tool.result` items, each query word
# starting a word of the same item, top level sessions only, ranked by
# hit count then recency (here a later item and a later session first).
SEARCH_WORD = re.compile(r"[^\W]+", re.UNICODE)


def search_words(text):
    return [w.lower() for w in SEARCH_WORD.findall(text or "") if 2 <= len(w) <= 64]


def search_text(kind, data):
    def flatten(value, out):
        if isinstance(value, str):
            out.append(value)
        elif isinstance(value, list):
            for v in value:
                flatten(v, out)
        elif isinstance(value, dict):
            for k, v in value.items():
                out.append(k)
                flatten(v, out)
        return out

    if kind == "user":
        return data.get("text") or ""
    if kind == "assistant":
        return "\n".join(b.get("text", "") for b in data.get("content") or [] if b.get("type") == "text")
    if kind == "tool.call":
        return " ".join(flatten(data.get("input"), [data.get("name") or ""]))
    if kind == "tool.result":
        content = data.get("content")
        return content if isinstance(content, str) else " ".join(flatten(content, []))
    return ""


def search_snippet(text, word):
    flat = " ".join(text.split())
    at = flat.lower().find(word)
    start = max(0, at - 40)
    start = min(start, max(0, len(flat) - 160))
    end = min(len(flat), start + 160)
    out = flat[start:end]
    return ("\u2026" if start > 0 else "") + out + ("\u2026" if end < len(flat) else "")


def search_hits(query, limit, project=None):
    words = search_words(query)
    hits = []
    if not words:
        return hits
    for order, (sid, session) in enumerate(sessions.items()):
        if session.kind != "session" or session.parent:
            continue
        if project is not None and session.cwd != project:
            continue
        title = session.title_override or session_title(session.log)
        for seq, item in enumerate(session.log):
            text = search_text(item.get("item"), item.get("data") or {})
            if not text:
                continue
            have = search_words(text)
            if not all(any(w.startswith(q) for w in have) for q in words):
                continue
            count = sum(1 for w in have if any(w.startswith(q) for q in words))
            hits.append(
                {
                    "session": sid,
                    "title": title,
                    "seq": seq,
                    "kind": item["item"],
                    "snippet": search_snippet(text, words[0]),
                    "at": 1_790_000_000_000 + order * 1000 + seq,
                    "_count": count,
                }
            )
    hits.sort(key=lambda h: (-h["_count"], -h["at"]))
    return [{k: v for k, v in h.items() if k != "_count"} for h in hits[:limit]]


def usage_report(session):
    """`GET /sessions/{id}/usage`'s shape (`apps/omnix/src/usage.rs`),
    folded by model from the fixture's `route` and `usage` items."""
    def figure():
        return {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "reasoning": 0, "cost_usd": None, "turns": 0}

    def add(f, data):
        for k in ("input", "output", "cache_read", "cache_write", "reasoning"):
            f[k] += data.get(k) or 0
        if isinstance(data.get("cost_usd"), (int, float)):
            f["cost_usd"] = (f["cost_usd"] or 0) + data["cost_usd"]
        f["turns"] += 1

    total = figure()
    by_model = {}
    model = None
    for item in session.log:
        if item.get("item") == "route":
            model = item["data"].get("model")
        if item.get("item") == "usage":
            add(total, item["data"])
            add(by_model.setdefault(model, figure()), item["data"])
    prompt = total["input"] + total["cache_read"] + total["cache_write"]
    total["cache_hit"] = total["cache_read"] * 100 // prompt if total["cache_read"] and prompt else None
    rows = sorted(by_model.items(), key=lambda kv: -(kv[1]["input"] + kv[1]["output"]))
    return {
        "total": total,
        "by_model": [{"model": m, **f} for m, f in rows],
        "by_skill": [],
        "by_agent": [],
        "by_mcp_server": [],
    }


SANDBOX_MODES = ("read-only", "workspace-write", "unconfined")


def sandbox_row(mode):
    if mode == "unconfined":
        return {"mode": mode, "enforcement": "none", "reason": None}
    return {
        "mode": mode,
        "enforcement": "partial",
        "reason": "Windows confines a command's writes only",
    }


def not_a_failure(error_item):
    """A hook's line, a background notice or a refused settings file: an
    `error` item that keeps the row's state (`docs/omnix.md` 4.10)."""
    data = error_item.get("data", {})
    return bool(data.get("hook") or data.get("notice") or data.get("kind") == "settings")


def session_errored(log):
    return any(i.get("item") == "error" and not not_a_failure(i) for i in log)


def session_state(log, running, awaiting):
    """The real server's five state precedence (`docs/omnix.md` 4.10): running, then
    awaiting, then error, then idle win in that order; `error` names a row
    whose last turn ended in one, and among the rest `idle` is a row with no
    turn ever finished while `done` is one where at least one has."""
    if running:
        return "running"
    if awaiting:
        return "awaiting"
    # A hook's line, a background notice and a refused settings file are
    # no failed turn: the row keeps its state (the real server's `state`).
    last = next(
        (
            i.get("item")
            for i in reversed(log)
            if i.get("item") != "session" and not (i.get("item") == "error" and not_a_failure(i))
        ),
        None,
    )
    if last == "error":
        return "error"
    if any(i.get("item") == "turn.done" for i in log):
        return "done"
    return "idle"


def session_tool_calls(log):
    return sum(1 for i in log if i.get("item") == "tool.call")


def session_activity(log, state):
    """The last `tool.call` name, or a fixed line for `thinking` and
    `waiting on you` (`docs/omnix.md` 4.16's own row field description)."""
    if state == "awaiting":
        return "waiting on you"
    last_tool = next(
        (i["data"].get("name") for i in reversed(log) if i.get("item") == "tool.call"), None
    )
    if last_tool:
        return last_tool
    if state == "running":
        return "thinking"
    return None


def broadcast_changed(sid):
    """Fans `sid`'s current row out to every `GET /events` subscriber, the
    fake's stand-in for `Sessions::notify`'s firehose send."""
    session = sessions.get(sid)
    if session is None:
        return
    row = session_row(sid, session)
    for q in firehose_subscribers:
        q.put(row)


def wait_state(session, until):
    """The same three states `Sessions::wait_state` recognises, from the
    same log rules `session_row` above already reads."""
    running = session.turn_started and not session.killed and not session_settled(session.log)
    parked = session_awaiting(session.log)
    idle = not running and not parked
    if until == "parked":
        return parked
    if until == "idle":
        return idle
    if until == "done":
        return idle and any(i.get("item") == "turn.done" for i in session.log)
    return False

# A second cwd (one project header per distinct cwd) and a
# session already `running` with no stream ever opened (the
# Background tasks panel reads `running` straight off `GET /sessions`, so
# this proves that without needing a client to visit it first). Canned, not
# wired to the SSE loop below: `run_canned_turn` only ever starts on the
# first `/events` subscriber (see `Session.turn_started`'s own comment), so
# marking this one running by hand, with a route and a user item but no
# turn.done, is the fake's stand-in for "a turn is in flight".
SESSION_ID_2 = "ses_dev0002"
_second = Session(SESSION_ID_2, cwd="C:/work/second-project")
_second.turn_started = True
_second.publish("user", {"text": "Running in the background, never opened"})
_second.publish("route", CANNED_ROUTE)
sessions[SESSION_ID_2] = _second

# A child agent row (a row with `parent` set), for
# the Background tasks panel's card rendering: `kind` "agent", a real
# `parent` id, `tokens` and a `tool.call` so `tool_calls` and `activity`
# both have something to show.
CHILD_AGENT_ID = "ses_dev0003"
_child = Session(
    CHILD_AGENT_ID,
    cwd="C:/work/example-project",
    kind="agent",
    parent=SESSION_ID,
    tokens=182000,
    agent={"name": "reviewer", "description": "Reviews staged diffs", "tools": ["Read", "Grep"]},
)
_child.turn_started = True
_child.publish("user", {"text": "Fix the flaky retry test"})
_child.publish("route", CANNED_ROUTE)
_child.publish("tool.call", {"id": "tc_c1", "name": "grep_files", "input": {"pattern": "flaky"}})
_child.publish("tool.call", {"id": "tc_c2", "name": "apply_patch", "input": {"path": "tests/retry.rs"}})
sessions[CHILD_AGENT_ID] = _child

# A finished turn on a
# subscription route (`claude_code`), so the status line, the thread header
# and the "Worked for" divider all have something real to read `billing:
# "plan"` and a `cache_read` count from, none of which `CANNED_ROUTE`
# (`anthropic`, priced) ever exercises. `usage_payload` is the same helper
# `run_canned_turn`'s own approval flow already calls for the priced case.
SUBSCRIPTION_ROUTE = {
    "provider": "claude_code",
    "model": "claude-sonnet-5",
    "skipped": [],
    "context_window": 200000,
}
SUBSCRIPTION_SESSION_ID = "ses_dev0004"
_plan = Session(SUBSCRIPTION_SESSION_ID, cwd="C:/work/example-project")
_plan.turn_started = True
_plan.publish("user", {"text": "Summarize this turn's own token accounting"})
_plan.publish("route", SUBSCRIPTION_ROUTE)
_plan.publish("text.delta", {"text": "Reading through the usage fields now."})
_plan.publish("usage", usage_payload(SUBSCRIPTION_ROUTE, 12000, 400, 231000, 0.0052))
_plan.publish("turn.done", {"stop": "end_turn"})
sessions[SUBSCRIPTION_SESSION_ID] = _plan

# A fourth, fully settled session exercising every kind
# that the live canned turn above never reaches on its own
# (a decision line, a route change, compaction, a context edit, an aborted
# turn, a background notification card, and a run of tool calls long enough
# to fold under the collapsed activity summary), all published at once so a
# screenshot of this one session shows every kind without clicking allow/
# deny by hand.
KITCHEN_SINK_ROUTE_1 = {
    "provider": "anthropic",
    "model": "claude-sonnet-5",
    "skipped": [{"provider": "openai", "model": "gpt-5", "reason": "cooldown"}],
    "context_window": 200000,
}
KITCHEN_SINK_ROUTE_2 = {
    "provider": "openai",
    "model": "gpt-5-codex",
    "skipped": [],
    "context_window": 128000,
}
KITCHEN_SINK_SESSION_ID = "ses_dev0005"
_sink = Session(KITCHEN_SINK_SESSION_ID, cwd="C:/work/example-project")
_sink.turn_started = True
_sink.publish("user", {"text": "Sweep the retry helpers and tidy up the ones with no backoff."})
_sink.publish("route", KITCHEN_SINK_ROUTE_1)
_sink.publish(
    "text.delta",
    {
        "text": (
            "## Plan\n\n"
            "**Cleanup:** three helpers need a backoff before their next retry.\n\n"
            "1. Read each helper\n"
            "2. Patch the missing backoff\n"
            "3. Re-run the suite\n\n"
            "```rust\n"
            "fn backs_off(attempt: u32) -> Duration {\n"
            "    Duration::from_millis(100 * 2u64.pow(attempt))\n"
            "}\n"
            "```\n"
            "Applying it with `apply_patch` next."
        )
    },
)
# Seven top level tool calls, one past the fold threshold, so the
# seventh's own row (and the six before it) land inside the collapsed
# activity summary instead of six separate rows in the transcript.
for n in range(1, 8):
    _sink.publish("tool.call", {"id": f"sink_tc_{n}", "name": "Read", "input": {"path": f"crates/omnix/src/retry_{n}.rs"}})
    _sink.publish("tool.result", {"id": f"sink_tc_{n}", "is_error": False, "content": f"pub fn retry_{n}() {{ ... }}"})
_sink.publish(
    "tool.call",
    {"id": "sink_patch", "name": "apply_patch", "input": {"path": "src/retry_1.rs", "diff": CANNED_PATCH_INPUT["diff"]}},
)
_sink.publish(
    "approval.needed",
    {"approval_id": "sink_ap_1", "tool_call_id": "sink_patch", "name": "apply_patch", "input": {"path": "src/retry_1.rs"}},
)
_sink.publish("decision", {"tool_call_id": "sink_patch", "name": "apply_patch", "allow": True, "remember": False})
_sink.publish("tool.result", {"id": "sink_patch", "is_error": False, "content": "wrote src/retry_1.rs"})
# A delegated command a person denied, so the decision line's own "Denied"
# branch has something to show too.
_sink.publish(
    "tool.call",
    {"id": "sink_bash", "name": "Bash", "input": {"command": "rm -rf target/"}, "delegated": True},
)
_sink.publish(
    "approval.needed",
    {"approval_id": "sink_ap_2", "tool_call_id": "sink_bash", "name": "Bash", "input": {"command": "rm -rf target/"}},
)
_sink.publish("decision", {"tool_call_id": "sink_bash", "name": "Bash", "allow": False, "remember": True})
_sink.publish("compaction", {"content": "Retry sweep so far: patched retry_1, six others read clean.", "own": True, "model": "gpt-oss-20b"})
_sink.publish("context", {"applied_edits": [{"type": "clear_tool_uses"}]})
_sink.publish("route", KITCHEN_SINK_ROUTE_2)
_sink.publish("error", {"message": "A background lint run finished: 0 warnings.", "notice": True})
_sink.publish("usage", usage_payload(KITCHEN_SINK_ROUTE_1, 22000, 1800, 4000, 0.0184))
_sink.publish("turn.done", {"stop": {"type": "other", "reason": "aborted"}})
sessions[KITCHEN_SINK_SESSION_ID] = _sink

# Two settled or parked sessions exercising the gap
# items that need a fixture rather than a click (the approval card's own
# scroll cap and the spawn_agent dedup); the Stop control needs no new
# fixture, SESSION_ID_2 below is already `running` with nothing parked.
# `dev/shoot_ui_pass.py` screenshots all three off these existing ids.
GAP_SPAWN_SESSION_ID = "ses_dev0006"
_gap_spawn = Session(GAP_SPAWN_SESSION_ID, cwd="C:/work/example-project")
_gap_spawn.turn_started = True
_gap_spawn.publish("user", {"text": "Spawn a triage agent for the retry helpers"})
_gap_spawn.publish("route", CANNED_ROUTE)
# The delegated/own pair for one spawn (`docs/omnix.md` 4.16): claude_code's own MCP report, `mcp__omnix__
# spawn_agent`, then Omnix's own log of the connector op the bridge actually
# ran, `spawn_agent`, same task/capability/cwd. `transcript.js`'s
# `twinOf` should fold these onto one row.
_SPAWN_INPUT = {"task": "Check the retry helpers for a missing backoff", "capability": "triage", "background": True}
_gap_spawn.publish("tool.call", {"id": "gap_spawn_1", "name": "mcp__omnix__spawn_agent", "input": _SPAWN_INPUT, "delegated": True})
_gap_spawn.publish("tool.call", {"id": "gap_spawn_2", "name": "spawn_agent", "input": _SPAWN_INPUT})
_gap_spawn.publish("tool.result", {"id": "gap_spawn_2", "is_error": False, "content": {"child_id": "ses_dev0008", "text": None}})
_gap_spawn.publish("usage", usage_payload(CANNED_ROUTE, 4000, 300, 0, 0.001))
_gap_spawn.publish("turn.done", {"stop": "end_turn"})
sessions[GAP_SPAWN_SESSION_ID] = _gap_spawn

GAP_DIFF_SESSION_ID = "ses_dev0007"
_gap_diff = Session(GAP_DIFF_SESSION_ID, cwd="C:/work/example-project")
_gap_diff.turn_started = True
_gap_diff.publish("user", {"text": "Review this big patch before it lands"})
_gap_diff.publish("route", CANNED_ROUTE)
# A patch long enough (repeats CANNED_PATCH_INPUT's own diff five times over)
# to clear the approval card's 40vh cap, so its Allow/Deny row is only
# reachable by the card's own scrollbar, not the transcript's.
_BIG_DIFF = CANNED_PATCH_INPUT["diff"] * 5
_gap_diff.publish("tool.call", {"id": "gap_big_patch", "name": "apply_patch", "input": {"path": "src/lib.rs", "diff": _BIG_DIFF}})
_gap_diff.publish(
    "approval.needed",
    {"approval_id": "gap_ap_1", "tool_call_id": "gap_big_patch", "name": "apply_patch", "input": {"path": "src/lib.rs", "diff": _BIG_DIFF}},
)
sessions[GAP_DIFF_SESSION_ID] = _gap_diff

# The composer's own fixtures. A long, real model name and a high effort
# so the model and effort chips have something to prove "never truncate to
# a stub" against, and a usage item close to the context window so the
# composer's context ring reads near full rather than a token sliver no
# screenshot could tell apart from empty.
COMPOSER_ROUTE = {
    "provider": "anthropic",
    "model": "claude-opus-4-5-20260101",
    "effort": "high",
    # A non-empty skipped list, so this fixture also
    # proves the model chip popover's own "skipped candidates" section
    # (composer.js's `routeSection`), not just its "routed to" line.
    "skipped": [{"provider": "openai", "model": "gpt-5", "reason": "cooldown"}],
    "context_window": 200000,
}
COMPOSER_DIFF = (
    "--- a/src/composer_demo.rs\n"
    "+++ b/src/composer_demo.rs\n"
    " pub struct Field {\n"
    "     value: String,\n"
    " }\n"
    "-impl Field {\n"
    "-    fn new() -> Self {\n"
    "-        Field { value: String::new() }\n"
    "-    }\n"
    "-}\n"
    "+impl Field {\n"
    "+    fn new() -> Self {\n"
    "+        Field { value: String::new() }\n"
    "+    }\n"
    "+\n"
    "+    fn with_value(value: String) -> Self {\n"
    "+        Field { value }\n"
    "+    }\n"
    "+\n"
    "+    fn clear(&mut self) {\n"
    "+        self.value.clear();\n"
    "+    }\n"
    "+}\n"
)
COMPOSER_SESSION_ID = "composer-showcase"
_composer = Session(COMPOSER_SESSION_ID, cwd="C:/work/composer-project")
_composer.turn_started = True
_composer.publish("user", {"text": "Grow the Field type a little"})
_composer.publish("route", COMPOSER_ROUTE)
_composer.publish(
    "tool.call",
    {"id": "composer_patch", "name": "apply_patch", "input": {"path": "src/composer_demo.rs", "diff": COMPOSER_DIFF}},
)
_composer.publish("tool.result", {"id": "composer_patch", "is_error": False, "content": "wrote src/composer_demo.rs"})
_composer.publish("usage", usage_payload(COMPOSER_ROUTE, 184000, 900, 12000, 0.0612))
_composer.publish("turn.done", {"stop": "end_turn"})
sessions[COMPOSER_SESSION_ID] = _composer

# The markdown parser needs every element it
# claims to render at once (headings, bold/italic/inline code, a link, an
# unordered and an ordered list, a blockquote, a horizontal rule, a table,
# and a fenced code block) in one already-settled turn, no streaming timing
# for a screenshot to race. Its session id has its own prefix.
MARKDOWN_DEMO_SESSION_ID = "transcript-markdown-demo"
_md = Session(MARKDOWN_DEMO_SESSION_ID, cwd="C:/work/example-project")
_md.turn_started = True
_md.publish("user", {"text": "Show every markdown element at once."})
_md.publish("route", CANNED_ROUTE)
_md.publish(
    "text.delta",
    {
        "text": (
            "# Heading one\n\n"
            "## Heading two\n\n"
            "### Heading three\n\n"
            "A paragraph with **bold**, *italic*, and `inline code`, plus a "
            "[link to the docs](https://example.com/docs).\n\n"
            "- First bullet\n"
            "- Second bullet\n\n"
            "1. First step\n"
            "2. Second step\n\n"
            "> A blockquote spanning\n"
            "> two lines.\n\n"
            "---\n\n"
            "| Name | Kind |\n"
            "| --- | --- |\n"
            "| retry_send | fn |\n"
            "| Backoff | struct |\n\n"
            "```rust\n"
            "// a comment above the function\n"
            "fn backs_off(attempt: u32) -> Duration {\n"
            "    let base = \"100ms\";\n"
            "    Duration::from_millis(100 * 2u64.pow(attempt))\n"
            "}\n"
            "```\n"
        )
    },
)
_md.publish("usage", usage_payload(CANNED_ROUTE, 3000, 200, 0, 0.0008))
_md.publish("turn.done", {"stop": "end_turn"})
sessions[MARKDOWN_DEMO_SESSION_ID] = _md

# ---- Tool card proof: one streak with an ordinary settled call (Read), a delegated Bash
# call whose result never lands (proving the summary's own running spinner),
# an errored Grep (proving the summary's own red text without opening it),
# an Edit, a Write, an Agent call and a spawn_agent pair (each of the
# "readable card body" tools), and one unknown tool (proving the key-value
# fallback, never JSON.stringify). A second, settled turn on the same
# session exercises a files-changed card and a subagent group, so this one
# fixture shows every tool card kind.
DEMO_ROUTE = {
    "provider": "anthropic",
    "model": "claude-sonnet-5",
    "effort": "medium",
    "skipped": [],
    "context_window": 200000,
}
TOOL_CARDS_ID = "tool-card-kinds"
_tool_cards = Session(TOOL_CARDS_ID, cwd="C:/work/example-project")
_tool_cards.turn_started = True
_tool_cards.publish("user", {"text": "Sweep the retry helpers, one tool card kind at a time."})
_tool_cards.publish("route", DEMO_ROUTE)
_tool_cards.publish("tool.call", {"id": "tc_read", "name": "Read", "input": {"path": "crates/omnix/src/retry.rs", "offset": 1, "limit": 40}})
_tool_cards.publish("tool.result", {"id": "tc_read", "is_error": False, "content": "pub fn retry_send() { ... }"})
_tool_cards.publish(
    "tool.call",
    {"id": "tc_bash", "name": "Bash", "input": {"command": "cargo test -p omnix retry:: -- --nocapture"}, "delegated": True},
)
# No matching tool.result for tc_bash: proves the streak summary's own
# live "Running Bash…" verb and spinner while a call is still open.
_tool_cards.publish("tool.call", {"id": "tc_grep", "name": "Grep", "input": {"pattern": "backoff", "path": "crates/omnix/src"}})
_tool_cards.publish("tool.result", {"id": "tc_grep", "is_error": True, "content": "grep: crates/omnix/src: permission denied"})
_tool_cards.publish("tool.call", {"id": "tc_edit", "name": "Edit", "input": CANNED_EDIT_INPUT, "delegated": True})
_tool_cards.publish("tool.result", {"id": "tc_edit", "is_error": False, "content": "edited src/parse.rs", "delegated": True})
_tool_cards.publish("tool.call", {"id": "tc_write", "name": "Write", "input": {"file_path": "src/new_module.rs", "content": "pub fn scaffold() {}\n"}})
_tool_cards.publish("tool.result", {"id": "tc_write", "is_error": False, "content": "wrote src/new_module.rs"})
_tool_cards.publish("tool.call", {"id": "tc_agent", "name": "Agent", "input": CANNED_AGENT_INPUT})
_tool_cards.publish("tool.result", {"id": "tc_agent", "is_error": False, "content": "No backoff on a 429; added retry_send's own cooldown."})
_tool_cards.publish("tool.call", {"id": "tc_spawn_1", "name": "mcp__omnix__spawn_agent", "input": _SPAWN_INPUT, "delegated": True})
_tool_cards.publish("tool.call", {"id": "tc_spawn_2", "name": "spawn_agent", "input": _SPAWN_INPUT})
_tool_cards.publish("tool.result", {"id": "tc_spawn_2", "is_error": False, "content": {"child_id": "tool-card-kinds-child", "text": None}})
# An unknown tool: the code-only item's own proof, a key-value list rather
# than a JSON dump once opened.
_tool_cards.publish("tool.call", {"id": "tc_unknown", "name": "check_flakiness", "input": {"suite": "retry", "runs": 20, "seed": 7}})
_tool_cards.publish("tool.result", {"id": "tc_unknown", "is_error": False, "content": "0 flakes in 20 runs"})
_tool_cards.publish("tool.call", {"id": "tc_patch", "name": "apply_patch", "input": CANNED_PATCH_INPUT})
_tool_cards.publish("tool.result", {"id": "tc_patch", "is_error": False, "content": "wrote src/lib.rs"})
_tool_cards.publish("usage", usage_payload(DEMO_ROUTE, 18000, 900, 4000, 0.0041))
_tool_cards.publish("turn.done", {"stop": "end_turn"})
sessions[TOOL_CARDS_ID] = _tool_cards

# A subagent group left running: no result yet, so the group's own
# "Running" status word is on screen.
RUNNING_AGENT_ID = "running-agent-group"
_running_agent = Session(RUNNING_AGENT_ID, cwd="C:/work/example-project")
_running_agent.turn_started = True
_running_agent.publish("user", {"text": "Spawn an agent and leave it running"})
_running_agent.publish("route", DEMO_ROUTE)
_running_agent.publish("tool.call", {"id": "tc_open_agent", "name": "Agent", "input": {"description": "Audit the retry helper", "prompt": "Check for a missing backoff.", "run_in_background": True}})
_running_agent.publish("tool.call", {"id": "tc_open_agent_1", "name": "Read", "input": {"path": "crates/omnix/src/retry.rs"}})
_running_agent.publish("tool.result", {"id": "tc_open_agent_1", "is_error": False, "content": "pub fn retry_send() { ... }"})
sessions[RUNNING_AGENT_ID] = _running_agent

# A parked approval whose diff clears the card's own 45vh cap, five
# repeats of the same canned patch, the same shape
# GAP_DIFF_SESSION_ID uses for a 40vh cap.
BIG_DIFF_ID = "big-diff-approval"
_big_diff = Session(BIG_DIFF_ID, cwd="C:/work/example-project")
_big_diff.turn_started = True
_big_diff.publish("user", {"text": "Review this big patch before it lands"})
_big_diff.publish("route", DEMO_ROUTE)
_BIG_DIFF = CANNED_PATCH_INPUT["diff"] * 5
_big_diff.publish("tool.call", {"id": "tc_big_patch", "name": "apply_patch", "input": {"path": "src/lib.rs", "diff": _BIG_DIFF}})
_big_diff.publish(
    "approval.needed",
    {"approval_id": "tc_ap_1", "tool_call_id": "tc_big_patch", "name": "apply_patch", "input": {"path": "src/lib.rs", "diff": _BIG_DIFF}},
)
sessions[BIG_DIFF_ID] = _big_diff
# ---- end tool card proof fixture ----

# ---- apply_patch diff fixture ----
# The real `apply_patch` tool call carries Codex's own multi-file `patch`
# text (crates/omnix/src/tools/apply_patch.rs's doc comment: `*** Begin
# Patch`, one `*** Add File:`/`*** Update File:`/`*** Delete File:` section
# per file, `*** End Patch`), not the flat `{path, diff}` shape every
# `CANNED_PATCH_INPUT`-based fixture above uses; this session is the one
# place that exercises the real shape, three files (add, update, delete) in
# one call, so `ui/js/diff.js`'s `parseApplyPatchSections` and its "one
# section per file" card (`transcript.js`'s `pushToolCard`) have something
# genuine to render against.
MULTI_FILE_PATCH = (
    "*** Begin Patch\n"
    "*** Add File: src/retry_backoff.rs\n"
    "+pub fn backoff_ms(attempt: u32) -> u64 {\n"
    "+    200 * 2u64.pow(attempt)\n"
    "+}\n"
    "*** Update File: src/retry.rs\n"
    "@@\n"
    " pub fn retry_send() {\n"
    "-    send_once();\n"
    "+    send_with_backoff(backoff_ms(0));\n"
    " }\n"
    "*** Delete File: src/retry_old.rs\n"
    "*** End Patch\n"
)
MULTI_PATCH_ID = "multi-file-patch"
_multi_patch = Session(MULTI_PATCH_ID, cwd="C:/work/example-project")
_multi_patch.turn_started = True
_multi_patch.publish("user", {"text": "Add a real backoff helper, wire it into retry_send, drop the old one."})
_multi_patch.publish("route", DEMO_ROUTE)
_multi_patch.publish("tool.call", {"id": "mfp_patch", "name": "apply_patch", "input": {"patch": MULTI_FILE_PATCH}})
_multi_patch.publish("tool.result", {"id": "mfp_patch", "is_error": False, "content": {"applied": ["src/retry_backoff.rs", "src/retry.rs", "src/retry_old.rs"]}})
_multi_patch.publish("usage", usage_payload(DEMO_ROUTE, 12000, 600, 2000, 0.0028))
_multi_patch.publish("turn.done", {"stop": "end_turn"})
sessions[MULTI_PATCH_ID] = _multi_patch

# A second, small fixture: a streak that HAS an error but is fully
# resolved (`turn.done` fired, nothing left running), so the streak's own
# summary line reads its "N failed" red text (`updateActivitySummaryLabel`,
# the streak summary) rather than the muted, still-running state `tool-card-kinds`
# (above) shows for as long as its own `tc_bash` call never gets a
# `tool.result`. A streak with an error is shown both while it runs and
# after it finishes: this session is the "after" half.
STREAK_FINISHED_ID = "streak-finished"
_streak_finished = Session(STREAK_FINISHED_ID, cwd="C:/work/example-project")
_streak_finished.turn_started = True
_streak_finished.publish("user", {"text": "Read the retry helpers and check for a stray import."})
_streak_finished.publish("route", DEMO_ROUTE)
_streak_finished.publish("tool.call", {"id": "sf_1", "name": "Read", "input": {"path": "src/retry.rs"}})
_streak_finished.publish("tool.result", {"id": "sf_1", "is_error": False, "content": "pub fn retry_send() { ... }"})
_streak_finished.publish("tool.call", {"id": "sf_2", "name": "Grep", "input": {"pattern": "unused_import", "path": "src"}})
_streak_finished.publish("tool.result", {"id": "sf_2", "is_error": True, "content": "grep: src: no such file or directory"})
_streak_finished.publish("usage", usage_payload(DEMO_ROUTE, 4000, 200, 0, 0.0006))
_streak_finished.publish("turn.done", {"stop": "end_turn"})
sessions[STREAK_FINISHED_ID] = _streak_finished
# ---- end apply_patch diff fixture ----

# ---- exec output fixture: head and tail preview, exit codes and duration ----
# One settled streak holding every exec-like shape a real log carries, each
# with a `ts` pair so a card can show its real duration: Omnix's own
# `run_command` (`exit_code` beside plain text output), Claude Code's
# delegated `Bash` (a plain string, "Exit code N" first on a failure), and
# Codex's delegated `command_execution` (the item object itself, with its
# `exit_code` and `is_error` beside it as `codex.rs` logs them), the
# bridged `mcp__omnix__run_command` (MCP text blocks), and output that is
# itself JSON. `dev/test_exec_output.py`
# drives it. Its own cwd keeps it a one row project, never under a fold.
EXEC_OUTPUT_ID = "exec-cards"
EXEC_OUTPUT_T0 = 1790000000000
_exec = Session(EXEC_OUTPUT_ID, cwd="C:/work/exec-output")
_exec.turn_started = True
_exec.publish("user", {"text": "Run the exec output checks."})
_exec.publish("route", DEMO_ROUTE)


def _exec_pair(call_id, name, command, result, start, ms, delegated=False):
    call = {"id": call_id, "name": name, "input": command, "ts": EXEC_OUTPUT_T0 + start}
    done = dict(result, id=call_id, ts=EXEC_OUTPUT_T0 + start + ms)
    if delegated:
        call["delegated"] = True
        done["delegated"] = True
    _exec.publish("tool.call", call)
    _exec.publish("tool.result", done)


_exec_pair("ex_three", "run_command", {"command": ["git", "status", "--short"]},
         {"is_error": False, "exit_code": 0, "content": " M src/a.rs\n M src/b.rs\n?? src/c.rs"}, 0, 1200)
_exec_pair("ex_twelve", "Bash", {"command": "cargo test -p omnix retry"},
         {"is_error": False, "content": "\n".join(f"test retry::case_{n:02} ... ok" for n in range(1, 13))},
         2000, 4300, delegated=True)
# A 5000-line output as the real server logs it: middle truncated to 16 KiB
# (`truncate_middle`), the banner, which names the dropped lines, in place
# of the middle.
_EXEC_KEPT = 800
_exec_pair("ex_five_k", "run_command", {"command": ["sh", "-c", "seq -f 'line %g' 1 5000"]},
         {"is_error": False, "exit_code": 0, "content": "\n".join(
             [f"line {n}" for n in range(1, _EXEC_KEPT + 1)]
             + [f"Warning: truncated output (original size: 43893 bytes, {5000 - 2 * _EXEC_KEPT} lines dropped)"]
             + [f"line {n}" for n in range(5001 - _EXEC_KEPT, 5001)])},
         7000, 300)
# The same cap on a failure: the "Exit code 1" lead is the output's first
# line, so it counts among the head the server kept.
# Shorter lines, so the server keeps more of them within its 16 KiB.
_EXEC_KEPT_FAIL = 1600
_exec_pair("ex_five_k_fail", "run_command", {"command": ["sh", "-c", "seq 1 5000; exit 1"]},
         {"is_error": True, "exit_code": 1, "content": "\n".join(
             ["Exit code 1"] + [str(n) for n in range(1, _EXEC_KEPT_FAIL)]
             + [f"Warning: truncated output (original size: 23906 bytes, {5001 - 2 * _EXEC_KEPT_FAIL} lines dropped)"]
             + [str(n) for n in range(5001 - _EXEC_KEPT_FAIL, 5001)])},
         7400, 400)
# `run_command.rs`'s own words for a binary that is not there.
_exec_pair("ex_exit127", "run_command", {"command": ["nosuchcmd", "--version"]},
         {"is_error": True, "exit_code": 127, "content": "Exit code 127\nnosuchcmd: command not found"}, 8000, 80)
_exec_pair("ex_exit127_cc", "Bash", {"command": "nosuchtool --help"},
         {"is_error": True, "content": "Exit code 127\n/usr/bin/bash: line 1: nosuchtool: command not found"},
         9000, 150, delegated=True)
_EXEC_CODEX_ITEM = {
    "id": "item_7",
    "type": "command_execution",
    "command": "npm run lint",
    "exit_code": 2,
    "status": "failed",
    "aggregated_output": "> lint\n> eslint .\nsrc/app.js: 'x' is defined but never used",
}
# `codex.rs` logs the call on the item's `item.started` (the item still
# running, no code or output yet) and the result on its `item.completed`,
# so the two `ts` bracket the real run.
_exec_pair("ex_codex", "command_execution",
         {"id": "item_7", "type": "command_execution", "command": "npm run lint", "status": "in_progress"},
         {"is_error": True, "exit_code": 2, "content": _EXEC_CODEX_ITEM}, 10000, 2600, delegated=True)
# A command Codex declined never ran: it has no start, so its call and
# result are logged together from `item.completed`.
_EXEC_CODEX_DECLINED = {"id": "item_8", "type": "command_execution", "command": "rm -rf build",
                      "status": "declined", "aggregated_output": ""}
_exec_pair("ex_codex_declined", "command_execution", _EXEC_CODEX_DECLINED,
         {"is_error": True, "content": _EXEC_CODEX_DECLINED}, 12700, 0, delegated=True)
_exec_pair("ex_ansi", "run_command", {"command": ["cargo", "build", "--color=always"]},
         {"is_error": False, "exit_code": 0, "content": (
             "\x1b[1m\x1b[32m   Compiling\x1b[0m omnix v0.1.0\n"
             "\x1b[1m\x1b[33mwarning\x1b[0m: unused variable\n"
             "\x1b[1m\x1b[32m    Finished\x1b[0m dev profile"
         )}, 13000, 900)
_exec_pair("ex_long", "run_command", {"command": ["cat", "dist/app.min.js"]},
         {"is_error": False, "exit_code": 0, "content": "x=1;" * 1500}, 14000, 50)
# A `run_command` result as logs before exec output carried it (the JSON text
# of `{exit_code, stdout, stderr}`, `is_error: false` even on a failure),
# so an old session still replays as output with its exit code; and output
# carrying escapes other than colour (an OSC title, an erase line, a
# 256-colour SGR, a bare carriage return) that must all vanish.
_exec_pair("ex_legacy", "run_command", {"command": ["make", "check"]},
         {"is_error": False, "content": '{"exit_code":1,"stderr":"make: *** [check] Error 1","stdout":"checking\\n"}'},
         14200, 700)
_exec_pair("ex_escapes", "run_command", {"command": ["npm", "install"]},
         {"is_error": False, "exit_code": 0, "content": (
             "\x1b]0;npm install\x07\x1b[2Kprogress 10%\rprogress 100%\n"
             "\x1b[38;5;196mdeprecated\x1b[0m inflight@1.0.6\n"
             "added 12 packages"
         )}, 14500, 2100)
# Output that is itself JSON stays its text (a legacy body is only ever the
# exact `{exit_code, stdout, stderr}` shape), and a payload's own
# `exit_code` never overrides the call's.
_exec_pair("ex_json", "run_command", {"command": ["cat", "package.json"]},
         {"is_error": False, "exit_code": 0,
          "content": '{\n  "name": "omnix-desktop",\n  "private": true\n}'}, 16700, 40)
_exec_pair("ex_json_cc", "Bash", {"command": "cat ci-result.json"},
         {"is_error": False, "content": '{"exit_code": 3, "ok": true}'}, 16800, 60, delegated=True)
# The claude_code route's bridged run_command as a real log holds it: the
# CLI's delegated call, then the bridge's own `run_command` pair under its
# own id, then the CLI's report of the MCP answer (text blocks). One card,
# one failure.
_EXEC_FMT = {"command": ["cargo", "fmt", "--check"]}
_EXEC_FMT_OUT = "Exit code 1\nDiff in src/main.rs at line 3"
_exec.publish("tool.call", {"id": "ex_bridged", "name": "mcp__omnix__run_command", "input": _EXEC_FMT,
                          "delegated": True, "ts": EXEC_OUTPUT_T0 + 16900})
_exec.publish("tool.call", {"id": "ex_bridged_own", "name": "run_command", "input": _EXEC_FMT,
                          "ts": EXEC_OUTPUT_T0 + 16910})
_exec.publish("tool.result", {"id": "ex_bridged_own", "is_error": True, "exit_code": 1, "content": _EXEC_FMT_OUT,
                            "ts": EXEC_OUTPUT_T0 + 17590})
_exec.publish("tool.result", {"id": "ex_bridged", "is_error": True, "delegated": True,
                            "content": [{"type": "text", "text": _EXEC_FMT_OUT}], "ts": EXEC_OUTPUT_T0 + 17600})
# A search with no match exits 1 and is an answer, not a failure; a command
# with no output says so; a success whose own first line reads "Exit code 5"
# keeps it.
_exec_pair("ex_nomatch", "run_command", {"command": ["rg", "needle", "src"]},
         {"is_error": False, "exit_code": 1, "content": "Exit code 1"}, 17700, 90)
_exec_pair("ex_empty", "run_command", {"command": ["mkdir", "build"]},
         {"is_error": False, "exit_code": 0, "content": ""}, 17800, 20)
_exec_pair("ex_own_lead", "run_command", {"command": ["./harness", "--child"]},
         {"is_error": False, "exit_code": 0, "content": "Exit code 5\nchild reported"}, 17900, 1500)
# Escapes that are neither CSI nor OSC: `tput sgr0`'s `ESC ( B` before its
# reset, DECSC and DECRC, keypad mode on and off, and a truecolour SGR in
# the ITU colon form that must not read as a reset.
_exec_pair("ex_escapes_other", "Bash", {"command": "sh ./colors.sh"},
         {"is_error": False, "content": (
             "\x1b[31mred\x1b(B\x1b[m after\n"
             "\x1b7saved\x1b8\n"
             "\x1b=keypad\x1b>\n"
             "\x1b[1;31mA\x1b[38:2::255:0:0mB\x1b[0m"
         )}, 18000, 30, delegated=True)
# A quoted command line of the shape a Bash card shows: an assignment, variables in
# and out of quotes, stages joined with and without spaces, a glob.
_exec_pair("ex_quoted", "Bash", {"command": (
    'WT="/c/work/wt/ui-pass" && git worktree add -q -b prod/ui-pass "$WT" main && git worktree list;'
    'wc -l docs/a.md|head -40 && ls apps/ui/* && ls "$USERPROFILE/refs" $HOME'
)}, {"is_error": False, "content": "Preparing worktree"}, 18100, 700, delegated=True)
# An OSC 8 link a byte cut left unterminated: the lines after it stay.
_exec_pair("ex_osc_cut", "Bash", {"command": "ls --hyperlink=always"},
         {"is_error": False, "content": "unterminated \x1b]8;;file:///c/work/a.rs\nnext line\nthird"},
         18800, 30, delegated=True)
# A failed tool that is not a command: a delegated Read of a missing file.
_exec_pair("ex_read_fail", "Read", {"file_path": "C:/work/exec-output/missing.rs"},
         {"is_error": True, "content": "File does not exist."}, 18900, 20, delegated=True)
# The claude_code route batching two bridged commands in one message: both
# CLI calls land before the bridge runs either, then each bridge pair, then
# the CLI's reports. Two cards, one verdict each.
_EXEC_CLIPPY = {"command": ["cargo", "clippy", "--", "-D", "warnings"]}
_EXEC_DOC = {"command": ["cargo", "doc", "--no-deps"]}
_EXEC_CLIPPY_OUT = "Exit code 1\nerror: unused import"
for _id, _input, _ms in (("ex_batch_a", _EXEC_CLIPPY, 0), ("ex_batch_b", _EXEC_DOC, 5)):
    _exec.publish("tool.call", {"id": _id, "name": "mcp__omnix__run_command", "input": _input,
                              "delegated": True, "ts": EXEC_OUTPUT_T0 + 19000 + _ms})
_exec.publish("tool.call", {"id": "ex_batch_a_own", "name": "run_command", "input": _EXEC_CLIPPY,
                          "ts": EXEC_OUTPUT_T0 + 19010})
_exec.publish("tool.result", {"id": "ex_batch_a_own", "is_error": True, "exit_code": 1,
                            "content": _EXEC_CLIPPY_OUT, "ts": EXEC_OUTPUT_T0 + 20010})
_exec.publish("tool.call", {"id": "ex_batch_b_own", "name": "run_command", "input": _EXEC_DOC,
                          "ts": EXEC_OUTPUT_T0 + 20020})
_exec.publish("tool.result", {"id": "ex_batch_b_own", "is_error": False, "exit_code": 0,
                            "content": "Documenting omnix", "ts": EXEC_OUTPUT_T0 + 21020})
_exec.publish("tool.result", {"id": "ex_batch_a", "is_error": True, "delegated": True,
                            "content": [{"type": "text", "text": _EXEC_CLIPPY_OUT}], "ts": EXEC_OUTPUT_T0 + 21030})
_exec.publish("tool.result", {"id": "ex_batch_b", "is_error": False, "delegated": True,
                            "content": [{"type": "text", "text": "Documenting omnix"}], "ts": EXEC_OUTPUT_T0 + 21040})
# A bridged command from before exec output previews: the bridge's own result is the legacy JSON text
# with no `exit_code`, and the CLI's report carries the same body.
_EXEC_OLD_CHECK = {"command": ["make", "lint"]}
_EXEC_OLD_BODY = '{"exit_code":2,"stderr":"make: *** [lint] Error 2","stdout":"linting\\n"}'
_exec.publish("tool.call", {"id": "ex_old_bridged", "name": "mcp__omnix__run_command", "input": _EXEC_OLD_CHECK,
                          "delegated": True, "ts": EXEC_OUTPUT_T0 + 21100})
_exec.publish("tool.call", {"id": "ex_old_bridged_own", "name": "run_command", "input": _EXEC_OLD_CHECK,
                          "ts": EXEC_OUTPUT_T0 + 21110})
_exec.publish("tool.result", {"id": "ex_old_bridged_own", "is_error": False, "content": _EXEC_OLD_BODY,
                            "ts": EXEC_OUTPUT_T0 + 21500})
_exec.publish("tool.result", {"id": "ex_old_bridged", "is_error": False, "delegated": True,
                            "content": [{"type": "text", "text": _EXEC_OLD_BODY}], "ts": EXEC_OUTPUT_T0 + 21510})
# Blank rows where the preview's head ends and where the output ends: both
# must draw, ten rows in all.
_exec_pair("ex_blanks", "run_command", {"command": ["sh", "./groups.sh"]},
         {"is_error": False, "exit_code": 0,
          "content": "h1\nh2\nh3\nh4\n\nm1\nm2\nt1\nt2\nt3\nt4\n\n"}, 21600, 40)
# A command a person denied never ran: a muted "Denied", no output.
_exec.publish("tool.call", {"id": "ex_denied", "name": "run_command", "input": {"command": ["rm", "-rf", "target"]},
                          "ts": EXEC_OUTPUT_T0 + 21700})
_exec.publish("approval.needed", {"approval_id": "ex_ap", "tool_call_id": "ex_denied", "name": "run_command",
                                "input": {"command": ["rm", "-rf", "target"]}})
_exec.publish("decision", {"tool_call_id": "ex_denied", "name": "run_command", "allow": False, "remember": False})
_exec.publish("tool.result", {"id": "ex_denied", "is_error": True,
                            "content": "denied by the operator (approval ex_denied)", "ts": EXEC_OUTPUT_T0 + 23000})
_exec.publish("usage", usage_payload(DEMO_ROUTE, 6000, 300, 0, 0.0011))
_exec.publish("turn.done", {"stop": "end_turn"})
sessions[EXEC_OUTPUT_ID] = _exec
# A command still running: the streak's line, the card and the rail row
# read what runs, never `run_command`.
EXEC_RUNNING_ID = "exec-card-running"
_exec_running = Session(EXEC_RUNNING_ID, cwd="C:/work/exec-running")
_exec_running.turn_started = True
_exec_running.publish("user", {"text": "Build the release."})
_exec_running.publish("route", DEMO_ROUTE)
_exec_running.publish("tool.call", {"id": "ex_run_build", "name": "run_command",
                                  "input": {"command": ["cargo", "build", "--release"]}})
sessions[EXEC_RUNNING_ID] = _exec_running
# A Codex command Omnix killed mid run: `codex.rs` closes the started item
# as `aborted`, and the turn ends aborted. The card reads Interrupted once,
# with no note repeating the log's word.
EXEC_ABORTED_ID = "exec-card-aborted"
_exec_aborted = Session(EXEC_ABORTED_ID, cwd="C:/work/exec-aborted")
_exec_aborted.turn_started = True
_exec_aborted.publish("user", {"text": "Lint it."})
_exec_aborted.publish("route", DEMO_ROUTE)
_exec_aborted.publish("tool.call", {"id": "item_9", "name": "command_execution", "delegated": True,
                                  "input": {"id": "item_9", "type": "command_execution",
                                            "command": "npm run lint", "status": "in_progress"},
                                  "ts": EXEC_OUTPUT_T0})
_exec_aborted.publish("tool.result", {"id": "item_9", "is_error": True, "delegated": True,
                                    "content": "aborted", "closed": "aborted", "ts": EXEC_OUTPUT_T0 + 1800})
_exec_aborted.publish("turn.done", {"stop": {"type": "other", "reason": "aborted"}})
sessions[EXEC_ABORTED_ID] = _exec_aborted
# ---- end exec output fixture ----

# ---- grouping fixture: grouping and diff wording ----
# One session, one turn per case, each with a `ts` pair per call.
# `dev/test_tool_grouping.py` drives it. Turn 1 is a mixed streak (three
# reads, a search, an empty file search, a command, the searches in Claude
# Code's own default result text); turn 2 is a read streak that a failed
# read and a folder listing cut; turns 3 to 7 are one `apply_patch` each: an
# added file, a deleted file (its result counting the lines it held), one
# edited file, three files, a rename; turn 8 is Omnix's own readers; turn 9
# a delegated Write that created its file; turn 10 nothing but reads; turns
# 11 and 12 Codex `file_change` items; turn 13 a failed patch; turns 14 and
# 15 a denied patch and a denied read. Omnix's own tools' results carry
# exactly what a real `omnix serve` logs (`_grp_own_read` and the patch
# results below): the tool's name, and its object result as an object.
GROUPING_ID = "grouping-cards"
GROUPING_T0 = 1790100000000
_grp = Session(GROUPING_ID, cwd="C:/work/grouping")
_grp.turn_started = True
_grp_clock = [0]


def _grp_pair(call_id, name, tool_input, result, delegated=False):
    _grp_clock[0] += 100
    call = {"id": call_id, "name": name, "input": tool_input, "ts": GROUPING_T0 + _grp_clock[0]}
    done = dict(result, id=call_id, ts=GROUPING_T0 + _grp_clock[0] + 40)
    if not delegated:
        # The loop logs its own tool's name on the result.
        done["name"] = name
    if delegated:
        call["delegated"] = True
        done["delegated"] = True
    _grp.publish("tool.call", call)
    _grp.publish("tool.result", done)


def _grp_turn(text, calls, files=None):
    """`files`, when given, is the turn's `checkpoint.files`, logged just
    before `turn.done` as the real server logs it: a move names
    both its source and its destination there."""
    _grp.publish("user", {"text": text})
    _grp.publish("route", DEMO_ROUTE)
    for call in calls:
        _grp_pair(*call)
    _grp.publish("text.delta", {"text": "Done."})
    _grp.publish("usage", usage_payload(DEMO_ROUTE, 1000, 50, 0, 0.0002))
    if files is not None:
        _grp.publish("checkpoint.files", {"turn": f"t2-turn-{_grp_clock[0]}", "files": files})
    _grp.publish("turn.done", {"stop": "end_turn"})


_GRP_OK = {"is_error": False, "content": "fn main() {}"}


def _grp_own_read(path, text):
    """`read_file`'s result as the loop logs it."""
    return {"is_error": False, "content": {
        "path": path, "content": text, "total_lines": len(text.split("\n")), "offset": 0}}


def _grp_applied(*paths, deleted=()):
    """`apply_patch`'s result as the loop logs it."""
    return {"is_error": False, "content": {
        "applied": list(paths), "deleted": [{"path": p, "lines": n} for p, n in deleted]}}


def _grp_patch(*body):
    return {"patch": "\n".join(["*** Begin Patch", *body, "*** End Patch"])}


_grp_turn("Look around, then run the tests.", [
    ("gr_r1", "Read", {"file_path": "C:/work/grouping/src/a.rs"}, _GRP_OK, True),
    ("gr_r2", "Read", {"file_path": "C:/work/grouping/src/b.rs"}, _GRP_OK, True),
    ("gr_r3", "Read", {"file_path": "C:/work/grouping/src/c.rs"}, _GRP_OK, True),
    ("gr_g1", "Grep", {"pattern": "fn parse", "path": "C:/work/grouping/src"},
     {"is_error": False, "content": "Found 2 files\nsrc/a.rs\nsrc/b.rs"}, True),
    ("gr_g2", "Glob", {"pattern": "**/*.toml"}, {"is_error": False, "content": "No files found"}, True),
    ("gr_b1", "Bash", {"command": "cargo test -q"}, {"is_error": False, "content": "ok"}, True),
])
_grp_turn("Read the parser files.", [
    ("gr_o1", "read_file", {"path": "src/one.rs"}, _grp_own_read("src/one.rs", "fn main() {}")),
    ("gr_o2", "read_file", {"path": "src/two.rs"}, _grp_own_read("src/two.rs", "fn main() {}")),
    ("gr_o3", "read_file", {"path": "src/missing.rs"},
     {"is_error": True,
      "content": "cannot read `src/missing.rs`: The system cannot find the file specified. (os error 2)"}),
    ("gr_o4", "read_file", {"path": "src/four.rs"}, _grp_own_read("src/four.rs", "fn main() {}")),
    ("gr_l1", "list_dir", {"path": "src"},
     {"is_error": False, "content": {"entries": ["src/one.rs", "src/two.rs", "src/four.rs"]}}),
    ("gr_o5", "read_file", {"path": "src/five.rs"}, _grp_own_read("src/five.rs", "fn main() {}")),
    ("gr_o6", "read_file", {"path": "src/six.rs"}, _grp_own_read("src/six.rs", "fn main() {}")),
])
_grp_turn("Add a notes file.", [
    ("gr_p_add", "apply_patch", _grp_patch("*** Add File: notes.txt", "+first", "+second"),
     _grp_applied("notes.txt")),
])
_grp_turn("Delete the stale file.", [
    ("gr_p_del", "apply_patch", _grp_patch("*** Delete File: stale.txt"),
     _grp_applied("stale.txt", deleted=[("stale.txt", 3)])),
])
_grp_turn("Fix the typo.", [
    ("gr_p_edit", "apply_patch",
     _grp_patch("*** Update File: keep.txt", "@@", " one", "-tow", "+two", " three"), _grp_applied("keep.txt")),
])
_grp_turn("Touch three files.", [
    ("gr_p_multi", "apply_patch",
     _grp_patch("*** Add File: x.txt", "+x",
               "*** Update File: y.txt", "@@", "-y", "+Y",
               "*** Update File: z.txt", "@@", " z", "+zz"), _grp_applied("x.txt", "y.txt", "z.txt")),
])
_grp_turn("Rename old.txt.", [
    ("gr_p_move", "apply_patch",
     _grp_patch("*** Update File: old.txt", "*** Move to: new.txt", "@@", "-alpha", "+ALPHA", " beta"),
     _grp_applied("new.txt")),
], files=["new.txt", "old.txt"])
# Turn 8: Omnix's own readers, whose results are objects, not text.
_grp_turn("Look at the library.", [
    ("gr_j1", "read_file", {"path": "src/lib.rs"}, _grp_own_read("src/lib.rs", "pub mod a;\npub mod b;")),
    ("gr_j2", "list_dir", {"path": "src"}, {"is_error": False, "content": {"entries": ["src/a.rs", "src/b.rs"]}}),
    ("gr_j3", "grep_files", {"pattern": "pub fn"},
     {"is_error": False, "content": {"matches": ["src/a.rs:1:pub fn a() {}"]}}),
])
_grp_turn("Write the new doc.", [
    ("gr_w1", "Write", {"file_path": "C:/work/grouping/docs/new.md", "content": "# New\nbody"},
     {"is_error": False, "content": "File created successfully at: C:/work/grouping/docs/new.md"}, True),
])
_grp_turn("Read the three modules.", [
    ("gr_s1", "Read", {"file_path": "C:/work/grouping/src/a.rs"}, _GRP_OK, True),
    ("gr_s2", "Read", {"file_path": "C:/work/grouping/src/b.rs"}, _GRP_OK, True),
    ("gr_s3", "Read", {"file_path": "C:/work/grouping/src/c.rs"}, _GRP_OK, True),
])
# Turns 11 and 12: the codex route's own edits, Codex `file_change` items
# as `codex.rs` logs them (named by the item's type, the item as both the
# input and the result), with no diff, as `codex exec --json` sends them.
def _grp_codex_change(call_id, changes):
    item = {"id": call_id, "type": "file_change", "changes": changes, "status": "completed"}
    return (call_id, "file_change", item, {"is_error": False, "content": item}, True)


_grp_turn("Swap the notes files.", [
    _grp_codex_change("gr_c2", [{"path": "C:/work/grouping/new.txt", "kind": "add"},
                               {"path": "C:/work/grouping/old.txt", "kind": "delete"}]),
])
_grp_turn("Tweak the parser.", [
    _grp_codex_change("gr_c1", [{"path": "C:/work/grouping/src/a.rs", "kind": "update"}]),
])
# Turn 13: a patch that failed; turn 14 a patch and turn 15 a read the
# user denied. None of them changed or read anything.
_grp_turn("Add another notes file.", [
    ("gr_p_fail", "apply_patch", _grp_patch("*** Add File: notes2.txt", "+x"),
     {"is_error": True, "content": "cannot write `notes2.txt`: permission denied"}),
])


def _grp_denied_turn(text, call_id, name, tool_input):
    _grp.publish("user", {"text": text})
    _grp.publish("route", DEMO_ROUTE)
    _grp_clock[0] += 100
    _grp.publish("tool.call", {"id": call_id, "name": name, "input": tool_input, "ts": GROUPING_T0 + _grp_clock[0]})
    _grp.publish("approval.needed", {"approval_id": f"{call_id}_ap", "tool_call_id": call_id,
                                    "name": name, "input": tool_input})
    _grp.publish("decision", {"tool_call_id": call_id, "name": name, "allow": False, "remember": False})
    _grp.publish("tool.result", {"id": call_id, "name": name, "is_error": True,
                                "content": f"denied by the operator (approval {call_id}_ap)",
                                "ts": GROUPING_T0 + _grp_clock[0] + 40})
    _grp.publish("text.delta", {"text": "Understood."})
    _grp.publish("usage", usage_payload(DEMO_ROUTE, 1000, 50, 0, 0.0002))
    _grp.publish("turn.done", {"stop": "end_turn"})


_grp_denied_turn("Add the draft.", "gr_p_deny", "apply_patch", _grp_patch("*** Add File: draft.txt", "+x"))
_grp_denied_turn("Read the secrets.", "gr_r_deny", "read_file", {"path": ".env"})

# Turn 16: a read the output cap cut in place (`truncate_object`), logged as
# its JSON text with the banner inside `content`; the card counts the 900
# lines the read covered, not the four it kept.
_GRP_CAPPED = "\n".join([
    "l0", "l1", "Warning: truncated output (original size: 9000 bytes, 896 lines dropped)", "l898", "l899"])
_grp_turn("Read the big file.", [
    ("gr_big", "read_file", {"path": "src/big.rs"}, {"is_error": False, "content": json.dumps(
        {"content": _GRP_CAPPED, "offset": 0, "path": "src/big.rs", "total_lines": 900})}),
])
# Turn 17: an edit of a file, then its move, in two calls: the files changed
# card keeps one row reading `old → new` with both calls' counts.
_grp_turn("Edit the parser, then move it.", [
    ("gr_mv_edit", "apply_patch",
     _grp_patch("*** Update File: src/p.rs", "@@", "-old", "+new"), _grp_applied("src/p.rs")),
    ("gr_mv_move", "apply_patch",
     _grp_patch("*** Update File: src/p.rs", "*** Move to: src/q.rs", "@@", " new", "+more"),
     _grp_applied("src/q.rs")),
], files=["src/p.rs", "src/q.rs"])
sessions[GROUPING_ID] = _grp

# A second session parked on one real `apply_patch` approval carrying an
# added file, a rename and a deleted file, so the approval card's titles
# read in the same Codex verbs the files changed card uses.
GROUPING_APPROVAL_ID = "grouping-approval"
_grp_ap = Session(GROUPING_APPROVAL_ID, cwd="C:/work/grouping")
_grp_ap.turn_started = True
_grp_ap.publish("user", {"text": "Tidy the notes."})
_grp_ap.publish("route", DEMO_ROUTE)
_GRP_AP_INPUT = _grp_patch(
    "*** Add File: notes.txt", "+first",
    "*** Update File: old.txt", "*** Move to: new.txt", "@@", "-alpha", "+ALPHA",
    "*** Delete File: stale.txt",
)
_grp_ap.publish("tool.call", {"id": "gr_ap_patch", "name": "apply_patch", "input": _GRP_AP_INPUT,
                             "ts": GROUPING_T0 + 10000})
_grp_ap.publish("approval.needed", {"approval_id": "gr_ap", "tool_call_id": "gr_ap_patch",
                                   "name": "apply_patch", "input": _GRP_AP_INPUT})
sessions[GROUPING_APPROVAL_ID] = _grp_ap

# The claude_code route's bridged calls: the CLI logs its own delegated
# `mcp__omnix__<tool>` call, the bridge then logs the op it ran under its
# bare name and id, and the CLI's result lands last as MCP text blocks
# (`claude_code.rs`, `turn.rs`'s `bridge_tool_call`). One bridged patch and
# two bridged reads.
GROUPING_BRIDGE_ID = "grouping-bridge"
_grp_br = Session(GROUPING_BRIDGE_ID, cwd="C:/work/grouping")
_grp_br.turn_started = True
_grp_br.publish("user", {"text": "Read two files and add the notes."})
_grp_br.publish("route", {**DEMO_ROUTE, "provider": "claude_code"})
_GRP_BR_PATCH = _grp_patch("*** Add File: notes.txt", "+first", "+second")


def _grp_bridged(n, name, tool_input, result):
    ts = GROUPING_T0 + 20000 + n * 100
    cli_id, own_id = f"toolu_{n}", f"own_{n}"
    _grp_br.publish("tool.call", {"id": cli_id, "name": f"mcp__omnix__{name}", "input": tool_input,
                                 "delegated": True, "ts": ts})
    _grp_br.publish("tool.call", {"id": own_id, "name": name, "input": tool_input, "ts": ts + 5})
    _grp_br.publish("tool.result", dict(result, id=own_id, name=name, ts=ts + 20))
    text = result["content"] if isinstance(result["content"], str) else json.dumps(result["content"])
    _grp_br.publish("tool.result", {"id": cli_id, "is_error": result["is_error"],
                                   "content": [{"type": "text", "text": text}], "delegated": True, "ts": ts + 30})


_grp_bridged(1, "read_file", {"path": "src/a.rs"}, _grp_own_read("src/a.rs", "fn a() {}"))
_grp_bridged(2, "read_file", {"path": "src/b.rs"}, _grp_own_read("src/b.rs", "fn b() {}"))
_grp_bridged(3, "apply_patch", _GRP_BR_PATCH, _grp_applied("notes.txt"))
_grp_br.publish("text.delta", {"text": "Done."})
_grp_br.publish("usage", usage_payload(DEMO_ROUTE, 1000, 50, 0, 0.0002))
_grp_br.publish("turn.done", {"stop": "end_turn"})
sessions[GROUPING_BRIDGE_ID] = _grp_br

# Two more cuts of a read run. Turn 1: two reads, a search, two reads,
# which Codex draws as two runs, never one run of four. Turn 2: two reads
# and a third that a Stop cut off (the server's own `aborted` error result
# and an aborted `turn.done`), which stays its own row.
# `dev/test_read_run_cuts.py` drives it.
GROUPING_CUTS_ID = "grouping-run-cuts"
_grp_cuts = Session(GROUPING_CUTS_ID, cwd="C:/work/grouping-cuts")
_grp_cuts.turn_started = True
_grp_cuts_ts = [GROUPING_T0 + 30000]


def _grp_cut(call_id, name, tool_input, result):
    _grp_cuts_ts[0] += 100
    _grp_cuts.publish("tool.call", {"id": call_id, "name": name, "input": tool_input,
                                   "delegated": True, "ts": _grp_cuts_ts[0]})
    _grp_cuts.publish("tool.result", dict(result, id=call_id, delegated=True, ts=_grp_cuts_ts[0] + 40))


_grp_cuts.publish("user", {"text": "Read around the parser."})
_grp_cuts.publish("route", DEMO_ROUTE)
for _id, _file in (("t2x_r1", "a.rs"), ("t2x_r2", "b.rs")):
    _grp_cut(_id, "Read", {"file_path": f"C:/work/grouping-cuts/src/{_file}"}, _GRP_OK)
_grp_cut("t2x_g1", "Grep", {"pattern": "fn parse", "path": "C:/work/grouping-cuts/src"},
        {"is_error": False, "content": "Found 1 file\nsrc/c.rs"})
for _id, _file in (("t2x_r3", "c.rs"), ("t2x_r4", "d.rs")):
    _grp_cut(_id, "Read", {"file_path": f"C:/work/grouping-cuts/src/{_file}"}, _GRP_OK)
_grp_cuts.publish("text.delta", {"text": "Done."})
_grp_cuts.publish("usage", usage_payload(DEMO_ROUTE, 1000, 50, 0, 0.0002))
_grp_cuts.publish("turn.done", {"stop": "end_turn"})
_grp_cuts.publish("user", {"text": "Read the lexer."})
_grp_cuts.publish("route", DEMO_ROUTE)
for _id, _file in (("t2x_s1", "lex.rs"), ("t2x_s2", "token.rs")):
    _grp_cut(_id, "Read", {"file_path": f"C:/work/grouping-cuts/src/{_file}"}, _GRP_OK)
_grp_cut("t2x_s3", "Read", {"file_path": "C:/work/grouping-cuts/src/span.rs"},
        {"is_error": True, "content": "aborted", "closed": "aborted"})
_grp_cuts.publish("turn.done", {"stop": {"type": "other", "reason": "aborted"}, "ts": _grp_cuts_ts[0] + 50})
sessions[GROUPING_CUTS_ID] = _grp_cuts
# ---- end grouping fixture ----

# An Edit a Stop cut off, closed with the server's `aborted`
# error result, which may never have run: its card reads Interrupted with
# the attempted change folded, never drawn as applied.
INTERRUPTED_EDIT_ID = "interrupted-edit"
_interrupted_edit = Session(INTERRUPTED_EDIT_ID, cwd="C:/work/example-project")
_interrupted_edit.turn_started = True
_interrupted_edit.publish("user", {"text": "Add a backoff to the retry helper."})
_interrupted_edit.publish("route", DEMO_ROUTE)
_interrupted_edit.publish("tool.call", {"id": "s3_int_edit", "name": "Edit", "input": CANNED_EDIT_INPUT})
_interrupted_edit.publish("tool.result", {"id": "s3_int_edit", "is_error": True, "content": "aborted",
                                "closed": "aborted"})
_interrupted_edit.publish("turn.done", {"stop": {"type": "other", "reason": "aborted"}})
sessions[INTERRUPTED_EDIT_ID] = _interrupted_edit

# A turn whose hello_echo call logged a `hello.echoed` item, so
# dev/shoot_plugin_slots.py shows hello's renderer on the transcript's own
# path, the generic fallback drawn in place once hello is off, and hello's
# renderer back in place once it is on again.
HELLO_ECHO_ID = "hello-echo-demo"
_hello_echo = Session(HELLO_ECHO_ID, cwd="C:/work/example-project")
_hello_echo.turn_started = True
_hello_echo.publish("user", {"text": "Echo ping through the hello plugin."})
_hello_echo.publish("route", DEMO_ROUTE)
_hello_echo.publish("tool.call", {"id": "h2_echo", "name": "hello_echo", "input": {"text": "ping"}})
_hello_echo.publish("hello.echoed", {"text": "ping", "id": "h2-echo-1"})
_hello_echo.publish("tool.result", {"id": "h2_echo", "is_error": False, "content": "{\"echo\":\"ping\"}"})
_hello_echo.publish("text.delta", {"text": "Hello echoed ping back."})
_hello_echo.publish("turn.done", {"stop": "end_turn"})
sessions[HELLO_ECHO_ID] = _hello_echo

# The Servers panel's canned list, read through
# `GET /launch-config` below, standing in for the Tauri side's own
# `.claude/launch.json` read (`commands::launch_config`) that dev mode has
# no filesystem to back.
def launch_log_path(name):
    """`commands::launch_log_path` under the fake home: the name kept to
    letters, digits, `-` and `_`, then the low 24 bits of its FNV-1a hash."""
    h = 0x811C9DC5
    for b in name.encode():
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    clean = "".join(c if (c.isascii() and c.isalnum()) or c in "-_" else "_" for c in name)
    return f"C:/fake-home/logs/launch-{clean}-{h & 0xFFFFFF:06x}.log"


CANNED_LAUNCH_CONFIG = [
    {"name": "web", "port": 5173, "url": None},
    {"name": "api", "port": 8000, "url": None},
]

# `GET /git-info` below, a dev-mode
# stand-in for the Tauri side's own `commands::git_info` (`api.js`'s
# `gitInfo`), which reads a real repo Rust side and always returns null in
# dev mode since the webview has no filesystem. Without it the harness could
# never show the branch bar at all. One canned branch serves every session:
# there is no per-session git state to key on, since every fixture session
# already carries its own `cwd` and none of them are a real git checkout.
CANNED_GIT_INFO = {"branch": "retry-backoff", "worktree": None}


def session_settled(log):
    """Whether the last turn ended: the last turn-progressing item is
    turn.done or error, or the session is parked (awaiting), which the real
    server counts as not running either.

    This must not look only at the literal
    last log item, so `usage`, published right after `turn.done` by the
    decisions route below, would make a settled session read as still running
    forever (its state stuck on "running" and `wait_state(..., "done")`
    never true). `usage` is bookkeeping the real server also emits after a
    turn ends, not a sign the turn continued, so it is skipped here along
    with `session`, the row's own metadata item. `checkpoint`,
    `checkpoint.files`, `undo` and `redo` are bookkeeping too; an undo
    logged after `turn.done` starts no turn (the real server reads
    `running` from memory)."""
    # A fork no turn has run on yet is settled, whatever the
    # copy it carries ended on (the real server reads `running` from memory).
    kinds = [i.get("item") for i in log]
    if "fork" in kinds and (
        "user" not in kinds or kinds.index("fork") > len(kinds) - 1 - kinds[::-1].index("user")
    ):
        return True
    # A turn that logged its `turn.done` has
    # ended, whatever follows it (a `compaction`, an `agent_done` pair a
    # child handed back after it, `trust.decided`); only a new `user` item
    # starts another, as the real server's `running` reads.
    if "user" in kinds:
        last_user = len(kinds) - 1 - kinds[::-1].index("user")
        if "turn.done" in kinds[last_user:]:
            return True
    last = next(
        (
            i.get("item")
            for i in reversed(log)
            if i.get("item")
            # A `shell` item starts no turn and ends none, as
            # `tui_routes`' row state test pins for the real server.
            not in ("session", "usage", "checkpoint", "checkpoint.files", "undo", "redo", "shell")
            and not (i.get("item") == "error" and not_a_failure(i))
        ),
        None,
    )
    return last in ("turn.done", "error", "header", None) or session_awaiting(log)


def session_awaiting(log):
    """The same rule `session_awaiting` in `apps/omnix/src/serve.rs` applies:
    the last approval.needed item sits after the last decision, turn.done,
    error or fork item."""
    asked = settled = -1
    for index, item in enumerate(log):
        kind = item.get("item")
        if kind == "approval.needed":
            asked = index
        elif kind in ("decision", "turn.done", "error", "fork") and not (
            kind == "error" and not_a_failure(item)
        ):
            # A hook's line, a notice or a refused settings file settles
            # no park (`docs/omnix.md` 4.10).
            settled = index
    return asked > settled


NOT_RUN = "Not run: the session was forked before this call finished."
REPORTS_TO_SOURCE = (
    "This background agent belongs to the source session: its result reaches that session, never this fork."
)
UNKNOWN_OUTCOME = (
    "Outcome unknown: the session was forked before this call's result,"
    " and it may have run in the source session."
)


COALESCED = ("text.delta", "reasoning")


def run_kind(item):
    """`crates/omnix/src/log.rs`'s `run_kind`: the run a row joins, or None."""
    kind = item.get("item")
    if kind not in COALESCED:
        return None
    data = item.get("data")
    if data is None:
        return kind
    if not isinstance(data, dict):
        return None
    text = data.get("text")
    return kind if text is None or isinstance(text, str) else None


def merged_with_ends(log):
    """`[(end, item)]`: `log` as `GET /sessions/{id}` returns it, each run of
    `text.delta` rows merged into one with their text, each run of
    `reasoning` rows into one, `end` the index of the run's last row
    (`log::read_coalesced` and `log::merged_ends`)."""
    out = []
    open_kind = None
    for n, item in enumerate(log):
        kind = run_kind(item)
        if kind is not None and kind == open_kind:
            _, run = out[-1]
            if kind == "text.delta":
                text = run["data"]["text"] + ((item.get("data") or {}).get("text") or "")
                run = {"item": kind, "data": {"text": text}}
            out[-1] = (n, run)
        elif kind is not None:
            data = {"text": (item.get("data") or {}).get("text") or ""} if kind == "text.delta" else {}
            out.append((n, {"item": kind, "data": data}))
        else:
            out.append((n, item))
        open_kind = kind
    return out


def merged(log):
    """The array `GET /sessions/{id}` returns."""
    return [item for _, item in merged_with_ends(log)]


def fork_session(sid, source, at):
    """The real `Sessions::fork` (`apps/omnix/src/session.rs`):
    the source's items 1..=at (all of them without `at`), then a `fork`
    marker, then an error `tool.result` per call the copy left open, its
    `forked` field `not_run` when the source asked approval for it and never
    allowed it, or never logged a `tool.call` for it (one the stuck guard
    cut), `unknown` otherwise (a tool_use block of an `assistant` item with
    no `tool.call` counts as an open call too), then an `assistant` item for
    a reply the cut split (only the result of a call an `assistant` item
    named splits one: a delegated or bridge call sits inside it); a cut
    before the `session` item still copies it, so at_item 0 keeps the cwd; the
    `session` item loses `parent`, each attachment is stored again under the
    fork's id, and the title reads `Fork of <title>`, cut to 200 characters.
    A cut into a running turn, or into one parked on a bridge approval, is a
    409. `at` counts in the array `GET /sessions/{id}` returns (`merged`),
    and the copy takes the rows of the items up to it, a run of deltas
    whole."""
    ends = [end for end, _ in merged_with_ends(source.log)]
    last = len(ends) - 1
    named = at
    if at is None:
        named = last
    elif isinstance(at, bool) or not isinstance(at, int) or at < 0:
        return 400, {"error": "at_item must be a log index"}
    elif at > last:
        return 400, {"error": f"at_item {at} is past the last item, {last}"}
    at = ends[named]
    parked = next(
        (i for i in reversed(source.log) if i.get("item") == "approval.needed"), None
    )
    bridge_parked = session_awaiting(source.log) and parked["data"].get("bridge") is True
    if source.turn_started and (bridge_parked or not session_settled(source.log)):
        users = [n for n, i in enumerate(source.log) if i.get("item") == "user"]
        if not users or at >= users[-1]:
            return 409, {"error": "a turn is running; wait for it to end, or fork from an earlier message"}
    fid = f"ses_{uuid.uuid4().hex[:8]}"
    fork = Session(fid, cwd=next(
        (i["data"].get("cwd") for i in source.log if i.get("item") == "session"), None
    ))
    fork.log = fork.log[:1]
    fork.turn_started = True
    fork.title_override = f"Fork of {source.title_override or session_title(source.log) or 'New session'}"[:200]
    # A fork starts from its source's choice.
    fork.sandbox = source.sandbox
    open_calls = []
    replied = set()
    streamed = ""
    # A cut before the `session` item still takes it, right after the header:
    # it carries the cwd and tools every turn reads.
    early = [
        i for n, i in enumerate(source.log) if i.get("item") == "session" and n > at
    ][:1]
    for item in early + source.log[1 : at + 1]:
        item = json.loads(json.dumps(item))
        kind, data = item.get("item"), item.get("data", {})
        if kind == "session":
            data["parent"] = None
            data["kind"] = "session"
        elif kind == "user":
            streamed = ""
            for a in data.get("attachments") or []:
                file = a["path"].rsplit("/", 1)[-1]
                # A stored file that is gone keeps its item, pointing at
                # the fork's own folder, as `copy_attachment` does.
                if (sid, file) in stored_attachments:
                    stored_attachments[(fid, file)] = stored_attachments[(sid, file)]
                a["path"] = f"C:/fake-home/runs/{fid}/attachments/{file}"
        elif kind == "tool.call":
            open_calls = [c for c in open_calls if c.get("id") != data.get("id")] + [data]
        elif kind == "tool.result":
            if data.get("id") in replied:
                streamed = ""
            open_calls = [c for c in open_calls if c.get("id") != data.get("id")]
        elif kind == "assistant":
            streamed = ""
            for block in data.get("content") or []:
                if block.get("type") == "tool_use":
                    replied.add(block.get("id"))
                fresh = all(c.get("id") != block.get("id") for c in open_calls)
                if block.get("type") == "tool_use" and isinstance(block.get("id"), str) and fresh:
                    open_calls.append(block)
        elif kind == "text.delta":
            streamed += data.get("text", "")
        fork.log.append(item)
    title = source.title_override or session_title(source.log)
    fork.log.append({"item": "fork", "data": {"source": sid, "at_item": named, "title": title}})
    ts = int(time.time() * 1000)
    for call in open_calls:
        asked = any(
            i.get("item") == "approval.needed" and i.get("data", {}).get("tool_call_id") == call.get("id")
            for i in source.log
        )
        first = next(
            (
                i for i in source.log
                if i.get("item") in ("tool.result", "decision")
                and call.get("id") in (i.get("data", {}).get("id"), i.get("data", {}).get("tool_call_id"))
            ),
            None,
        )
        denied = first is None or (first["item"] == "decision" and first["data"].get("allow") is False)
        started = any(
            i.get("item") == "tool.call" and i.get("data", {}).get("id") == call.get("id")
            for i in source.log
        )
        not_run = (asked and denied) or (not started and first is None)
        result = {
            "id": call.get("id"), "name": call.get("name"), "is_error": True,
            "content": NOT_RUN if not_run else UNKNOWN_OUTCOME,
            "forked": "not_run" if not_run else "unknown", "ts": ts,
        }
        for key in ("delegated", "agent"):
            if call.get(key) is not None:
                result[key] = call[key]
        fork.log.append({"item": "tool.result", "data": result})
    # The words the cut split came before any hand back below.
    if streamed:
        fork.log.append({"item": "assistant", "data": {
            "role": "assistant", "content": [{"type": "text", "text": streamed}],
        }})
    # A background child reports to the source, its parent, never here. A
    # spawn is background when the input it ran with asked for it (its
    # approval.needed input when it parked, a hook's rewrite applied, else
    # its own call's): a foreground child that logged no reply returns the
    # same null text and already finished.
    calls = [i.get("data", {}) for i in fork.log if i.get("item") == "tool.call"]
    done = {(c.get("input") or {}).get("child_id") for c in calls if c.get("name") == "agent_done"}
    ran = {c.get("id"): c.get("input") for c in calls if c.get("name") == "spawn_agent"}
    for i in fork.log:
        if i.get("item") == "approval.needed" and i.get("data", {}).get("tool_call_id") in ran:
            ran[i["data"]["tool_call_id"]] = i["data"].get("input")
    background = set()
    for cid, args in ran.items():
        args = args if isinstance(args, dict) else {}
        if args.get("background", args.get("run_in_background")) is True:
            background.add(cid)
    for i in list(fork.log):
        data, content = i.get("data", {}), i.get("data", {}).get("content")
        if i.get("item") != "tool.result" or data.get("id") not in background or not isinstance(content, dict):
            continue
        child = content.get("child_id")
        if not isinstance(child, str) or "text" not in content or content["text"] is not None or child in done:
            continue
        cid = f"fork_{uuid.uuid4().hex[:8]}"
        fork.log.append({"item": "tool.call", "data": {
            "id": cid, "name": "agent_done", "input": {"child_id": child}, "ts": ts,
        }})
        fork.log.append({"item": "tool.result", "data": {
            "id": cid, "name": "agent_done", "is_error": True, "content": REPORTS_TO_SOURCE,
            "forked": "source", "ts": ts,
        }})
    sessions[fid] = fork
    return 200, {"id": fid}


def session_title(log):
    """The same rule `session_title` in `apps/omnix/src/serve.rs` applies to
    a real `GET /sessions` row: the first `user` item's text, its first
    line, cut to 60 characters with an ellipsis; `None` with no `user` item
    yet."""
    for item in log:
        if item.get("item") == "user":
            text = item.get("data", {}).get("text", "")
            first_line = text.splitlines()[0].strip() if text else ""
            if len(first_line) > 60:
                return first_line[:60] + "…"
            return first_line
    return None


def publish_stamped(session, kind, data):
    """A `tool.call` or `tool.result` stamped with `ts` in milliseconds, as
    the real server's `turn::attach_ts` and `RunLog` stamp both, so a
    replayed canned turn reads the elapsed times it showed live. The real
    `turn.done` of a turn that ended on its own carries no `ts`."""
    session.publish(kind, {**data, "ts": int(time.time() * 1000)})


def run_canned_turn(session):
    session.publish("user", {"text": CANNED_USER_TEXT})
    session.publish("route", CANNED_ROUTE)
    # An Agent group, three delegated rows inside it, then its own
    # result two seconds later. Published first, right after the route, so
    # a dev harness capturing the group's own "in progress" moment (the
    # composer chip, the Background tasks card) has the group's full open
    # window to work with, not whatever is left of it after the text and
    # tool rows below stream first.
    publish_stamped(session,"tool.call", {"id": "tc_agent", "name": "Agent", "input": CANNED_AGENT_INPUT})
    time.sleep(0.2)
    publish_stamped(session,
        "tool.call", {"id": "tc_agent_1", "name": "Read", "input": {"path": "crates/omnix/src/retry.rs"}}
    )
    time.sleep(0.2)
    publish_stamped(session,
        "tool.result", {"id": "tc_agent_1", "is_error": False, "content": "pub fn retry_send() { ... }"}
    )
    time.sleep(0.2)
    publish_stamped(session,
        "tool.call",
        {"id": "tc_agent_2", "name": "Grep", "input": {"pattern": "backoff", "path": "crates/omnix/src"}},
    )
    time.sleep(0.2)
    publish_stamped(session,"tool.result", {"id": "tc_agent_2", "is_error": False, "content": "no matches"})
    time.sleep(0.2)
    # A real `Bash` command line easily runs
    # past 48 characters ("python -m pytest -q");
    # this one is long enough to prove the row label truncates the command
    # itself rather than falling back to its first word.
    publish_stamped(session,
        "tool.call",
        {
            "id": "tc_agent_3",
            "name": "Bash",
            "input": {"command": "cargo test -p omnix retry::tests::backs_off_before_a_429 -- --nocapture"},
        },
    )
    time.sleep(0.2)
    publish_stamped(session,
        "tool.result",
        {"id": "tc_agent_3", "is_error": False, "content": "test retry::tests::backs_off ... ok"},
    )
    time.sleep(2)
    publish_stamped(session,
        "tool.result",
        {
            "id": "tc_agent",
            "is_error": False,
            "content": "No backoff on a 429; added retry_send's own cooldown.",
        },
    )
    time.sleep(0.2)
    for word in CANNED_TEXT.split(" "):
        session.publish("text.delta", {"text": word + " "})
        time.sleep(0.05)
    session.publish("reasoning", {})
    time.sleep(0.2)
    publish_stamped(session,"tool.call", {"id": "tc_1", "name": "grep_files", "input": CANNED_TOOL_INPUT})
    time.sleep(0.2)
    publish_stamped(session,
        "tool.result", {"id": "tc_1", "is_error": False, "content": CANNED_TOOL_RESULT}
    )
    time.sleep(0.2)
    # A delegated Edit, already resolved: unlike the apply_patch
    # below it needs no approval, so it lands in the same turn's files
    # changed card once the turn ends without waiting on a decision.
    publish_stamped(session,"tool.call", {"id": "tc_edit", "name": "Edit", "input": CANNED_EDIT_INPUT, "delegated": True})
    time.sleep(0.2)
    publish_stamped(session,
        "tool.result", {"id": "tc_edit", "is_error": False, "content": "edited src/parse.rs", "delegated": True}
    )
    time.sleep(0.2)
    # The call itself is published before the approval that parks it, the
    # same order a real apply_patch takes: this is what lets the desktop's
    # "files changed" card correlate the later
    # tool.result with this call's own path and diff.
    publish_stamped(session,
        "tool.call",
        {"id": "tc_2", "name": "apply_patch", "input": CANNED_PATCH_INPUT},
    )
    session.publish(
        "approval.needed",
        {
            "approval_id": "ap_1",
            "tool_call_id": "tc_2",
            "name": "apply_patch",
            "input": CANNED_PATCH_INPUT,
        },
    )


# A turn whose text starts with this plays one that changes two
# files, a delegated Edit of src/parse.rs then an apply_patch of src/lib.rs
# parked on approval (`/decisions` below finishes it), its `checkpoint`
# item logged before the first write, as the real server logs it. Its
# `checkpoint.files`, logged just before `turn.done`, also names the
# Cargo.lock a command rewrote, a file no patch row shows. A text starting
# with `UNDO_CMD_PREFIX` plays a turn that wrote only through a command;
# one with `UNDO_KILLED_PREFIX` plays that turn, then the `user` item of a
# next turn a killed server never ended: the log ends with no `turn.done`
# while the row reads idle, as after a real server's restart.
UNDO_PREFIX = "Undo: "
UNDO_CMD_PREFIX = "Undo: cmd "
UNDO_KILLED_PREFIX = "Undo: killed "
UNDO_SLOW_PREFIX = "Undo: slow "
UNDO_SLOW_SECS = 30
UNDO_FILES = ["src/parse.rs", "src/lib.rs", "Cargo.lock"]
UNDO_CMD_FILES = ["Cargo.lock", "src/gen.rs"]


def run_undo_turn(session, turn, text):
    session.publish("user", {"text": text})
    session.publish("route", CANNED_ROUTE)
    snapshot = {"turn": turn, "snapshot": "5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e", "repo": session.cwd}
    session.slow_undo = text.startswith(UNDO_SLOW_PREFIX)
    if text.startswith((UNDO_CMD_PREFIX, UNDO_KILLED_PREFIX, UNDO_SLOW_PREFIX)):
        session.publish("tool.call", {"id": "tc_cmd", "name": "run_command", "input": {"command": ["cargo", "update"]}})
        session.publish("tool.result", {"id": "tc_cmd", "is_error": False, "content": "updated"})
        session.publish("checkpoint", snapshot)
        session.publish("checkpoint.files", {"turn": turn, "files": UNDO_CMD_FILES})
        session.publish("turn.done", {"stop": "end_turn"})
        session.publish("usage", usage_payload(CANNED_ROUTE, 3000, 200, 0, 0.0008))
        if text.startswith(UNDO_KILLED_PREFIX):
            session.killed = True
            session.publish("user", {"text": "cut off by a server restart"})
        return
    session.publish("checkpoint", snapshot)
    session.publish("tool.call", {"id": "tc_edit", "name": "Edit", "input": CANNED_EDIT_INPUT, "delegated": True})
    session.publish(
        "tool.result", {"id": "tc_edit", "is_error": False, "content": "edited src/parse.rs", "delegated": True}
    )
    session.publish("tool.call", {"id": "tc_2", "name": "apply_patch", "input": CANNED_PATCH_INPUT})
    session.publish(
        "approval.needed",
        {"approval_id": "ap_1", "tool_call_id": "tc_2", "name": "apply_patch", "input": CANNED_PATCH_INPUT},
    )


def undo_turn(session, turn, redo):
    """`POST /sessions/{id}/turns/{turn}/undo` (or `/redo`) with the real
    route's rules (`apps/omnix/src/checkpoint.rs`): 409 with
    `Sessions::hold`'s words while a turn is parked or running (checked
    first, as the real route holds the session before reading anything),
    404 for a turn with no checkpoint, 409 for an undo of an undone turn or
    a redo of one that is not, else the `undo` or `redo` item and 200
    `{files}`. A slow session's undo or redo holds, with `undoing` set,
    until `POST /dev/undo_release` or UNDO_SLOW_SECS, and a second one
    meanwhile is the real 409."""
    if session.undoing:
        return 409, {"error": "another undo or redo is running"}
    if session_awaiting(session.log):
        return 409, {"error": "a turn is waiting for approval"}
    if session.turn_started and not session.killed and not session_settled(session.log):
        return 409, {"error": "a turn is running"}
    if not any(i["item"] == "checkpoint.files" and i["data"].get("turn") == turn for i in session.log):
        return 404, {"error": "this turn has no checkpoint"}
    last = next(
        (i["item"] for i in reversed(session.log)
         if i["item"] in ("undo", "redo") and i["data"].get("turn") == turn),
        None,
    )
    undone = last == "undo"
    if redo and not undone:
        return 409, {"error": "this turn is not undone"}
    if not redo and undone:
        return 409, {"error": "this turn is already undone"}
    files = next(
        i["data"]["files"] for i in reversed(session.log)
        if i["item"] == "checkpoint.files" and i["data"].get("turn") == turn
    )
    if session.slow_undo:
        session.undoing = True
        try:
            session.undo_release.wait(UNDO_SLOW_SECS)
        finally:
            session.undo_release.clear()
            session.undoing = False
    session.publish("redo" if redo else "undo", {"turn": turn, "files": files})
    return 200, {"files": files}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass  # the canned server's own request log adds nothing here

    def _cors(self):
        # The real server checks an explicit origin allowlist (`docs/omnix.md` 4.10);
        # this fake one only exists to drive a browser open on a different
        # port during dev, so it allows whatever page asked, browser test
        # convenience over the real server's origin rule.
        origin = self.headers.get("Origin")
        if origin:
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Access-Control-Allow-Headers", "Authorization, Content-Type")
            self.send_header("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS")

    def do_OPTIONS(self):
        self.send_response(204)
        self._cors()
        self.end_headers()

    def _send_json(self, status, body):
        payload = json.dumps(body).encode()
        self.send_response(status)
        self._cors()
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def _authorized(self):
        return self.headers.get("Authorization") == f"Bearer {TOKEN}"

    def _body(self):
        length = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(length) if length else b"{}"
        return json.loads(raw or b"{}")

    def do_GET(self):
        if self.path == "/health":
            self._send_json(200, {"version": "0.0.0-dev", "commit": "abc1234", "providers": ["anthropic"], "sessions": 1})
            return
        if not self._authorized():
            self.send_response(401)
            self.end_headers()
            return
        if self.path.startswith("/plugins"):
            fake_plugins.handle(self, "GET")
            return
        if fake_worktrees.handles("GET", self.path):
            fake_worktrees.handle(self, "GET")
            return
        if fake_settings.handles("GET", self.path):
            fake_settings.handle(self, "GET")
            return
        if self.path.startswith("/launch-config"):
            # No real contract route: dev mode's stand-in for the Tauri
            # side's own `launch_config` command (see the comment on
            # CANNED_LAUNCH_CONFIG above). rightcol.js only calls this in
            # dev mode; Tauri never does.
            self._send_json(200, CANNED_LAUNCH_CONFIG)
            return
        if self.path.startswith("/git-info"):
            # No real contract route either: dev mode's stand-in for
            # `commands::git_info` (see CANNED_GIT_INFO above). `api.js`'s
            # `gitInfo` only calls this in dev mode; Tauri reads the real
            # repo instead.
            query = urllib.parse.urlparse(self.path).query
            cwd = urllib.parse.parse_qs(query).get("cwd", [None])[0]
            self._send_json(200, {**CANNED_GIT_INFO, "worktree": cwd})
            return
        if self.path == "/account":
            self._send_json(200, {"providers": account_providers})
            return
        if self.path == "/routes":
            self._send_json(
                200,
                [
                    {
                        "capability": CAPABILITY,
                        "candidates": [
                            {**c, "efforts": PROVIDER_EFFORTS.get(c["provider"], [])}
                            for c in CANNED_CANDIDATES
                        ],
                        "models": CANNED_MODELS,
                        "floor": 0.7,
                    }
                ],
            )
            return
        # The archived rows apart, search and usage.
        if self.path.startswith("/sessions?") or self.path.startswith("/search"):
            parsed = urllib.parse.urlparse(self.path)
            query = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/sessions":
                wanted = query.get("archived", [None])[0]
                if wanted not in (None, "true"):
                    self._send_json(400, {"error": "archived must be true when given"})
                    return
                rows = [
                    session_row(sid, s)
                    for sid, s in sessions.items()
                    if s.archived == (wanted == "true")
                ]
                self._send_json(200, rows)
                return
            if parsed.path == "/search":
                q = (query.get("q", [""])[0] or "").strip()
                if not q:
                    self._send_json(400, {"error": "q is required: the words to search for"})
                    return
                limit = min(int(query.get("limit", ["50"])[0] or 50), 200)
                project = query.get("project", [None])[0]
                self._send_json(200, {"hits": search_hits(q, limit, project), "oldest_indexed": {}})
                return
        if self.path.startswith("/sessions/") and self.path.endswith("/usage"):
            session = sessions.get(self.path.split("/")[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            self._send_json(200, usage_report(session))
            return
        if self.path == "/sessions":
            # Reuses `session_row` instead of this
            # route's own former copy of the same fields, so the Background
            # tasks panel's `kind`/`parent`/`state`/`tokens`/`tool_calls`/
            # `activity`/`ended_at` show up here too, the same shape
            # `session.changed` already carried.
            rows = [session_row(sid, session) for sid, session in sessions.items() if not session.archived]
            self._send_json(200, rows)
            return
        if urllib.parse.urlparse(self.path).path == "/events":
            self.send_response(200)
            self._cors()
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            q = queue.Queue()
            rows = [session_row(sid, session) for sid, session in sessions.items()]
            frame = f"event: session.list\ndata: {json.dumps(rows)}\n\n"
            self.wfile.write(frame.encode())
            self.wfile.flush()
            firehose_subscribers.append(q)
            try:
                while True:
                    row = q.get(timeout=IDLE_TIMEOUT)
                    # A delete sends `{id, deleted: true}`.
                    if row.get("deleted"):
                        frame = f"event: session.deleted\ndata: {json.dumps({'id': row['id']})}\n\n"
                    else:
                        frame = f"event: session.changed\ndata: {json.dumps(row)}\n\n"
                    self.wfile.write(frame.encode())
                    self.wfile.flush()
            except (queue.Empty, BrokenPipeError, ConnectionAbortedError):
                return
        parsed_path = urllib.parse.urlparse(self.path)
        if parsed_path.path.startswith("/sessions/") and parsed_path.path.endswith("/wait"):
            sid = parsed_path.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self.end_headers()
                return
            params = urllib.parse.parse_qs(parsed_path.query)
            until = (params.get("until") or [""])[0]
            if until not in ("idle", "parked", "done"):
                self._send_json(400, {"error": "until must be idle, parked or done"})
                return
            timeout = min(float((params.get("timeout") or ["30"])[0]), 300.0)
            deadline = time.time() + timeout
            while True:
                if wait_state(session, until):
                    self._send_json(200, {"id": sid, "state": until})
                    return
                if time.time() >= deadline:
                    self._send_json(408, {"state": until})
                    return
                time.sleep(0.05)
        if parsed_path.path.startswith("/sessions/") and parsed_path.path.endswith("/log"):
            # The paged log: `{items, more}`, each item with
            # its `seq`, never the header.
            sid = parsed_path.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            params = urllib.parse.parse_qs(parsed_path.query)
            try:
                after = int((params.get("after") or ["0"])[0])
                limit = min(int((params.get("limit") or ["500"])[0]), 1000)
            except ValueError:
                self._send_json(400, {"error": "after and limit must be whole numbers"})
                return
            rows = [
                {"item": i["item"], "data": i.get("data"), "seq": n}
                for n, i in enumerate(session.log)
                if n > after and n > 0
            ]
            session.log_reads = getattr(session, "log_reads", []) + [after]
            self._send_json(200, {"items": rows[:limit], "more": len(rows) > limit})
            return
        if parsed_path.path == "/dev/stream_opens":
            sid = (urllib.parse.parse_qs(parsed_path.query).get("session") or [""])[0]
            session = sessions.get(sid)
            self._send_json(200, {
                "opens": session.stream_opens if session else [],
                "log_reads": getattr(session, "log_reads", []) if session else [],
            })
            return
        if parsed_path.path.startswith("/sessions/") and parsed_path.path.endswith("/events"):
            sid = parsed_path.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                # With the CORS headers, so a browser reads the 404 (a
                # deleted session) instead of a network error it retries.
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            # `Last-Event-ID` (a header wins) or
            # `?after=` replays only the items above it, with no header.
            header = self.headers.get("Last-Event-ID")
            query = (urllib.parse.parse_qs(parsed_path.query).get("after") or ["0"])[0]
            try:
                after = int(header if header is not None else query)
            except ValueError:
                self._send_json(400, {"error": "after must be a whole number"})
                return
            session.stream_opens.append({"after": after, "header": header is not None})
            self.send_response(200)
            self._cors()
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            q = session.subscribe(after)
            with session.start_lock:
                first = not session.turn_started
                session.turn_started = True
            if first:
                threading.Thread(target=run_canned_turn, args=(session,), daemon=True).start()
            try:
                while True:
                    entry = q.get(timeout=IDLE_TIMEOUT)
                    if entry is None:
                        session.subscribers.remove(q)
                        return
                    seq, item = entry
                    kind = "header" if item["item"] == "header" else item["item"]
                    frame_id = f"id: {seq}\n" if seq else ""
                    frame = f"{frame_id}event: {kind}\ndata: {json.dumps(item.get('data', item))}\n\n"
                    self.wfile.write(frame.encode())
                    self.wfile.flush()
            except (queue.Empty, BrokenPipeError, ConnectionAbortedError, ConnectionResetError):
                if q in session.subscribers:
                    session.subscribers.remove(q)
                return
        if self.path.startswith("/terminals/") and self.path.endswith("/events"):
            tid = self.path.split("/")[2]
            term = terminals.get(tid)
            if term is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            self.send_response(200)
            self._cors()
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            try:
                while True:
                    item = term.queue.get(timeout=IDLE_TIMEOUT)
                    frame = f"event: {item['type']}\ndata: {json.dumps(item['data'])}\n\n"
                    self.wfile.write(frame.encode())
                    self.wfile.flush()
                    if item["type"] == "closed":
                        return
            except (queue.Empty, BrokenPipeError, ConnectionAbortedError):
                return
        parts = self.path.split("/")
        if len(parts) == 5 and parts[1] == "sessions" and parts[3] == "attachments":
            # `GET /sessions/{id}/attachments/{file}`: plain names only, the
            # same rule the real route applies, so `..` is a 404 here too.
            sid, file = parts[2], urllib.parse.unquote(parts[4])
            found = stored_attachments.get((sid, file)) if PLAIN_NAME.match(file) else None
            if found is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            mime, raw = found
            self.send_response(200)
            self._cors()
            self.send_header("Content-Type", mime if mime.startswith("image/") else "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
            return
        if self.path.startswith("/sessions/"):
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            self._send_json(200, merged(session.log))
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        if not self._authorized():
            self.send_response(401)
            self.end_headers()
            return
        if self.path.startswith("/plugins"):
            fake_plugins.handle(self, "POST", self._body())
            return
        if fake_settings.handles("POST", self.path):
            fake_settings.handle(self, "POST", self._body())
            return
        if self.path != "/sessions" and fake_worktrees.handles("POST", self.path):
            fake_worktrees.handle(self, "POST", self._body())
            return
        if self.path == "/sessions":
            body = self._body()
            # A session in its own worktree.
            if fake_worktrees.handles("POST", self.path, body):
                fake_worktrees.handle(self, "POST", body)
                return
            sid = f"ses_{uuid.uuid4().hex[:8]}"
            # A `POST /sessions` cwd (`ui/js/api.js`'s `createSession`,
            # File > Open folder and the sidebar's own folder row) is kept,
            # so a session opened against a fresh folder groups under that
            # folder's own name in the sidebar rather than under the
            # placeholder `example-project`.
            cwd = body.get("cwd") or None
            sessions[sid] = Session(sid, cwd=cwd) if cwd else Session(sid)
            # A new session reads unread from its first end.
            sessions[sid].read = 0
            sessions[sid].started_unix = int(time.time())
            if "resume-warn" in (cwd or ""):
                # No canned turn starts on open: the session reads idle.
                sessions[sid].turn_started = True
            if "shell-replay" in (cwd or ""):
                # Only `!` lines ran here: no canned turn starts on open.
                sessions[sid].turn_started = True
                for card in SHELL_REPLAY:
                    sessions[sid].log.append({"item": "shell", "data": dict(card)})
            self._send_json(200, {"id": sid})
            broadcast_changed(sid)
            return
        parts = self.path.split("/")
        if len(parts) == 6 and parts[1] == "sessions" and parts[3] == "turns" and parts[5] in ("undo", "redo"):
            session = sessions.get(parts[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            status, body = undo_turn(session, parts[4], parts[5] == "redo")
            self._send_json(status, body)
            return
        if len(parts) == 4 and parts[1] == "sessions" and parts[3] == "shell":
            # A `!` line's card, logged as one `shell` item and
            # answered 204, as `tui_routes::shell` does; the server runs
            # nothing.
            session = sessions.get(parts[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            item, reason = shell_card(self._body())
            if reason:
                self._send_json(400, {"error": reason})
                return
            session.publish("shell", item)
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if len(parts) == 4 and parts[1] == "sessions" and parts[3] == "compact":
            # The out of turn compaction, as `compact_session`
            # answers it: 409 while a turn runs or waits, `compacted: false`
            # with nothing logged for a log with no user item, else one
            # `compaction` item.
            session = sessions.get(parts[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            if session.turn_started and not session_settled(session.log):
                self._send_json(409, {"error": "a turn is running"})
                return
            if not any(i.get("item") == "user" for i in session.log):
                self._send_json(200, {"compacted": False})
                return
            session.publish("compaction", {"content": "Summary of the session so far.", "own": True, "model": "gpt-oss-20b"})
            self._send_json(200, {"compacted": True})
            return
        if self.path.endswith("/turns"):
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            body = self._body()
            # A turn naming `model`/`effort`
            # (the composer's picker choice) is echoed back on a fresh
            # `route` item, the same field the real server's `route` log
            # item and `GET /sessions` row both carry it on
            # (`docs/omnix.md` 4.10).
            # A turn with neither field (the very first, canned one) leaves
            # the log alone; `run_canned_turn` publishes its own route.
            uploads, refused = accept_attachments(body)
            if refused:
                self._send_json(400, {"error": refused})
                return
            turn = f"turn{uuid.uuid4().hex[:6]}"
            if session is not None:
                session.halted = False
            if session is not None and body.get("text", "").startswith(UNDO_PREFIX):
                session.turn_started = True
                threading.Thread(
                    target=run_undo_turn, args=(session, turn, body["text"]), daemon=True
                ).start()
                self._send_json(202, {"turn": turn})
                return
            if session is not None and body.get("text", "").startswith(BLOCKED_PREFIX):
                # A prompt a UserPromptSubmit hook blocks logs no
                # `user` item, only the hook's message line and a turn.done
                # with no usage (`docs/omnix.md` 4.10).
                session.publish(
                    "error",
                    {"message": "Blocked by a UserPromptSubmit hook: fixture", "hook": True},
                )
                session.publish("turn.done", {"stop": {"type": "other", "reason": "blocked"}})
                self._send_json(202, {"turn": turn})
                return
            if session is not None and uploads:
                # The turn's own `user` item, as the real
                # server logs it (paths and sizes, never the base64), ahead
                # of the route; a short canned answer follows below.
                logged = store_attachments(sid, turn, uploads)
                session.publish("user", {"text": body.get("text", ""), "attachments": logged})
            model = body.get("model")
            if session is not None and model:
                provider = next(
                    (c["provider"] for c in CANNED_CANDIDATES if c["model"] == model),
                    CANNED_ROUTE["provider"],
                )
                session.publish(
                    "route",
                    {
                        "provider": provider,
                        "model": model,
                        "effort": body.get("effort"),
                        "skipped": [],
                        "context_window": CANNED_ROUTE["context_window"],
                    },
                )
            if session is not None and uploads:
                session.publish("text.delta", {"text": f"Got {len(uploads)} attachment(s)."})
                session.publish("turn.done", {"stop": "end_turn"})
            self._send_json(202, {"turn": turn})
            return
        if self.path.endswith("/decisions"):
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            body = self._body()
            if session is not None and not session_awaiting(session.log):
                # Nothing parked (never asked, already decided,
                # or cancelled by a Stop) takes no decision, as the real
                # route answers.
                self._send_json(409, {"error": "this session is not parked"})
                return
            if session is not None:
                # The real server logs a
                # `decision` item at the moment a decision is made
                # (`apps/omnix/src/turn.rs`), so this fixture logs one too, and a
                # desktop built against it can exercise the span a
                # parked row's own elapsed excludes. The tool's own name
                # comes off the matching `approval.needed` already in the
                # log, the same lookup the real server's decision route
                # does against its own pending approvals.
                tool_call_id = body.get("tool_call_id")
                asked = next(
                    (
                        i["data"]
                        for i in reversed(session.log)
                        if i.get("item") == "approval.needed"
                        and i.get("data", {}).get("tool_call_id") == tool_call_id
                    ),
                    None,
                )
                # A note rides the decision item, and a denial's
                # result carries it to the model, as `turn.rs`'s
                # `denied_content` writes it.
                note = body.get("note")
                note = note.strip() if isinstance(note, str) and note.strip() else None
                decision = {
                    "tool_call_id": tool_call_id,
                    "name": asked.get("name") if asked else None,
                    "allow": bool(body.get("allow")),
                    "remember": bool(body.get("remember")),
                }
                if note:
                    decision["note"] = note
                session.publish("decision", decision)
                if not body.get("allow"):
                    denied = f"denied by the operator (approval {asked.get('approval_id') if asked else tool_call_id})"
                    if note:
                        denied += f". The user said what to do instead: {note}"
                    publish_stamped(
                        session,
                        "tool.result",
                        {"id": tool_call_id, "name": decision["name"], "is_error": True, "content": denied},
                    )
                if body.get("allow"):
                    # An allowed apply_patch actually runs, so the desktop's
                    # "files changed" card has a
                    # real tool.result to build itself from, not just the
                    # parked approval.needed input.
                    publish_stamped(
                        session,
                        "tool.result",
                        {"id": "tc_2", "is_error": False, "content": "wrote src/lib.rs"},
                    )
                # An undoable turn's files, just before its end.
                checkpoint = next(
                    (i["data"] for i in reversed(session.log) if i.get("item") == "checkpoint"),
                    None,
                )
                if checkpoint and not any(
                    i.get("item") == "checkpoint.files" and i["data"].get("turn") == checkpoint["turn"]
                    for i in session.log
                ):
                    session.publish("checkpoint.files", {"turn": checkpoint["turn"], "files": UNDO_FILES})
                session.publish("turn.done", {"stop": "end_turn"})
                # Real fields (the `usage` shape of
                # `docs/omnix.md` 4.10), not `cost_usd` alone, so the usage
                # popover's context window row and bar have numbers to show
                # in dev instead of "unknown". Exactly
                # one `usage` item per turn, as the real server logs, built through
                # `usage_payload` so a `claude_code` or `codex` route (were
                # `CANNED_ROUTE` ever pointed at one) would show `cost_usd:
                # null` and `billing: "plan"` the same way the real server
                # does, not a dollar figure the vendor never charged.
                session.publish(
                    "usage",
                    usage_payload(CANNED_ROUTE, 48000, 1200, 30000, 0.0052),
                )
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path.startswith("/sessions/") and self.path.endswith("/fork"):
            sid = self.path.split("/")[2]
            source = sessions.get(sid)
            if source is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            try:
                body = self._body()
            except ValueError:
                self._send_json(400, {"error": "bad json"})
                return
            if not isinstance(body, dict):
                self._send_json(400, {"error": "the body must be a JSON object"})
                return
            status, body = fork_session(sid, source, body.get("at_item"))
            self._send_json(status, body)
            if status == 200:
                broadcast_changed(body["id"])
            return
        # Flags, read state and the wait's continue.
        parts = self.path.split("/")
        if len(parts) == 4 and parts[1] == "sessions" and parts[3] in (
            "archive", "unarchive", "pin", "unpin", "read", "continue",
        ):
            session = sessions.get(parts[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            verb = parts[3]
            if verb in ("archive", "unarchive"):
                session.archived = verb == "archive"
            elif verb in ("pin", "unpin"):
                session.pinned = verb == "pin"
            elif verb == "read":
                seq = self._body().get("seq")
                if not isinstance(seq, int) or isinstance(seq, bool) or seq < 0:
                    self._send_json(400, {"error": "seq must be a non-negative integer"})
                    return
                session.read = max(session.read or 0, min(seq, len(session.log) - 1))
                broadcast_changed(parts[2])
                row = session_row(parts[2], session)
                self._send_json(200, {"id": parts[2], "read": session.read, "unread": row["unread"]})
                return
            else:
                until = session.waiting_until
                if until is None:
                    self._send_json(409, {"error": "the session is not waiting on a usage limit"})
                    return
                session.waiting_until = None
                session.publish("turn.resumed", {"by": "continue"})
                self._send_json(202, {"until": until})
                return
            broadcast_changed(parts[2])
            self._send_json(200, {"id": parts[2], "archived": session.archived, "pinned": session.pinned})
            return
        if self.path == "/dev/wait":
            # No real contract route: the session's running turn starts
            # waiting out a usage limit until `until`, as a turn whose every
            # candidate is held logs `turn.waiting`.
            body = self._body()
            session = sessions.get(body.get("session"))
            if session is None:
                self._send_json(404, {"error": "no such session"})
                return
            session.turn_started = True
            session.waiting_until = int(body["until"])
            session.publish("turn.waiting", {"until": session.waiting_until, "reason": "usage_limit"})
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path.startswith("/sessions/") and self.path.endswith("/sandbox"):
            # The real route's rules: a mode no sandbox names
            # is a 400, Codex's `danger-full-access` reads as `unconfined`.
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            mode = self._body().get("mode")
            if mode == "danger-full-access":
                mode = "unconfined"
            if mode not in SANDBOX_MODES:
                self._send_json(400, {"error": "mode must be read-only, workspace-write or unconfined"})
                return
            session.sandbox = mode
            self._send_json(200, {"id": sid, "sandbox": sandbox_row(mode)})
            broadcast_changed(sid)
            return
        if self.path.startswith("/sessions/") and self.path.endswith("/rename"):
            # The real route's rules: trimmed, not blank, at
            # most 200 characters, one line; an empty 404 for an unknown
            # session.
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            title = self._body().get("title")
            if not isinstance(title, str):
                self._send_json(400, {"error": "title is required"})
                return
            title = title.strip()
            if all(c.isspace() or c in TITLE_INVISIBLE for c in title):
                self._send_json(400, {"error": "title is blank"})
                return
            if len(title) > 200:
                self._send_json(400, {"error": "title is longer than 200 characters"})
                return
            if any(c in TITLE_LINE_BREAKS for c in title):
                self._send_json(400, {"error": "title must be one line"})
                return
            # Rust's `char::is_control` is exactly category Cc, C1 included.
            if any(unicodedata.category(c) == "Cc" for c in title):
                self._send_json(400, {"error": "title may not contain control characters"})
                return
            session.title_override = title
            self._send_json(200, {"id": sid, "title": title})
            broadcast_changed(sid)
            return
        if self.path.endswith("/steer") and self.path.startswith("/sessions/"):
            # A steer is taken while the session runs, 202, and
            # logged a moment later as a `user` item flagged `steer`, as the
            # real server logs it at the turn's next step boundary; 409 when
            # no turn runs, 400 without text.
            session = sessions.get(self.path.split("/")[2])
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            text = self._body().get("text")
            if not isinstance(text, str) or not text.strip():
                self._send_json(400, {"error": "text is required"})
                return
            if not (session.turn_started and not session_settled(session.log)):
                self._send_json(409, {"error": "no turn is running"})
                return
            threading.Timer(0.5, session.publish, args=("user", {"text": text, "steer": True})).start()
            self.send_response(202)
            self._cors()
            self.end_headers()
            return
        if self.path.endswith("/abort"):
            # A running turn stops at once, `turn.done` `aborted`,
            # so a client's hand back of its queue can be seen. A call still
            # open closes first with exactly what the real server logs for a
            # delegated call its killed CLI left open (`docs/omnix.md` 4.10;
            # `providers/open_calls.rs`): an error result whose
            # content is `aborted`. A session whose cwd holds `stop-race`
            # plays the turn that ended on its own just as Stop landed:
            # `end_turn`, and the steers it held are dropped all the same.
            session = sessions.get(self.path.split("/")[2])
            if session is not None and session_awaiting(session.log):
                # Stop while a call waits on its approval cancels
                # it, as `turn.rs`'s `cancel_parked` logs it: the call's
                # `aborted` error result, then the turn's aborted end, and
                # no decision.
                parked = next(i["data"] for i in reversed(session.log) if i["item"] == "approval.needed")
                session.publish("tool.result", {"id": parked["tool_call_id"], "name": parked.get("name"),
                                                "is_error": True, "content": "aborted", "closed": "aborted"})
                session.publish("turn.done", {"stop": {"type": "other", "reason": "aborted"}})
            elif session is not None and session.turn_started and not session_settled(session.log):
                done = {i["data"].get("id") for i in session.log if i["item"] == "tool.result"}
                for item in [i for i in session.log if i["item"] == "tool.call"]:
                    if item["data"].get("id") not in done:
                        session.publish("tool.result", {"id": item["data"]["id"], "is_error": True, "content": "aborted",
                                                        "closed": "aborted"})
                raced = "stop-race" in (session.cwd or "")
                stop = {"type": "end_turn"} if raced else {"type": "other", "reason": "aborted"}
                session.publish("turn.done", {"stop": stop})
                session.halted = True
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path.endswith("/terminals") and self.path.startswith("/sessions/"):
            sid = self.path.split("/")[2]
            session = sessions.get(sid)
            if session is None:
                self.send_response(404)
                self._cors()
                self.end_headers()
                return
            global _terminal_counter
            _terminal_counter += 1
            tid = f"term-fake-{_terminal_counter}"
            shell = "pwsh.exe" if sys.platform == "win32" else "bash"
            cwd = session.cwd or "/workspace"
            terminals[tid] = FakeTerminal(tid, shell, cwd)
            terminals[tid].session_id = sid
            self._send_json(200, {"id": tid, "shell": shell, "cwd": cwd})
            return
        if self.path.startswith("/terminals/") and self.path.endswith("/input"):
            tid = self.path.split("/")[2]
            term = terminals.get(tid)
            body = self._body()
            if term is not None and not term.closed:
                try:
                    raw = base64.b64decode(body.get("data", ""))
                except (binascii.Error, ValueError):
                    raw = b""
                term.feed_input(raw)
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path.startswith("/terminals/") and self.path.endswith("/resize"):
            tid = self.path.split("/")[2]
            term = terminals.get(tid)
            body = self._body()
            if term is not None:
                term.resize(int(body.get("cols", 80)), int(body.get("rows", 24)))
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path.startswith("/terminals/") and self.path.endswith("/close"):
            tid = self.path.split("/")[2]
            term = terminals.pop(tid, None)
            if term is not None:
                term.close()
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path == "/dev/publish":
            # No real contract route: logs `items` ([{item, data}]) on
            # `session` as a turn would, for the client tests. Sets
            # `turn_started` so the canned turn never runs there. `lag`
            # logs them unsent and sends the `stream.lagged` naming them;
            # `drop` then closes every open stream.
            body = self._body()
            session = sessions.get(body.get("session"))
            if session is None:
                self._send_json(404, {"error": "no such session"})
                return
            session.turn_started = True
            lag = bool(body.get("lag"))
            first = len(session.log)
            for item in body.get("items") or []:
                session.publish(item["item"], item.get("data") or {}, lagged=lag)
            if lag and len(session.log) > first:
                session.lag_mark(first, len(session.log) - 1)
            if body.get("drop"):
                session.drop_streams()
            self._send_json(200, {"last": len(session.log) - 1})
            return
        if self.path == "/dev/account":
            # No real contract route (like /launch-config): overrides what
            # `GET /account` answers, for dev/test_rate_limits.py.
            global account_providers
            account_providers = self._body().get("providers", [])
            self._send_json(200, {"providers": account_providers})
            return
        if self.path == "/dev/undo_release":
            # No real contract route either: ends a slow undo or redo on
            # `session` now, so a test holds it exactly as long as it needs.
            session = sessions.get(self._body().get("session"))
            if session is None:
                self._send_json(404, {"error": "no such session"})
                return
            session.undo_release.set()
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path == "/dev/session":
            # No real contract route either: sets what a row
            # reports so the usage history has varied days to draw: the
            # start time as unix seconds, `tokens`, `turns` (that many
            # `turn.done` items), `model`, `kind` and `parent` (a child's
            # spend), `archived`. No canned turn starts on a session set so.
            body = self._body()
            session = sessions.get(body.get("session"))
            if session is None:
                self._send_json(404, {"error": "no such session"})
                return
            session.turn_started = True
            if "started_unix" in body:
                session.started_unix = int(body["started_unix"])
            if "tokens" in body:
                session.tokens = int(body["tokens"])
            if "model" in body:
                session.log.append({"item": "route", "data": {**CANNED_ROUTE, "model": body["model"], "skipped": []}})
            for _ in range(int(body.get("turns", 0))):
                session.log.append({"item": "turn.done", "data": {}})
            if "kind" in body:
                session.kind = body["kind"]
            if "parent" in body:
                session.parent = body["parent"]
            if "archived" in body:
                session.archived = bool(body["archived"])
            broadcast_changed(body["session"])
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path == "/dev/rate_limit":
            # No real contract route either: logs a `rate_limit` item with
            # `data` on `session` and republishes its row, as a real turn's
            # provider signal does (after a route and a usage item when the
            # session has logged no usage yet).
            body = self._body()
            session = sessions.get(body.get("session"))
            if session is None:
                self._send_json(404, {"error": "no such session"})
                return
            data = body.get("data") or {}
            # A real signal arrives inside a turn that routed and used
            # tokens, so a session with no turn yet gets that first.
            if not any(i.get("item") == "usage" for i in session.log):
                route = {**CANNED_ROUTE, "provider": data.get("provider", "claude_code"), "skipped": []}
                session.publish("route", route)
                session.publish("usage", usage_payload(route, 24000, 300, 0, None))
            session.publish("rate_limit", data)
            self.send_response(204)
            self._cors()
            self.end_headers()
            return
        if self.path == "/launch/start":
            # No real contract route, and no process is actually spawned
            # here: dev mode's stand-in for the Tauri side's own
            # `launch_start` command (`commands.rs`), which does spawn the
            # entry's command and wait for its port. `rightcol.js` only
            # calls this in dev mode; Tauri never does.
            body = self._body()
            name = body.get("name")
            entry = next((e for e in CANNED_LAUNCH_CONFIG if e["name"] == name), None)
            if entry is None:
                self._send_json(404, {"error": f"no launch.json entry named {name}"})
                return
            url = entry["url"] or f"http://127.0.0.1:{entry['port']}"
            # `log` as the Tauri side names it (`docs/omnix.md` 4.10).
            self._send_json(200, {"id": f"tab_{name}", "url": url, "log": launch_log_path(name)})
            return
        self.send_response(404)
        self._cors()
        self.end_headers()


# The rename route's `is_line_break` and `is_invisible` (serve.rs).
TITLE_LINE_BREAKS = set("\n\r\x0b\x0c\x85\u2028\u2029")
TITLE_INVISIBLE = set(
    "\xad\u180e\ufeff"
    + "".join(map(chr, range(0x200B, 0x2010)))
    + "".join(map(chr, range(0x202A, 0x202F)))
    + "".join(map(chr, range(0x2060, 0x2065)))
    + "".join(map(chr, range(0x2066, 0x2070)))
)


def _delete_session(handler):
    """`DELETE /sessions/{id}`: the session and every child
    agent under it, 409 while one runs a turn unless `?force=1`, their
    terminals closed, `session.deleted` on the firehose for each, `{deleted:
    [ids]}` back, the real route's shape. An undo or redo of one of them
    refuses it under any force, with the real route's words."""
    if fake_worktrees.handles("DELETE", handler.path):
        fake_worktrees.handle(handler, "DELETE")
        return
    parsed = urllib.parse.urlparse(handler.path)
    parts = parsed.path.strip("/").split("/")
    if len(parts) != 2 or parts[0] != "sessions" or parts[1] not in sessions:
        handler.send_response(404)
        handler._cors()
        handler.end_headers()
        return
    force = (urllib.parse.parse_qs(parsed.query).get("force") or [""])[0] == "1"
    doomed = [parts[1]]
    for sid in doomed:
        doomed.extend(c for c, s in sessions.items() if s.parent == sid and c not in doomed)
    if any(sessions[sid].undoing for sid in doomed):
        handler._send_json(409, {"error": "an undo is running; delete the session once it ends",
                                 "refused": "undo"})
        return
    running = [
        sid for sid in doomed
        if sessions[sid].turn_started and not session_settled(sessions[sid].log)
    ]
    if running and not force:
        handler._send_json(409, {"error": "the session is running or waiting on a decision",
                                 "refused": "busy"})
        return
    # An unapplied worktree stays unless discarded.
    discard = (urllib.parse.parse_qs(parsed.query).get("discard") or [""])[0] == "1"
    kept = fake_worktrees.kept_on_delete(doomed, discard)
    for sid in doomed:
        sessions.pop(sid, None)
        for tid, term in list(terminals.items()):
            if getattr(term, "session_id", None) == sid:
                terminals.pop(tid).close()
        for q in firehose_subscribers:
            q.put({"id": sid, "deleted": True})
    handler._send_json(200, {"deleted": doomed, **({"kept": kept} if kept else {})})


Handler.do_DELETE = lambda self: (
    _delete_session(self)
    if self._authorized()
    else (self.send_response(401), self.end_headers())
)


fake_worktrees.bind(sys.modules[__name__])


def main():
    global IDLE_TIMEOUT
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 31400
    if len(sys.argv) > 2:
        IDLE_TIMEOUT = float(sys.argv[2])
    # The default `request_queue_size` (5, from `socketserver`) is too
    # small: the server wide `/events` firehose holds a long connection
    # beside each session's own `/events` stream, and the browser's
    # own reconnect-with-backoff loop (api.js) opens more while either drops.
    # Too small a backlog here reads as the server refusing connections it
    # never actually saw, not a real server bug, so it is raised well past
    # what this dev fixture is ever likely to need at once.
    ThreadingHTTPServer.request_queue_size = 64
    ThreadingHTTPServer.daemon_threads = True
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"fake omnix serve on http://127.0.0.1:{port}, token {TOKEN}")
    print(f"open ui/index.html?port={port}&token={TOKEN} through a local HTTP server")
    if IDLE_TIMEOUT != 30.0:
        print(f"idle timeout set to {IDLE_TIMEOUT}s (default 30s) for reconnect testing")
    server.serve_forever()


if __name__ == "__main__":
    main()
