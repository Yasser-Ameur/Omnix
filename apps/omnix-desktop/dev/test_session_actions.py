"""From the user's side: rename a session in place from the
header's title menu, and rename, copy the id of, or delete one from its
sidebar row, against the real fake_server.py and the real ui/ in Chromium.

The header's Rename swaps the title for a text box named "Session title";
Enter saves, Escape cancels. A sidebar row opens a menu (role menu) with
Rename, Fork, Copy session ID and Delete on a right click, or from a hover button
named "Session actions". Delete asks first in a dialog (role dialog or
alertdialog) with Cancel and Delete buttons, then removes the row and
selects a neighbour. Proof screenshots land in SESSION_ACTIONS_PROOF_DIR, both themes.

Run: python -m pytest dev/test_session_actions.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")
PlaywrightTimeout = playwright.TimeoutError

HERE = Path(__file__).resolve().parent
API_PORT = 31561
UI_PORT = 8561
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/actions"
# A test run never rewrites the committed shots; shoot_session_actions.py
# owns those. Set SESSION_ACTIONS_PROOF_DIR to keep this run's own.
PROOF = Path(os.environ.get("SESSION_ACTIONS_PROOF_DIR") or tempfile.mkdtemp(prefix="session-actions-proof-"))


def call(method, path, body=None, timeout=5):
    req = urllib.request.Request(
        f"{API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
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
def titled(servers):
    """Three fresh sessions in their own project group, titled through the
    rename route so every row and the header read distinctly."""
    ids = []
    for name in ("Alpha", "Beta", "Gamma"):
        sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
        call("POST", f"/sessions/{sid}/rename", {"title": name})
        ids.append(sid)
    return ids


@pytest.fixture
def page(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        context = browser.new_context(viewport={"width": 1280, "height": 860})
        context.grant_permissions(
            ["clipboard-read", "clipboard-write"], origin=f"http://127.0.0.1:{UI_PORT}"
        )
        yield context.new_page()
        browser.close()


def open_app(page, theme, select):
    page.goto(UI)
    page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
    page.click(f".session-row[data-id='{select}']")
    page.wait_for_selector(f".session-row[data-id='{select}'][aria-current='true']")
    # The boot selects the first row on its own; wait until the header
    # shows the row this test picked, not that one.
    page.wait_for_function(
        "id => document.querySelector('.thread-title')?.textContent === "
        "document.querySelector(`.session-row[data-id='${id}'] .title`)?.textContent",
        arg=select,
    )
    # header.js fills the branch pill after an async git lookup, and the
    # pill's width squeezes the ellipsised title: the header's layout has
    # settled only once it is on screen (the fake server always has one).
    page.wait_for_function(
        "() => document.querySelector('.branch-pill')?.getBoundingClientRect().width > 0"
    )


def row_menu(page, sid, how):
    """Opens the row's menu. A row update repaints the row where it stands,
    so the hover and the click land in one try."""
    row = page.locator(f".session-row[data-id='{sid}']")
    if how == "right-click":
        row.click(button="right")
    else:
        row.hover()
        page.locator(f"li:has(> .session-row[data-id='{sid}'])").get_by_role(
            "button", name="Session actions"
        ).click()
    menu = page.get_by_role("menu")
    menu.wait_for()
    return menu


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_header_rename_saves_on_enter_and_cancels_on_escape(page, titled, theme):
    sid = titled[0]
    open_app(page, theme, sid)
    title = page.locator(".thread-title")

    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.wait_for()
    assert box.input_value() == "Alpha", "the edit starts from the current title"
    box.fill("Never saved")
    box.press("Escape")
    assert box.count() == 0
    assert title.inner_text() == "Alpha"
    assert rows()[sid]["title"] == "Alpha"

    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box.fill("  Ship the release  ")
    page.screenshot(path=str(PROOF / f"session-actions-header-rename-{theme}.png"))
    box.press("Enter")
    page.wait_for_function(
        "() => document.querySelector('.thread-title')?.textContent === 'Ship the release'"
    )
    assert rows()[sid]["title"] == "Ship the release"
    assert (
        page.locator(f".session-row[data-id='{sid}'] .title").inner_text()
        == "Ship the release"
    ), "the sidebar row follows the rename"


@pytest.mark.parametrize("how", ["right-click", "kebab"])
def test_a_row_menu_offers_rename_copy_and_delete(page, titled, how):
    sid = titled[1]
    open_app(page, "light", titled[0])
    menu = row_menu(page, sid, how)
    labels = [e.inner_text().strip().splitlines()[0] for e in menu.get_by_role("menuitem").all()]
    # Pin, Archive and Usage before Delete.
    assert labels == ["Rename", "Fork", "Copy session ID", "Pin", "Archive", "Usage", "Delete"], labels

    menu.get_by_role("menuitem", name="Copy session ID").click()
    assert page.evaluate("navigator.clipboard.readText()") == sid
    page.get_by_role("status").filter(has_text="Copied session ID").wait_for()

    row_menu(page, sid, how).get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.fill(f"Renamed by {how}")
    box.press("Enter")
    page.wait_for_function(
        "([id, t]) => document.querySelector(`.session-row[data-id='${id}'] .title`)"
        "?.textContent === t",
        arg=[sid, f"Renamed by {how}"],
    )
    assert rows()[sid]["title"] == f"Renamed by {how}"


def test_delete_asks_in_a_themed_dialog_then_removes_the_row_and_selects_a_neighbour(
    page, titled
):
    sid = titled[1]
    open_app(page, "light", sid)
    order = page.eval_on_selector_all(
        f".project-group:has(.session-row[data-id='{sid}']) .session-row",
        "els => els.map(e => e.dataset.id)",
    )
    at = order.index(sid)
    neighbours = {order[i] for i in (at - 1, at + 1) if 0 <= i < len(order)}

    looks = {}
    for theme in ("light", "dark"):
        page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
        row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
        dialog = page.locator("[role=dialog], [role=alertdialog]")
        dialog.wait_for()
        assert "Beta" in dialog.inner_text(), "the dialog names what it deletes"
        looks[theme] = dialog.evaluate(CONTRAST_JS)
        page.keyboard.press("Tab")
        ring = page.evaluate("getComputedStyle(document.activeElement).boxShadow")
        assert ring.startswith(looks[theme]["bg"]), f"the ring's gap is the dialog's fill: {ring}"
        page.screenshot(path=str(PROOF / f"session-actions-delete-dialog-{theme}.png"))
        dialog.get_by_role("button", name="Cancel").click()
        dialog.wait_for(state="detached")
        assert sid in rows(), "Cancel deletes nothing"
        assert page.evaluate("document.activeElement.dataset.id") == sid, "Cancel refocuses the row"

    assert looks["light"]["bg"] != looks["dark"]["bg"], f"the dialog follows the theme: {looks}"
    for theme, look in looks.items():
        assert look["ratio"] >= 4.5, f"{theme} dialog text contrast: {look}"

    row_menu(page, sid, "kebab").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    dialog.get_by_role("button", name="Delete").click()
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached")
    assert sid not in rows()
    current = page.get_attribute(".session-row[aria-current='true']", "data-id")
    assert current in neighbours, f"{current} is not next to {sid} in {order}"
    assert page.evaluate("document.activeElement.dataset.id") == current, (
        "focus lands on the selected neighbour, not the page"
    )
    assert page.locator(".thread-title").inner_text() == rows()[current]["title"]
    page.screenshot(path=str(PROOF / "session-actions-after-delete-dark.png"))


def test_a_409_offers_stop_and_delete_and_a_404_counts_as_deleted(page, titled):
    sid = titled[1]
    open_app(page, "dark", titled[0])
    answers = [
        (409, {"error": "the session is running or waiting on a decision", "refused": "busy"}),
        (404, {"error": "not found"}),
    ]
    seen = []

    def on_delete(route):
        if route.request.method != "DELETE":
            return route.continue_()
        seen.append(route.request.url)
        status, body = answers[len(seen) - 1]
        route.fulfill(status=status, content_type="application/json", body=json.dumps(body),
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route("**/sessions/*", on_delete)
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.get_by_role("button", name="Delete").click()
    stop = dialog.get_by_role("button", name="Stop and delete")
    stop.wait_for()
    note = dialog.locator(".confirm-dialog-error")
    assert "{" not in note.inner_text(), "no raw JSON in the dialog"
    assert "note" in note.get_attribute("class"), "a 409 is information, not an error"
    # No row in view is busy, so the 409 may be any turn or approval: the
    # note alone says so, and the body does not repeat it.
    assert note.inner_text() == "Something started, so deleting now stops it first."
    assert dialog.locator(".confirm-dialog-body").inner_text().endswith("and its transcript.")
    stop.click()
    dialog.wait_for(state="detached")
    assert seen[1].endswith("?force=1"), seen
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached")


@pytest.mark.parametrize("theme", ["dark", "light"])
def test_an_undo_409_says_to_wait_and_a_plain_delete_lands_once_it_ends(page, titled, theme):
    """The fake server's real undo 409: no turn runs, so the button stays
    Delete, and the retry after the undo is a plain delete that lands. The
    undo holds until the test releases it, so no step races a clock."""
    sid = titled[1]
    turn = call("POST", f"/sessions/{sid}/turns", {"text": "Undo: slow cmd update the lock"})["turn"]
    call("GET", f"/sessions/{sid}/wait?until=idle&timeout=10")
    undone = []
    undo = threading.Thread(
        target=lambda: undone.append(
            call("POST", f"/sessions/{sid}/turns/{turn}/undo", {}, timeout=40)
        )
    )
    undo.start()
    # Held once a redo, which alone never succeeds here, meets "another
    # undo or redo is running" instead of "this turn is not undone".
    for _ in range(100):
        try:
            call("POST", f"/sessions/{sid}/turns/{turn}/redo", {})
        except urllib.error.HTTPError as err:
            if b"another undo" in err.read():
                break
        time.sleep(0.05)
    else:
        raise AssertionError("the undo never held the session")
    try:
        seen = []
        page.on("request", lambda r: r.method == "DELETE" and seen.append(r.url))
        open_app(page, theme, titled[0])
        row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
        dialog = page.locator(".confirm-dialog")
        dialog.get_by_role("button", name="Delete").click()
        note = dialog.locator(".confirm-dialog-error")
        note.wait_for()
        assert note.inner_text() == "An undo is running. Delete the session once it ends."
        assert "note" in note.get_attribute("class"), "an undo's 409 is information"
        assert dialog.get_by_role("button", name="Delete").count() == 1, "no Stop and delete"
        page.screenshot(path=str(PROOF / f"session-actions-delete-undo-409-{theme}.png"))
    finally:
        call("POST", "/dev/undo_release", {"session": sid})
    undo.join(timeout=10)
    assert undone, "the held undo finished"
    dialog.get_by_role("button", name="Delete").click()
    dialog.wait_for(state="detached")
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached")
    assert sid not in rows()
    assert len(seen) == 2 and not any("force" in u for u in seen), seen


@pytest.mark.parametrize("theme", ["dark", "light"])
@pytest.mark.parametrize(
    "second, words, is_note",
    [
        ({"error": "an undo is running; delete the session once it ends", "refused": "undo"},
         "An undo is running. Delete the session once it ends.", True),
        ({"error": "the session is running or waiting on a decision", "refused": "busy"},
         "It could not be stopped, so nothing was deleted.", False),
    ],
)
def test_a_409_on_a_forced_delete_never_repeats_the_turn_started_note(
    page, titled, second, words, is_note, theme
):
    sid = titled[1]
    open_app(page, theme, titled[0])
    seen = []

    def on_delete(route):
        if route.request.method != "DELETE":
            return route.continue_()
        seen.append(route.request.url)
        body = second if len(seen) > 1 else {"error": "the session is running or waiting on a decision", "refused": "busy"}
        route.fulfill(status=409, content_type="application/json", body=json.dumps(body),
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route("**/sessions/*", on_delete)
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.get_by_role("button", name="Delete").click()
    dialog.get_by_role("button", name="Stop and delete").click()
    note = dialog.locator(".confirm-dialog-error")
    page.wait_for_function(
        "w => document.querySelector('.confirm-dialog-error')?.textContent === w", arg=words
    )
    assert seen[1].endswith("?force=1"), seen
    assert ("note" in note.get_attribute("class")) == is_note
    kind = "undo" if is_note else "stop"
    page.screenshot(path=str(PROOF / f"session-actions-delete-forced-409-{kind}-{theme}.png"))


def test_the_delete_dialog_cannot_be_dismissed_while_its_delete_is_in_flight(page, titled):
    sid = titled[1]
    open_app(page, "dark", titled[0])
    held = []

    def hold(route):
        if route.request.method != "DELETE":
            return route.continue_()
        held.append(route)

    page.route("**/sessions/*", hold)
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.get_by_role("button", name="Delete").click()
    page.wait_for_function("() => document.querySelector('.confirm-dialog .danger')?.disabled")
    assert len(held) == 1
    page.keyboard.press("Escape")
    page.mouse.click(5, 5)
    assert dialog.count() == 1, "Escape and an outside click wait for the delete"
    held[0].fulfill(status=500, content_type="application/json",
                    body=json.dumps({"error": "could not remove the run folder (os error 32)"}),
                    headers={"Access-Control-Allow-Origin": "*"})
    note = dialog.locator(".confirm-dialog-error")
    note.wait_for()
    assert note.inner_text() == "Could not remove the run folder."
    assert page.evaluate("document.activeElement.textContent") == "Delete"
    page.keyboard.press("Escape")
    dialog.wait_for(state="detached")
    assert page.locator(f".session-row[data-id='{sid}']").count() == 1


def test_a_refused_rename_stays_open_with_the_reason(page, titled):
    sid = titled[2]
    open_app(page, "light", titled[0])
    page.route("**/rename", lambda route: route.fulfill(
        status=400, content_type="application/json",
        body=json.dumps({"error": "title must be one line"}),
        headers={"Access-Control-Allow-Origin": "*"}))
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    assert box.evaluate("e => e.scrollLeft") == 0, "the box opens at the title's start"
    box.fill("Refused")
    box.press("Enter")
    alert = page.get_by_role("alert").filter(has_text="Could not rename")
    alert.wait_for()
    assert alert.inner_text() == "Could not rename: title must be one line."
    assert box.count() == 1, "the box stays open"
    box.press("Escape")
    assert page.locator(f".session-row[data-id='{sid}'] .title").inner_text() == "Gamma"


@pytest.mark.parametrize("where", ["row", "header"])
def test_enter_on_a_blank_title_says_why_and_escape_keeps_the_old_one(page, titled, where):
    sid = titled[0]
    open_app(page, "light", sid)
    if where == "row":
        row_menu(page, sid, "right-click").get_by_role("menuitem", name="Rename").click()
    else:
        page.click(".title-chevron")
        page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.fill("   ")
    box.press("Enter")
    alert = page.get_by_role("alert").filter(has_text="A title cannot be empty.")
    alert.wait_for()
    assert box.count() == 1, "the box stays open on a blank Enter"
    box.press("Escape")
    assert box.count() == 0
    assert rows()[sid]["title"] == "Alpha"
    assert page.locator(".thread-title").inner_text() == "Alpha"


@pytest.mark.parametrize("width", [1280, 800])
def test_the_header_rename_box_grows_with_its_text_up_to_the_chips(page, titled, width):
    sid = titled[0]
    call("POST", f"/sessions/{sid}/rename", {"title": "Short"})
    page.set_viewport_size({"width": width, "height": 860})
    open_app(page, "dark", sid)
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    opened = box.evaluate("e => e.getBoundingClientRect().width")
    box.fill("Keep the retry helpers small, name each after what it retries, and drop installer artefacts")
    grown = box.evaluate("e => e.getBoundingClientRect().width")
    assert grown > opened + 100, (opened, grown)
    # It fills the free width and stops there: the chevron and the chips
    # stay whole, the last of them at the left side's own end.
    gap = page.evaluate("""() => {
        const left = document.querySelector('.header-left').getBoundingClientRect();
        const ends = [...document.querySelectorAll('.title-chevron, .project-chip, .branch-pill')]
          .filter(e => !e.closest('[hidden]'))
          .map(e => e.getBoundingClientRect().right);
        return left.right - Math.max(...ends); }""")
    assert -0.5 <= gap <= 2, f"{gap}px between the last chip and the left side's end"
    page.screenshot(path=str(PROOF / f"session-actions-header-rename-long-{width}.png"))
    page.keyboard.press("Escape")


def test_the_header_rename_note_is_wider_than_its_box(page, titled):
    sid = titled[0]
    call("POST", f"/sessions/{sid}/rename", {"title": "Tiny"})
    page.set_viewport_size({"width": 800, "height": 860})
    open_app(page, "light", sid)
    page.route("**/rename", lambda route: route.fulfill(
        status=400, content_type="application/json",
        body=json.dumps({"error": "title is longer than 200 characters"}),
        headers={"Access-Control-Allow-Origin": "*"}))
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.fill("Tiny too")
    box.press("Enter")
    note = page.get_by_role("alert").filter(has_text="Could not rename")
    note.wait_for()
    assert note.inner_text() == "Could not rename: title is longer than 200 characters."
    lines = note.evaluate(
        "e => Math.round(e.getBoundingClientRect().height / parseFloat(getComputedStyle(e).lineHeight))"
    )
    assert lines <= 2, f"the note wraps to {lines} lines under a small box"
    page.screenshot(path=str(PROOF / "session-actions-header-rename-refused-800.png"))
    box.press("Escape")


def test_the_delete_dialog_follows_the_row_while_it_is_open(page, titled):
    sid = titled[1]
    open_app(page, "light", titled[0])
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.wait_for()
    assert "first." not in dialog.inner_text(), "an idle row stops nothing"
    dialog.get_by_role("button", name="Delete", exact=True).wait_for()
    # Opening the session's stream starts its canned turn on the fake
    # server: the row turns running, then parks on its approval.
    req = urllib.request.Request(
        f"{API}/sessions/{sid}/events", headers={"Authorization": f"Bearer {TOKEN}"}
    )
    urllib.request.urlopen(req, timeout=5).close()
    dialog.get_by_role("button", name="Stop and delete").wait_for()
    assert "first." in dialog.inner_text(), dialog.inner_text()
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")
    assert sid in rows()


@pytest.mark.parametrize("selected", [True, False])
def test_a_delete_from_another_client_closes_the_open_dialog(page, titled, selected):
    sid = titled[1]
    open_app(page, "light", sid if selected else titled[0])
    order = page.eval_on_selector_all(
        f".project-group:has(.session-row[data-id='{sid}']) .session-row",
        "els => els.map(e => e.dataset.id)",
    )
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.wait_for()
    # Opening the selected row started its canned turn: force stops it.
    call("DELETE", f"/sessions/{sid}?force=1")
    dialog.wait_for(state="detached")
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached")
    focused = page.evaluate("document.activeElement.dataset.id")
    if selected:
        at = order.index(sid)
        assert focused in {order[i] for i in (at - 1, at + 1) if 0 <= i < len(order)}
        page.wait_for_selector(f".session-row[data-id='{focused}'][aria-current='true']")
    else:
        assert focused == titled[0], "focus stays on the selected row"
    assert page.locator(".confirm-dialog-error").count() == 0


def test_a_snapshot_without_the_dialogs_row_closes_the_dialog(page, titled):
    """A reconnect's `session.list` that no longer holds the row closes its
    delete dialog, as a `session.deleted` would. The firehose is served
    from the test, one snapshot per connection, so the client reconnects
    and the next snapshot drops the row."""
    sid = titled[1]
    snapshot = {"rows": list(rows().values())}

    def firehose(route):
        frame = f"event: session.list\ndata: {json.dumps(snapshot['rows'])}\n\n"
        route.fulfill(status=200, content_type="text/event-stream", body=frame,
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route(lambda url: urllib.parse.urlparse(url).path == "/events", firehose)
    open_app(page, "light", titled[0])
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.wait_for()
    snapshot["rows"] = [r for r in snapshot["rows"] if r["id"] != sid]
    dialog.wait_for(state="detached", timeout=15000)
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached")
    assert page.evaluate("document.activeElement.dataset.id") == titled[0]
    assert page.locator(".confirm-dialog-error").count() == 0


def test_a_snapshot_without_the_open_session_opens_its_neighbour(page, titled):
    """A reconnect's `session.list` that no longer holds the session on
    screen goes the way a `session.deleted` does: the row next to it opens,
    header and all, and the gone one's transcript leaves with it."""
    sid = titled[1]
    snapshot = {"rows": list(rows().values())}

    def firehose(route):
        frame = f"event: session.list\ndata: {json.dumps(snapshot['rows'])}\n\n"
        route.fulfill(status=200, content_type="text/event-stream", body=frame,
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route(lambda url: urllib.parse.urlparse(url).path == "/events", firehose)
    open_app(page, "light", sid)
    order = page.eval_on_selector_all(
        f".project-group:has(.session-row[data-id='{sid}']) .session-row",
        "els => els.map(e => e.dataset.id)",
    )
    at = order.index(sid)
    neighbour = order[at + 1] if at + 1 < len(order) else order[at - 1]
    snapshot["rows"] = [r for r in snapshot["rows"] if r["id"] != sid]
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached", timeout=15000)
    page.wait_for_selector(f".session-row[data-id='{neighbour}'][aria-current='true']")
    page.wait_for_function(
        "id => document.querySelector('.thread-title')?.textContent === "
        "document.querySelector(`.session-row[data-id='${id}'] .title`)?.textContent",
        arg=neighbour,
    )


def test_a_row_a_snapshot_left_out_comes_back_with_its_next_row(page, titled):
    """The server leaves out of a `session.list` any row it could not read
    just then, so a snapshot that lacks a row never marks it deleted: the
    next connection's `session.changed` for it brings the row back."""
    sid = titled[1]
    full = list(rows().values())
    snapshot = {"frames": [("session.list", full)]}

    def firehose(route):
        body = "".join(f"event: {kind}\ndata: {json.dumps(data)}\n\n"
                       for kind, data in snapshot["frames"])
        route.fulfill(status=200, content_type="text/event-stream", body=body,
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route(lambda url: urllib.parse.urlparse(url).path == "/events", firehose)
    open_app(page, "light", titled[0])
    snapshot["frames"] = [("session.list", [r for r in full if r["id"] != sid])]
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached", timeout=15000)
    row = next(r for r in full if r["id"] == sid)
    snapshot["frames"].append(("session.changed", row))
    page.wait_for_selector(f".session-row[data-id='{sid}']", timeout=15000)


def test_a_turn_starting_while_a_plain_delete_is_in_flight_reads_as_started(page, titled):
    """The row turns running while the plain DELETE is held: the 409 that
    follows is a turn that started, not a stop that failed, and the button
    then names the forced delete the next click sends."""
    sid = titled[1]
    open_app(page, "dark", titled[0])
    held = []

    def hold(route):
        if route.request.method != "DELETE":
            return route.continue_()
        held.append(route)

    page.route("**/sessions/*", hold)
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.get_by_role("button", name="Delete", exact=True).click()
    page.wait_for_function("() => document.querySelector('.confirm-dialog .danger')?.disabled")
    urllib.request.urlopen(urllib.request.Request(
        f"{API}/sessions/{sid}/events", headers={"Authorization": f"Bearer {TOKEN}"}
    ), timeout=5).close()
    page.wait_for_function(
        "id => document.querySelector(`.session-row[data-id='${id}'] .state-glyph`)"
        "?.matches('.state-running, .state-awaiting')",
        arg=sid,
    )
    assert len(held) == 1 and not held[0].request.url.endswith("?force=1")
    held[0].fulfill(status=409, content_type="application/json",
                    body=json.dumps({"error": "the session is running or waiting on a decision",
                                     "refused": "busy"}),
                    headers={"Access-Control-Allow-Origin": "*"})
    note = dialog.locator(".confirm-dialog-error")
    note.wait_for()
    assert note.inner_text() == "Something started, so deleting now stops it first."
    dialog.get_by_role("button", name="Stop and delete").wait_for()
    assert "first." in dialog.locator(".confirm-dialog-body").inner_text()
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")


def test_the_row_a_delete_dialog_is_about_keeps_its_hover_ground(page, titled):
    sid = titled[1]
    open_app(page, "light", titled[0])
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    dialog.wait_for()
    item = page.locator(f"li:has(> .session-row[data-id='{sid}'])")
    assert "menu-target" in item.get_attribute("class")
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")
    assert "menu-target" not in (item.get_attribute("class") or "")


def test_a_rename_box_opens_with_the_label_an_untitled_row_shows(page, titled):
    # A session never opened has no title. The boot opens only the newest
    # row, so a titled one is made after it.
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    newest = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{newest}/rename", {"title": "Newest"})
    assert rows()[sid].get("title") is None
    open_app(page, "light", newest)
    label = page.locator(f".session-row[data-id='{sid}'] .title").inner_text()
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    assert box.input_value() == label == "triage"
    box.press("Enter")
    assert box.count() == 0
    assert rows()[sid].get("title") is None, "an unchanged box saves nothing"


def test_the_header_rename_box_opens_with_the_label_an_untitled_session_shows(page, titled):
    # Opening a session starts the fake server's canned turn, whose first
    # message titles it; holding its event stream keeps it untitled while
    # it is on screen, as a real session is before its first turn.
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    page.route(f"**/sessions/{sid}/events*", lambda route: route.abort())
    open_app(page, "light", sid)
    assert rows()[sid].get("title") is None
    label = page.locator(".thread-title").inner_text()
    assert label == page.locator(f".session-row[data-id='{sid}'] .title").inner_text()
    assert label == "triage", label
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    # Each read waits, bounded, for the state it checks; a
    # bare read straight after the click flaked under a loaded full run.
    playwright.expect(box).to_have_value(label, timeout=15000)
    box.press("Enter")
    box.wait_for(state="detached", timeout=15000)
    playwright.expect(page.locator(".thread-title")).to_have_text(label, timeout=15000)
    assert rows()[sid].get("title") is None, "an unchanged box saves nothing"


def test_a_rename_failure_drops_the_os_error_code(page, titled):
    sid = titled[2]
    open_app(page, "light", titled[0])
    page.route("**/rename", lambda route: route.fulfill(
        status=500, content_type="application/json",
        body=json.dumps({"error": "could not write the title (os error 5)"}),
        headers={"Access-Control-Allow-Origin": "*"}))
    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.fill("Refused")
    box.press("Enter")
    alert = page.get_by_role("alert").filter(has_text="Could not write")
    alert.wait_for()
    assert alert.inner_text() == "Could not write the title."
    box.press("Escape")


ROW_BG = "id => getComputedStyle(document.querySelector(`.session-row[data-id='${id}']`)).backgroundColor"


def hovered_bg(page, selector, sid):
    """Hovers `selector` and reads row `sid`'s ground."""
    page.locator(selector).hover()
    return page.evaluate(ROW_BG, sid)


def test_a_row_update_keeps_the_hovered_row_and_its_hover_button(page, titled):
    """A row update lands while the pointer rests on that row: the row is
    repainted where it stands, so it keeps :hover and its hover button
    stays on screen."""
    sid = titled[1]
    open_app(page, "light", titled[0])
    item = f"li:has(> .session-row[data-id='{sid}'])"
    page.locator(f".session-row[data-id='{sid}']").hover()
    page.eval_on_selector(item, "li => { li.dataset.probe = 'kept'; }")
    shown = "sel => getComputedStyle(document.querySelector(sel)).visibility"
    assert page.evaluate(shown, f"{item} .session-kebab") == "visible"
    call("POST", f"/sessions/{sid}/rename", {"title": "Beta renamed"})
    page.wait_for_function(
        "id => document.querySelector(`.session-row[data-id='${id}'] .title`)"
        "?.textContent === 'Beta renamed'",
        arg=sid,
    )
    # Opening its stream starts the canned turn: the row's state changes.
    urllib.request.urlopen(urllib.request.Request(
        f"{API}/sessions/{sid}/events", headers={"Authorization": f"Bearer {TOKEN}"}
    ), timeout=5).close()
    page.wait_for_function(
        "id => document.querySelector(`.session-row[data-id='${id}'] .state-glyph`)"
        "?.matches('.state-running, .state-awaiting')",
        arg=sid,
    )
    assert page.eval_on_selector(item, "li => li.dataset.probe") == "kept", "the row was rebuilt"
    assert page.evaluate(shown, f"{item} .session-kebab") == "visible"
    assert page.evaluate(ROW_BG, sid) != "rgba(0, 0, 0, 0)", "the row lost its hover ground"
    page.locator(f"{item} .session-kebab").click()
    page.get_by_role("menu").wait_for()
    page.keyboard.press("Escape")


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_only_the_selected_row_reads_filled(page, titled, theme):
    open_app(page, theme, titled[0])
    bg = ROW_BG
    selected = page.evaluate(bg, titled[0])
    hovered = hovered_bg(page, f".session-row[data-id='{titled[1]}']", titled[1])
    assert hovered not in (selected, "rgba(0, 0, 0, 0)"), (selected, hovered)
    row_menu(page, titled[2], "right-click")
    target = page.evaluate(bg, titled[2])
    assert target not in (selected, "rgba(0, 0, 0, 0)"), (selected, target)
    page.screenshot(path=str(PROOF / f"session-actions-row-menu-target-{theme}.png"))
    page.keyboard.press("Escape")


def test_a_focused_row_draws_its_ring_inside_itself(page, titled):
    open_app(page, "dark", titled[0])
    page.focus(f".session-row[data-id='{titled[1]}']")
    # Keyboard focus, as a user tabbing back would give it.
    page.keyboard.press("Shift+Tab")
    page.keyboard.press("Tab")
    assert page.evaluate("document.activeElement.dataset.id") == titled[1]
    shadow = page.evaluate("getComputedStyle(document.activeElement).boxShadow")
    assert "inset" in shadow and shadow.count("rgb") == 1, shadow


def test_the_header_rename_box_moves_nothing(page, titled):
    # Wider than the box's 120px floor, so the box takes the title's width.
    call("POST", f"/sessions/{titled[0]}/rename",
         {"title": "Keep the retry helpers small and name each one after what it retries"})
    open_app(page, "dark", titled[0])
    where = """() => { const t = document.querySelector('.thread-title');
        const r = document.createRange(); r.selectNodeContents(t);
        return [Math.round(r.getBoundingClientRect().left),
                Math.round(document.querySelector('.title-chevron').getBoundingClientRect().left)]; }"""
    before = page.evaluate(where)
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    after = page.evaluate("""() => { const i = document.querySelector('.thread-title-input');
        const cs = getComputedStyle(i);
        return [Math.round(i.getBoundingClientRect().left + parseFloat(cs.paddingLeft)
                           + parseFloat(cs.borderLeftWidth)),
                Math.round(document.querySelector('.title-chevron').getBoundingClientRect().left)]; }""")
    assert after == before, f"{before} -> {after}"
    font = "e => { const s = getComputedStyle(e); return [s.fontWeight, s.fontSize, s.fontFamily]; }"
    assert page.eval_on_selector(".thread-title-input", font) == page.eval_on_selector(
        ".thread-title", font
    ), "the box keeps the title's weight, size and family"
    page.keyboard.press("Escape")


# The dialog's own text colour against its own background, as WCAG measures
# it, both read from computed styles so a hard-coded colour shows up too.
CONTRAST_JS = """
(el) => {
  const rgb = (s) => s.match(/[0-9.]+/g).slice(0, 3).map(Number);
  const lum = ([r, g, b]) => {
    const f = (c) => { c /= 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4; };
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
  };
  const style = getComputedStyle(el);
  const a = lum(rgb(style.color));
  const b = lum(rgb(style.backgroundColor));
  return { bg: style.backgroundColor, ratio: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05) };
}
"""


def test_the_header_menu_matches_the_row_menu_and_its_delete_asks_first(page, titled):
    sid = titled[0]
    open_app(page, "light", sid)
    page.click(".title-chevron")
    menu = page.get_by_role("menu")
    labels = [e.inner_text().strip().splitlines()[0] for e in menu.get_by_role("menuitem").all()]
    # Pin, Archive and Usage before Delete.
    assert labels == ["Rename", "Fork", "Copy session ID", "Pin", "Archive", "Usage", "Delete"], labels
    menu.get_by_role("menuitem", name="Delete").click()
    dialog = page.locator(".confirm-dialog")
    assert "Alpha" in dialog.inner_text()
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")
    assert sid in rows()


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_after_a_header_rename_the_chevron_ring_is_drawn_inside_it(page, titled, theme):
    open_app(page, theme, titled[0])
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.fill("Ring check")
    box.press("Enter")
    page.wait_for_function("() => document.activeElement?.classList.contains('title-chevron')")
    # Keyboard focus, as a user tabbing back would give it.
    page.keyboard.press("Shift+Tab")
    page.keyboard.press("Tab")
    shadow = page.evaluate(
        "() => getComputedStyle(document.querySelector('.title-chevron')).boxShadow"
    )
    assert "inset" in shadow, shadow
    assert shadow.count("rgb") == 1, f"one inset ring, no outer ring to clip: {shadow}"


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_the_row_stays_highlighted_while_its_hover_button_is_hovered(page, titled, theme):
    sid = titled[1]
    open_app(page, theme, titled[0])
    on_row = hovered_bg(page, f".session-row[data-id='{sid}']", sid)
    on_kebab = hovered_bg(page, f"li:has(> .session-row[data-id='{sid}']) .session-kebab", sid)
    assert on_kebab == on_row and on_row != "rgba(0, 0, 0, 0)", (on_row, on_kebab)


def test_a_row_rename_keeps_keyboard_focus_on_the_row_and_f2_starts_one(page, titled):
    sid = titled[2]
    open_app(page, "dark", titled[0])
    page.focus(f".session-row[data-id='{sid}']")
    page.keyboard.press("F2")
    box = page.get_by_role("textbox", name="Session title")
    box.wait_for()
    box.fill("Kept in place")
    box.press("Enter")
    page.wait_for_function(
        "([id, t]) => document.querySelector(`.session-row[data-id='${id}'] .title`)"
        "?.textContent === t",
        arg=[sid, "Kept in place"],
    )
    # The server's own `session.changed` for the rename re-renders the list;
    # give it time to land, then focus must still be on the renamed row.
    page.wait_for_timeout(500)
    assert page.evaluate("() => document.activeElement?.dataset?.id") == sid


def test_a_row_renames_while_its_project_search_is_open(page, titled):
    sid = titled[1]
    open_app(page, "light", titled[0])
    group = page.locator(f".project-group:has(.session-row[data-id='{sid}'])")
    group.locator(".project-header").get_by_role("button", name="Search actions").click()
    search = group.get_by_role("textbox", name="Search sessions in actions")
    page.wait_for_function(
        "() => document.activeElement?.classList.contains('project-search-input')"
    )
    search.press_sequentially("Be")
    # A firehose row landing mid-typing re-renders the list; the field keeps
    # the focus and the caret.
    call("POST", f"/sessions/{sid}/rename", {"title": "Beta, from the server"})
    page.wait_for_function(
        "id => document.querySelector(`.session-row[data-id='${id}'] .title`)"
        "?.textContent === 'Beta, from the server'",
        arg=sid,
    )
    search.press_sequentially("ta")
    assert search.input_value() == "Beta"
    assert page.evaluate("document.activeElement.classList.contains('project-search-input')")

    row_menu(page, sid, "right-click").get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    box.wait_for()
    page.wait_for_timeout(100)
    assert box.count() == 1, "the rename box stays open"
    assert page.evaluate("document.activeElement.getAttribute('aria-label')") == "Session title"
    box.fill("Beta found")
    box.press("Enter")
    page.wait_for_function(
        "([id, t]) => document.querySelector(`.session-row[data-id='${id}'] .title`)"
        "?.textContent === t",
        arg=[sid, "Beta found"],
    )
    page.wait_for_timeout(300)
    assert page.evaluate("() => document.activeElement?.dataset?.id") == sid, (
        "focus goes back to the row, not the search field"
    )


def test_the_header_menu_moves_with_the_keyboard_and_gives_focus_back(page, titled):
    open_app(page, "dark", titled[0])
    page.focus(".title-chevron")
    page.keyboard.press("Enter")
    menu = page.get_by_role("menu")
    menu.wait_for()
    focused = "() => document.activeElement?.textContent"
    assert page.evaluate(focused) == "Rename", "the menu takes the focus on open"
    page.keyboard.press("ArrowDown")
    # Fork is disabled while the canned turn runs, and the arrows skip
    # a disabled row.
    if menu.get_by_role("menuitem", name="Fork").is_enabled():
        assert page.evaluate(focused) == "Fork"
        page.keyboard.press("ArrowDown")
    assert page.evaluate(focused) == "Copy session ID"
    page.keyboard.press("End")
    assert page.evaluate(focused) == "Delete"
    page.keyboard.press("ArrowDown")
    assert page.evaluate(focused) == "Rename", "the arrows wrap"
    page.keyboard.press("Escape")
    assert menu.count() == 0
    assert page.evaluate("document.activeElement.classList.contains('title-chevron')")
    classes = "els => els.map(e => e.className)"
    page.keyboard.press("Enter")
    header_rows = page.eval_on_selector_all("[role=menu] [role=menuitem]", classes)
    page.keyboard.press("Tab")
    assert menu.count() == 0, "Tab closes it too"
    row_menu(page, titled[1], "right-click")
    assert page.eval_on_selector_all("[role=menu] [role=menuitem]", classes) == header_rows, (
        "one menu, drawn the same from the header and the row"
    )


@pytest.mark.parametrize("width", [800, 1600])
def test_the_header_menu_opens_left_aligned_to_its_chevron_at_every_width(page, titled, width):
    page.set_viewport_size({"width": width, "height": 860})
    open_app(page, "light", titled[0])
    page.click(".title-chevron")
    page.get_by_role("menu").wait_for()
    chevron = page.eval_on_selector(".title-chevron", "e => e.getBoundingClientRect().left")
    menu = page.eval_on_selector("[role=menu]", "e => e.getBoundingClientRect().left")
    assert round(menu) == round(chevron), (menu, chevron)


@pytest.mark.parametrize("theme", ["light", "dark"])
@pytest.mark.parametrize("width", [800, 1600])
def test_the_copy_notice_sits_above_the_composer(page, titled, width, theme):
    page.set_viewport_size({"width": width, "height": 860})
    open_app(page, theme, titled[0])
    row_menu(page, titled[0], "right-click").get_by_role("menuitem", name="Copy session ID").click()
    notice = page.get_by_role("status").filter(has_text="Copied session ID")
    notice.wait_for()
    got = page.evaluate("""() => {
        const n = document.querySelector('.flash-notice').getBoundingClientRect();
        const c = document.getElementById('composer').getBoundingClientRect();
        return {bottom: n.bottom, top: c.top, centre: n.left + n.width / 2,
                composer: c.left + c.width / 2};
    }""")
    assert got["bottom"] <= got["top"], f"the notice overlaps the composer: {got}"
    assert abs(got["centre"] - got["composer"]) <= 1, f"centred on the composer: {got}"
    page.screenshot(path=str(PROOF / f"session-actions-copy-notice-{theme}-{width}.png"))


def test_the_filter_menu_is_the_same_keyboard_menu_and_gives_focus_back(page, titled):
    open_app(page, "light", titled[0])
    button = page.get_by_role("button", name="Filter actions (All)")
    button.focus()
    page.keyboard.press("Enter")
    page.get_by_role("menu", name="Filter actions").wait_for()
    focused = "() => document.activeElement?.textContent"
    assert page.evaluate(focused) == "✓ All"
    page.keyboard.press("ArrowDown")
    assert page.evaluate(focused) == "Running"
    page.keyboard.press("Escape")
    assert page.get_by_role("menu").count() == 0
    assert page.evaluate("document.activeElement.dataset.filterKey") == CWD
    page.keyboard.press("Enter")
    page.keyboard.press("End")
    page.keyboard.press("Enter")
    assert page.get_by_role("menu").count() == 0
    page.wait_for_function(
        "() => document.activeElement?.getAttribute('aria-label') === 'Filter actions (Awaiting)'"
    )  # focus lands on the rebuilt filter button


def test_a_right_click_menu_hides_the_hover_button_it_would_cover(page, titled):
    sid = titled[1]
    open_app(page, "light", titled[0])
    kebab = f"li:has(> .session-row[data-id='{sid}']) .session-kebab"
    shown = "sel => getComputedStyle(document.querySelector(sel)).visibility"
    row_menu(page, sid, "right-click")
    assert page.evaluate(shown, kebab) == "hidden", "the menu at the pointer covers the button"
    page.keyboard.press("Escape")
    row_menu(page, sid, "kebab")
    assert page.evaluate(shown, kebab) == "visible", "a menu under the button keeps it"
    page.keyboard.press("Escape")


def test_a_derived_title_opens_the_rename_box_without_its_ellipsis(page, titled):
    # Opening a session runs the fake server's canned turn, whose first
    # message is longer than 60 characters: its derived title ends in one.
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    open_app(page, "light", sid)
    page.wait_for_function(
        "() => document.querySelector('.thread-title')?.textContent.endsWith('\u2026')"
    )
    label = page.locator(".thread-title").inner_text()
    page.click(".title-chevron")
    page.get_by_role("menuitem", name="Rename").click()
    box = page.get_by_role("textbox", name="Session title")
    assert box.input_value() == label[:-1] and len(label) == 61, label
    box.press("Enter")
    assert box.count() == 0
    assert rows()[sid]["title"] == label, "an unchanged box saves nothing"
