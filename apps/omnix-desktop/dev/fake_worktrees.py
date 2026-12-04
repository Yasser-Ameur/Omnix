"""Worktrees and goals in the fake server (`docs/omnix.md` 4.19): `POST /sessions` with `worktree: true`, `.../worktree/
apply`, `.../goal`, `.../loops` and `.../best-of`, the row's `worktree`,
`best_of` and `goal`, and a delete's `kept`. Shapes only, no git: a
worktree session's folder is `<cwd>/.omnix/worktrees/<id>` on `omnix/<id>`
from `main`, an apply always lands, and a best of N's runs end at once
with canned changes. `fake_server.py` binds this module to itself (`bind`)
and hands it the requests `handles` names.
"""
import threading
import time
import urllib.parse
import uuid

server = None  # the fake_server module, set by `bind`


def bind(module):
    global server
    server = module


def _parts(path):
    return urllib.parse.urlparse(path).path.strip("/").split("/")


def handles(method, path, body=None):
    parts = _parts(path)
    if method == "POST" and parts == ["dev", "worktree_child"]:
        return True
    if method == "POST" and parts == ["sessions"]:
        return bool((body or {}).get("worktree"))
    if len(parts) < 3 or parts[0] != "sessions":
        return False
    tail = parts[2:]
    return (method, tail) in (
        ("POST", ["worktree", "apply"]),
        ("POST", ["goal"]),
        ("DELETE", ["goal"]),
        ("POST", ["loops"]),
        ("GET", ["loops"]),
        ("POST", ["best-of"]),
    ) or (method == "DELETE" and len(tail) == 2 and tail[0] == "loops")


def row_fields(session):
    """The row's `worktree` (with `applied`), `best_of` and `goal`."""
    info = getattr(session, "worktree", None)
    worktree = None
    if info:
        worktree = {**info, "applied": getattr(session, "applied", None)}
    return {
        "worktree": worktree,
        "best_of": getattr(session, "best_of", None),
        "goal": getattr(session, "goal", None),
    }


def kept_on_delete(doomed, discard):
    """A delete's `kept`: each doomed session's worktree not applied and
    not discarded."""
    out = []
    for sid in doomed:
        s = server.sessions.get(sid)
        info = getattr(s, "worktree", None) if s else None
        if info and not discard and not getattr(s, "applied", None):
            out.append({"id": sid, "path": info["path"], "branch": info["branch"]})
    return out


def make_worktree_session(cwd, best_of=None, title=None):
    sid = f"ses_{uuid.uuid4().hex[:8]}"
    path = f"{cwd}/.omnix/worktrees/{sid}"
    session = server.Session(sid, cwd=path)
    session.worktree = {
        "path": path,
        "branch": f"omnix/{sid}",
        "base": "main",
        "base_commit": "0" * 40,
        "repo": cwd,
    }
    session.applied = None
    if best_of is not None:
        session.best_of = best_of
        session.log[1]["data"]["best_of"] = best_of
    session.log[1]["data"]["worktree"] = session.worktree
    if title:
        session.title_override = title
    server.sessions[sid] = session
    return sid


