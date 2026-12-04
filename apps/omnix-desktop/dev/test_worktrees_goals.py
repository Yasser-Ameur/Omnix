"""Worktrees and goals from the user's side, against fake_server.py
(its `fake_worktrees.py`) and the real ui/ in Chromium: the new session form's
`Work in a new worktree` switch, the header's `Apply to <base>`, the delete
dialog's discard box, a child card's branch, files and answer, the goal bar
and its Stop, the loops strip, the composer's `/goal` and `/loop`, a goal or
loop turn's label, and a best of N's line and compare card with Apply.

Run: python -m pytest dev/test_worktrees_goals.py (from apps/omnix-desktop).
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
API_PORT = 31671
UI_PORT = 8671
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/goals-project"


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


def rows():
    return {r["id"]: r for r in call("GET", "/sessions")}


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


def quiet_session(title, worktree=False):
    """A session whose canned turn never runs (a publish marks it started)."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD, "worktree": worktree})["id"]
    call("POST", f"/sessions/{sid}/rename", {"title": title})
    call("POST", "/dev/publish", {"session": sid, "items": [
        {"item": "user", "data": {"text": f"{title} task"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
    ]})
    return sid


def open_session(page, sid):
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")


def test_the_new_session_form_offers_a_worktree_and_the_session_opens_in_it(page):
    anchor = quiet_session("Form anchor")
    open_session(page, anchor)
    before = set(rows())
    page.get_by_role("button", name="New session in goals-project").click()
    form = page.get_by_role("dialog", name="New session")
    form.wait_for()
    assert CWD in form.inner_text()
    switch = form.get_by_role("switch")
    switch.wait_for()
    assert not switch.is_checked(), "off by default"
    switch.check()
    form.get_by_role("button", name="Create").click()
    for _ in range(80):
        new = [r for r in rows().values() if r["id"] not in before]
        if new:
            break
        time.sleep(0.1)
    assert len(new) == 1 and new[0]["worktree"]["branch"] == f"omnix/{new[0]['id']}", new
    page.locator(f".session-row[data-id='{new[0]['id']}'][aria-current='true']").wait_for()
    page.locator(".apply-button", has_text="Apply to main").wait_for()
    # The worktree session sits in the project it came from, with its glyph.
    row = page.locator(f".session-row[data-id='{new[0]['id']}']")
    assert row.locator(".worktree-glyph").count() == 1
    assert page.get_by_role("button", name="New session in ses_").count() == 0, "no project of its own"


def test_escape_cancels_the_form_and_no_session_is_made(page):
    anchor = quiet_session("Cancel anchor")
    open_session(page, anchor)
    before = set(rows())
    page.get_by_role("button", name="New session in goals-project").click()
    page.get_by_role("dialog", name="New session").wait_for()
    page.keyboard.press("Escape")
    page.wait_for_timeout(300)
    assert page.get_by_role("dialog", name="New session").count() == 0
    assert set(rows()) == before


def test_apply_to_base_squashes_and_the_header_then_reads_applied(page):
    sid = quiet_session("Apply me", worktree=True)
    open_session(page, sid)
    button = page.locator(".apply-button", has_text="Apply to main")
    button.click()
    page.get_by_role("menuitem", name="Squash into main").click()
    page.locator(".apply-button", has_text="Applied to main").wait_for()
    assert rows()[sid]["worktree"]["applied"]["mode"] == "squash"
    page.get_by_text("Applied omnix/").first.wait_for()


def test_the_delete_dialog_keeps_or_discards_the_worktree(page):
    kept = quiet_session("Keep tree", worktree=True)
    gone = quiet_session("Drop tree", worktree=True)
    applied = quiet_session("Applied tree", worktree=True)
    call("POST", f"/sessions/{applied}/worktree/apply", {"mode": "merge"})
    open_session(page, kept)
    # An applied worktree may hold work done since, so its
    # dialog offers the box too.
    page.locator(f".session-row[data-id='{applied}']").click(button="right")
    page.get_by_role("menuitem", name="Delete").click()
    dialog = page.get_by_role("alertdialog")
    dialog.get_by_role("checkbox", name="Discard its worktree and branch").wait_for()
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")
    for sid, discard in ((kept, False), (gone, True)):
        page.locator(f".session-row[data-id='{sid}']").click(button="right")
        page.get_by_role("menuitem", name="Delete").click()
        dialog = page.get_by_role("alertdialog")
        box = dialog.get_by_role("checkbox", name="Discard its worktree and branch")
        box.wait_for()
        if discard:
            box.check()
        dialog.get_by_role("button", name="Delete").click()
        dialog.wait_for(state="detached")
        assert sid not in rows()
        if not discard:
            page.get_by_text(f"Kept the worktree {CWD}/.omnix/worktrees/{sid}").wait_for()


def test_a_child_card_names_its_branch_files_and_checked_answer(page):
    parent = quiet_session("Parent of a tree child")
    child = call("POST", "/dev/worktree_child", {"parent": parent, "title": "Tree child"})["id"]
    open_session(page, parent)
    content = {"child_id": child, "text": "done", "aborted": False, "branch": f"omnix/{child}",
               "changed_files": ["src/a.rs", "src/b.rs"], "output": {"ok": True}}
    call("POST", "/dev/publish", {"session": parent, "items": [
        {"item": "tool.call", "data": {"id": "done1", "name": "agent_done", "input": {"child_id": child}}},
        {"item": "tool.result", "data": {"id": "done1", "name": "agent_done", "is_error": False, "content": content}},
    ]})
    if not page.locator(".rightcol-open").count():
        page.locator(".titlebar-menu-item button", has_text="View").click()
        page.locator(".titlebar-dropdown-row", has_text="Toggle right column").click()
    # The child ended, so its card sits in the Done group, opened here.
    page.locator(".bg-done-row").click()
    card = page.locator(".bg-card", has_text="Tree child")
    card.locator(".bg-card-branch", has_text=f"omnix/{child} \u00b7 2 files changed").wait_for()
    card.locator(".bg-card-answer", has_text="Answer checked").wait_for()
    card.locator(".apply-button", has_text="Apply to main").wait_for()


def test_the_goal_bar_shows_its_round_and_stop_ends_it(page):
    sid = quiet_session("Goal bar")
    call("POST", f"/sessions/{sid}/goal", {"text": "every test passes", "round": 3})
    open_session(page, sid)
    bar = page.locator(".goal-bar")
    bar.wait_for()
    assert "every test passes" in bar.inner_text() and "Round 3 of 20" in bar.inner_text()
    bar.get_by_role("button", name="Stop the goal").click()
    page.locator(".goal-ended", has_text="Goal stopped: stopped by the user").wait_for()
    assert page.locator(".goal-bar").count() == 0
    assert rows()[sid]["goal"]["state"] == "stopped"


def test_the_goal_bar_and_strip_belong_to_the_open_session_only(page):
    other = quiet_session("No goal here")
    sid = quiet_session("Goal elsewhere")
    call("POST", f"/sessions/{sid}/goal", {"text": "only mine"})
    call("POST", f"/sessions/{sid}/loops", {"interval_secs": 600, "prompt": "only my loop"})
    open_session(page, sid)
    page.locator(".goal-bar", has_text="only mine").wait_for()
    page.locator(".loop-strip", has_text="only my loop").wait_for()
    page.click(f".session-row[data-id='{other}']")
    page.wait_for_selector(f".session-row[data-id='{other}'][aria-current='true']")
    page.locator(".goal-bar").wait_for(state="detached")
    page.locator(".loop-strip").wait_for(state="detached")


def test_the_composer_sets_a_goal_and_a_loop_and_the_strip_stops_it(page):
    sid = quiet_session("Composer commands")
    open_session(page, sid)
    box = page.locator("#composer textarea")
    box.fill("/goal ship the release")
    box.press("Enter")
    page.locator(".goal-bar", has_text="ship the release").wait_for()
    assert rows()[sid]["goal"]["text"] == "ship the release"
    box.fill("/loop 5m check the build")
    box.press("Enter")
    strip = page.locator(".loop-strip", has_text="check the build")
    strip.wait_for()
    assert "Every 5 min" in strip.inner_text()
    assert page.locator(".user-turn", has_text="/loop").count() == 0, "a command is never a message"
    strip.get_by_role("button", name="Stop the loop check the build").click()
    strip.wait_for(state="detached")
    assert call("GET", f"/sessions/{sid}/loops")["loops"] == []


def test_a_goal_round_and_a_loop_run_carry_their_label(page):
    sid = quiet_session("Labels")
    call("POST", "/dev/publish", {"session": sid, "items": [
        {"item": "user", "data": {"text": "add the missing test", "goal": True}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
        {"item": "user", "data": {"text": "check the build", "loop": True, "loop_id": "L1"}},
    ]})
    open_session(page, sid)
    goal = page.locator(".user-turn", has_text="add the missing test")
    goal.locator(".turn-label", has_text="Goal").wait_for()
    page.locator(".user-turn", has_text="check the build").locator(".turn-label", has_text="Loop").wait_for()
    assert page.locator(".user-turn", has_text="Labels task").locator(".turn-label").count() == 0


def test_a_best_of_draws_its_line_then_a_compare_card_whose_apply_lands(page):
    sid = quiet_session("Best of source")
    open_session(page, sid)
    runs = call("POST", f"/sessions/{sid}/best-of", {"n": 3})["runs"]
    page.locator(".best-of-line", has_text="Best of 3 running").wait_for()
    card = page.locator(".compare-card")
    card.wait_for()
    assert card.locator(".compare-row").count() == 3
    first = card.locator(".compare-row").first
    assert "claude-sonnet-5-5" in first.inner_text() and "+42" in first.inner_text()
    assert "Split the parser" in first.inner_text()
    first.locator(".apply-button").click()
    page.get_by_role("menuitem", name="Merge into main").click()
    first.locator(".apply-button", has_text="Applied to main").wait_for()
    assert rows()[runs[0]]["worktree"]["applied"]["mode"] == "merge"
    # A row names its first files inline, and one button
    # shows the rest, with no tooltip needed.
    third = card.locator(".compare-row").nth(2)
    names = third.locator(".compare-file-names")
    assert names.inner_text() == "src/lib.rs, src/parse.rs, tests/parse.rs"
    more = third.get_by_role("button", name="and 2 more")
    assert more.get_attribute("aria-expanded") == "false"
    more.focus()
    page.keyboard.press("Enter")
    assert names.inner_text() == "src/lib.rs, src/parse.rs, tests/parse.rs, tests/lex.rs, README.md"
    assert third.get_by_role("button", name="Show fewer").get_attribute("aria-expanded") == "true"
    assert card.locator(".compare-facts [title]").count() == 0
    # A run's name opens its session.
    card.locator(".compare-model").nth(1).click()
    page.locator(f".session-row[data-id='{runs[1]}'][aria-current='true']").wait_for()
