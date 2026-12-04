"""From the user's side: undo a turn's file changes, against the
real fake_server.py and the real ui/ in Chromium.

The canned turn changes two files (a delegated Edit of src/parse.rs, then
an allowed apply_patch of src/lib.rs) and its log carries a `checkpoint`
item `{turn, snapshot, repo}` and, just before `turn.done`, a
`checkpoint.files` item that also names a Cargo.lock a command rewrote.
Its card reads "Edited 3 files", the Cargo.lock as a row without
counts, so it names every file its Undo writes back, and offers Undo. Undo first asks in a dialog
listing all three of the server's files; Cancel posts nothing,
confirming posts `POST /sessions/{id}/turns/{turn}/undo`, and the card then
reads "Undone" with a Redo button, which posts `.../redo` and gives the
card its Undo back. An undo takes the turn's changes out of the branch
bar's totals and a redo puts them back, and neither makes the session
read as running. The state is drawn from the log's `undo` and `redo`
items alone, so a reload shows the same card. A refused undo (409) shows
the server's reason and leaves the card as it was. A turn that wrote only
through a command gets a card listing the server's files, with Undo. A
log a killed server left ending with a `user` item and no `turn.done`
still offers Undo once the row reads idle.

Run: python -m pytest dev/test_undo.py (from apps/omnix-desktop).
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
API_PORT = 31565
UI_PORT = 8565
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/undoing"
CHANGED = ["src/parse.rs", "src/lib.rs", "Cargo.lock"]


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


def running(sid):
    return next(r for r in call("GET", "/sessions") if r["id"] == sid)["running"]


def items_of(sid, kind):
    return [i for i in call("GET", f"/sessions/{sid}") if i.get("item") == kind]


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
def edited(servers):
    """A session whose one canned turn changed two files and finished;
    returns its id and the turn id `POST /turns` answered."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    turn = call("POST", f"/sessions/{sid}/turns", {"text": "Undo: edit the files"})["turn"]
    for _ in range(150):
        if next(r for r in call("GET", "/sessions") if r["id"] == sid)["awaiting"]:
            break
        time.sleep(0.1)
    call("POST", f"/sessions/{sid}/decisions",
         {"turn": "", "tool_call_id": "tc_2", "allow": True, "remember": False})
    for _ in range(100):
        if items_of(sid, "turn.done"):
            break
        time.sleep(0.05)
    [checkpoint] = items_of(sid, "checkpoint")
    assert checkpoint["data"]["turn"] == turn, checkpoint
    return sid, turn