def handle(handler, method, body=None):
    body = body or {}
    parts = _parts(handler.path)
    if parts == ["dev", "worktree_child"]:
        # No real route: a child agent of `parent` in its own worktree, for
        # the child card's tests.
        parent = server.sessions.get(body.get("parent"))
        if parent is None:
            handler._send_json(404, {"error": "no such parent"})
            return
        cwd = next((i["data"].get("cwd") for i in parent.log if i.get("item") == "session"), None) or "C:/work/example-project"
        sid = make_worktree_session(cwd, title=body.get("title") or "Child")
        child = server.sessions[sid]
        child.kind = "agent"
        child.parent = body["parent"]
        child.log[1]["data"]["kind"] = "agent"
        child.log[1]["data"]["parent"] = body["parent"]
        server.broadcast_changed(sid)
        handler._send_json(200, {"id": sid})
        return
    if method == "POST" and parts == ["sessions"]:
        cwd = body.get("cwd") or "C:/work/example-project"
        sid = make_worktree_session(cwd)
        handler._send_json(200, {"id": sid})
        server.broadcast_changed(sid)
        return
    sid = parts[1]
    session = server.sessions.get(sid)
    if session is None:
        handler.send_response(404)
        handler._cors()
        handler.end_headers()
        return
    tail = parts[2:]
    if tail == ["worktree", "apply"]:
        info = getattr(session, "worktree", None)
        if not info:
            handler._send_json(409, {"error": "this session has no worktree", "refused": "none"})
            return
        mode = body.get("mode") or "merge"
        if mode not in ("merge", "squash", "patch"):
            handler._send_json(400, {"error": "mode must be merge, squash or patch"})
            return
        commit = None if mode == "patch" else uuid.uuid4().hex + "00000000"
        session.applied = {"mode": mode, "at": int(time.time()), "commit": commit}
        server.broadcast_changed(sid)
        handler._send_json(200, {"mode": mode, "base": info["base"], "branch": info["branch"],
                                 "commit": commit, "files": ["src/lib.rs"]})
        return
    if tail == ["goal"] and method == "POST":
        text = (body.get("text") or "").strip()
        if not text:
            handler._send_json(400, {"error": "text is required"})
            return
        # The fixture takes a `round` too, so a test or a shot can show a
        # goal some rounds in; the real route starts at 1.
        session.goal = {
            "text": text,
            "round": body.get("round", 1),
            "max_rounds": body.get("max_rounds", 20),
            "idle_limit_secs": body.get("idle_limit_secs", 900),
            "state": body.get("state", "active"),
            "reason": body.get("reason"),
        }
        server.broadcast_changed(sid)
        handler._send_json(200, {"goal": session.goal})
        return
    if tail == ["goal"] and method == "DELETE":
        goal = getattr(session, "goal", None)
        if not goal:
            handler._send_json(404, {"error": "this session has no goal"})
            return
        if goal["state"] == "active":
            goal = {**goal, "state": "stopped", "reason": "stopped by the user"}
            session.goal = goal
            server.broadcast_changed(sid)
        handler._send_json(200, {"goal": goal})
        return
    loops = session.__dict__.setdefault("loops", [])
    if tail == ["loops"] and method == "GET":
        handler._send_json(200, {"loops": loops})
        return
    if tail == ["loops"] and method == "POST":
        interval = body.get("interval_secs")
        if not isinstance(interval, int) or not 60 <= interval <= 3600:
            handler._send_json(400, {"error": "interval_secs must be a whole number from 60 to 3600"})
            return
        now = int(time.time())
        loop = {
            "id": uuid.uuid4().hex[:12], "interval_secs": interval, "prompt": body.get("prompt", ""),
            "until": body.get("until"), "runs": 0, "idle_runs": 0, "next_at": now + interval,
            "created_at": now, "state": "active", "reason": None,
        }
        loops.append(loop)
        handler._send_json(200, {"loop": loop})
        return
    if method == "DELETE" and len(tail) == 2 and tail[0] == "loops":
        before = len(loops)
        loops[:] = [l for l in loops if l["id"] != tail[1]]
        if len(loops) == before:
            handler._send_json(404, {"error": f"no loop {tail[1]} on this session"})
            return
        handler._send_json(200, {"deleted": tail[1]})
        return
    if tail == ["best-of"]:
        _best_of(handler, sid, session, body)
        return
    handler.send_response(404)
    handler._cors()
    handler.end_headers()


# A best of N's canned runs: each model's changed files, size and summary.
CANNED_RUNS = [
    ("claude-sonnet-5-5", ["src/lib.rs", "src/parse.rs"], 42, 7, 0.21, "Split the parser and kept every test green"),
    ("gpt-6-astra", ["src/lib.rs"], 18, 3, 0.34, "Fixed the off by one in the tokenizer"),
    ("claude-opus-5-5", ["src/lib.rs", "src/parse.rs", "tests/parse.rs", "tests/lex.rs", "README.md"], 96, 12, 0.88,
     "Rewrote parsing with a test for each case"),
]


def _best_of(handler, sid, session, body):
    text = body.get("text") or next(
        (i["data"].get("text") for i in reversed(session.log) if i.get("item") == "user"), None
    )
    if not text:
        handler._send_json(400, {"error": "the session has no message to run again; send text"})
        return
    n = body.get("n") or 3
    cwd = next((i["data"].get("cwd") for i in session.log if i.get("item") == "session"), None) or "C:/work/example-project"
    runs = []
    for index in range(n):
        model, *_ = CANNED_RUNS[index % len(CANNED_RUNS)]
        rid = make_worktree_session(cwd, {"source": sid, "index": index}, f"Best of {n}: {model}")
        runs.append((rid, CANNED_RUNS[index % len(CANNED_RUNS)]))
        server.broadcast_changed(rid)
    session.turn_started = True
    session.publish("best_of", {"runs": [{"id": rid, "model": run[0], "provider": None} for rid, run in runs], "text": text})

    def finish():
        time.sleep(0.3)
        rows = [
            {"id": rid, "branch": f"omnix/{rid}", "model": model, "provider": None, "state": "done",
             "changed_files": files, "added": added, "removed": removed, "cost_usd": cost, "summary": summary}
            for rid, (model, files, added, removed, cost, summary) in runs
        ]
        session.publish("best_of.result", {"runs": rows})

    threading.Thread(target=finish, daemon=True).start()
    handler._send_json(200, {"runs": [rid for rid, _ in runs]})
