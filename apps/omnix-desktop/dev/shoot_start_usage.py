"""Proof screenshots for the usage panel on the empty session
screen, against fake_server.py and the real ui/ in Chromium at 1:1, in both
themes. Starts its own fake server and static server. Not part of the app or
its gates.

The fake gets sessions across varied days with unix second times, as the
real server writes them: several on one day, a child's spend, an archived
session, and rate limits on four providers. Every capture is the live panel.

Usage: python dev/shoot_start_usage.py (from apps/omnix-desktop). Output:
dev/screenshots/start_usage_{dark,light,narrow,short,off,fresh_dark,
fresh_light}.png. It fails if the panel covers the composer at 1200x640 or
700x700.
"""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT, UI_PORT, TOKEN = 31780, 8780, "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
DAY = 86400


def call(path, body):
    req = urllib.request.Request(
        f"{API}{path}", method="POST", data=json.dumps(body).encode(),
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req) as resp:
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


def seed():
    """Sessions at (days ago, hour, tokens, turns, model); returns the newest id."""
    now = int(time.time())
    plan = [
        (0, 3, 48210, 9, "claude-sonnet-5"), (0, 5, 12400, 3, "claude-sonnet-5"), (0, 9, 8100, 2, "gpt-5"),
        (1, 4, 20300, 5, "claude-sonnet-5"), (2, 4, 9700, 2, "gpt-5"), (2, 6, 15200, 4, "claude-sonnet-5"),
        (4, 3, 30100, 7, "claude-sonnet-5"), (7, 5, 6400, 2, "gpt-5"), (8, 3, 11800, 3, "claude-sonnet-5"),
        (8, 4, 22600, 6, "claude-sonnet-5"), (8, 7, 5200, 1, "gpt-5"), (8, 9, 17400, 4, "claude-sonnet-5"),
        (12, 3, 9300, 2, "claude-sonnet-5"), (15, 4, 14100, 3, "gpt-5"), (15, 8, 7700, 2, "claude-sonnet-5"),
        (20, 3, 26500, 8, "claude-sonnet-5"), (25, 5, 4100, 1, "gpt-5"),
    ]
    ids = []
    for ago, hours_ago, tokens, turns, model in plan:
        sid = call("/sessions", {"cwd": "C:/work/usage"})["id"]
        call("/dev/session", {"session": sid, "started_unix": now - ago * DAY - hours_ago * 3600,
                              "tokens": tokens, "turns": turns, "model": model})
        ids.append(sid)
    # A spawned child's spend counts toward Tokens, never Sessions.
    child = call("/sessions", {"cwd": "C:/work/usage"})["id"]
    call("/dev/session", {"session": child, "started_unix": now - 3 * 3600, "tokens": 777, "kind": "agent", "parent": ids[0]})
    # An archived session, 40 days back, only in All.
    old = call("/sessions", {"cwd": "C:/work/usage"})["id"]
    call("/dev/session", {"session": old, "started_unix": now - 40 * DAY, "tokens": 90000, "turns": 12, "model": "archived-model", "archived": True})
    soon = now + 90 * 60
    for data in (
        {"provider": "claude_code", "window": "five_hour", "utilization": 0.62, "resets_at": soon,
         "status": "allowed", "windows": {"five_hour": 0.62, "seven_day": 0.31}},
        {"provider": "anthropic", "window": "requests", "resets_at": soon - 3600 + 7200, "status": "rejected"},
        {"provider": "codex", "window": "five_hour", "utilization": 0.87, "resets_at": soon + 3 * DAY, "status": "warning"},
        {"provider": "openai", "window": "tokens", "status": "warning"},
    ):
        call("/dev/rate_limit", {"session": ids[0], "data": data})
    return ids[0]


def fits(page, name):
    """The panel stays above the composer, which stays clickable."""
    box = page.evaluate(
        """() => {
          const p = document.getElementById('start-usage').getBoundingClientRect();
          const c = document.getElementById('composer').getBoundingClientRect();
          const el = document.elementFromPoint(c.left + c.width / 2, c.top + c.height / 2);
          return { panelBottom: p.bottom, composerTop: c.top, hit: !!(el && el.closest('#composer')) };
        }"""
    )
    assert box["panelBottom"] <= box["composerTop"] - 12, (name, box)
    assert box["hit"], (name, box)


