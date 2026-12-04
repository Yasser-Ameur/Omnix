"""The Settings page's routes for dev/fake_server.py (`GET /doctor` and the rest,
`docs/omnix.md` 4.10), with canned answers in their
shapes, plus `/dev/desktop-settings`, the dev stand-in for the app's own
`desktop.json` commands. `GET /docs` serves the real docs/omnix-desktop.md,
as the server embeds it. A stored key is kept only as "stored"; its value
is dropped on arrival, as the server keeps it only in the keyring.
Stdlib only.
"""
import copy
import time
import urllib.parse
from pathlib import Path

DOCS = Path(__file__).resolve().parents[3] / "docs" / "omnix-desktop.md"

ROUTES = {
    ("GET", "/doctor"),
    ("POST", "/doctor/probe"),
    ("POST", "/setup/key"),
    ("POST", "/setup/dictation"),
    ("POST", "/dictation/test"),
    ("GET", "/settings"),
    ("GET", "/docs"),
    ("GET", "/trust"),
    ("POST", "/trust"),
    ("GET", "/dev/desktop-settings"),
    ("POST", "/dev/desktop-settings"),
    ("POST", "/dev/settings-reset"),
}

INITIAL = {
    "stored": {"openai"},
    "dictation": {"engine": "whisper_server", "url": "http://127.0.0.1:8178"},
    "trust": {"projects": {"C:/work/other": {"hooks_hash": "9f2c" * 16, "at": 1790000000}}},
    "desktop": {
        "notifications": {"park": True, "turn_end": True, "child_done": True, "routine": True},
        "shortcut": "Ctrl+Shift+Space",
        "updater": {"endpoint": "", "pubkey": ""},
    },
    # What the fake heard on the routes that carry a secret: the route and
    # the provider only, never the key itself.
    "calls": [],
    "logins": {},
    "signed_in": {"claude_code": True, "codex": False},
    # `POST /dev/login-silent`: a claude sign in prints no link until the
    # pane asks for the terminal run.
    "login_silent": False,
    # `GET /mcp`'s servers, in the server's shapes, one
    # per state the pane draws.
    "mcp": [
        {"name": "fake", "scope": "project", "transport": "stdio", "state": "pending_approval",
         "reason": "not started until you approve this folder's servers", "tools": 0},
        {"name": "off", "scope": "project", "transport": "stdio", "state": "disabled",
         "reason": "disabled in settings", "tools": 0},
        {"name": "quiet", "scope": "user", "transport": "stdio", "state": "idle", "tools": 4},
        {"name": "github", "scope": "user", "transport": "http", "state": "connected", "tools": 12},
        {"name": "docs", "scope": "local", "transport": "stdio", "state": "failed",
         "reason": "the server exited: npx: command not found", "tools": 0},
        {"name": "linear", "scope": "user", "transport": "http", "state": "needs_auth",
         "reason": "the server answered 401 (Bearer realm=\"linear\"); Omnix does not support OAuth yet", "tools": 0},
        {"name": "legacy", "scope": "user", "transport": "sse", "state": "unsupported",
         "reason": "Omnix speaks stdio and streamable HTTP, not sse", "tools": 0},
    ],
}
state = copy.deepcopy(INITIAL)

PROJECT_HASH = "4a1e" * 16


# The sign-in routes (`POST /login/{provider}`), matched by
# shape since they carry an id, with a scripted flow: a sign in reads
# `starting` once, then `waiting` with a URL (and a device code for codex)
# until `POST /dev/login-finish` names its end state.
LOGIN_PROVIDERS = ("claude_code", "codex")
LOGIN_URLS = {
    "claude_code": ("https://claude.ai/oauth/authorize?fake=1", None),
    "codex": ("https://auth.openai.com/codex/device", "FAKE-0042"),
}


def _login_route(method, path):
    parts = path.strip("/").split("/")
    if method == "POST" and parts[0] == "login" and len(parts) == 2:
        return True
    if method == "POST" and parts == ["login", "claude_code", "token"]:
        return True
    if method == "POST" and parts[0] == "login" and len(parts) == 3 and parts[2] in ("cancel", "code", "terminal"):
        return True
    if method == "GET" and parts[0] == "login" and len(parts) == 2:
        return True
    if method == "POST" and parts[0] == "logout" and len(parts) == 2:
        return True
    return method == "POST" and path in ("/dev/login-finish", "/dev/login-silent")


