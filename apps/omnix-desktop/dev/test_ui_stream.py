"""Streaming from the user's side, against the real fake_server.py and
the real ui/ in Chromium: what a session switch, a firehose row and a
sidebar update cost.

Switching onto a session whose log holds 500 items reads the log
once, rebuilds no sidebar node (the selection moves `aria-current`), and
asks for one scroll, not two per replayed item.

Run: python -m pytest dev/test_ui_stream.py (from apps/omnix-desktop).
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
API_PORT = 31583
UI_PORT = 8583
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"

# Counts, in the page, what a switch does: childList changes under the
# sidebar, and animation frames asked for by the transcript's scroll
# (`scrollToEndNow`, the streaming flush aside).
INSTRUMENT = """() => {
  const w = window;
  w.__ui = { sidebarChanges: 0, scrolls: 0 };
  new MutationObserver((records) => {
    w.__ui.sidebarChanges += records.filter((r) => r.type === "childList").length;
  }).observe(document.getElementById("sidebar"), { childList: true, subtree: true });
  const raf = w.requestAnimationFrame.bind(w);
  w.requestAnimationFrame = (fn) => {
    const src = String(fn);
    if (src.includes("scrollToEndNow") && !src.includes("partial")) w.__ui.scrolls += 1;
    return raf(fn);
  };
}"""


def call(path):
    req = urllib.request.Request(f"{API}{path}", headers={"Authorization": f"Bearer {TOKEN}"})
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


def long_log(n):
    """`n` items: turns of a user line, a reply and its end."""
    items = []
    seq = 0
    while len(items) < n:
        turn = len(items) // 3
        for item, data in (
            ("user", {"text": f"question {turn}"}),
            ("text.delta", {"text": f"Answer **{turn}** with `code` and prose."}),
            ("turn.done", {"stop": {"type": "end_turn"}}),
        ):
            seq += 1
            items.append({"item": item, "data": data, "seq": seq})
    return items[:n]


@pytest.fixture(scope="module")
def servers():
    procs = [
        subprocess.Popen(
            [sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ),
        subprocess.Popen(
            [sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1"],
            cwd=HERE.parent / "ui",
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ),
    ]
    wait_up(f"{API}/health")
    wait_up(UI)
    yield
    for proc in procs:
        proc.terminate()
        proc.wait(timeout=5)


@pytest.fixture(scope="module")
def browser(servers):
    with playwright.sync_playwright() as pw:
        browser = pw.chromium.launch()
        yield browser
        browser.close()


@pytest.fixture(scope="module")
def page(browser):
    page = browser.new_page(viewport={"width": 1200, "height": 900})
    page.goto(UI)
    yield page
    page.close()


def test_a_switch_onto_a_500_item_log_reads_once_rebuilds_no_sidebar_and_scrolls_once(page):
    page.wait_for_selector(".session-row[data-id]", timeout=10000)
    first, target = page.evaluate(
        "[...document.querySelectorAll('.session-row[data-id]')].slice(0, 2).map((b) => b.dataset.id)"
    )
    page.click(f".session-row[data-id='{first}']", timeout=5000)
    page.wait_for_timeout(500)
    items = long_log(500)
    reads = []

    def serve(route):
        reads.append(route.request.url)
        route.fulfill(status=200, content_type="application/json", body=json.dumps({"items": items, "more": False}))

    page.route(f"**/sessions/{target}/log*", serve)
    page.evaluate(INSTRUMENT)
    page.click(f".session-row[data-id='{target}']", timeout=5000)
    page.wait_for_function("document.body.innerText.includes('question 166')", timeout=10000)
    page.wait_for_timeout(300)
    counts = page.evaluate("window.__ui")
    assert len(reads) == 1
    assert counts["sidebarChanges"] == 0
    assert counts["scrolls"] == 1
    assert page.get_attribute(f".session-row[data-id='{target}']", "aria-current") == "true"
    assert page.get_attribute(f".session-row[data-id='{first}']", "aria-current") == "false"

    # The page holds the last 50 messages; the button above them brings
    # back 50 more and the message the user read stays where it was.
    turns = "document.querySelectorAll('#transcript .user-turn').length"
    assert page.evaluate(turns) == 50
    page.evaluate("document.getElementById('transcript').scrollTop = 0")
    page.wait_for_timeout(100)
    anchor_top = "document.querySelector('#transcript .user-turn').getBoundingClientRect().top"
    before = page.evaluate("[document.querySelector('#transcript .user-turn').innerText, " + anchor_top + "]")
    page.click(".load-earlier")
    page.wait_for_timeout(100)
    assert page.evaluate(turns) == 100
    after = page.evaluate(
        "(text) => [...document.querySelectorAll('#transcript .user-turn')].find((el) => el.innerText === text).getBoundingClientRect().top",
        before[0],
    )
    assert abs(after - before[1]) < 2
    # Scroll anchoring is off only while the insert runs.
    assert page.evaluate("getComputedStyle(document.getElementById('transcript')).overflowAnchor") == "auto"
    page.click(".load-earlier")
    page.click(".load-earlier")
    page.wait_for_timeout(100)
    assert page.evaluate(turns) == 167
    assert page.locator(".load-earlier").count() == 0


def test_the_first_session_opens_while_the_plugin_list_is_still_loading(browser):
    """Boot draws the first transcript without waiting on plugins;
    the plugin list answering later still loads them."""
    held = []
    page = browser.new_page(viewport={"width": 1200, "height": 900})
    page.route(f"{API}/plugins", lambda route: held.append(route))
    page.goto(UI)
    page.wait_for_selector(".session-row[aria-current='true']", timeout=4000)
    page.wait_for_function("document.querySelectorAll('#transcript .line').length > 0", timeout=4000)
    assert held, "the plugin list was asked for"
    for route in held:
        route.continue_()
    page.wait_for_timeout(300)
    page.close()


def frame_text(page, selector):
    """The text inside the plugin frame of the item `selector` names."""
    handle = page.query_selector(selector)
    frame = handle.query_selector("iframe") if handle else None
    content = frame.content_frame() if frame else None
    return content.inner_text("body") if content else None


def wait_frame_text(page, selector, text, seconds=8):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            if frame_text(page, selector) == text:
                return True
        except Exception:
            pass
        page.wait_for_timeout(100)
    return False


def test_a_plugin_item_behind_load_earlier_draws_its_frame_once_its_page_joins(browser):
    """A run frame is never built in a page held off
    screen, where it would never load and its renderer's wait would draw
    the item generic for good; it opens when Load earlier brings it in."""
    page = browser.new_page(viewport={"width": 1200, "height": 900})
    page.goto(UI)
    page.wait_for_selector("iframe.plugin-frame-main", state="attached", timeout=10000)
    page.evaluate("import(new URL('js/plugins.js', location.href)).then((m) => { m.pluginWait.ms = 300; })")
    page.wait_for_selector(".session-row[data-id]", timeout=10000)
    first, target = page.evaluate(
        "[...document.querySelectorAll('.session-row[data-id]')].slice(0, 2).map((b) => b.dataset.id)"
    )
    page.click(f".session-row[data-id='{first}']", timeout=5000)
    page.wait_for_timeout(300)
    items = long_log(500)
    at = next(n for n, i in enumerate(items) if i["data"].get("text") == "question 100")
    items.insert(at + 2, {"item": "hello.echoed", "data": {"text": "far back"}})
    for seq, item in enumerate(items, start=1):
        item["seq"] = seq
    page.route(f"**/sessions/{target}/log*", lambda route: route.fulfill(
        status=200, content_type="application/json", body=json.dumps({"items": items, "more": False})))
    page.click(f".session-row[data-id='{target}']", timeout=5000)
    page.wait_for_function("document.body.innerText.includes('question 166')", timeout=10000)
    page.wait_for_timeout(1000)
    page.click(".load-earlier")
    assert wait_frame_text(page, "[data-plugin-kind='hello.echoed']", "Hello echoed: far back")
    page.close()


def test_an_item_replayed_before_the_plugin_list_draws_with_its_renderer_once_the_list_answers(browser):
    """Boot opens the first session before the
    plugin list answers; a plugin item it replays draws generic and keeps
    its kind, and the list's arrival draws it with the plugin's renderer."""
    held = []
    page = browser.new_page(viewport={"width": 1200, "height": 900})
    page.route(f"{API}/plugins", lambda route: held.append(route))
    log = [
        {"item": "user", "data": {"text": "echo it"}, "seq": 1},
        {"item": "hello.echoed", "data": {"text": "early"}, "seq": 2},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}}, "seq": 3},
    ]
    page.route("**/sessions/*/log*", lambda route: route.fulfill(
        status=200, content_type="application/json", body=json.dumps({"items": log, "more": False})))
    page.goto(UI)
    item = "[data-plugin-kind='hello.echoed']"
    page.wait_for_selector(f"{item} .plugin-item-head", timeout=10000)
    assert held, "the plugin list was still out"
    for route in held:
        route.continue_()
    assert wait_frame_text(page, item, "Hello echoed: early")
    page.close()


def publish(session, items):
    req = urllib.request.Request(
        f"{API}/dev/publish",
        method="POST",
        data=json.dumps({"session": session, "items": items}).encode(),
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    urllib.request.urlopen(req, timeout=5).read()


def test_a_checkout_during_a_turn_shows_in_the_branch_pill_after_the_turn(browser):
    """The same folder keeps its cached branch, but
    the open session's row changes and its turn's end ask git again (at
    most once every 2 s), so a checkout made meanwhile shows."""
    branch = {"name": "before"}
    page = browser.new_page(viewport={"width": 1200, "height": 900})
    page.route("**/git-info*", lambda route: route.fulfill(
        status=200, content_type="application/json",
        body=json.dumps({"branch": branch["name"], "worktree": None})))
    page.goto(UI)
    page.wait_for_selector(".session-row[aria-current='true']", timeout=10000)
    page.wait_for_function("document.querySelector('.branch-pill')?.textContent === 'before'", timeout=5000)
    sid = page.get_attribute(".session-row[aria-current='true']", "data-id")
    branch["name"] = "after"
    page.wait_for_timeout(2100)
    publish(sid, [{"item": "turn.done", "data": {"stop": {"type": "end_turn"}}}])
    page.wait_for_function("document.querySelector('.branch-pill')?.textContent === 'after'", timeout=5000)
    page.close()
