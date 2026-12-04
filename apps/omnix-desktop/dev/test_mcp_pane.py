"""The MCP pane from the user's side: Settings > MCP servers draws each
server's name, scope badge, transport, state in words with its reason and
tool count, offers Approve only to a project server waiting for approval
and Reconnect to one that can start, says servers run outside the sandbox
and that OAuth is not supported; a transcript row of an MCP tool heads with
its server as a chip and the bare tool name, the full name on hover. Both
themes at 1600 and 800 px are shot (to MCP_PANE_PROOF when set, else a
temporary folder) and checked for horizontal overflow. Against
fake_server.py (its fake_settings.py plays `/mcp`) and the real ui/ in
Chromium.

Run: python -m pytest dev/test_mcp_pane.py (from apps/omnix-desktop).
"""
import itertools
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
API_PORT = 31657
UI_PORT = 8657
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
FOLDERS = itertools.count()


def call(method, path, body=None):
    req = urllib.request.Request(
        f"{API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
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
    call("POST", "/dev/settings-reset", {})
    with playwright.sync_playwright() as p:
        b = p.chromium.launch()
        yield b
        b.close()


def session(cwd=None, items=None):
    """A finished session in a folder of its own, with `items` as its log."""
    cwd = cwd or f"C:/work/mcp-{next(FOLDERS)}"
    sid = call("POST", "/sessions", {"capability": "default", "cwd": cwd})["id"]
    items = items or [
        {"item": "user", "data": {"text": "List the servers"}},
        {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
    ]
    call("POST", "/dev/publish", {"session": sid, "items": items})
    return sid, cwd


def open_session(page, sid):
    page.goto(UI)
    page.locator(f"[data-id='{sid}']").first.click()
    page.locator(f"[data-id='{sid}'][aria-current='true']").first.wait_for(timeout=8000)
    page.locator(".user-turn").first.wait_for(timeout=8000)


def open_mcp(page):
    page.keyboard.press("Control+,")
    page.locator(".settings-nav-row", has_text="MCP servers").first.click()
    page.locator(".settings-content h2", has_text="MCP servers").wait_for()
    page.locator(".mcp-server").first.wait_for(timeout=8000)


def card(page, name):
    return page.locator(f".mcp-server[data-server='{name}']")


def test_each_server_reads_its_scope_transport_state_reason_and_actions(browser):
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    sid, cwd = session()
    open_session(page, sid)
    open_mcp(page)
    content = page.locator(".settings-content").inner_text()
    assert "outside the session's sandbox" in content
    assert "does not support OAuth yet" in content
    assert "{" not in content, "no raw JSON"
    assert cwd in content
    expected = {
        "fake": ("Project", "stdio", "Waiting for your approval", ["Approve this folder's servers (fake)"]),
        "off": ("Project", "stdio", "Disabled", []),
        "quiet": ("User", "stdio", "Idle, closed after 10 minutes unused; the next call starts it, 4 tools", ["Reconnect quiet"]),
        "github": ("User", "HTTP", "Connected, 12 tools", ["Reconnect github"]),
        "docs": ("Local", "stdio", "Failed", ["Reconnect docs"]),
        "linear": ("User", "HTTP", "Needs authentication", ["Reconnect linear"]),
        "legacy": ("User", "sse", "Not supported", []),
    }
    for name, (scope, transport, state, buttons) in expected.items():
        c = card(page, name)
        assert c.locator(".mcp-server-name").inner_text() == name
        assert c.locator(".mcp-scope").inner_text() == scope
        assert c.locator(".mcp-transport").inner_text() == transport
        assert c.locator("[data-state] .row-value").inner_text() == state
        labels = [b.get_attribute("aria-label") for b in c.locator("button").all()]
        assert labels == buttons, name
    assert "npx: command not found" in card(page, "docs").inner_text()
    reason = card(page, "docs").locator(".settings-note")
    assert "is-error" in reason.get_attribute("class")
    assert "Omnix does not support OAuth yet" in card(page, "linear").inner_text()
    assert "disabled in settings" in card(page, "off").inner_text()
    # Said before the click: approving is for the whole folder.
    assert "every server in this folder's .mcp.json" in card(page, "fake").inner_text()
    assert "mcp_env_allow" in card(page, "fake").inner_text()
    # An idle server is neutral: no error ink.
    assert card(page, "quiet").locator(".settings-note.is-error").count() == 0
    assert card(page, "fake").get_by_role("button").inner_text() == "Approve this folder's servers"


def test_an_idle_row_with_no_kept_count_reads_no_count(browser):
    """A forgotten folder's row for a server added or
    changed since has no `tools`; it reads its state alone, never `0 tools`."""
    page = browser.new_page()
    page.goto(UI)
    texts = page.evaluate(
        """async () => {
          const { stateText } = await import('./js/settings-mcp.js');
          return [stateText({ state: 'idle' }), stateText({ state: 'idle', tools: 4 })];
        }"""
    )
    assert texts == [
        "Idle, closed after 10 minutes unused; the next call starts it",
        "Idle, closed after 10 minutes unused; the next call starts it, 4 tools",
    ]


def test_slash_mcp_opens_the_pane(browser):
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    sid, _ = session()
    open_session(page, sid)
    page.locator("#composer textarea").fill("/mcp")
    page.locator(".slash-row", has_text="/mcp").wait_for()
    page.keyboard.press("Enter")
    page.locator(".settings-content h2", has_text="MCP servers").wait_for()
    page.locator(".mcp-server").first.wait_for(timeout=8000)


def test_approve_trusts_the_project_server_and_the_pane_draws_it_connected(browser):
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    sid, cwd = session()
    open_session(page, sid)
    open_mcp(page)
    card(page, "fake").get_by_role("button", name="Approve this folder's servers (fake)").click()
    page.wait_for_function(
        "document.querySelector(\".mcp-server[data-server='fake'] [data-state] .row-value\")"
        "?.textContent === 'Connected, 3 tools'"
    )
    assert "Approved fake: Connected, 3 tools." in page.locator(".mcp-servers").inner_text()
    assert card(page, "fake").locator("button").count() == 1
    calls = call("POST", "/dev/settings-reset", {})["calls"]
    assert {"route": "/mcp/fake/approve", "cwd": cwd} in calls


def test_an_mcp_tool_row_heads_with_its_server_chip_and_the_bare_name(browser):
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    items = [
        {"item": "user", "data": {"text": "Echo hi"}},
        {"item": "tool.call", "data": {"id": "c1", "name": "mcp__fake__echo", "input": {"text": "hi"}}},
        {"item": "tool.result", "data": {"id": "c1", "name": "mcp__fake__echo", "is_error": False, "content": "hi"}},
        {"item": "tool.call", "data": {"id": "c2", "name": "mcp__omnix__read_file", "input": {"path": "a.txt"}}},
        {"item": "tool.result", "data": {"id": "c2", "name": "mcp__omnix__read_file", "is_error": False, "content": "x"}},
        {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "It said hi."}]}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
    ]
    sid, _ = session(items=items)
    open_session(page, sid)
    page.locator(".activity-summary-line, .tool-card").first.wait_for(timeout=8000)
    # Open any folded streak so the cards are drawn on screen.
    for summary in page.locator(".activity-summary-line[aria-expanded='false']").all():
        summary.click()
    chips = page.locator(".tool-card-server")
    chips.first.wait_for(timeout=8000)
    assert chips.count() == 1, "the bridge's own tools carry no chip"
    header = chips.first.locator("xpath=..")
    assert chips.first.inner_text() == "fake"
    name = header.locator(".tool-card-name")
    assert name.inner_text() == "echo"
    assert name.get_attribute("title") == "mcp__fake__echo"


