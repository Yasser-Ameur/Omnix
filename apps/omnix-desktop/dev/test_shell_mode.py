"""From the user's side: the composer's `!` shell mode, against the
real fake_server.py and the real ui/ in Chromium.

A session whose cwd holds `shell-replay` starts with two `shell` items, as
if the terminal client ran two `!` lines in it; opening it draws both cards
from the log, the failed one in its failed state. Typing `!echo hi` shows
the shell mode hint, and Enter runs the line in the session's terminal
(fake_server.py's scripted shell answers the marker script), posts its
card to `POST /sessions/{id}/shell` and never starts a turn; the card the
logged item draws reads `hi` and `exit 0`, once, and a reload replays it.

Run: python -m pytest dev/test_shell_mode.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31591
UI_PORT = 8591
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/shell-replay"


def call(method, path, body=None):
    req = urllib.request.Request(
        f"{API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        text = resp.read().decode()
    return json.loads(text) if text else None


def wait_up(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


@pytest.fixture(scope="module")
def servers():
    api = subprocess.Popen(
        [sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    ui = subprocess.Popen(
        [sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
         "--directory", str(HERE.parent / "ui")],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        yield
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


@pytest.fixture
def page(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        yield browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        browser.close()


def open_session(page):
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    return sid


def test_the_shell_route_logs_a_checked_card():
    # The fake answers the route as `tui_routes::shell` does: 204 and one
    # item, 400 for a body it refuses.
    with subprocess.Popen(
        [sys.executable, str(HERE / "fake_server.py"), str(API_PORT + 1)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ) as api:
        try:
            base = f"http://127.0.0.1:{API_PORT + 1}"
            wait_up(f"{base}/health")

            def post(path, body):
                req = urllib.request.Request(
                    f"{base}{path}",
                    method="POST",
                    data=json.dumps(body).encode(),
                    headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
                )
                try:
                    with urllib.request.urlopen(req, timeout=5) as resp:
                        return resp.status, resp.read().decode()
                except urllib.error.HTTPError as err:
                    return err.code, err.read().decode()

            status, body = post("/sessions", {"capability": "default", "cwd": CWD})
            sid = json.loads(body)["id"]
            card = {"command": "ls", "output": "a\n", "exit_code": 0, "interrupted": False}
            assert post(f"/sessions/{sid}/shell", card)[0] == 204
            assert post(f"/sessions/{sid}/shell", {"command": " ", "output": ""})[0] == 400
            assert post(f"/sessions/{sid}/shell", {"command": "ls", "output": "", "exit_code": "0"})[0] == 400
            assert post("/sessions/nope/shell", card)[0] == 404
            req = urllib.request.Request(f"{base}/sessions/{sid}", headers={"Authorization": f"Bearer {TOKEN}"})
            with urllib.request.urlopen(req, timeout=5) as resp:
                log = json.load(resp)
            shells = [it["data"] for it in log if it.get("item") == "shell"]
            assert [s["command"] for s in shells] == ["echo hi", "cargo test", "ls"]
            assert shells[-1] == {"command": "ls", "output": "a\n", "exit_code": 0}
        finally:
            api.terminate()


def test_replayed_shell_items_draw_their_cards(page):
    open_session(page)
    cards = page.locator(".shell-card")
    cards.nth(1).wait_for()
    assert cards.count() == 2
    first, second = cards.nth(0), cards.nth(1)
    assert first.locator(".shell-command").inner_text() == "! echo hi"
    assert first.locator(".tool-card-exit").inner_text() == "exit 0"
    assert "hi" in first.locator(".exec-output").inner_text()
    assert second.locator(".tool-card-failed").inner_text() == "Failed (exit 101)"
    # Fourteen lines fold to the first and last five around the toggle.
    assert second.locator(".result-more").inner_text().startswith("\u2026 +4 lines")


def test_a_bang_line_runs_in_the_terminal_and_never_starts_a_turn(page):
    sid = open_session(page)
    page.locator(".shell-card").nth(1).wait_for()
    posted = []
    page.on("request", lambda r: posted.append(r.url) if r.method == "POST" else None)
    field = page.get_by_role("textbox", name="Message")
    field.fill("!echo hi")
    hint = page.locator(".composer-shell-hint")
    hint.wait_for()
    assert "Shell mode" in hint.inner_text()
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/shell"), timeout=10000) as sent:
        field.press("Enter")
    assert json.loads(sent.value.post_data) == {
        "command": "echo hi", "output": "hi\n", "exit_code": 0, "interrupted": False,
    }
    cards = page.locator(".shell-card")
    cards.nth(2).wait_for()
    page.wait_for_selector(".shell-card.is-running", state="detached")
    assert cards.count() == 3
    assert cards.nth(2).locator(".tool-card-exit").inner_text() == "exit 0"
    assert "hi" in cards.nth(2).locator(".exec-output").inner_text()
    assert not any(u.endswith(f"/sessions/{sid}/turns") for u in posted)
    assert not any(it.get("item") == "user" for it in call("GET", f"/sessions/{sid}"))
    assert field.input_value() == ""
    assert hint.is_hidden()

    page.reload()
    page.click(f".session-row[data-id='{sid}']")
    page.locator(".shell-card").nth(2).wait_for()
    assert page.locator(".shell-card").count() == 3
