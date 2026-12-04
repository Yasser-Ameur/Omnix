"""The resume warning, from the user's side: a send on a stale plan session
(its row carries a `resume_warn_at` long past) asks first. Start fresh sends
the turn in a new session of the same folder with the picked model and effort;
Resume anyway sends it where it is; Escape keeps the text.

Run: python -m pytest dev/test_resume_warning.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31791
UI_PORT = 8791
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/resume-warn"


def call(path, body=None):
    req = urllib.request.Request(
        f"{API}{path}",
        method="POST" if body is not None else "GET",
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return json.loads(resp.read().decode())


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


def open_stale(p, sid):
    browser = p.chromium.launch()
    page = browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
    page.add_init_script(
        "localStorage.setItem('omnix:model-picker:%s', JSON.stringify("
        "{provider: 'anthropic', model: 'claude-opus-5-5', effort: 'high'}))" % sid
    )
    posts = []
    page.on(
        "request",
        lambda req: posts.append((req.url.replace(API, ""), json.loads(req.post_data or "null")))
        if req.method == "POST"
        else None,
    )
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_function("() => !document.querySelector('#stop-turn') || document.querySelector('#stop-turn').hidden")
    return browser, page, posts


def ask(page, text):
    page.fill("#turn-input", text)
    page.press("#turn-input", "Enter")
    page.wait_for_selector("#resume-dialog-title", timeout=10000)


def turns(posts):
    return [(u, b) for u, b in posts if u.endswith("/turns")]


def test_start_fresh_sends_in_a_new_session_with_the_picked_model_and_effort(servers):
    sid = call("/sessions", {"capability": "default", "cwd": CWD})["id"]
    with playwright.sync_playwright() as p:
        browser, page, posts = open_stale(p, sid)
        ask(page, "Carry on")
        # A second Enter while the card is up posts nothing.
        page.press("#turn-input", "Enter")
        page.click("text=Start fresh")
        deadline = time.time() + 15
        while not turns(posts) and time.time() < deadline:
            page.wait_for_timeout(100)
        page.wait_for_timeout(500)
        browser.close()
    made = [b for u, b in posts if u == "/sessions"]
    row = next(r for r in call("/sessions") if r["id"] == sid)
    assert made == [{"capability": row["capability"], "cwd": CWD}], posts
    sent = turns(posts)
    assert len(sent) == 1, posts
    url, body = sent[0]
    assert not url.endswith(f"/sessions/{sid}/turns"), url
    assert (body["text"], body["model"], body["effort"]) == ("Carry on", "claude-opus-5-5", "high"), body


def test_resume_anyway_sends_here_and_escape_keeps_the_text(servers):
    sid = call("/sessions", {"capability": "default", "cwd": CWD})["id"]
    with playwright.sync_playwright() as p:
        browser, page, posts = open_stale(p, sid)
        ask(page, "First")
        page.keyboard.press("Escape")
        assert page.input_value("#turn-input") == "First"
        assert not turns(posts), posts
        page.press("#turn-input", "Enter")
        page.wait_for_selector("#resume-dialog-title", timeout=10000)
        page.click("text=Resume anyway")
        deadline = time.time() + 15
        while not turns(posts) and time.time() < deadline:
            page.wait_for_timeout(100)
        browser.close()
    sent = turns(posts)
    assert len(sent) == 1 and sent[0][0].endswith(f"/sessions/{sid}/turns"), posts
    assert not [1 for u, _ in posts if u == "/sessions"], posts
