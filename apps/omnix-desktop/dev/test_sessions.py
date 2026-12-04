"""Sessions from the user's side, against the real fake_server.py and
the real ui/ in Chromium: the sidebar's search box and its hits, Pin and
Archive with the Archived section, the unread dot, the usage limit wait's
banner, the header's Usage table and the cache share beside the context
ring (`docs/omnix.md` 4.10).

fake_server.py answers GET /search, GET /sessions?archived=true, the flag,
read and continue routes and GET /sessions/{id}/usage with the real
routes' rules, and one dev-only route (no contract route, like
/dev/rate_limit): POST /dev/wait `{session, until}` starts a usage limit
wait on that session's running turn, logging `turn.waiting`. Each test
works in sessions of its own, under a project folder of its own.

Run: python -m pytest dev/test_sessions.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import json
import subprocess
import sys
import time
import urllib.request
import uuid
from datetime import datetime
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31661
UI_PORT = 8661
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


def project():
    """A folder no other test's sessions sit in, so its group shows them
    all, newest first, above every fixture's."""
    return f"C:/work/sessions-{uuid.uuid4().hex[:6]}"


def new_session(cwd):
    return call("POST", "/sessions", {"capability": "default", "cwd": cwd})["id"]


def publish(sid, items):
    return call("POST", "/dev/publish", {"session": sid, "items": items})["last"]


def turn(text, reply, extra=()):
    return [
        {"item": "user", "data": {"text": text}},
        *extra,
        {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": reply}]}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1790000000"}},
    ]


def open_row(page, sid):
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")


def test_a_search_lists_its_hits_by_session_and_a_hit_opens_its_item(page):
    cwd = project()
    a, b = new_session(cwd), new_session(cwd)
    word = f"zeb{uuid.uuid4().hex[:6]}"
    filler = [item for n in range(30) for item in turn(f"filler message {n}", f"filler reply {n}")]
    publish(a, turn(f"find the {word} bug", "looking", [
        {"item": "tool.call", "data": {"id": "c1", "name": "grep_files", "input": {"pattern": word}}},
        {"item": "tool.result", "data": {"id": "c1", "name": "grep_files", "is_error": False,
                                          "content": f"src/lib.rs:4: {word} lives here"}},
    ]) + filler)
    publish(b, turn(f"another {word} note", "noted"))
    page.goto(UI)
    box = page.get_by_role("searchbox", name="Search every session")
    box.wait_for()
    # Ctrl+F while the sidebar has focus goes to the box.
    page.locator(".session-row").first.focus()
    page.keyboard.press("Control+f")
    assert page.evaluate("document.activeElement.classList.contains('sidebar-search-input')")
    page.keyboard.type(word)
    page.locator(".search-group").first.wait_for()
    groups = page.locator(".search-group")
    assert groups.count() == 2, page.locator(".search-results").inner_text()
    assert not page.locator(".sidebar-projects").is_visible(), "the hits stand in for the projects"
    hits_a = page.locator(f".search-hit[data-session='{a}']")
    assert hits_a.count() >= 2, page.locator(".search-results").inner_text()
    mark = hits_a.first.locator("mark")
    assert mark.first.inner_text().lower().startswith("zeb")
    # The hit in the call's result opens the session scrolled to it, past
    # the thirty turns after it that the replay draws first.
    result = page.locator(f".search-hit[data-session='{a}']").filter(has_text="Result")
    seq = int(result.get_attribute("data-seq"))
    result.click()
    # The hits stay up for the next one; the row is selected behind them.
    page.wait_for_selector(f".session-row[data-id='{a}'][aria-current='true']", state="attached")
    target = page.locator(".search-target")
    target.wait_for()
    assert int(target.get_attribute("data-seq")) <= seq
    assert target.is_visible()
    in_view = page.evaluate("""() => {
        const t = document.querySelector('.search-target').getBoundingClientRect();
        const c = document.getElementById('transcript').getBoundingClientRect();
        return t.bottom > c.top && t.top < c.bottom;
    }""")
    assert in_view, "the hit's line is on screen"
    # Escape clears the box and brings the projects back.
    box.focus()
    page.keyboard.press("Escape")
    page.locator(".sidebar-projects").wait_for(state="visible")
    assert box.input_value() == ""


def test_an_answer_for_an_older_query_never_replaces_the_newer_one(page):
    page.goto(UI)
    page.get_by_role("searchbox", name="Search every session").wait_for()
    shown = page.evaluate("""async () => {
        const { SessionSearch } = await import('./js/search.js');
        let release;
        const slow = new Promise((r) => (release = r));
        const s = new SessionSearch({
            search: (q) => (q === 'old' ? slow : Promise.resolve({ hits: [{ session: 'n', title: 'New', seq: 1, kind: 'user', snippet: 'new words' }] })),
        });
        document.body.appendChild(s.el);
        s.input.value = 'old';
        s.changed();
        await new Promise((r) => setTimeout(r, 260));
        s.input.value = 'new';
        s.changed();
        await new Promise((r) => setTimeout(r, 260));
        release({ hits: [{ session: 'o', title: 'Old', seq: 1, kind: 'user', snippet: 'old words' }] });
        await new Promise((r) => setTimeout(r, 50));
        return s.results.innerText;
    }""")
    assert "New" in shown and "Old" not in shown, shown


