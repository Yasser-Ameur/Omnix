"""The narrow rule from the user's side, against the real fake_server.py
and the real ui/ in Chromium: while #main would be under 560px beside it,
the open right column is a drawer over #main's right edge, below the
header, and holds still; the header's toggle stays lit only while the
column shows, so a lit toggle never shows nothing at 800px.

The column must not swap each frame between beside the transcript and
under the sidebar (hiding it widens #main past 560px, which would show it
again), and under 800px #main must not sit in the hidden sidebar's 200px
track. Each case samples the layout over 20 frames and wants one state.

Run: python -m pytest dev/test_rightcol_narrow.py (from apps/omnix-desktop).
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
API_PORT = 31573
UI_PORT = 8573
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken"

SAMPLE = """() => new Promise((done) => {
  const out = new Set();
  let n = 0;
  const box = (id) => {
    const r = document.getElementById(id).getBoundingClientRect();
    return [Math.round(r.x), Math.round(r.y), Math.round(r.width), Math.round(r.height)];
  };
  const frame = () => {
    out.add(JSON.stringify({ rightcol: box("rightcol"), main: box("main"), sidebar: box("sidebar") }));
    if (++n < 20) requestAnimationFrame(frame);
    else done([...out]);
  };
  requestAnimationFrame(frame);
})"""


def wait_up(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


@pytest.fixture(scope="module")
def browser():
    procs = [
        subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
        subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                          "--directory", str(HERE.parent / "ui")],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
    ]
    try:
        wait_up(f"http://127.0.0.1:{API_PORT}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        with playwright.sync_playwright() as p:
            chromium = p.chromium.launch()
            yield chromium
            chromium.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait(timeout=5)


def open_column(browser, width):
    page = browser.new_page(viewport={"width": width, "height": 860})
    page.goto(UI)
    page.wait_for_selector('[data-plugin="hello"][data-plugin-slot="sidebar"]')
    if not page.locator(".rightcol-open").count():
        # Not forced: Playwright must find this toggle stable.
        page.get_by_role("button", name="Toggle the browser pane").click(timeout=5000)
    page.wait_for_selector(".rightcol-open")
    page.wait_for_timeout(300)
    states = [json.loads(s) for s in page.evaluate(SAMPLE)]
    return page, states


TOGGLE_LIT = """() => document.querySelector('[aria-label="Toggle the browser pane"]').classList.contains("active")"""
HEADER_BOTTOM = "() => Math.round(document.getElementById('header').getBoundingClientRect().bottom)"
RIGHTCOL_WIDTH = "() => document.getElementById('rightcol').getBoundingClientRect().width"


@pytest.mark.parametrize("width", [700, 800, 900])
def test_without_room_the_column_is_a_drawer_and_holds_still(browser, width):
    page, states = open_column(browser, width)
    assert len(states) == 1, f"the layout changed between frames: {states}"
    [state] = states
    x, y, w, h = state["rightcol"]
    assert w > 0 and h > 0, "the column shows"
    assert x + w == width, "the drawer sits on the window's right edge"
    assert y == page.evaluate(HEADER_BOTTOM), "the drawer starts below the header, so its toggle stays reachable"
    assert state["sidebar"][2] > 0, "the sidebar shows"
    assert state["main"][0] == state["sidebar"][2], "#main sits right of the sidebar"
    assert state["main"][2] == width - state["sidebar"][2], "the drawer leaves #main's width alone"
    assert page.evaluate(TOGGLE_LIT), "the lit toggle matches a column on screen"
    assert page.locator('#rightcol [data-plugin="hello"][data-plugin-slot="pane"]').is_visible()
    page.get_by_role("button", name="Toggle the browser pane").click(timeout=5000)
    page.wait_for_selector(".rightcol-open", state="detached")
    assert not page.evaluate(TOGGLE_LIT)
    assert page.evaluate(RIGHTCOL_WIDTH) == 0
    page.close()


def test_with_room_the_column_and_a_plugin_pane_show_and_hold_still(browser):
    page, states = open_column(browser, 1280)
    assert len(states) == 1, f"the layout changed between frames: {states}"
    [state] = states
    assert state["rightcol"][2] > 0 and state["rightcol"][1] == state["main"][1]
    assert state["main"][2] >= 560
    assert page.locator('#rightcol [data-plugin="hello"][data-plugin-slot="pane"]').is_visible()
    page.close()
