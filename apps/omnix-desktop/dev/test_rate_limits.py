"""From the user's side: the account row and rate limits,
against the real fake_server.py and the real ui/ in Chromium.

The sidebar footer's account row shows the rail mark (never the
provider's), "Omnix" and the plan GET /account reports ("Max" for a claude_code `plan: "max"`), or "API"
for an API key provider. A session whose row carries a `rate_limits` entry
near or at its limit shows a quiet banner above the composer ("Usage limit
reached, resets at 14:30" once hit), gone once the limit reads `allowed`
again, and the context ring's tooltip carries the same reset.

fake_server.py serves GET /account and two dev-only routes this test drives
(no real contract route, like /launch-config): POST /dev/account `{providers}`
replaces what GET /account answers, and POST /dev/rate_limit `{session, data}`
logs a `rate_limit` item with that data on that session (after a route and a
usage item, as inside a real turn, when the session has logged no usage) and
republishes its row, whose `rate_limits` keeps the latest item per provider.
The test opens a session of its own, in its own project group, since the
fixture's first session sits under its group's "Show more".

Run: python -m pytest dev/test_rate_limits.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import json
import subprocess
import sys
import time
import urllib.request
from datetime import datetime, timedelta
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31564
UI_PORT = 8564
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/limits"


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


def at_1430():
    """Unix seconds of the next 14:30, local time: the browser runs in the
    same zone as this process, so the page reads it back as 14:30. A reset
    already past reads as lifted, so after 14:30 it is tomorrow's."""
    now = datetime.now()
    at = now.replace(hour=14, minute=30, second=0, microsecond=0)
    if at <= now:
        at += timedelta(days=1)
    return int(at.timestamp())


def limit(sid, status, **extra):
    return {
        "session": sid,
        "data": {"provider": "claude_code", "window": "five_hour", "resets_at": at_1430(),
                 "status": status, **extra},
    }


