"""Drives the sign-in flow end to end against a real `omnix serve` and fake
`claude` and `codex` CLIs, never the user's own (docs/omnix.md, "Sign in").

The rule it enforces: no real `claude` or `codex` CLI ever runs. Every
fake is named by an absolute `[providers.*] binary` in a scratch
`config.toml`, the server runs with a `PATH` holding only the system folders, a scratch home and
scratch `CLAUDE_CONFIG_DIR` and `CODEX_HOME`, and the drive aborts before any
sign in or sign out unless the fakes' own call log shows that the server's
status probe reached them. Every later step checks the log for the call it
caused, and aborts the moment one is missing.

Covers, in order: the guard; a claude sign in over a pipe to done, with
the 409 for a second sign in; a claude logout; a silent piped login never
replaced unasked and done through its own callback; the pseudo terminal run
on request, a second ask 409 at once; cancel, the fake gone; a piped login
that exits 0 still signed out going to the terminal, and a terminal ask
with a URL shown answered 409; a link on another host failing at once; the
token store writing config.toml; sign out removing the token, and a second
sign out leaving the file byte for byte; a code pasted back; the codex
device code to done and its logout; the server's shutdown ending a running
sign in; and the call log holding only calls to the fakes.

Run: python scripts/signin_drive.py [path to omnix(.exe)]
(default target/debug/omnix(.exe)). Stdlib only.
"""
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

WINDOWS = os.name == "nt"
REPO = Path(__file__).resolve().parents[1]

FAKE_PRELUDE = r'''import json, os, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
NAME = os.path.splitext(os.path.basename(__file__))[0]
args = sys.argv[1:]
tty = sys.stdout.isatty()
with open(os.path.join(HERE, "calls.log"), "a") as f:
    f.write(NAME + " " + " ".join(args) + (" tty" if tty else "") + "\n")
def path(name):
    return os.path.join(HERE, name)
def has(name):
    return os.path.exists(path(name))
def touch(name):
    open(path(name), "a").close()
def out(text):
    sys.stdout.write(text + "\n")
    sys.stdout.flush()
def mark_pid():
    with open(path(NAME + ".pid"), "w") as f:
        f.write(str(os.getpid()))
'''

FAKE_CLAUDE = r'''
cmd = " ".join(args[:2])
if cmd == "auth status":
    out(json.dumps({"loggedIn": has("claude.in"), "authMethod": "claude.ai" if has("claude.in") else "none"}))
    sys.exit(0 if has("claude.in") else 1)
if cmd == "auth logout":
    if has("claude.in"):
        os.remove(path("claude.in"))
    out("Successfully logged out")
    sys.exit(0)
if cmd == "auth login":
    mark_pid()
    mode = open(path("claude.mode")).read().strip()
    if mode == "pipe" or (mode == "pty" and tty):
        out("Opening browser to sign in...")
        out("https://claude.ai/oauth/authorize?drive=" + mode)
        while not has("claude.in"):
            time.sleep(0.1)
        out("Login successful")
        sys.exit(0)
    if mode == "exit0" and not tty:
        sys.exit(0)
    if mode == "exit0":
        out("https://claude.ai/oauth/authorize?drive=exit0")
        while not has("claude.in"):
            time.sleep(0.1)
        out("Login successful")
        sys.exit(0)
    if mode == "evil":
        out("https://evil.example/oauth/authorize")
        time.sleep(600)
    if mode == "silent":
        while not has("claude.in"):
            time.sleep(0.1)
        out("Login successful")
        sys.exit(0)
    if mode == "code":
        out("https://claude.ai/oauth/authorize?code=true")
        sys.stdout.write("Paste code here if prompted > ")
        sys.stdout.flush()
        line = sys.stdin.readline().strip()
        if line == "drive#42":
            touch("claude.in")
            out("Login successful")
            sys.exit(0)
        sys.stderr.write("Error: wrong code\n")
        sys.exit(1)
    time.sleep(600)
sys.exit(2)
'''