def handles(method, path):
    path = path.partition("?")[0]
    return (method, path) in ROUTES or _login_route(method, path) or _mcp_route(method, path)


def _mcp_route(method, path):
    """`GET /mcp`, `POST /mcp/{name}/reconnect` or `approve`."""
    parts = path.strip("/").split("/")
    if parts == ["mcp"]:
        return method == "GET"
    return method == "POST" and len(parts) == 3 and parts[0] == "mcp" and parts[2] in ("reconnect", "approve")


def _mcp(handler, method, path, query):
    """The MCP routes: approve trusts every project server and connects it;
    reconnect answers the server's row as it stands, so a failed one stays
    failed with its reason."""
    cwd = urllib.parse.parse_qs(query).get("cwd", ["C:/work/omnix"])[0]
    servers = state["mcp"]
    parts = path.strip("/").split("/")
    if parts == ["mcp"]:
        handler._send_json(200, {"cwd": cwd, "servers": servers, "errors": []})
        return
    name, verb = parts[1], parts[2]
    state["calls"].append({"route": f"/mcp/{name}/{verb}", "cwd": cwd})
    server = next((s for s in servers if s["name"] == name), None)
    if server is None:
        handler._send_json(404, {"error": f"no MCP server `{name}` in {cwd}"})
        return
    if verb == "approve":
        if server["scope"] != "project":
            handler._send_json(409, {"error": f"`{name}` is not a project server; only a project's .mcp.json servers wait for approval"})
            return
        for s in servers:
            if s["scope"] == "project" and s["state"] == "pending_approval":
                s.update({"state": "connected", "tools": 3})
                s.pop("reason", None)
    handler._send_json(200, server)


def _login(handler, method, path, body):
    parts = path.strip("/").split("/")
    logins = state["logins"]
    if path == "/login/claude_code/token":
        token = (body.get("token") or "").strip()
        state["calls"].append({"route": path})
        if not token or any(c.isspace() for c in token):
            handler._send_json(400, {"error": "paste the token claude setup-token printed"})
        else:
            # A token signs the claude CLI in, as the real one's status reads.
            state["signed_in"]["claude_code"] = True
            handler._send_json(200, {"stored": True})
    elif path == "/dev/login-silent":
        state["login_silent"] = bool(body.get("silent", True))
        handler._send_json(200, {"silent": state["login_silent"]})
    elif path == "/dev/login-finish":
        for login in logins.values():
            if login["state"] in ("starting", "waiting"):
                login["state"] = body.get("state", "done")
                if login["state"] == "done":
                    state["signed_in"][login["provider"]] = True
                if login["state"] == "failed":
                    login["message"] = body.get("message", "the browser said no")
        handler._send_json(200, {"logins": logins})
    elif parts[0] == "logout":
        if parts[1] not in LOGIN_PROVIDERS:
            handler._send_json(400, {"error": "provider must be claude_code or codex"})
            return
        state["signed_in"][parts[1]] = False
        handler._send_json(200, {"provider": parts[1], "ok": True})
    elif method == "POST" and len(parts) == 2:
        provider = parts[1]
        if provider not in LOGIN_PROVIDERS:
            handler._send_json(400, {"error": "provider must be claude_code or codex"})
            return
        for lid, login in logins.items():
            if login["provider"] == provider and login["state"] in ("starting", "waiting"):
                handler._send_json(409, {"error": f"a sign in to {provider} is already running", "id": lid})
                return
        lid = f"login-fake-{len(logins) + 1}"
        logins[lid] = {"provider": provider, "state": "starting"}
        handler._send_json(200, {"id": lid, "state": "starting"})
    elif parts[1] not in logins:
        handler._send_json(404, {"error": "no such sign in"})
    elif method == "POST" and parts[2:] == ["terminal"]:
        login = logins[parts[1]]
        state["calls"].append({"route": "/login/{id}/terminal"})
        url_shows = not state["login_silent"] or login.get("terminal")
        if (login["provider"] != "claude_code" or login["state"] != "waiting"
                or login.get("terminal") or url_shows):
            handler._send_json(409, {"error": "this sign in cannot switch to a terminal"})
        else:
            login["terminal"] = True
            # The terminal run takes a moment to print its link.
            login["terminal_at"] = time.time()
            handler._send_json(200, {"state": login["state"]})
    elif method == "POST" and parts[2:] == ["code"]:
        login = logins[parts[1]]
        code = (body.get("code") or "").strip()
        state["calls"].append({"route": "/login/{id}/code"})
        if not code or any(c.isspace() for c in code):
            handler._send_json(400, {"error": "paste the code the browser showed"})
        elif login["provider"] != "claude_code" or login["state"] != "waiting":
            handler._send_json(409, {"error": "this sign in is not waiting for a code"})
        else:
            login["code_sent"] = True
            handler._send_json(200, {"state": login["state"]})
    elif method == "POST":
        login = logins[parts[1]]
        if login["state"] in ("starting", "waiting"):
            login["state"] = "cancelled"
        handler._send_json(200, {"state": login["state"]})
    else:
        login = logins[parts[1]]
        view = {"state": login["state"]}
        if login["state"] == "starting":
            login["state"] = "waiting"
        elif (login["state"] == "waiting" and login["provider"] == "claude_code"
              and state["login_silent"] and not login.get("terminal")):
            view["message"] = "the browser should have opened; if it did not, ask for the link"
        elif (login["state"] == "waiting" and login.get("terminal")
              and time.time() < login["terminal_at"] + 1.5):
            view["message"] = "asking the CLI for the link under a terminal"
        elif login["state"] == "waiting":
            url, code = LOGIN_URLS[login["provider"]]
            view["url"] = url
            if code:
                view["code"] = code
        elif login.get("message"):
            view["message"] = login["message"]
        handler._send_json(200, view)