def test_the_search_box_has_one_focus_mark_and_a_match_one_emphasis(page):
    # A border, not a border and a ring; the
    # matched word bold, not bold, underlined and gold.
    page.goto(UI)
    box = page.get_by_role("searchbox", name="Search every session")
    box.wait_for()
    box.focus()
    style = page.evaluate("""() => {
        const s = getComputedStyle(document.querySelector('.sidebar-search-input'));
        return [s.boxShadow, s.outlineStyle];
    }""")
    assert style == ["none", "none"], style
    mark = page.evaluate("""async () => {
        const { markMatches } = await import('./js/search.js');
        const p = document.createElement('span');
        p.className = 'search-hit-snippet';
        p.appendChild(markMatches('deploy now', 'deploy'));
        document.querySelector('.search-results').hidden = false;
        document.querySelector('.search-results').appendChild(p);
        const s = getComputedStyle(p.querySelector('mark'));
        return [s.fontWeight, s.textDecorationLine];
    }""")
    assert mark == ["600", "none"], mark


def test_an_answer_naming_dropped_items_ends_its_hits_with_a_note(page):
    # The 2 MB cap drops a long session's oldest items; the
    # answer's oldest_indexed names them and the hits say so.
    page.goto(UI)
    page.get_by_role("searchbox", name="Search every session").wait_for()
    shown = page.evaluate("""async () => {
        const { SessionSearch } = await import('./js/search.js');
        const hit = { session: 'n', title: 'New', seq: 9, kind: 'user', snippet: 'new words' };
        const s = new SessionSearch({
            search: (q) => Promise.resolve(q === 'full'
                ? { hits: [hit], oldest_indexed: { n: 40, m: 7 } }
                : { hits: [hit], oldest_indexed: {} }),
        });
        document.body.appendChild(s.el);
        s.input.value = 'full';
        s.changed();
        await new Promise((r) => setTimeout(r, 260));
        const full = s.results.innerText;
        s.input.value = 'whole';
        s.changed();
        await new Promise((r) => setTimeout(r, 260));
        return [full, s.results.innerText];
    }""")
    assert "Older items of 2 sessions are not indexed" in shown[0], shown
    assert "not indexed" not in shown[1], shown


def test_pin_and_archive_from_the_row_menu_and_the_archived_section(page):
    cwd = project()
    older, newer = new_session(cwd), new_session(cwd)
    publish(older, turn("the older one", "ok"))
    publish(newer, turn("the newer one", "ok"))
    page.goto(UI)
    page.locator(f".session-row[data-id='{older}']").wait_for()
    group = page.locator(".project-group").filter(has=page.locator(f".session-row[data-id='{older}']"))
    ids = lambda: [e.get_attribute("data-id") for e in group.locator(".session-row").all()]
    assert ids()[:2] == [newer, older]

    page.click(f".session-row[data-id='{older}']", button="right")
    page.get_by_role("menuitem", name="Pin").click()
    page.wait_for_function(
        f"() => document.querySelector(\".session-row[data-id='{older}'] .pin-glyph:not([hidden])\")")
    assert ids()[:2] == [older, newer], "a pinned row sorts first in its project"

    page.click(f".session-row[data-id='{older}']", button="right")
    names = page.get_by_role("menuitem").all_inner_texts()
    assert "Unpin" in names and "Archive" in names
    assert names[-1].startswith("Delete"), names
    page.get_by_role("menuitem", name="Archive").click()
    toggle = page.locator(".archived-toggle")
    toggle.wait_for()
    assert "Archived (1)" in toggle.inner_text()
    assert toggle.get_attribute("aria-expanded") == "false"
    assert older not in ids()
    toggle.click()
    page.locator(f".archived-rows .session-row[data-id='{older}']").wait_for()
    # It leaves the default list and is listed by the archived query.
    assert all(r["id"] != older for r in call("GET", "/sessions"))
    assert any(r["id"] == older for r in call("GET", "/sessions?archived=true"))
    page.click(f".archived-rows .session-row[data-id='{older}']", button="right")
    page.get_by_role("menuitem", name="Unarchive").click()
    page.wait_for_function(
        f"() => document.querySelector(\".project-group .session-row[data-id='{older}']\")")
    assert page.locator(".archived-toggle").count() == 0


