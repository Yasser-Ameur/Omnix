"""The sandbox from the user's side, against the real fake_server.py and
the real ui/ in Chromium.

The session header shows the row's sandbox as a chip, `<mode> · <enforcement>`,
the reason as its title. `/status` names it with its reason. The composer's `/sandbox <mode>` switches it
through `POST /sessions/{id}/sandbox` and the chip follows the row;
`/sandbox unconfined` asks first in a dialog whose No is focused, and No
keeps the mode. An escalation's approval card reads the mode and the
model's justification under its title and offers no "for this session".

Run: python -m pytest dev/test_sandbox.py (from apps/omnix-desktop). Needs
Playwright's Chromium; starts and stops its own two servers.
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
API_PORT = 31571
UI_PORT = 8571
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/sandbox-project"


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


def open_quiet_session(page):
    """A fresh session whose canned turn never runs, selected."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", "/dev/publish", {"session": sid, "items": []})
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    return sid


def send(page, text):
    box = page.locator("#composer textarea").first
    box.fill(text)
    box.press("Enter")


def test_the_header_chip_shows_the_mode_and_follows_a_switch(page):
    sid = open_quiet_session(page)
    chip = page.locator(".sandbox-chip")
    chip.wait_for(state="visible", timeout=5000)
    assert chip.text_content() == "workspace-write \u00b7 partial"
    assert "writes only" in chip.get_attribute("title")
    send(page, "/sandbox read-only")
    page.wait_for_function(
        "() => document.querySelector('.sandbox-chip')?.textContent === 'read-only \u00b7 partial'",
        timeout=5000,
    )
    assert next(r for r in call("GET", "/sessions") if r["id"] == sid)["sandbox"]["mode"] == "read-only"


def test_slash_status_names_the_sandbox_and_its_reason(page):
    open_quiet_session(page)
    page.locator(".sandbox-chip").wait_for(state="visible", timeout=5000)
    send(page, "/status")
    notice = page.locator(".flash-notice")
    notice.wait_for(timeout=5000)
    assert notice.text_content().startswith("Sandbox: workspace-write · partial. Windows confines")


def test_unconfined_asks_first_with_no_focused(page):
    sid = open_quiet_session(page)
    send(page, "/sandbox unconfined")
    dialog = page.get_by_role("alertdialog")
    dialog.wait_for(timeout=5000)
    assert "unconfined" in dialog.text_content()
    focused = page.evaluate("() => document.activeElement.textContent")
    assert focused == "No"
    page.keyboard.press("Enter")
    dialog.wait_for(state="detached", timeout=5000)
    assert next(r for r in call("GET", "/sessions") if r["id"] == sid)["sandbox"]["mode"] == "workspace-write"
    send(page, "/sandbox unconfined")
    page.get_by_role("button", name="Run unconfined").click()
    page.wait_for_function(
        "() => document.querySelector('.sandbox-chip')?.dataset.enforcement === 'none'",
        timeout=5000,
    )


def test_an_escalation_card_reads_its_mode_and_justification_and_offers_no_session_option(page):
    sid = open_quiet_session(page)
    call("POST", "/dev/publish", {"session": sid, "items": [
        {"item": "user", "data": {"text": "install it"}},
        {"item": "tool.call", "data": {"id": "t1", "name": "run_command", "input": {
            "command": ["npm", "install"], "sandbox": "unconfined",
            "justification": "npm writes its cache in your home"}}},
        {"item": "approval.needed", "data": {"approval_id": "a1", "tool_call_id": "t1", "name": "run_command", "input": {
            "command": ["npm", "install"], "sandbox": "unconfined",
            "justification": "npm writes its cache in your home"}}},
    ]})
    card = page.locator("#approval-card:not([hidden])")
    card.wait_for(timeout=5000)
    line = card.locator(".approval-escalation")
    assert line.text_content() == "Outside the sandbox, under unconfined: npm writes its cache in your home"
    assert page.locator("#approval-card .allow-session").is_hidden()
    assert card.locator(".deny").text_content().startswith("2. No")
    page.keyboard.press("a")
    time.sleep(0.3)
    assert card.is_visible(), "a is no answer to an escalation"