def _doctor():
    stored = state["stored"]

    def keyed(pid, base_url):
        row = {"id": pid, "kind": "api", "registered": pid in stored,
               "key": "present" if pid in stored else "missing", "base_url": base_url}
        if pid not in stored:
            row["fix"] = f"store a key here or run omnix setup {pid}"
        return row

    d = state["dictation"]
    return {
        "providers": [
            keyed("anthropic", "https://api.anthropic.com"),
            keyed("openai", "https://api.openai.com"),
            keyed("deepseek", "https://api.deepseek.com"),
            {"id": "local", "kind": "local", "registered": True, "key": "n/a",
             "base_url": "http://127.0.0.1:11434"},
            {"id": "claude_code", "kind": "plan", "registered": True,
             "binary": "C:/Users/dev/.local/bin/claude.exe",
             "logged_in": state["signed_in"]["claude_code"]},
            {"id": "codex", "kind": "plan", "registered": False, "binary": None,
             "logged_in": True if state["signed_in"]["codex"] else None,
             "fix": "run omnix setup codex"},
        ],
        "dictation": {
            "engine": d["engine"],
            "url": d["url"],
            "reachable": False if d["engine"] == "whisper_server" else (True if d["engine"] == "openai" else None),
            "sidecar": {"binary": True, "build": "cpu", "models": ["tiny.en"]},
            "last": {"seconds": 0.42, "at": "2026-10-02T09:14:03Z"},
        },
    }


def _settings(cwd):
    trusted = state["trust"]["projects"].get(cwd, {}).get("hooks_hash") == PROJECT_HASH
    sep = "\\" if "\\" in cwd else "/"
    project_hooks = [{"event": "PreToolUse", "matcher": "Bash", "type": "command",
                      "command": "./scripts/guard.sh"}]
    return {
        "levels": [
            {"scope": "user", "path": "C:/Users/dev/.claude/settings.json", "exists": True,
             "permissions": {"defaultMode": "acceptEdits", "allow": ["Read", "Bash(git status)"],
                             "ask": [], "deny": [], "additionalDirectories": []},
             "hooks": [{"event": "Stop", "matcher": None, "type": "command", "command": "notify-send done"}],
             "runs": True},
            {"scope": "project", "path": f"{cwd}{sep}.claude{sep}settings.json", "exists": True,
             "permissions": {"allow": [], "ask": ["Bash(npm publish:*)"], "deny": ["Bash(rm -rf:*)"],
                             "additionalDirectories": []},
             "hooks": project_hooks, "runs": trusted},
            {"scope": "local", "path": f"{cwd}{sep}.claude{sep}settings.local.json", "exists": False,
             "permissions": {"allow": [], "ask": [], "deny": [], "additionalDirectories": []},
             "hooks": [], "runs": False},
            {"scope": "managed", "path": "C:/Program Files/ClaudeCode/managed-settings.json", "exists": False,
             "permissions": {"allow": [], "ask": [], "deny": [], "additionalDirectories": []},
             "hooks": [], "runs": False},
        ],
        "mode": "acceptEdits",
        "disable_all_hooks": False,
        "allow_managed_hooks_only": False,
        "errors": [],
        "notices": [],
        "project": {"root": cwd, "hooks_hash": PROJECT_HASH,
                    "hooks": [dict(h, hash="ab12" * 16) for h in project_hooks], "trusted": trusted},
    }


