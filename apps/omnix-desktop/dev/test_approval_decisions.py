"""From the user's side: every closed approval leaves one
permanent decision line, against the real fake_server.py and the real ui/
in Chromium.

The canned turn a fresh session runs parks on an `apply_patch` to
src/lib.rs. Answering its card, by key, collapses it to one line in the
flow: "Allowed <what> this time" (y), "Allowed <what> for this session" (a),
"Denied <what>" with the note typed after n, and "Cancelled" when Stop
lands while the card waits. A reload replays the session from its log and
must draw the same lines, word for word. The card itself keeps the numbered list's
keys and wording, draws its patch through diff.js, and caps at 45vh.

Run: python -m pytest dev/test_approval_decisions.py (from
apps/omnix-desktop). Needs Playwright's Chromium; starts and stops its own
two servers.
"""
import json
import re
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31565
UI_PORT = 8565
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/approval"
NOTE = "use a temp dir instead"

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


def open_parked(page):
    """A fresh session, selected, its canned turn parked on the card."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.locator("#approval-card:not([hidden])").wait_for(timeout=15000)
    return sid


def decision_lines(page):
    """Each decision line's words, its leading glyph dropped."""
    texts = page.locator(".line.decision").evaluate_all("els => els.map((e) => e.textContent)")
    return [re.sub(r"^[^A-Za-z]+", "", t).strip() for t in texts]


def card_focused(page):
    """Waits until the approval card holds focus, so its key reaches it."""
    page.wait_for_function(
        "() => document.querySelector('#approval-card')?.contains(document.activeElement)",
        timeout=15000,
    )


def settled_lines(page, count=1):
    page.wait_for_function(
        "n => document.querySelectorAll('.line.decision').length >= n", arg=count, timeout=15000
    )
    # The turn's own closing items land right after the decision.
    page.wait_for_selector("#stop-turn", state="hidden", timeout=15000)
    return decision_lines(page)


def replayed_lines(page, sid, count=1):
    page.reload()
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_function(
        "n => document.querySelectorAll('.line.decision').length >= n", arg=count, timeout=15000
    )
    return decision_lines(page)


def test_y_allows_this_time_and_the_line_replays(page):
    sid = open_parked(page)
    card_focused(page)
    page.keyboard.press("y")
    lines = settled_lines(page)
    assert page.locator("#approval-card:not([hidden])").count() == 0
    assert len(lines) == 1, lines
    assert re.fullmatch(r"Allowed \S.*lib\.rs.* this time", lines[0]), lines
    assert replayed_lines(page, sid) == lines


def test_a_allows_for_the_session_and_the_line_replays(page):
    sid = open_parked(page)
    card_focused(page)
    page.keyboard.press("a")
    lines = settled_lines(page)
    assert len(lines) == 1, lines
    assert re.fullmatch(r"Allowed \S.*lib\.rs.* for this session", lines[0]), lines
    assert replayed_lines(page, sid) == lines


def test_n_denies_with_its_note_on_the_line_and_the_line_replays(page):
    sid = open_parked(page)
    # The key reaches the card only once it holds focus; a
    # press before that was lost under a loaded full run.
    card_focused(page)
    page.keyboard.press("n")
    note = page.locator("#approval-card .approval-note")
    note.wait_for()
    note.fill(NOTE)
    note.press("Enter")
    lines = settled_lines(page)
    assert len(lines) == 1, lines
    assert re.match(r"Denied \S.*lib\.rs", lines[0]), lines
    assert NOTE in lines[0], lines
    # The note is said once, on its decision line, never again as a
    # separate user card.
    assert page.locator(".user-turn", has_text=NOTE).count() == 0
    assert replayed_lines(page, sid) == lines
    assert page.locator(".user-turn", has_text=NOTE).count() == 0


def test_stop_while_the_card_waits_cancels_and_the_line_replays(page):
    sid = open_parked(page)
    page.locator("#stop-turn").click()
    page.wait_for_selector("#approval-card", state="hidden", timeout=5000)
    lines = settled_lines(page)
    assert len(lines) == 1, lines
    assert lines[0].startswith("Cancelled"), lines
    assert not any(line.startswith(("Allowed", "Denied")) for line in lines), lines
    row = next(r for r in call("GET", "/sessions") if r["id"] == sid)
    assert not row.get("awaiting"), row
    assert replayed_lines(page, sid) == lines


def test_the_card_shows_the_keys_its_diff_and_stays_within_45vh(page):
    open_parked(page)
    card = page.locator("#approval-card")
    labels = [card.locator(sel).inner_text() for sel in (".allow", ".allow-session", ".deny")]
    assert labels == [
        "1. Yes (y)",
        "2. Yes, for this session (a)",
        "3. No, and tell the model what to do instead (n)",
    ], labels
    assert card.locator(".body .inline-diff").count() >= 1, "the patch draws through diff.js"
    height = card.evaluate("el => el.getBoundingClientRect().height")
    assert height <= 0.45 * 860 + 1, height


def test_escape_denies_with_no_note_and_the_hint_names_the_keys(page):
    sid = open_parked(page)
    card = page.locator("#approval-card")
    assert card.locator(".title").inner_text() == "Make these edits?"
    assert card.locator(".approval-hint").inner_text() == "Enter to confirm, Esc to deny"
    # The focused row carries the pointer on the raised fill.
    marker = card.locator(".allow").evaluate("el => getComputedStyle(el, '::before').visibility")
    assert marker == "visible", marker
    # The parked call's own row waits in the wait ink.
    wait_ink = page.evaluate("getComputedStyle(document.documentElement).getPropertyValue('--wait').trim()")
    parked = page.locator(".tool-card-header .elapsed.is-parked")
    assert parked.count() == 1
    probe = page.evaluate(
        "c => { const s = document.createElement('span'); s.style.color = c; document.body.append(s);"
        " const v = getComputedStyle(s).color; s.remove(); return v; }",
        wait_ink,
    )
    assert parked.evaluate("el => getComputedStyle(el).color") == probe
    card_focused(page)
    page.keyboard.press("Escape")
    lines = settled_lines(page)
    assert lines == ["Denied the edit to src/lib.rs"], lines
    assert replayed_lines(page, sid) == lines


def test_keys_typed_in_the_composer_never_answer_the_card(page):
    open_parked(page)
    field = page.get_by_role("textbox", name="Message")
    field.click()
    field.press_sequentially("yan")
    assert field.input_value() == "yan"
    assert page.locator("#approval-card:not([hidden])").count() == 1
    assert page.locator(".line.decision").count() == 0


def test_the_selected_row_keeps_a_dimmed_pointer_while_focus_is_elsewhere(page):
    open_parked(page)
    card = page.locator("#approval-card")
    card_focused(page)
    page.keyboard.press("ArrowDown")
    marker = "el => { const s = getComputedStyle(el, '::before'); return [s.visibility, s.color]; }"
    focused = card.locator(".allow-session").evaluate(marker)
    assert focused[0] == "visible", focused
    # A click on the transcript takes focus out of the card, which waits.
    page.locator("#transcript").click(position={"x": 5, "y": 5})
    assert not card.evaluate("el => el.contains(document.activeElement)")
    away = card.locator(".allow-session").evaluate(marker)
    assert away[0] == "visible", away
    assert away[1] != focused[1], (away, focused)
    assert card.locator(".allow").evaluate(marker)[0] == "hidden"
    # An arrow from outside goes back to the selected row first.
    page.keyboard.press("ArrowDown")
    assert card.locator(".allow-session").evaluate("el => el === document.activeElement")