@pytest.mark.parametrize("theme", ["light", "dark"])
@pytest.mark.parametrize("width", [1600, 800])
def test_the_pane_and_the_row_fit_both_themes_and_widths(browser, theme, width):
    out = Path(os.environ.get("MCP_PANE_PROOF") or tempfile.mkdtemp(prefix="mcp-pane-"))
    out.mkdir(parents=True, exist_ok=True)
    page = browser.new_page(viewport={"width": width, "height": 1000}, color_scheme=theme)
    items = [
        {"item": "user", "data": {"text": "Echo hi through the fake server"}},
        {"item": "tool.call", "data": {"id": "c1", "name": "mcp__fake__echo", "input": {"text": "hi"}}},
        {"item": "tool.result", "data": {"id": "c1", "name": "mcp__fake__echo", "is_error": False, "content": "hi"}},
        {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "The server said hi."}]}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
    ]
    sid, _ = session(items=items)
    open_session(page, sid)
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    for summary in page.locator(".activity-summary-line[aria-expanded='false']").all():
        summary.click()
    page.locator(".tool-card-server").first.wait_for(timeout=8000)
    page.wait_for_timeout(300)
    page.screenshot(path=str(out / f"mcp-row-{theme}-{width}.png"))
    chip = page.locator(".tool-card-server").first
    colors = chip.evaluate("e => [getComputedStyle(e).color, getComputedStyle(e).backgroundColor]")
    assert colors[0] != colors[1]
    open_mcp(page)
    page.wait_for_timeout(300)
    page.screenshot(path=str(out / f"mcp-pane-{theme}-{width}.png"), full_page=True)
    overflow = page.evaluate("document.documentElement.scrollWidth - document.documentElement.clientWidth")
    assert overflow <= 0, f"the page scrolls sideways by {overflow}px"
    for c in page.locator(".mcp-server").all():
        box = c.bounding_box()
        assert box["x"] + box["width"] <= width, "a card runs past the window"
