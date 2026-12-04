"""The model pin from the user's side: a turn sent on a session
whose picker was never opened carries the provider the session's row names
beside its model, so a plan pick and an API pick of the same id never swap.

Run: python -m pytest dev/test_model_pin.py (from apps/omnix-desktop).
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
API_PORT = 31591
UI_PORT = 8591
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/model-pin"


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


def test_a_turn_on_a_settled_session_carries_the_rows_provider_beside_its_model(servers):
    sid = call("/sessions", {"capability": "default", "cwd": CWD})["id"]
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        sent = []
        page.on(
            "request",
            lambda req: sent.append(json.loads(req.post_data))
            if req.url.endswith(f"/sessions/{sid}/turns")
            else None,
        )
        page.goto(UI)
        page.click(f".session-row[data-id='{sid}']")
        # The canned turn parks on its card: allow it and let it settle.
        page.locator("#approval-card:not([hidden])").wait_for(timeout=15000)
        page.wait_for_function(
            "() => document.querySelector('#approval-card')?.contains(document.activeElement)",
            timeout=15000,
        )
        page.keyboard.press("y")
        page.wait_for_selector("#stop-turn", state="hidden", timeout=15000)
        row = next(r for r in call("/sessions") if r["id"] == sid)
        assert row["provider"], row
        # Reopened with nothing remembered, the picker seeds from the row.
        page.evaluate("localStorage.clear()")
        page.reload()
        page.click(f".session-row[data-id='{sid}']")
        page.wait_for_selector(".line.decision", timeout=15000)
        page.fill("#turn-input", "One more pass")
        page.press("#turn-input", "Enter")
        deadline = time.time() + 15
        while not sent and time.time() < deadline:
            page.wait_for_timeout(100)
        browser.close()
    assert sent, "no turn was posted"
    assert (sent[0].get("model"), sent[0].get("provider")) == (row["model"], row["provider"]), sent