def handle(handler, method, body=None):
    """Answers one request `handles` named."""
    global state
    path, _, query = handler.path.partition("?")
    body = body or {}
    if _mcp_route(method, path):
        _mcp(handler, method, path, query)
    elif _login_route(method, path):
        _login(handler, method, path, body)
    elif method == "GET" and path == "/doctor":
        handler._send_json(200, _doctor())
    elif path == "/doctor/probe":
        pid = body.get("provider")
        if pid not in ("anthropic", "openai", "deepseek", "local"):
            handler._send_json(400, {"error": "provider must be anthropic, openai, deepseek or local"})
        else:
            handler._send_json(200, {"provider": pid, "reachable": pid in state["stored"]})
    elif path == "/setup/key":
        pid, key = body.get("provider"), (body.get("key") or "").strip()
        state["calls"].append({"route": "/setup/key", "provider": pid})
        if pid not in ("anthropic", "openai", "deepseek", "local"):
            handler._send_json(400, {"error": "provider must be anthropic, openai, deepseek or local"})
        elif not key:
            handler._send_json(400, {"error": "key is required"})
        else:
            registered = pid in state["stored"]
            state["stored"].add(pid)
            handler._send_json(200, {"provider": pid, "stored": True, "registered": registered})
    elif path == "/setup/dictation":
        engine = body.get("engine")
        if engine not in ("whisper_server", "openai", "none"):
            handler._send_json(400, {"error": "engine must be whisper_server, openai or none"})
            return
        state["dictation"] = {"engine": engine, "url": body.get("url")}
        answer = {"engine": engine, "url": body.get("url")}
        if body.get("download"):
            answer["installed"] = "whisper.cpp v1.8.2 (cpu) and ggml-tiny.en.bin installed under ~/.omnix/dictation/whisper"
        handler._send_json(200, answer)
    elif path == "/dictation/test":
        handler._send_json(200, {"text": "Testing one two three.", "latency_secs": 0.41})
    elif method == "GET" and path == "/settings":
        cwd = urllib.parse.parse_qs(query).get("cwd", [None])[0]
        if not cwd:
            handler._send_json(400, {"error": "cwd is required"})
        else:
            handler._send_json(200, _settings(cwd))
    elif method == "GET" and path == "/docs":
        handler._send_json(200, {"markdown": DOCS.read_text(encoding="utf-8")})
    elif method == "GET" and path == "/trust":
        handler._send_json(200, state["trust"])
    elif method == "POST" and path == "/trust":
        root, digest = body.get("root"), body.get("hooks_hash")
        if not root or not digest or not isinstance(body.get("trust"), bool):
            handler._send_json(400, {"error": "root and hooks_hash are required"})
            return
        if body["trust"]:
            state["trust"]["projects"][root] = {"hooks_hash": digest, "at": 1790100000}
        else:
            state["trust"]["projects"].pop(root, None)
        handler._send_json(200, {"root": root, "hooks_hash": digest, "trusted": body["trust"]})
    elif method == "GET" and path == "/dev/desktop-settings":
        handler._send_json(200, state["desktop"])
    elif method == "POST" and path == "/dev/desktop-settings":
        if body.get("notifications") is not None:
            state["desktop"]["notifications"] = body["notifications"]
        if body.get("shortcut") is not None:
            state["desktop"]["shortcut"] = body["shortcut"]
        handler._send_json(200, state["desktop"])
    elif method == "POST" and path == "/dev/settings-reset":
        calls = state["calls"]
        state = copy.deepcopy(INITIAL)
        handler._send_json(200, {"calls": calls})
