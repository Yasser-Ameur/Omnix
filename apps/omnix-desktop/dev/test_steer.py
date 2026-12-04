"""From the user's side: steering a running turn, against the
real fake_server.py and the real ui/ in Chromium.

While a turn runs the composer stays usable and Stop stays shown. Enter
posts `POST /sessions/{id}/steer {text, expected_turn}` and draws the
message as a user card marked "Steering" until the server logs it (a
`user` item with `steer: true`), when the marker goes and the card is the
logged one, drawn once, which a reload replays in the same place. Tab
queues the message instead, as a removable chip above the field, and Stop
still stops. fake_server.py answers a steer while the session runs with
202 and logs its `user` item a moment later, and 409 otherwise.

Run: python -m pytest dev/test_steer.py (from apps/omnix-desktop).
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
API_PORT = 31563
UI_PORT = 8563
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/steering"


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


def open_running(page, cwd=CWD):
    """A fresh session, selected: opening its stream starts the fake's
    canned turn, which runs for several seconds before it parks."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": cwd})["id"]
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    page.wait_for_selector("#stop-turn:not([hidden])")
    return sid


def logged_steers(sid):
    return [
        it for it in call("GET", f"/sessions/{sid}")
        if it.get("item") == "user" and it.get("data", {}).get("steer") is True
    ]


def test_enter_while_running_steers_and_the_card_is_marked_until_logged(page):
    sid = open_running(page)
    posted = []
    page.on(
        "request",
        lambda r: posted.append((r.url, r.post_data)) if r.method == "POST" else None,
    )
    field = page.get_by_role("textbox", name="Message")
    assert field.is_enabled() and field.is_editable()
    field.fill("also check the retry path")
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/steer")) as sent:
        field.press("Enter")
    assert json.loads(sent.value.post_data)["text"] == "also check the retry path"

    card = page.locator(".user-turn", has_text="also check the retry path")
    card.get_by_text("Steering").wait_for()
    steers = [url for url, _ in posted if url.endswith(f"/sessions/{sid}/steer")]
    assert len(steers) == 1
    assert not any(url.endswith(f"/sessions/{sid}/turns") for url, _ in posted)
    assert page.locator("#stop-turn").is_visible(), "Stop stays while steering"
    assert field.input_value() == ""

    card.get_by_text("Steering").wait_for(state="detached", timeout=5000)
    assert len(logged_steers(sid)) == 1
    assert card.count() == 1, "the logged steer replaces the pending card, never adds one"

    page.reload()
    page.click(f".session-row[data-id='{sid}']")
    replayed = page.locator(".user-turn", has_text="also check the retry path")
    replayed.first.wait_for()
    assert replayed.count() == 1
    assert replayed.get_by_text("Steering").count() == 0


def test_tab_queues_a_removable_chip_and_stop_still_stops(page):
    sid = open_running(page)
    posted = []
    page.on("request", lambda r: posted.append(r.url) if r.method == "POST" else None)
    field = page.get_by_role("textbox", name="Message")
    field.fill("first queued")
    field.press("Tab")
    field.fill("second queued")
    field.press("Tab")

    chips = page.get_by_role("list", name="Queued messages").get_by_role("listitem")
    assert chips.all_inner_texts() == ["first queued", "second queued"]
    assert not any(u.endswith("/steer") or u.endswith("/turns") for u in posted)
    chips.filter(has_text="first queued").get_by_role(
        "button", name="Remove queued message"
    ).click()
    assert chips.all_inner_texts() == ["second queued"]

    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/abort")):
        page.get_by_role("button", name="Stop", exact=True).click()
    assert logged_steers(sid) == []


def test_a_queued_message_is_sent_once_the_turn_ends_on_its_own(page):
    sid = open_running(page)
    field = page.get_by_role("textbox", name="Message")
    field.fill("after the turn")
    field.press("Tab")
    chips = page.get_by_role("list", name="Queued messages").get_by_role("listitem")
    assert chips.all_inner_texts() == ["after the turn"]

    # The canned turn parks on an approval; allowing it ends the turn.
    # Stop stays up while the card waits, since it cancels it.
    page.locator("#approval-card:not([hidden])").wait_for(timeout=15000)
    parked = next(
        it["data"] for it in call("GET", f"/sessions/{sid}") if it.get("item") == "approval.needed"
    )
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        call(
            "POST",
            f"/sessions/{sid}/decisions",
            {"turn": "", "tool_call_id": parked["tool_call_id"], "allow": True, "remember": False},
        )
    assert json.loads(sent.value.post_data)["text"] == "after the turn"
    page.get_by_role("list", name="Queued messages").wait_for(state="hidden")


def test_stop_hands_the_queue_and_an_untaken_steer_back_to_the_composer(page):
    sid = open_running(page)
    field = page.get_by_role("textbox", name="Message")
    field.fill("queued one")
    field.press("Tab")
    field.fill("steer one")
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/steer")):
        field.press("Enter")
    page.get_by_role("button", name="Stop", exact=True).click()

    page.wait_for_function(
        "want => document.querySelector('#turn-input').value === want",
        arg="steer one\nqueued one",
    )
    assert page.locator(".user-turn.is-steering").count() == 0
    assert page.get_by_role("list", name="Queued messages").is_hidden()
    assert page.evaluate(
        "(() => { const t = document.querySelector('#turn-input');"
        " return t.scrollHeight <= t.clientHeight + 1; })()"
    ), "the field grows to show the whole handed back draft"
    time.sleep(0.8)
    assert logged_steers(sid) == [], "the stopped turn never took the steer"