FAKE_CODEX = r'''
cmd = " ".join(args[:2])
if cmd == "login status":
    sys.stderr.write("Logged in using ChatGPT\n" if has("codex.in") else "Not logged in\n")
    sys.exit(0 if has("codex.in") else 1)
if args[:1] == ["logout"]:
    if has("codex.in"):
        os.remove(path("codex.in"))
    sys.stderr.write("Successfully logged out\n")
    sys.exit(0)
if args[:1] == ["app-server"]:
    mark_pid()
    for line in sys.stdin:
        msg = json.loads(line)
        method = msg.get("method")
        if method == "initialize":
            out(json.dumps({"id": msg["id"], "result": {"userAgent": "fake"}}))
        elif method == "account/login/start" and msg["params"]["type"] == "chatgpt":
            out(json.dumps({"id": msg["id"], "error": {"code": -32000, "message": "port 1455 in use"}}))
        elif method == "account/login/start":
            out(json.dumps({"id": msg["id"], "result": {"type": "chatgptDeviceCode", "loginId": "D1",
                "verificationUrl": "https://auth.openai.com/codex/device", "userCode": "DRIV-0042"}}))
            while not has("codex.in"):
                time.sleep(0.1)
            out(json.dumps({"method": "account/login/completed",
                "params": {"loginId": "D1", "success": True, "error": None}}))
    sys.exit(0)
sys.exit(2)
'''


class Abort(Exception):
    pass


def fake(bindir, name, body):
    """Writes fake `name` and answers its absolute path."""
    script = bindir / f"{name}.py"
    script.write_text(FAKE_PRELUDE + body, encoding="utf-8")
    if WINDOWS:
        shim = bindir / f"{name}.cmd"
        shim.write_text(f'@"{sys.executable}" "%~dp0{name}.py" %*\r\n', encoding="utf-8")
        path = shim
    else:
        path = bindir / name
        path.write_text(f"#!{sys.executable}\n" + FAKE_PRELUDE + body, encoding="utf-8")
        path.chmod(0o755)
        script.unlink()
    path = path.resolve()
    if not path.is_absolute():
        raise Abort(f"{path} is not absolute")
    return path


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def alive(pid):
    if WINDOWS:
        out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"],
                             capture_output=True, text=True).stdout
        return str(pid) in out
    try:
        os.kill(int(pid), 0)
        return True
    except OSError:
        return False


def host_main(trigger, command):
    """Windows only: runs `command` in this (hidden) console, then sends
    the console a Ctrl+C once `trigger` exists, as a terminal's Ctrl+C
    would reach `omnix serve`, and exits with the server's code."""
    import ctypes
    kernel32 = ctypes.windll.kernel32
    # A process started in a new process group (as a tool's shell may be)
    # ignores Ctrl+C, and its children inherit that: turn it back on for
    # the server, then off for this host so the event spares it.
    kernel32.SetConsoleCtrlHandler(None, False)
    proc = subprocess.Popen(command)
    kernel32.SetConsoleCtrlHandler(None, True)
    while proc.poll() is None and not os.path.exists(trigger):
        time.sleep(0.1)
    if proc.poll() is None:
        kernel32.GenerateConsoleCtrlEvent(0, 0)
    try:
        sys.exit(proc.wait(timeout=60))
    except subprocess.TimeoutExpired:
        proc.kill()
        sys.exit(99)


