"""Mods from the user's side, in Chromium against fake_server.py and
the real ui/: the `mod.*` frames a server sends (fed to the page's own
`mods.js`, as its `/events` stream would) draw a pane as a right column
card with the column's expand and close controls and a 12 px gap to the
next card, the band and the status lines inside the composer's gutters, a
mod's Markdown through the transcript's renderer, Inputs and Selects of
one height in the app's field style, and a toast that goes after its
`timeoutMs`; Settings > Mods says a failed mod failed, in red, without
repeating its name, its scope a badge and its actions 8 px apart. Both
themes at 1600 and 800 px are shot (to MODS_PROOF when set, else a
temporary folder) and checked for horizontal overflow.

Run: python -m pytest dev/test_mods.py (from apps/omnix-desktop).
"""
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31673
UI_PORT = 8673
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
PROOF = Path(os.environ.get("MODS_PROOF") or tempfile.mkdtemp(prefix="mods-proof-"))


def box(children, **props):
    return {"type": "Box", "props": props, "children": children}


def text(t, **props):
    return {"type": "Text", "props": props, "children": [t]}


PANE = box([
    text("Modernization plan", bold=True),
    text("3 of 7 steps done", dimColor=True),
    box([text("Passed ", color="success"), text("12 tests"), text("  2 failed", color="error")], gap=1),
    {"type": "Markdown", "props": {"source": "## Notes\n- **bold** item\n- `code` item\nSee the [docs](https://example.com)."}, "children": []},
    {"type": "Code", "props": {"source": "fn main() {\n    println!(\"hi\");\n}", "language": "rust"}, "children": []},
    {"type": "Input", "props": {"placeholder": "Filter steps", "label": "Filter", "onInput": {"mod": "demo", "handle": 2}}, "children": []},
    {"type": "Select", "props": {"label": "Scope", "value": "all", "options": [{"value": "all", "label": "All steps"}, {"value": "open", "label": "Open steps"}], "onSelect": {"mod": "demo", "handle": 3}}, "children": []},
    box([
        {"type": "Button", "props": {"label": "Run next", "variant": "primary", "onPress": {"mod": "demo", "handle": 4}}, "children": []},
        {"type": "Button", "props": {"label": "Skip", "onPress": {"mod": "demo", "handle": 5}}, "children": []},
    ], gap=1),
], flexDirection="column", gap=1, borderStyle="round", padding=1)
SECOND = box([text("4 tool calls", bold=True), text("done Read", dimColor=True)], flexDirection="column")
BAND = box([text("Last turn: ", dimColor=True), text("3 tools, 41s"),
            {"type": "Button", "props": {"label": "Hide", "onPress": {"mod": "demo", "handle": 7}}, "children": []}], gap=1)
MODS = {"mods": [
    {"name": "code-modernization", "version": "1.2.0", "description": "Plans a legacy migration and walks the steps.", "scope": "user", "enabled": True, "loaded": True, "commands": [{"name": "modernize", "description": "Plan the migration"}], "tools": ["mcp__code-modernization__plan"], "panes": [{"id": "plan", "title": "Plan", "isShown": True}]},
    {"name": "turn-timer", "version": "0.3.1", "description": "Shows how long the last turn took.", "scope": "project", "enabled": False, "loaded": False, "commands": [], "tools": [], "panes": []},
    {"name": "broken-mod", "version": "0.1.0", "description": "A mod whose entry throws.", "scope": "dev", "enabled": True, "loaded": False, "error": "broken-mod: did not load: SyntaxError: unexpected token at register.ts:12", "commands": [], "tools": [], "panes": []},
]}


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
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        yield
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


@pytest.fixture
def browser(servers):
    with playwright.sync_playwright() as p:
        b = p.chromium.launch()
        yield b
        b.close()


def page_with_mods(browser, width, theme):
    """A page on the first session, every `/mods` route answered here and
    each post recorded in `page.posts`."""
    page = browser.new_page(viewport={"width": width, "height": 900})
    page.posts = []
    page.errors = []
    page.on("pageerror", lambda e: page.errors.append(str(e)))

    def mods_route(route):
        req = route.request
        if req.method == "GET":
            route.fulfill(status=200, content_type="application/json", body=json.dumps(MODS))
        else:
            page.posts.append((req.url.split(str(API_PORT), 1)[1], json.loads(req.post_data or "{}")))
            route.fulfill(status=200, content_type="application/json", body="{}")

    page.route("**/mods", mods_route)
    page.route("**/mods/**", mods_route)
    page.goto(UI)
    page.locator(".sidebar-row, .session-row").first.wait_for(timeout=10000)
    page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
    page.locator(".sidebar-row, .session-row").first.click()
    page.wait_for_timeout(600)
    sid = page.evaluate("() => document.querySelector('[aria-current=\"true\"][data-id]')?.dataset.id ?? null")
    assert sid, "no session opened"
    frames = [
        ("mod.list", MODS),
        ("mod.ui", {"mod": "demo", "component": "Pane", "requestId": "plan", "surface": "desktop", "props": {"title": "Modernization plan"}, "tree": PANE}),
        ("mod.ui", {"mod": "calls", "component": "Pane", "requestId": "calls", "surface": "desktop", "props": {"title": "Tool calls"}, "tree": SECOND}),
        ("mod.ui", {"mod": "demo", "component": "AbovePrompt", "requestId": sid, "session": sid, "surface": "desktop", "props": {}, "tree": BAND}),
        ("mod.status", {"mod": "turn-timer", "text": "last turn 41s"}),
        ("mod.toast", {"mod": "demo", "text": "Step 3 finished", "timeoutMs": 1500, "session": sid}),
    ]
    page.evaluate("async (fr) => { const m = await import('/js/mods.js'); for (const [t, d] of fr) m.onModFrame(t, d); }", frames)
    page.locator(".mods-pane").first.wait_for(timeout=5000)
    page.wait_for_timeout(300)
    return page, sid


