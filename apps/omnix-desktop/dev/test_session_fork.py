"""From the user's side: fork a session, against the real
fake_server.py and the real ui/ in Chromium.

Hovering any user message shows a button named "Fork from here" (its
tooltip: "Fork before this message and edit it in a new session"); the
header's title menu offers "Fork". Either posts `POST /sessions/{id}/fork`
(with `at_item` just before the message, without it for the whole log), and
the new session opens selected, titled "Fork of <title>", its transcript
holding the source's messages up to the fork point, then the "Forked from
<title>" line, and nothing after it. Fork from here puts the message's text
and files back in the composer; the whole-session Fork waits for a running
turn to end, and a fork of a session parked on an approval shows no
approval card and no call still running.

Run: python -m pytest dev/test_session_fork.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import base64
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31562
UI_PORT = 8562
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/forking"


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


def user_texts(items):
    return [i["data"]["text"] for i in items if i.get("item") == "user"]


def copied(fork_id):
    """The fork's items before its `fork` marker, and the marker itself."""
    log = call("GET", f"/sessions/{fork_id}")
    at = next(n for n, i in enumerate(log) if i.get("item") == "fork")
    return log[:at], log[at]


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
def source(servers):
    """A session titled "Source" with two short user turns in its log."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{sid}/rename", {"title": "Source"})
    note = base64.b64encode(b"note").decode()
    for text in ("Opening turn", "Later turn"):
        call("POST", f"/sessions/{sid}/turns",
             {"text": text, "attachments": [{"name": "n.txt", "mime": "text/plain", "data": note}]})
    return sid


@pytest.fixture
def page(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        yield browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        browser.close()


def open_source(page, sid):
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    page.locator(".user-turn", has_text="Later turn").wait_for()


def opened_fork(page, sid, before):
    """Waits for a new row to be selected and returns its id."""
    page.wait_for_function(
        "([sid, before]) => { const id = document.querySelector("
        "\".session-row[aria-current='true']\")?.dataset.id;"
        " return id && id !== sid && !before.includes(id); }",
        arg=[sid, list(before)],
    )
    fork_id = page.get_attribute(".session-row[aria-current='true']", "data-id")
    page.wait_for_function(
        "() => document.querySelector('.thread-title')?.textContent === 'Fork of Source'"
    )
    row = rows()[fork_id]
    assert row["title"] == "Fork of Source", row
    assert row["cwd"] == CWD and row["parent"] is None, row
    return fork_id


def wait_parked(sid):
    for _ in range(150):
        if rows()[sid]["awaiting"]:
            return
        time.sleep(0.1)
    raise AssertionError(f"{sid} never parked on its canned approval")


def test_fork_from_here_forks_before_the_message_and_puts_it_back_in_the_composer(page, source):
    open_source(page, source)
    before = set(rows())
    second = page.locator(".user-turn", has_text="Later turn")
    second.hover()
    button = second.get_by_role("button", name="Fork from here", exact=True)
    assert button.get_attribute("title") == (
        "Fork before this message and edit it in a new session"
    ), "the tooltip is the one clause, the name stays apart"
    button.click()

    fork_id = opened_fork(page, source, before)
    items, marker = copied(fork_id)
    assert marker["data"]["source"] == source, marker
    assert user_texts(items) == ["Opening turn"], "the fork ends just before the hovered message"
    page.locator(".user-turn", has_text="Opening turn").wait_for()
    assert page.locator(".user-turn", has_text="Later turn").count() == 0, (
        "nothing from the fork point on reaches the fork's transcript"
    )
    notice = page.locator(".line.notice", has_text="Forked from")
    assert notice.inner_text().strip() == "Forked from Source"
    page.wait_for_function("() => document.querySelector('#composer textarea').value === 'Later turn'")
    page.locator("#composer .attach-tile", has_text="n.txt").wait_for()
    # One file size reads one way: the draft tile's label in the sent
    # card's sans face, size and ink, never mono.
    font = "e => [getComputedStyle(e).fontFamily, getComputedStyle(e).fontSize, getComputedStyle(e).color]"
    draft = page.locator("#composer .attach-size").first.evaluate(font)
    sent = page.locator(".user-turn .user-file-size").first.evaluate(font)
    assert draft == sent and "Plex Sans" in draft[0], (draft, sent)
    # The file tile's remove button takes the chip's pair, not the scrim.
    chip = page.locator(".user-turn .user-file-chip").first.evaluate("e => getComputedStyle(e).backgroundColor")
    remove = page.locator("#composer .attach-tile.is-file .attach-remove").first
    assert remove.evaluate("e => getComputedStyle(e).backgroundColor") == chip
    assert "Later turn" in user_texts(call("GET", f"/sessions/{source}")), (
        "the source keeps its whole log"
    )

    # The marker's source title is a link back to the source.
    notice.get_by_role("button", name="Source").click()
    page.wait_for_selector(f".session-row[data-id='{source}'][aria-current='true']")


def test_fork_from_here_on_the_first_message_is_a_server_fork_whose_send_waits_for_its_files(page, source):
    open_source(page, source)
    before = set(rows())
    first = page.locator(".user-turn", has_text="Opening turn")
    first.hover()
    first.get_by_role("button", name="Fork from here", exact=True).click()

    fork_id = opened_fork(page, source, before)
    items, marker = copied(fork_id)
    assert marker["data"]["source"] == source, marker
    assert user_texts(items) == [], "nothing before the first message but the header"
    page.wait_for_function("() => document.querySelector('#composer textarea').value === 'Opening turn'")
    # The marker is the transcript's first line: no gap above it, as a
    # first user card has none.
    gap = page.locator(".line.notice.is-fork").evaluate("e => getComputedStyle(e).marginTop")
    assert gap == "0px", gap
    # Enter at once: the send waits for the refilled file.
    page.locator("#composer textarea").press("Enter")
    for _ in range(100):
        users = [i for i in call("GET", f"/sessions/{fork_id}") if i.get("item") == "user"]
        if users:
            break
        time.sleep(0.05)
    assert [a["name"] for a in users[0]["data"].get("attachments") or []] == ["n.txt"], users


def test_the_hidden_fork_button_takes_no_click(page, source):
    open_source(page, source)
    before = set(rows())
    page.mouse.move(0, 0)
    box = page.evaluate(
        "() => { const b = document.querySelector('.user-turn .user-fork').getBoundingClientRect();"
        " return [b.x + b.width / 2, b.y + b.height / 2]; }"
    )
    hit = page.evaluate("([x, y]) => document.elementFromPoint(x, y)?.className ?? ''", box)
    assert "user-fork" not in hit, hit
    page.mouse.click(*box)
    time.sleep(0.5)
    assert set(rows()) == before, "a click where nothing is drawn forked the session"


def test_a_slow_mouse_crosses_the_gap_and_reaches_the_fork_button(page, source):
    open_source(page, source)
    card = page.locator(".user-turn", has_text="Later turn")
    edge = card.bounding_box()
    button = card.locator(".user-fork")
    box = button.bounding_box()
    assert edge["x"] - (box["x"] + box["width"]) >= 8, "the focus ring clears the bubble"
    middle = [box["x"] + box["width"] / 2, box["y"] + box["height"] / 2]
    page.mouse.move(edge["x"] + 10, middle[1])
    page.mouse.move(*middle, steps=30)
    page.wait_for_function(
        "([x, y]) => document.elementFromPoint(x, y)?.closest('.user-fork') !== null", arg=middle
    )


def test_fork_in_the_title_menu_forks_the_whole_parked_session(page, source):
    open_source(page, source)
    # The canned turn runs as the source opens and holds for seconds (its
    # agent group alone waits 2 s) before it parks: Fork waits for it. The
    # menu reads the client's row, so the check starts once that row shows
    # running, and it always runs.
    page.locator(f".session-row[data-id='{source}'] .state-running").wait_for()
    page.click(".title-chevron")
    fork_item = page.get_by_role("menuitem", name="Fork", exact=True)
    assert fork_item.is_disabled(), "a running session cannot be forked whole"
    page.keyboard.press("Escape")
    wait_parked(source)
    page.locator("#approval-card:not([hidden])").wait_for()
    before = set(rows())
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Fork", exact=True).click()

    fork_id = opened_fork(page, source, before)
    items, marker = copied(fork_id)
    assert marker["data"]["source"] == source, marker
    texts = user_texts(items)
    assert texts[:2] == ["Opening turn", "Later turn"], texts
    assert user_texts(call("GET", f"/sessions/{source}"))[: len(texts)] == texts, (
        "a whole fork copies every message"
    )
    page.locator(".user-turn", has_text="Later turn").wait_for()
    page.locator(".line.notice", has_text="Forked from Source").wait_for()
    assert page.locator("#approval-card:not([hidden])").count() == 0, (
        "the approval the copy ended on is dropped"
    )
    row = rows()[fork_id]
    assert not row["awaiting"] and not row["running"], row
    summaries = page.locator(".activity-summary-line").all_inner_texts()
    assert not any("Running" in t for t in summaries), summaries
    status = page.locator(".tool-card.not-applied .tool-card-header .elapsed")
    assert status.inner_text() == "Not run"
    card = page.locator(".tool-card.not-applied")
    assert "is-error" not in (card.get_attribute("class") or ""), "a call that never ran is no failure"
    assert status.get_attribute("title").startswith("Not run: the session was forked")
    assert "the session was forked" not in card.inner_text(), "the reason is said once, in the tooltip"
    assert any("not run" in t for t in summaries), summaries
    assert not any("failed" in t for t in summaries), summaries
    assert page.input_value("#composer textarea") == "", "a whole fork opens with an empty composer"
    assert page.locator("#composer .attach-tile").count() == 0


def test_fork_from_here_is_reached_by_tab_and_opens_on_enter(page, source):
    open_source(page, source)
    page.mouse.move(0, 0)
    before = set(rows())
    page.locator("#transcript").click(position={"x": 2, "y": 2})
    for _ in range(300):
        page.keyboard.press("Tab")
        if page.evaluate("() => document.activeElement?.classList.contains('user-fork')"):
            break
    else:
        raise AssertionError("Tab never reached a Fork from here button")
    # A focused fork button shows, once its fade is over.
    page.wait_for_function("() => getComputedStyle(document.activeElement).opacity === '1'", timeout=2000)
    page.keyboard.press("Enter")
    opened_fork(page, source, before)


def test_a_draft_stays_with_its_session_and_the_fork_gets_only_the_message(page, source):
    open_source(page, source)
    page.fill("#composer textarea", "half typed draft")
    page.locator("#composer input[type=file]").set_input_files(
        files=[{"name": "stale.txt", "mimeType": "text/plain", "buffer": b"stale"}]
    )
    page.locator("#composer .attach-tile", has_text="stale.txt").wait_for()
    before = set(rows())
    second = page.locator(".user-turn", has_text="Later turn")
    second.hover()
    second.get_by_role("button", name="Fork from here", exact=True).click()
    opened_fork(page, source, before)
    page.wait_for_function("() => document.querySelector('#composer textarea').value === 'Later turn'")
    page.locator("#composer .attach-tile", has_text="n.txt").wait_for()
    tiles = page.locator("#composer .attach-tile").all_inner_texts()
    assert len(tiles) == 1 and "stale.txt" not in tiles[0], tiles

    page.click(f".session-row[data-id='{source}']")
    page.wait_for_function("() => document.querySelector('#composer textarea').value === 'half typed draft'")
    tiles = page.locator("#composer .attach-tile").all_inner_texts()
    assert len(tiles) == 1 and "stale.txt" in tiles[0], tiles