class Drive:
    def __init__(self, omnix):
        self.root = Path(tempfile.mkdtemp(prefix="omnix-signin-drive-")).resolve()
        self.bin = self.root / "bin"
        self.home = self.root / "home"
        self.user = self.root / "user"
        for d in (self.bin, self.home, self.user, self.root / "claude-config", self.root / "codex-home"):
            d.mkdir()
        self.claude = fake(self.bin, "claude", FAKE_CLAUDE)
        self.codex = fake(self.bin, "codex", FAKE_CODEX)
        self.port = free_port()
        cfg = (f"[providers.claude_code]\nbinary = {json.dumps(str(self.claude))}\n\n"
               f"[providers.codex]\nbinary = {json.dumps(str(self.codex))}\n\n"
               f"[server]\nport = {self.port}\n")
        (self.home / "config.toml").write_text(cfg, encoding="utf-8")
        self.omnix = omnix
        self.server = None
        self.trigger = self.root / "shutdown.now"
        self.token = None

    # --- the server ---

    def env(self):
        keep = {k: v for k, v in os.environ.items()
                if k.upper() in ("SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP", "LANG")}
        system = [os.path.join(os.environ.get("SYSTEMROOT", r"C:\Windows"), "System32"),
                  os.environ.get("SYSTEMROOT", r"C:\Windows")] if WINDOWS else ["/usr/bin", "/bin"]
        keep.update({
            "PATH": os.pathsep.join(system),
            "OMNIX_HOME": str(self.home),
            "OMNIX_USER_HOME": str(self.user),
            "HOME": str(self.user),
            "USERPROFILE": str(self.user),
            "CLAUDE_CONFIG_DIR": str(self.root / "claude-config"),
            "CODEX_HOME": str(self.root / "codex-home"),
        })
        return keep

    def start(self):
        log = open(self.root / "serve.log", "w")
        command = [str(self.omnix), "serve"]
        if WINDOWS:
            info = subprocess.STARTUPINFO()
            info.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            info.wShowWindow = 0
            self.server = subprocess.Popen(
                [sys.executable, __file__, "--host", str(self.trigger), "--", *command],
                env=self.env(), stdout=log, stderr=subprocess.STDOUT,
                creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=info)
        else:
            self.server = subprocess.Popen(command, env=self.env(), stdout=log, stderr=subprocess.STDOUT)
        boot = self.home / "serve.json"
        for _ in range(200):
            if boot.exists():
                try:
                    self.token = json.loads(boot.read_text())["token"]
                    return
                except (ValueError, KeyError):
                    pass
            if self.server.poll() is not None:
                raise Abort(f"omnix serve exited: {(self.root / 'serve.log').read_text()}")
            time.sleep(0.1)
        raise Abort("omnix serve never wrote serve.json")

    def shutdown(self):
        if WINDOWS:
            self.trigger.touch()
        else:
            self.server.send_signal(signal.SIGINT)
        try:
            return self.server.wait(timeout=90)
        except subprocess.TimeoutExpired:
            raise Abort("omnix serve did not stop on Ctrl+C") from None

    def call(self, method, path, body=None):
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", method=method,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                return resp.status, json.loads(resp.read() or b"null")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"null")

    # --- the guard ---

    def calls(self):
        log = self.bin / "calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def expect_call(self, line, since=0):
        """Aborts unless the fakes logged `line` (a prefix) after `since`."""
        if not any(l.startswith(line) for l in self.calls()[since:]):
            raise Abort(f"the fake never logged {line!r}: the server may have run another CLI. "
                        f"Calls: {self.calls()}")

    def guard(self):
        before = len(self.calls())
        status, account = self.call("GET", "/account")
        if status != 200:
            raise Abort(f"GET /account answered {status}")
        self.expect_call("claude auth status", before)
        self.expect_call("codex login status", before)
        return account

    # --- steps ---

    def until(self, lid, state, seconds=40):
        deadline = time.time() + seconds
        while True:
            status, view = self.call("GET", f"/login/{lid}")
            if view and view.get("state") == state:
                return view
            if time.time() > deadline:
                raise Abort(f"sign in {lid} never reached {state}: {view}")
            time.sleep(0.2)

    def until_message(self, lid, seconds=40):
        """Waits for a waiting sign in with no URL and a message."""
        deadline = time.time() + seconds
        while True:
            status, view = self.call("GET", f"/login/{lid}")
            if view and view.get("state") == "waiting" and "url" not in view and view.get("message"):
                return view
            if time.time() > deadline:
                raise Abort(f"sign in {lid} never said the browser should have opened: {view}")
            time.sleep(0.2)

    def until_url(self, lid, seconds=40):
        deadline = time.time() + seconds
        while True:
            status, view = self.call("GET", f"/login/{lid}")
            if view and view.get("url"):
                return view
            if time.time() > deadline:
                raise Abort(f"sign in {lid} never showed a URL: {view}")
            time.sleep(0.2)

    def login(self, provider):
        status, body = self.call("POST", f"/login/{provider}")
        if status != 200:
            raise Abort(f"POST /login/{provider} answered {status} {body}")
        return body["id"]

    def mode(self, mode):
        (self.bin / "claude.mode").write_text(mode)

    def logged_in(self, provider):
        status, account = self.call("GET", "/account")
        return next(p for p in account["providers"] if p["id"] == provider)["logged_in"]