def no_overflow(page):
    return page.evaluate("() => document.documentElement.scrollWidth <= window.innerWidth + 1")


@pytest.mark.parametrize("width", [1600, 800])
@pytest.mark.parametrize("theme", ["light", "dark"])
def test_the_pane_band_status_and_toast_draw_in_the_apps_own_frame(browser, width, theme):
    page, _ = page_with_mods(browser, width, theme)
    PROOF.mkdir(parents=True, exist_ok=True)
    page.screenshot(path=str(PROOF / f"mods-{width}-{theme}.png"))
    page.locator(".mods-panes").screenshot(path=str(PROOF / f"mods-pane-{width}-{theme}.png"))
    page.locator("#composer").screenshot(path=str(PROOF / f"mods-composer-{width}-{theme}.png"))
    assert no_overflow(page)
    # Two panes, 12 px apart, each with the column's expand and close.
    cards = page.locator(".mods-pane")
    assert cards.count() == 2
    first, second = cards.nth(0).bounding_box(), cards.nth(1).bounding_box()
    assert round(second["y"] - (first["y"] + first["height"])) == 12
    for i in range(2):
        header = cards.nth(i).locator(".panel-header")
        assert header.locator("button[aria-label^='Expand']").count() == 1
        assert header.locator(".panel-close").count() == 1
    # The band and the status inside the composer's gutters.
    composer = page.locator("#composer").bounding_box()
    for sel in (".mods-band", ".mods-status"):
        b = page.locator(sel).bounding_box()
        assert round(b["x"] - composer["x"]) == 16, sel
        assert round((composer["x"] + composer["width"]) - (b["x"] + b["width"])) == 16, sel
    # Markdown through the transcript's renderer: no raw marks.
    md = page.locator(".mods-markdown")
    shown = md.inner_text()
    for mark in ("##", "**", "`", "]("):
        assert mark not in shown, mark
    assert md.locator("h2").count() == 1 and md.locator("li").count() == 2
    assert md.locator("code").count() == 1 and md.locator("a").count() == 1
    # An Input and a Select of one height, their labels above.
    heights = [page.locator(sel).bounding_box()["height"] for sel in (".mods-input .mods-field", ".mods-select .mods-field")]
    assert heights[0] == heights[1], heights
    # The toast goes after its timeoutMs.
    assert page.locator(".notice-item", has_text="Step 3 finished").count() == 1
    page.wait_for_timeout(1800)
    assert page.locator(".notice-item", has_text="Step 3 finished").count() == 0
    assert not page.errors, page.errors
    page.close()


def test_the_close_control_is_the_persons_close(browser):
    page, _ = page_with_mods(browser, 1600, "light")
    page.locator(".mods-pane[data-pane='calls'] .panel-close").click()
    page.wait_for_timeout(200)
    assert ("/mods/calls/ui/close", {"id": "calls"}) in page.posts
    page.close()


@pytest.mark.parametrize("width", [1600, 800])
@pytest.mark.parametrize("theme", ["light", "dark"])
def test_settings_mods_says_a_failed_mod_failed(browser, width, theme):
    page, _ = page_with_mods(browser, width, theme)
    page.keyboard.press("Control+,")
    page.locator(".settings-nav-row", has_text="Mods").first.click()
    page.locator(".mods-card").first.wait_for(timeout=8000)
    page.screenshot(path=str(PROOF / f"settings-mods-{width}-{theme}.png"))
    assert no_overflow(page)
    broken = page.locator(".mods-card[data-mod='broken-mod']")
    state = broken.locator(".mods-state")
    assert state.inner_text() == "Failed to load"
    assert "is-failed" in state.get_attribute("class")
    reason = broken.locator(".settings-note.is-error").inner_text()
    assert reason == "SyntaxError: unexpected token at register.ts:12"
    assert broken.locator(".mods-scope").inner_text() == "Development folder"
    buttons = page.locator(".mods-card[data-mod='code-modernization'] .settings-card-actions button")
    a, b = buttons.nth(0).bounding_box(), buttons.nth(1).bounding_box()
    assert round(b["x"] - (a["x"] + a["width"])) == 8
    page.close()