def test_stop_racing_a_natural_end_still_hands_back_and_sends_nothing(page):
    """Stop lands as the turn ends on its own: the server logs `end_turn`
    and drops the steer it held. The client reads that as the stop it asked
    for: the steer and the queue come back to the composer, no card stays
    "Steering", and nothing is sent as a new turn."""
    sid = open_running(page, cwd="C:/work/stop-race")
    posted = []
    page.on("request", lambda r: posted.append(r.url) if r.method == "POST" else None)
    field = page.get_by_role("textbox", name="Message")
    field.fill("queued two")
    field.press("Tab")
    field.fill("steer two")
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/steer")):
        field.press("Enter")
    page.get_by_role("button", name="Stop", exact=True).click()

    page.wait_for_function(
        "want => document.querySelector('#turn-input').value === want",
        arg="steer two\nqueued two",
    )
    page.wait_for_selector("#stop-turn", state="hidden")
    assert page.locator(".user-turn.is-steering").count() == 0
    assert page.get_by_role("list", name="Queued messages").is_hidden()
    time.sleep(0.8)
    assert not any(u.endswith(f"/sessions/{sid}/turns") for u in posted), posted
    assert logged_steers(sid) == []


def test_an_interrupted_edit_reads_as_an_attempted_change(page):
    """An Edit a Stop cut off may never have run, so its diff is folded
    behind the attempted change toggle with quiet totals, and its
    Interrupted word is never red."""
    page.goto(UI)
    page.click(".session-row[data-id='interrupted-edit']")
    card = page.locator(".tool-card.not-applied").first
    card.wait_for(state="attached")
    if card.is_hidden():
        page.locator(".activity-summary-line").first.click()
    card.wait_for()
    # The muted word before the duration, as an exec card draws an
    # interrupted call; nothing on the card reads red.
    status = card.locator(".tool-card-header .tool-card-exit")
    assert status.inner_text() == "Interrupted"
    assert card.locator(".is-failed").count() == 0
    assert "is-error" not in (card.get_attribute("class") or "")
    assert card.locator(".tool-card-body").is_hidden()
    toggle = card.get_by_role("button", name="Show the attempted change")
    toggle.click()
    assert card.locator(".tool-card-body").is_visible()


def test_stop_settles_a_running_agent_card(page):
    """A Stop while an agent card still reads Running closes it as
    Interrupted, in quiet ink and never red: the fake closes the open call
    with the `aborted` error result the real server logs for it."""
    open_running(page)
    status = page.locator(".agent-group .agent-group-status").first
    status.wait_for()
    assert status.inner_text() == "Running"
    page.get_by_role("button", name="Stop", exact=True).click()
    page.wait_for_selector("#stop-turn", state="hidden")
    page.wait_for_function(
        "() => document.querySelector('.agent-group .agent-group-status').textContent !== 'Running'"
    )
    assert status.inner_text() == "Interrupted"
    card = page.locator(".line.agent-group").first
    assert "is-failed" not in (card.get_attribute("class") or "")


@pytest.mark.parametrize("neighbour", [True, False])
def test_a_row_a_snapshot_left_out_keeps_its_queue_and_draft(page, neighbour):
    """The server leaves out of a `session.list` a row it could not read
    just then (a log read that failed for a moment). Only the row goes:
    when its next row brings it back, the queued chip and the draft typed
    while the turn ran are still there, with or without a neighbour to
    move to meanwhile."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/steer-omit"})["id"]
    other = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/steer-omit"})["id"]
    current = {r["id"]: r for r in call("GET", "/sessions")}
    row = dict(current[sid], running=True, awaiting=False)
    kept = [current[other]] if neighbour else []
    snapshot = {"frames": [("session.list", [row, *kept])]}

    def firehose(route):
        body = "".join(f"event: {kind}\ndata: {json.dumps(data)}\n\n"
                       for kind, data in snapshot["frames"])
        route.fulfill(status=200, content_type="text/event-stream", body=body,
                      headers={"Access-Control-Allow-Origin": "*"})

    page.route(lambda url: url.split("?")[0].endswith(f":{API_PORT}/events"), firehose)
    page.goto(UI)
    # The boot opens the first row on its own; a click before it lands
    # would lose to it.
    page.wait_for_selector(".session-row[aria-current='true']")
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    page.wait_for_selector("#stop-turn:not([hidden])")
    field = page.get_by_role("textbox", name="Message")
    field.fill("queued while unread")
    field.press("Tab")
    field.fill("draft while unread")
    chips = page.get_by_role("list", name="Queued messages").get_by_role("listitem")
    assert chips.all_inner_texts() == ["queued while unread"]

    snapshot["frames"] = [("session.list", kept)]
    page.wait_for_selector(f".session-row[data-id='{sid}']", state="detached", timeout=15000)
    if neighbour:
        page.wait_for_selector(f".session-row[data-id='{other}'][aria-current='true']")
    assert page.get_by_role("list", name="Queued messages").is_hidden()
    assert field.input_value() == ""

    snapshot["frames"].append(("session.changed", row))
    page.click(f".session-row[data-id='{sid}']", timeout=15000)
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    chips.first.wait_for()
    assert chips.all_inner_texts() == ["queued while unread"]
    assert field.input_value() == "draft while unread"