def test_the_account_row_shows_the_rail_mark_omnix_and_the_plan_or_api(page):
    call("POST", "/dev/account", {"providers": [
        {"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True},
    ]})
    page.goto(UI)
    row = page.locator(".sidebar-footer")
    row.wait_for()
    assert row.locator("svg.rail-mark").count() == 1
    assert row.locator("svg.provider-mark").count() == 0, "no vendor mark in Omnix's footer"
    text = row.inner_text()
    assert text.replace("\n", "").startswith("Omnix \u00b7 Max"), text
    # The account fetch can redraw the footer between two reads, so a box
    # read mid-redraw is None: measure both in one poll, bounded.
    for _ in range(50):
        name = row.locator(".footer-name").bounding_box()
        plan = row.locator(".footer-plan").bounding_box()
        if name and plan:
            break
        page.wait_for_timeout(100)
    assert name and plan, (name, plan)
    assert abs(name["y"] + name["height"] - plan["y"] - plan["height"]) < 3, (name, plan)

    call("POST", "/dev/account", {"providers": [
        {"id": "anthropic", "kind": "api", "logged_in": True},
    ]})
    page.reload()
    row.wait_for()
    assert row.locator("svg.rail-mark").count() == 1
    assert row.locator("svg.provider-mark").count() == 0, "no vendor mark in Omnix's footer"
    text = row.inner_text()
    assert "Omnix" in text and "API" in text and "Max" not in text, text


def test_the_account_row_follows_a_login_on_window_focus(page):
    call("POST", "/dev/account", {"providers": [
        {"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True},
    ]})
    page.goto(UI)
    row = page.locator(".sidebar-footer")
    page.locator(".footer-plan").filter(has_text="Max").wait_for()
    call("POST", "/dev/account", {"providers": [
        {"id": "anthropic", "kind": "api", "logged_in": True},
    ]})
    page.wait_for_timeout(5500)
    # A focus redraws only the footer: a row node from before it survives.
    page.evaluate("""() => {
        document.querySelector('.session-row').dataset.probe = '1';
        window.dispatchEvent(new Event('focus'));
    }""")
    page.locator(".footer-plan").filter(has_text="API").wait_for(timeout=5000)
    assert "Max" not in row.inner_text()
    assert page.locator(".session-row[data-probe='1']").count() == 1


def test_a_limit_banner_sits_above_the_composer_and_the_ring_says_when_it_resets(page):
    call("POST", "/dev/account", {"providers": [
        {"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True},
    ]})
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    banner = page.get_by_role("status").filter(has_text="resets at 14:30")
    assert banner.count() == 0

    call("POST", "/dev/rate_limit", limit(sid, "warning", utilization=0.98))
    banner.wait_for()
    assert "reached" not in banner.inner_text()
    ring = page.locator(".usage-chip")
    ring.wait_for()
    assert "14:30" in (ring.get_attribute("title") or ""), ring.get_attribute("title")

    call("POST", "/dev/rate_limit", limit(sid, "rejected", utilization=1.0))
    page.get_by_role("status").filter(
        has_text="Usage limit reached, resets at 14:30"
    ).wait_for()
    box = banner.bounding_box()
    field = page.get_by_role("textbox", name="Message").bounding_box()
    assert box["y"] + box["height"] <= field["y"], (box, field)

    call("POST", "/dev/rate_limit", limit(sid, "allowed", utilization=0.1))
    banner.wait_for(state="detached", timeout=5000)


def test_the_banner_shows_the_limit_closest_to_its_cap_and_an_api_hit_as_a_rate_limit(page):
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    near = limit(sid, "warning", utilization=0.91)
    near["data"]["provider"] = "codex"
    call("POST", "/dev/rate_limit", near)
    call("POST", "/dev/rate_limit", limit(sid, "warning", utilization=0.99))
    page.get_by_role("status").filter(has_text="(99% used)").wait_for()

    hit = limit(sid, "rejected")
    hit["data"]["provider"] = "local"
    hit["data"]["window"] = "requests"
    call("POST", "/dev/rate_limit", hit)
    page.get_by_role("status").filter(has_text="Rate limit reached, resets at 14:30").wait_for()


def open_new_session(page):
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    return sid


def test_an_api_warning_names_a_rate_limit(page):
    sid = open_new_session(page)
    near = limit(sid, "warning", utilization=0.95)
    near["data"]["provider"] = "openai"
    near["data"]["window"] = "tokens"
    call("POST", "/dev/rate_limit", near)
    page.get_by_role("status").filter(has_text="Approaching rate limit (95% used)").wait_for()


def test_the_banner_text_starts_where_the_placeholder_does(page):
    sid = open_new_session(page)
    call("POST", "/dev/rate_limit", limit(sid, "warning", utilization=0.95))
    page.get_by_role("status").filter(has_text="Approaching usage limit").wait_for()
    # Measured once the banner and the field hold still: the banner's
    # entrance and the composer's own resize moved both for a frame or two,
    # which made a single early reading flaky.
    offsets = page.evaluate("""() => new Promise((done) => {
        const measure = () => {
            const r = document.createRange();
            r.selectNodeContents(document.querySelector('.limit-banner'));
            const f = document.querySelector('[aria-label="Message"]');
            const cs = getComputedStyle(f);
            return [r.getBoundingClientRect().left,
                    f.getBoundingClientRect().left + parseFloat(cs.borderLeftWidth) + parseFloat(cs.paddingLeft)];
        };
        let last = null, still = 0, frames = 0;
        const tick = () => {
            const now = measure();
            still = last && now[0] === last[0] && now[1] === last[1] ? still + 1 : 0;
            last = now;
            if (still >= 5 || ++frames > 180) done(now);
            else requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
    })""")
    text_x, field_x = offsets
    assert abs(text_x - field_x) <= 2, (text_x, field_x)


def test_the_ring_lists_every_window_the_cli_reported(page):
    sid = open_new_session(page)
    call("POST", "/dev/rate_limit", limit(
        sid, "allowed", utilization=0.04, windows={"five_hour": 0.04, "seven_day": 0.29}))
    ring = page.locator(".usage-chip")
    ring.wait_for()
    page.wait_for_function(
        "() => (document.querySelector('.usage-chip').title || '').includes('Weekly limit 29% used')")
    assert "5-hour limit 4% used" in ring.get_attribute("title")