def test_an_unread_row_shows_a_dot_until_its_transcript_foot_shows(page):
    cwd = project()
    watched, other = new_session(cwd), new_session(cwd)
    page.goto(UI)
    open_row(page, watched)
    dot = page.locator(f".session-row[data-id='{other}'] .unread-dot")
    dot.wait_for(state="attached")
    assert not dot.is_visible(), "a session with nothing ended reads as read"
    publish(other, turn("work while away", "finished"))
    dot.wait_for(state="visible")
    assert dot.get_attribute("aria-label") == "Unread"
    # The dot's column is kept on every row, so a read row's
    # title starts where an unread one's does.
    lefts = page.evaluate(f"""() => [
        document.querySelector(".session-row[data-id='{watched}'] .title").getBoundingClientRect().left,
        document.querySelector(".session-row[data-id='{other}'] .title").getBoundingClientRect().left]""")
    assert lefts[0] == lefts[1], lefts
    open_row(page, other)
    dot.wait_for(state="hidden", timeout=5000)
    assert call("GET", "/sessions") and next(
        r for r in call("GET", "/sessions") if r["id"] == other)["unread"] is False
    # The open session's next end is read at once: its foot shows.
    publish(other, turn("again", "done again"))
    page.wait_for_timeout(800)
    assert not dot.is_visible()


def test_a_waiting_turn_shows_its_banner_with_the_time_and_the_wait_controls(page):
    cwd = project()
    sid = new_session(cwd)
    page.goto(UI)
    open_row(page, sid)
    publish(sid, [{"item": "user", "data": {"text": "a long job"}}])
    until = int(time.time()) + 2 * 3600 + 5 * 60 + 30
    call("POST", "/dev/wait", {"session": sid, "until": until})
    banner = page.locator(".wait-banner")
    banner.wait_for(state="visible")
    hhmm = datetime.fromtimestamp(until).strftime("%H:%M")
    text = banner.inner_text()
    assert f"Waiting for the usage limit to reset at {hhmm} (in 2h 5m)" in text, text
    for label in ("Wait", "Try now", "Stop"):
        assert banner.get_by_role("button", name=label).is_visible(), label
    box = banner.bounding_box()
    field = page.get_by_role("textbox", name="Message").bounding_box()
    assert box["y"] + box["height"] <= field["y"], (box, field)
    assert page.locator(f".session-row[data-id='{sid}'] .state-glyph").get_attribute("title") == (
        "Waiting for the usage limit")
    # Wait folds the banner to its line.
    banner.get_by_role("button", name="Wait").click()
    assert not banner.get_by_role("button", name="Try now").is_visible()
    assert banner.is_visible()
    # Try now ends the wait: the server logs `turn.resumed` and the row
    # stops waiting, which takes the banner away.
    call("POST", "/dev/wait", {"session": sid, "until": until + 60})
    banner.get_by_role("button", name="Try now").wait_for(state="visible")
    banner.get_by_role("button", name="Try now").click()
    banner.wait_for(state="hidden", timeout=5000)
    log = call("GET", f"/sessions/{sid}")
    assert any(i.get("item") == "turn.resumed" and i["data"] == {"by": "continue"} for i in log)


def test_stop_on_the_banner_ends_the_waiting_turn(page):
    sid = new_session(project())
    page.goto(UI)
    open_row(page, sid)
    publish(sid, [{"item": "user", "data": {"text": "a long job"}}])
    call("POST", "/dev/wait", {"session": sid, "until": int(time.time()) + 600})
    banner = page.locator(".wait-banner")
    banner.wait_for(state="visible")
    banner.get_by_role("button", name="Stop").click()
    banner.wait_for(state="hidden", timeout=5000)
    log = call("GET", f"/sessions/{sid}")
    assert log[-1]["item"] == "turn.done" and log[-1]["data"]["stop"]["reason"] == "aborted", log[-1]


def test_the_title_menu_opens_the_usage_table_and_the_cache_share_shows(page):
    sid = new_session(project())
    publish(sid, [
        {"item": "user", "data": {"text": "count it"}},
        {"item": "route", "data": {"provider": "anthropic", "model": "claude-sonnet-5", "skipped": []}},
        {"item": "usage", "data": {"input": 100, "output": 20, "cache_read": 300, "cache_write": 100,
                                    "reasoning": 0, "cost_usd": 0.0123}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1790000000"}},
    ])
    page.goto(UI)
    open_row(page, sid)
    cache = page.locator(".cache-hit")
    cache.wait_for(state="visible")
    assert cache.inner_text() == "cache 60% hit"
    page.locator(".title-chevron").click()
    page.get_by_role("menuitem", name="Usage").click()
    dialog = page.get_by_role("dialog", name="Usage of count it")
    dialog.wait_for()
    assert "cache 60% hit" in dialog.inner_text()
    table = dialog.locator("table.usage-table")
    assert table.locator("caption").inner_text() == "By model"
    assert "claude-sonnet-5" in table.inner_text()
    page.keyboard.press("Escape")
    dialog.wait_for(state="detached")