api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)])
ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                       "--directory", str(HERE.parent / "ui")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
try:
    wait_up(f"{API}/health")
    wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
    newest = seed()
    # A session the fake never drives: `/dev/session` marks its canned turn
    # started, so nothing is ever logged and it stays truly empty.
    fresh = call("/sessions", {"cwd": "C:/work/fresh"})["id"]
    call("/dev/session", {"session": fresh})
    out = HERE / "screenshots"
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            page = browser.new_page(viewport={"width": 1200, "height": 800})
            page.goto(UI)
            page.wait_for_selector("#sidebar [data-id]", timeout=5000)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            # A fresh session opened from the sidebar shows the panel too, and
            # still shows it a moment later (nothing is drawn into it).
            page.click(f"[data-id='{fresh}']")
            page.wait_for_selector("#start-usage:not([hidden])", timeout=5000)
            page.wait_for_timeout(800)
            assert page.evaluate("!document.getElementById('start-usage').hidden"), "fresh session lost its panel"
            page.screenshot(path=str(out / f"start_usage_fresh_{theme}.png"))
            page.keyboard.press("Control+w")
            page.wait_for_selector("#start-usage:not([hidden])", timeout=5000)
            page.wait_for_selector(".su-day-4", timeout=5000)
            page.wait_for_timeout(500)
            page.screenshot(path=str(out / f"start_usage_{theme}.png"))
            # The panel is before the composer in the tab order, and the mono
            # numbers keep 0 while the labels keep 0.01em.
            assert page.evaluate(
                "document.getElementById('start-usage').compareDocumentPosition(document.getElementById('composer')) & Node.DOCUMENT_POSITION_FOLLOWING"
            )
            spacing = page.evaluate(
                "[getComputedStyle(document.querySelector('.su-stat-value')).letterSpacing, getComputedStyle(document.querySelector('.su-pct')).letterSpacing, getComputedStyle(document.querySelector('.su-stat-label')).letterSpacing]"
            )
            assert spacing[0] in ("0px", "normal") and spacing[1] in ("0px", "normal") and spacing[2] not in ("0px", "normal"), spacing
            if theme == "dark":
                # A range press keeps focus on its button through a redraw.
                page.click(".su-range-button[data-range='7']")
                page.wait_for_timeout(200)
                assert page.evaluate("document.activeElement?.dataset?.range") == "7"
                # The archived session reaches the panel through the sidebar's own
                # rows (no read of its own): in the Models view over All time its
                # model, which no other row carries, is in the table.
                page.click(".su-view-button[data-view='models']")
                page.click(".su-range-button[data-range='all']")
                page.wait_for_function(
                    "[...document.querySelectorAll('.su-model-row')].some((r) => r.textContent.startsWith('Archived Model'))",
                    timeout=5000,
                )
                page.click(".su-range-button[data-range='30']")
                page.wait_for_function(
                    "![...document.querySelectorAll('.su-model-row')].some((r) => r.textContent.startsWith('Archived Model'))",
                    timeout=5000,
                )
                page.screenshot(path=str(out / "start_usage_models.png"))
                page.click(".su-view-button[data-view='overview']")
                for size, name in (((700, 800), "narrow"), ((1200, 640), "short"), ((700, 700), "short_narrow")):
                    page.set_viewport_size({"width": size[0], "height": size[1]})
                    page.wait_for_timeout(400)
                    if name != "narrow":
                        fits(page, name)
                    page.screenshot(path=str(out / f"start_usage_{name}.png"))
                page.set_viewport_size({"width": 1200, "height": 800})
            page.close()
        # The setting off: nothing is drawn on the empty screen.
        page = browser.new_page(viewport={"width": 1200, "height": 800})
        page.add_init_script("localStorage.setItem('omnix:start-usage', '0')")
        page.goto(UI)
        page.wait_for_selector("#sidebar [data-id]", timeout=5000)
        page.keyboard.press("Control+w")
        page.wait_for_timeout(500)
        assert page.evaluate("document.getElementById('start-usage').hidden")
        page.screenshot(path=str(out / "start_usage_off.png"))
        page.close()
        browser.close()
    print("done")
finally:
    for proc in (api, ui):
        proc.terminate()
        proc.wait(timeout=5)
