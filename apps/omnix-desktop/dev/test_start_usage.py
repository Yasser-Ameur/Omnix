"""From the user's side: the usage panel's ledger is written
whatever screen shows, so a session worked in another view and then
deleted keeps its last totals in the history.

Against fake_server.py (its `/dev/session` route sets what a row reports)
and the real ui/ in Chromium. A session starts at 100 tokens and 1 turn,
the empty screen shows it, another session is opened (the panel is hidden
while its transcript holds items), the first one grows to 9,000 tokens and 7
turns and is deleted, and the empty screen again must count the growth.

Run: python -m pytest dev/test_start_usage.py (from apps/omnix-desktop).
The suite must run alone: the dev tests use fixed ports (this file 31781 and
8781, test_fake_server.py 31499, which another fake server also uses), so
overlapping runs silently talk to each other's servers.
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
API_PORT = 31781
UI_PORT = 8781
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"


def call(method, path, body=None):
    req = urllib.request.Request(
        f"{API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        raw = resp.read()
        return json.loads(raw) if raw else None


def wait_up(url):
    for _ in range(80):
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
        [sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1", "--directory", str(HERE.parent / "ui")],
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
        yield browser.new_context(viewport={"width": 1200, "height": 800}).new_page()
        browser.close()


def stat(page, label):
    """The history overview's number for `label`."""
    text = page.evaluate(
        "(label) => [...document.querySelectorAll('.su-stat')].find((s) => s.textContent.startsWith(label))?.textContent ?? ''",
        label,
    )
    return int("".join(c for c in text[len(label):] if c.isdigit()) or 0)


def test_a_session_grown_elsewhere_and_then_deleted_keeps_its_last_totals(page):
    sid = call("POST", "/sessions", {"cwd": "C:/work/ledger"})["id"]
    call("POST", "/dev/session", {"session": sid, "started_unix": int(time.time()), "tokens": 100, "turns": 1, "model": "gpt-5"})
    page.goto(UI)
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-stat", timeout=5000)
    tokens, messages = stat(page, "Tokens"), stat(page, "Messages")

    # Another session on screen: the transcript holds items, the panel hides.
    open_another(page, sid)
    call("POST", "/dev/session", {"session": sid, "tokens": 9000, "turns": 6})
    page.wait_for_timeout(500)
    call("DELETE", f"/sessions/{sid}")
    page.wait_for_selector(f"[data-id='{sid}']", state="detached", timeout=5000)

    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-stat", timeout=5000)
    assert stat(page, "Tokens") - tokens == 8900
    assert stat(page, "Messages") - messages == 6


def test_deleting_the_newest_row_on_the_empty_screen_moves_last_session_on(page):
    now = int(time.time())
    older = call("POST", "/sessions", {"cwd": "C:/work/last"})["id"]
    newest = call("POST", "/sessions", {"cwd": "C:/work/last"})["id"]
    call("POST", "/dev/session", {"session": older, "started_unix": now - 60, "tokens": 5005, "turns": 1, "model": "gpt-5"})
    call("POST", "/dev/session", {"session": newest, "started_unix": now, "tokens": 7007, "turns": 1, "model": "gpt-5"})
    page.goto(UI)
    page.wait_for_selector(f"[data-id='{newest}']", timeout=5000)
    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-totals", timeout=5000)
    assert "7,007 tokens" in page.inner_text(".su-totals")
    call("DELETE", f"/sessions/{newest}")
    page.wait_for_function(
        "document.querySelector('.su-totals')?.textContent.includes('5,005 tokens')", timeout=5000
    )
    assert "$0.0041" in page.inner_text(".su-totals")


# The ledger's flush logic: counted writes, a delete inside the 300 ms
# timer's window, and a navigation inside it.
COUNT_WRITES = """
(() => {
  const set = Storage.prototype.setItem;
  window.__ledgerWrites = 0;
  Storage.prototype.setItem = function (k, v) {
    if (k === 'omnix:usage-ledger') window.__ledgerWrites += 1;
    return set.call(this, k, v);
  };
})();
"""


def ledger_entry(page, sid):
    return page.evaluate(
        "(sid) => JSON.parse(localStorage.getItem('omnix:usage-ledger') || '{\"s\":{}}').s[sid] ?? null", sid
    )


def ledger_tokens(page, sid):
    return page.evaluate(
        "(sid) => JSON.parse(localStorage.getItem('omnix:usage-ledger') || '{\"s\":{}}').s[sid]?.tokens ?? null", sid
    )