def ok(text):
    print(f"ok   {text}", flush=True)


def drive(d):
    d.start()
    ok(f"omnix serve on port {d.port}, fakes {d.claude} and {d.codex}")
    account = d.guard()
    ok(f"guard: the status probe reached both fakes ({account})")

    n = len(d.calls())
    d.mode("pipe")
    lid = d.login("claude_code")
    view = d.until(lid, "waiting")
    d.expect_call("claude auth login", n)
    assert view["url"] == "https://claude.ai/oauth/authorize?drive=pipe", view
    status, body = d.call("POST", "/login/claude_code")
    assert status == 409 and body["id"] == lid, (status, body)
    ok(f"claude over a pipe: waiting with {view['url']}; a second sign in is 409 naming {lid}")
    (d.bin / "claude.in").touch()
    d.until(lid, "done")
    assert d.logged_in("claude_code") is True
    ok("claude over a pipe: done, GET /account reads logged_in true")

    n = len(d.calls())
    status, body = d.call("POST", "/logout/claude_code")
    d.expect_call("claude auth logout", n)
    assert status == 200 and body["ok"] is True and not (d.bin / "claude.in").exists(), body
    assert d.logged_in("claude_code") is False
    ok(f"logout claude: {body}, GET /account reads logged_in false")

    n = len(d.calls())
    d.mode("silent")
    lid = d.login("claude_code")
    view = d.until_message(lid)
    time.sleep(3)
    if any("tty" in l for l in d.calls()[n:]):
        raise Abort("a silent piped login was replaced by a terminal run unasked")
    (d.bin / "claude.in").touch()
    d.until(lid, "done")
    d.expect_call("claude auth login", n)
    if any("tty" in l for l in d.calls()[n:]):
        raise Abort("the silent piped login's own callback did not end the sign in")
    ok(f"a piped claude that prints no link is never replaced unasked: it said {view['message']!r} and its own callback signed in")
    d.call("POST", "/logout/claude_code")

    n = len(d.calls())
    d.mode("pty")
    lid = d.login("claude_code")
    d.until_message(lid)
    status, body = d.call("POST", f"/login/{lid}/terminal")
    assert status == 200, (status, body)
    again, _ = d.call("POST", f"/login/{lid}/terminal")
    assert again == 409, again
    view = d.until_url(lid)
    d.expect_call("claude auth login tty", n)
    assert view["url"] == "https://claude.ai/oauth/authorize?drive=pty", view
    ok(f"claude under a pseudo terminal on request (a second ask 409 at once): waiting with {view['url']}")
    pid = (d.bin / "claude.pid").read_text().strip()
    status, body = d.call("POST", f"/login/{lid}/cancel")
    assert body == {"state": "cancelled"}, body
    deadline = time.time() + 10
    while alive(pid):
        if time.time() > deadline:
            raise Abort(f"the cancelled claude {pid} still runs")
        time.sleep(0.2)
    ok(f"cancel: cancelled, the fake claude ({pid}) is gone")

    n = len(d.calls())
    d.mode("exit0")
    lid = d.login("claude_code")
    view = d.until_url(lid)
    d.expect_call("claude auth login tty", n)
    assert view["url"] == "https://claude.ai/oauth/authorize?drive=exit0", view
    again, _ = d.call("POST", f"/login/{lid}/terminal")
    assert again == 409, again
    (d.bin / "claude.in").touch()
    d.until(lid, "done")
    ok(f"a piped claude that exits 0 still signed out goes to the terminal: {view['url']}, then done; a terminal ask with a URL shown is 409")
    d.call("POST", "/logout/claude_code")

    n = len(d.calls())
    d.mode("evil")
    lid = d.login("claude_code")
    view = d.until(lid, "failed", seconds=20)
    d.expect_call("claude auth login", n)
    assert "evil.example" in view.get("message", "") and "url" not in view, view
    ok(f"a link on another host is never shown: failed at once, {view['message']!r}")

    config = d.home / "config.toml"
    status, body = d.call("POST", "/login/claude_code/token", {"token": "drive-token-not-real"})
    assert status == 200 and body == {"stored": True}, (status, body)
    assert 'CLAUDE_CODE_OAUTH_TOKEN = "drive-token-not-real"' in config.read_text(), config.read_text()
    ok("token store: config.toml holds the token, the answer does not")
    n = len(d.calls())
    status, body = d.call("POST", "/logout/claude_code")
    d.expect_call("claude auth logout", n)
    assert body["ok"] is True and "drive-token-not-real" not in config.read_text(), (body, config.read_text())
    before = config.read_bytes()
    d.call("POST", "/logout/claude_code")
    assert config.read_bytes() == before, "a sign out with no token rewrote config.toml"
    ok("sign out: removed the token from config.toml, and a second one left the file byte for byte")

    n = len(d.calls())
    d.mode("code")
    lid = d.login("claude_code")
    d.until(lid, "waiting")
    status, body = d.call("POST", f"/login/{lid}/code", {"code": "drive#42"})
    assert status == 200, (status, body)
    d.until(lid, "done")
    d.expect_call("claude auth login", n)
    ok("a code pasted back: the fake read it on stdin and the sign in is done")
    d.call("POST", "/logout/claude_code")

    n = len(d.calls())
    lid = d.login("codex")
    view = d.until(lid, "waiting")
    d.expect_call("codex app-server", n)
    assert view["url"] == "https://auth.openai.com/codex/device" and view["code"] == "DRIV-0042", view
    ok(f"codex: the app server's device code, waiting with {view['url']} and {view['code']}")
    (d.bin / "codex.in").touch()
    d.until(lid, "done")
    d.expect_call("codex login status", n)
    assert d.logged_in("codex") is True
    n = len(d.calls())
    status, body = d.call("POST", "/logout/codex")
    d.expect_call("codex logout", n)
    assert body["ok"] is True and d.logged_in("codex") is False, body
    ok(f"codex: done, then logout {body}")

    n = len(d.calls())
    d.mode("pipe")
    lid = d.login("claude_code")
    d.until(lid, "waiting")
    d.expect_call("claude auth login", n)
    pid = (d.bin / "claude.pid").read_text().strip()
    code = d.shutdown()
    deadline = time.time() + 10
    while alive(pid):
        if time.time() > deadline:
            raise Abort(f"the running claude sign in {pid} outlived the server")
        time.sleep(0.2)
    ok(f"shutdown: the server exited {code} and the running claude sign in ({pid}) is gone")

    outside = [l for l in d.calls() if not l.startswith(("claude ", "codex "))]
    if outside:
        raise Abort(f"unexpected call log lines: {outside}")
    ok(f"call log: all {len(d.calls())} calls reached the fakes")


def main():
    if len(sys.argv) > 2 and sys.argv[1] == "--host":
        host_main(sys.argv[2], sys.argv[sys.argv.index("--") + 1:])
    exe = "omnix.exe" if WINDOWS else "omnix"
    omnix = Path(sys.argv[1] if len(sys.argv) > 1 else REPO / "target" / "debug" / exe).resolve()
    d = Drive(omnix)
    try:
        drive(d)
    except (Abort, AssertionError) as e:
        print(f"ABORT {e}", flush=True)
        if d.server and d.server.poll() is None:
            if WINDOWS:
                subprocess.run(["taskkill", "/T", "/F", "/PID", str(d.server.pid)], capture_output=True)
            d.server.kill()
        sys.exit(1)
    print(f"all steps passed; scratch {d.root}")


if __name__ == "__main__":
    main()