@pytest.fixture
def page(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        yield browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        browser.close()


def open_card(page, sid):
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    card = page.locator(".files-changed-card", has_text="Edited 3 files")
    card.wait_for()
    return card


def diff_totals(page):
    totals = page.locator(".diff-bar-totals")
    return totals.inner_text() if totals.count() and totals.is_visible() else None


def undo_button(card):
    return card.get_by_role("button", name="Undo", exact=True)


def test_undo_asks_listing_the_files_then_reads_undone_with_redo_and_survives_a_reload(page, edited):
    sid, turn = edited
    card = open_card(page, sid)
    before = diff_totals(page)
    assert before, "the turn's changes show in the branch bar"

    rows = card.locator(".file-row")
    assert rows.count() == len(CHANGED), "the card lists every file its Undo writes back"
    lock_row = card.locator(".file-row", has_text="Cargo.lock").inner_text()
    assert "+" not in lock_row, "a command's file has no counts"
    undo_button(card).click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    dialog.wait_for()
    text = dialog.inner_text()
    for path in CHANGED:
        assert path in text, f"the dialog lists every file the server restores: {text!r}"
    assert dialog.locator("li").count() == rows.count(), "the card and the dialog agree"
    dialog.get_by_role("button", name="Cancel").click()
    dialog.wait_for(state="detached")
    assert items_of(sid, "undo") == [], "Cancel posts nothing"

    undo_button(card).click()
    dialog.wait_for()
    dialog.get_by_role("button", name="Undo", exact=True).click()
    dialog.wait_for(state="detached")
    card.get_by_text("Undone", exact=True).wait_for()
    redo = card.get_by_role("button", name="Redo", exact=True)
    redo.wait_for()
    assert undo_button(card).count() == 0, "an undone card offers Redo, not Undo"
    [undo] = items_of(sid, "undo")
    assert undo["data"]["turn"] == turn, undo
    page.wait_for_function("() => !document.querySelector('.diff-bar-totals')?.checkVisibility()")
    assert running(sid) is False, "an undo starts no turn"

    # The transcript draws only from log items: a reload shows the same card.
    card = open_card(page, sid)
    card.get_by_text("Undone", exact=True).wait_for()
    card.get_by_role("button", name="Redo", exact=True).click()
    undo_button(card).wait_for()
    assert card.get_by_text("Undone", exact=True).count() == 0
    [redo_item] = items_of(sid, "redo")
    assert redo_item["data"]["turn"] == turn, redo_item
    page.locator(".diff-bar-totals").wait_for()
    assert diff_totals(page) == before, "a redo puts the totals back"
    assert running(sid) is False, "a redo starts no turn"

    card = open_card(page, sid)
    undo_button(card).wait_for()


def test_a_refused_undo_shows_the_servers_reason_and_keeps_the_card(page, edited):
    sid, turn = edited
    card = open_card(page, sid)
    reason = "src/lib.rs changed since this turn"
    page.route(
        f"**/sessions/{sid}/turns/{turn}/undo",
        lambda route: route.fulfill(
            status=409,
            headers={"Access-Control-Allow-Origin": "*", "Content-Type": "application/json"},
            body=json.dumps({"error": reason}),
        ),
    )
    undo_button(card).click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    dialog.get_by_role("button", name="Undo", exact=True).click()
    page.get_by_text(reason).wait_for()
    dialog.get_by_role("button", name="Try again", exact=True).wait_for()
    assert card.get_by_text("Undone", exact=True).count() == 0
    assert undo_button(card).is_visible(), "the card still offers Undo after a refusal"


def test_a_turn_that_wrote_only_through_a_command_gets_a_card_with_undo(page, servers):
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    turn = call("POST", f"/sessions/{sid}/turns", {"text": "Undo: cmd update the lock"})["turn"]
    for _ in range(100):
        if items_of(sid, "turn.done"):
            break
        time.sleep(0.05)
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    card = page.locator(".files-changed-card", has_text="Edited 2 files")
    card.wait_for()
    for path in ["Cargo.lock", "src/gen.rs"]:
        card.get_by_text(path, exact=True).wait_for()
    undo_button(card).click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    assert "src/gen.rs" in dialog.inner_text()
    dialog.get_by_role("button", name="Undo", exact=True).click()
    card.get_by_text("Undone", exact=True).wait_for()
    [undo] = items_of(sid, "undo")
    assert undo["data"] == {"turn": turn, "files": ["Cargo.lock", "src/gen.rs"]}, undo


def test_a_log_a_killed_server_left_mid_turn_still_offers_undo(page, servers):
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{sid}/turns", {"text": "Undo: killed update the lock"})
    for _ in range(100):
        if len(items_of(sid, "user")) == 2:
            break
        time.sleep(0.05)
    assert running(sid) is False
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    card = page.locator(".files-changed-card", has_text="Edited 2 files")
    card.wait_for()
    button = undo_button(card)
    page.wait_for_function(
        "() => !document.querySelector('.files-changed-undo')?.disabled"
    )
    assert button.is_enabled(), "the replayed cut-off turn does not hold Undo back"


def chevron_gap(card):
    """How far the header chevron's right edge sits from the first row's
    chevron, or from the card's content edge on a card with no counts. An
    open chevron is rotated, so each right edge is read untransformed."""
    return card.evaluate(
        """c => {
          const right = (q) => {
            const el = c.querySelector(q);
            if (!el) return undefined;
            const r = el.getBoundingClientRect();
            return (r.left + r.right) / 2 + el.offsetWidth / 2;
          };
          const edge = right('.file-row .chevron') ?? right('.files-changed-top');
          return edge - right('.files-changed-tail > .chevron');
        }"""
    )


def test_the_header_chevron_keeps_the_right_edge_with_or_without_counts(page, edited):
    sid, _ = edited
    counted = chevron_gap(open_card(page, sid))
    cmd = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{cmd}/turns", {"text": "Undo: cmd update the lock"})
    for _ in range(100):
        if items_of(cmd, "turn.done"):
            break
        time.sleep(0.05)
    page.click(f".session-row[data-id='{cmd}']")
    card = page.locator(".files-changed-card", has_text="Edited 2 files")
    card.wait_for()
    assert card.locator(".files-changed-stat").is_hidden(), "a command's files carry no totals"
    assert card.locator(".file-row-note").first.inner_text() == "no diff"
    assert abs(chevron_gap(card) - counted) < 1, "the chevron stays at the right edge"
    assert abs(counted) < 1, "the header chevron sits in the rows' chevron column"


def test_undo_waiting_on_an_approval_says_so(page, edited):
    sid, _ = edited
    card = open_card(page, sid)
    call("POST", f"/sessions/{sid}/turns", {"text": "Undo: edit the files"})
    button = card.locator(".files-changed-undo").first
    # The row turns running, then awaiting; the tooltip follows each.
    page.wait_for_function(
        "() => document.querySelector('.files-changed-undo')?.title"
        " === 'Unavailable while a turn is waiting for approval'"
    )
    assert button.is_disabled()


def column_gaps(card):
    """How far the header's diff mark and title sit from the first row's
    file icon and path, left edge to left edge."""
    return card.evaluate(
        """card => {
            const left = (sel) => card.querySelector(sel).getBoundingClientRect().left;
            return [
                left('.files-changed-header .files-changed-glyph') - left('.file-row .file-icon'),
                left('.files-changed-title') - left('.file-row .path-chip'),
            ];
        }"""
    )


def test_the_header_title_sits_flush_left_in_the_rows_path_column(page, edited):
    sid, _ = edited
    counted = open_card(page, sid)
    cmd = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{cmd}/turns", {"text": "Undo: cmd update the lock"})
    for _ in range(100):
        if items_of(cmd, "turn.done"):
            break
        time.sleep(0.05)
    for gap in column_gaps(counted):
        assert abs(gap) < 1, "the counted card's title is not centred"
    page.click(f".session-row[data-id='{cmd}']")
    card = page.locator(".files-changed-card", has_text="Edited 2 files")
    card.wait_for()
    for gap in column_gaps(card):
        assert abs(gap) < 1, "the command-only card's title is not centred"



def allow_the_canned_patch(sid):
    for _ in range(150):
        if next(r for r in call("GET", "/sessions") if r["id"] == sid)["awaiting"]:
            break
        time.sleep(0.1)
    call("POST", f"/sessions/{sid}/decisions",
         {"turn": "", "tool_call_id": "tc_2", "allow": True, "remember": False})


def test_undoing_a_later_turn_gives_the_diff_pane_back_the_earlier_rows(page, edited):
    sid, _ = edited
    later = call("POST", f"/sessions/{sid}/turns", {"text": "Undo: edit the files"})["turn"]
    allow_the_canned_patch(sid)
    for _ in range(100):
        if len(items_of(sid, "turn.done")) == 2:
            break
        time.sleep(0.05)
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    cards = page.locator(".files-changed-card", has_text="Edited 3 files")
    cards.nth(1).wait_for()
    undo_button(cards.nth(1)).click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    dialog.get_by_role("button", name="Undo", exact=True).click()
    cards.nth(1).get_by_text("Undone", exact=True).wait_for()
    [undo] = items_of(sid, "undo")
    assert undo["data"]["turn"] == later, undo
    page.get_by_role("button", name="Toggle the diff review pane").click()
    rows = page.locator(".pane-file-row")
    rows.first.wait_for()
    text = " ".join(rows.all_inner_texts())
    for path in ["src/parse.rs", "src/lib.rs"]:
        assert path in text, f"the earlier turn's {path} is still changed on disk: {text!r}"


def test_the_server_refuses_an_undo_confirmed_while_a_turn_waits(page, edited):
    sid, turn = edited
    card = open_card(page, sid)
    undo_button(card).click()
    dialog = page.locator("[role=dialog], [role=alertdialog]")
    dialog.wait_for()
    call("POST", f"/sessions/{sid}/turns", {"text": "Undo: edit the files"})
    for _ in range(150):
        if next(r for r in call("GET", "/sessions") if r["id"] == sid)["awaiting"]:
            break
        time.sleep(0.1)
    dialog.get_by_role("button", name="Undo", exact=True).click()
    dialog.get_by_text("a turn is waiting for approval").wait_for()
    assert items_of(sid, "undo") == [], "a refused undo logs nothing"