def seed_session(tokens=100):
    sid = call("POST", "/sessions", {"cwd": "C:/work/flush"})["id"]
    call("POST", "/dev/session", {"session": sid, "started_unix": int(time.time()), "tokens": tokens, "turns": 1, "model": "gpt-5"})
    return sid


BUSY = iter(range(1000))


def open_another(page, sid):
    """Opens a session of its own that draws one item and then never changes,
    so the panel is hidden and does not paint and no totals move under the
    test (a fixture session would start its canned turn and spend tokens)."""
    busy = call("POST", "/sessions", {"cwd": f"C:/work/busy{next(BUSY)}"})["id"]
    call("POST", "/dev/publish", {"session": busy, "items": [{"item": "user", "data": {"text": "hello"}}]})
    page.wait_for_selector(f"[data-id='{busy}']", timeout=5000)
    page.click(f"[data-id='{busy}']")
    page.wait_for_selector("#start-usage", state="hidden", timeout=5000)


def freeze(page):
    """Stops the page's clock where it is: no timer fires until `run_for`.
    The tests below then do not depend on how fast the machine is."""
    # `pause_at` takes seconds since the epoch and refuses a time already
    # past, so it goes a few seconds on (timers due before then fire).
    page.clock.pause_at(page.evaluate("Math.floor(Date.now() / 1000)") + 3)


def wait_until(check, what, seconds=10):
    """Polls from Python, since a frozen page clock stops the page's own
    polling timers."""
    end = time.time() + seconds
    while time.time() < end:
        if check():
            return
        time.sleep(0.05)
    raise AssertionError(what)


def test_a_burst_of_row_changes_writes_the_ledger_once(page):
    sid = seed_session()
    page.add_init_script(COUNT_WRITES)
    page.clock.install()
    page.goto(UI)
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-stat", timeout=5000)
    base = stat(page, "Tokens")
    # The snapshot's own write of the initial rows has landed before the
    # clock stops and the counter starts.
    wait_until(lambda: ledger_tokens(page, sid) == 100, "the first record never landed")
    freeze(page)
    page.evaluate("window.__ledgerWrites = 0")
    for i in range(1, 31):
        call("POST", "/dev/session", {"session": sid, "tokens": 100 + i * 100})
    # The last change has reached the panel; painting wrote nothing.
    wait_until(lambda: stat(page, "Tokens") == base + 3000, "the burst never reached the panel")
    assert page.evaluate("window.__ledgerWrites") == 0
    # The flush timer fires once, 300 ms after the first change.
    page.clock.run_for(350)
    assert page.evaluate("window.__ledgerWrites") == 1
    entry = ledger_entry(page, sid)
    assert (entry["tokens"], entry["turns"], entry["model"]) == (3100, 1, "gpt-5")


def test_a_delete_inside_the_flush_window_keeps_the_last_totals(page):
    sid = seed_session()
    page.clock.install()
    page.goto(UI)
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-stat", timeout=5000)
    open_another(page, sid)
    wait_until(lambda: ledger_tokens(page, sid) == 100, "the first record never landed")
    freeze(page)
    call("POST", "/dev/session", {"session": sid, "tokens": 9000})
    call("DELETE", f"/sessions/{sid}")
    page.wait_for_selector(f"[data-id='{sid}']", state="detached", timeout=5000)
    # The flush timer has not run; the drop itself wrote the last totals.
    assert ledger_tokens(page, sid) == 9000
    page.clock.run_for(350)
    assert ledger_tokens(page, sid) == 9000


def test_leaving_the_page_inside_the_flush_window_keeps_the_ledger(page):
    sid = seed_session()
    page.clock.install()
    page.goto(UI)
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.keyboard.press("Control+w")
    page.wait_for_selector("#start-usage:not([hidden]) .su-stat", timeout=5000)
    base = stat(page, "Tokens")
    wait_until(lambda: ledger_tokens(page, sid) == 100, "the first record never landed")
    freeze(page)
    call("POST", "/dev/session", {"session": sid, "tokens": 9000})
    wait_until(lambda: stat(page, "Tokens") == base + 8900, "the change never reached the panel")
    page.goto("about:blank")
    call("DELETE", f"/sessions/{sid}")
    page.goto(UI)
    page.wait_for_selector("#sidebar [data-id]", timeout=5000)
    entry = ledger_entry(page, sid)
    assert (entry["tokens"], entry["turns"], entry["model"]) == (9000, 1, "gpt-5")
