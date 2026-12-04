"""From the user's side, against fake_server.py and the real ui/
in Chromium: a parent agent's message drawn with its `From parent` label.

Run: python -m pytest dev/test_sweep.py (from apps/omnix-desktop).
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
API_PORT = 31681
UI_PORT = 8681
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
CWD = "C:/work/sweep-project"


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


def quiet_session(title, items=()):
    """A session whose canned turn never runs (a publish marks it started)."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": CWD})["id"]
    call("POST", f"/sessions/{sid}/rename", {"title": title})
    call("POST", "/dev/publish", {"session": sid, "items": [
        {"item": "user", "data": {"text": f"{title} task"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
        *items,
    ]})
    return sid


def open_session(page, sid):
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")


def test_a_parents_message_carries_a_from_parent_label_and_the_persons_none(page):
    sid = quiet_session("Parent", [
        {"item": "user", "data": {"text": "also check the docs", "steer": True, "from": "parent"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
        {"item": "user", "data": {"text": "and now the tests", "from": "parent"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "3"}},
    ])
    open_session(page, sid)
    for text in ("also check the docs", "and now the tests"):
        card = page.locator(".user-turn", has_text=text)
        label = card.locator(".turn-label", has_text="From parent")
        label.wait_for()
        # Sentence case, as `Goal` and `Loop` read.
        assert label.inner_text() == "From parent"
    assert page.locator(".user-turn", has_text="Parent task").locator(".turn-label").count() == 0


def run_command(page, text):
    box = page.locator("#composer textarea")
    box.fill(text)
    box.press("Enter")


def test_history_lists_past_prompts_most_used_first_and_a_pick_fills_the_field(page):
    sid = quiet_session("History")
    open_session(page, sid)
    page.evaluate("""() => localStorage.setItem("omnix:prompt-history", JSON.stringify([
        {text: "cargo test", at: Date.now() - 1000},
        {text: "explain the router\\nin detail", at: Date.now() - 900},
        {text: "cargo test", at: Date.now() - 800},
    ]))""")
    run_command(page, "/history")
    menu = page.locator(".slash-menu")
    menu.wait_for()
    rows = menu.locator(".history-row")
    assert rows.count() == 2
    assert rows.nth(0).locator(".slash-name").inner_text() == "cargo test"
    assert rows.nth(0).locator(".slash-desc").inner_text() == "sent 2 times"
    assert rows.nth(1).locator(".slash-name").inner_text() == "explain the router"
    page.keyboard.press("ArrowDown")
    page.keyboard.press("Enter")
    menu.wait_for(state="hidden")
    assert page.locator("#composer textarea").input_value() == "explain the router\nin detail"
    assert page.locator(".user-turn", has_text="/history").count() == 0, "a command is never a message"


def test_history_with_nothing_sent_says_so(page):
    sid = quiet_session("History empty")
    open_session(page, sid)
    page.evaluate("() => localStorage.removeItem('omnix:prompt-history')")
    run_command(page, "/history")
    page.locator(".flash-notice", has_text="No prompt history yet").wait_for()


def test_a_sent_prompt_joins_the_history(page):
    sid = quiet_session("History send")
    open_session(page, sid)
    page.evaluate("() => localStorage.removeItem('omnix:prompt-history')")
    run_command(page, "remember this prompt")
    page.wait_for_function("() => (localStorage.getItem('omnix:prompt-history') || '').includes('remember this prompt')")


def test_effort_sets_the_chip_for_the_next_turn_and_refuses_an_unknown_level(page):
    sid = quiet_session("Effort")
    open_session(page, sid)
    run_command(page, "/effort ultra")
    page.locator(".flash-notice", has_text="Unknown effort ultra; claude-sonnet-5 takes: low, medium, high").wait_for()
    run_command(page, "/effort high")
    page.locator(".flash-notice", has_text="Effort high for the next turn").wait_for()
    page.locator(".effort-chip", has_text="High").wait_for()
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "go on")
    body = json.loads(sent.value.post_data)
    assert body["effort"] == "high", body
    # The next turn's effort alone. `/effort` pins no
    # model or provider of its own (the turn carries whatever the session's
    # picker seed would send anyway), the picker never stores its effort,
    # and the turn after goes back to the seed's.
    page.wait_for_selector("#stop-turn", state="hidden", timeout=15000)
    # Once that turn ran, the chip reads the effort
    # the next turn goes with, never the one turn's High.
    page.wait_for_function(
        "() => { const c = document.querySelector('.effort-chip'); return c && (c.hidden || c.textContent !== 'High'); }",
        timeout=15000,
    )
    page.wait_for_timeout(300)
    chip = page.locator(".effort-chip")
    assert chip.is_hidden() or chip.inner_text() != "High"
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "and then")
    after = json.loads(sent.value.post_data)
    assert after.get("effort") != "high", after
    assert (body.get("model"), body.get("provider")) == (after.get("model"), after.get("provider")), (body, after)
    stored = page.evaluate(f"() => localStorage.getItem('omnix:model-picker:{sid}')")
    assert stored is None or json.loads(stored).get("effort") != "high", stored


def test_a_pending_effort_leaves_the_chip_on_a_session_switch_and_a_rewind(page):
    """`/effort` set and not yet sent is dropped on a
    session switch, so the chip there reads that session's own effort, never
    the pending Low its next turn would not send; a `/rewind` fork too."""
    sid = quiet_session("Pending effort", [
        {"item": "user", "data": {"text": "second ask"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
    ])
    other = quiet_session("Switched to")
    open_session(page, sid)
    chip = page.locator(".effort-chip")

    def not_low():
        page.wait_for_timeout(300)
        return chip.is_hidden() or chip.inner_text() != "Low"

    run_command(page, "/effort low")
    page.locator(".effort-chip", has_text="Low").wait_for()
    page.click(f".session-row[data-id='{other}']")
    page.wait_for_selector(f".session-row[data-id='{other}'][aria-current='true']")
    assert not_low(), "the pending effort followed the switch"
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    run_command(page, "/effort low")
    page.locator(".effort-chip", has_text="Low").wait_for()
    run_command(page, "/rewind")
    page.wait_for_function(
        "() => document.querySelector('#composer textarea')?.value === 'second ask'", timeout=15000
    )
    assert not_low(), "the pending effort followed the rewind fork"


def test_a_one_turn_effort_stays_one_turn_after_a_reload(page):
    """The replayed `route` of a turn `/effort` set
    alone never becomes the picker's stored effort, so after a reload the
    next turn goes without it and the chip does not read it."""
    sid = quiet_session("Effort reload")
    open_session(page, sid)
    run_command(page, "/effort high")
    page.locator(".effort-chip", has_text="High").wait_for()
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "go on")
    assert json.loads(sent.value.post_data)["effort"] == "high"
    page.wait_for_selector("#stop-turn", state="visible", timeout=15000)
    page.wait_for_selector("#stop-turn", state="hidden", timeout=60000)
    open_session(page, sid)
    # The log's replay, the turn's `route` with it, joins the page at once,
    # so once its first message shows the chip reads what that route left.
    page.wait_for_function(
        "() => document.getElementById('transcript')?.textContent.includes('Effort reload task')",
        timeout=10000,
    )
    chip = page.locator(".effort-chip")
    assert chip.is_hidden() or chip.inner_text() != "High"
    stored = page.evaluate(f"() => localStorage.getItem('omnix:model-picker:{sid}')")
    assert stored is None or json.loads(stored).get("effort") != "high", stored
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "and then")
    after = json.loads(sent.value.post_data)
    assert after.get("effort") != "high", after


def one_turn_low(page, sid):
    """The picker at High, then a turn `/effort low` set alone, run to its
    end."""
    page.goto(UI)
    page.evaluate(
        "sid => localStorage.setItem('omnix:model-picker:' + sid, JSON.stringify("
        "{provider: null, model: 'claude-sonnet-5', effort: 'high'}))",
        sid,
    )
    open_session(page, sid)
    run_command(page, "/effort low")
    page.locator(".effort-chip", has_text="Low").wait_for()
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "go on")
    assert json.loads(sent.value.post_data)["effort"] == "low"
    page.wait_for_selector("#stop-turn", state="visible", timeout=15000)
    page.wait_for_selector("#stop-turn", state="hidden", timeout=60000)


def picker_effort(page, sid):
    stored = page.evaluate(f"() => localStorage.getItem('omnix:model-picker:{sid}')")
    return json.loads(stored).get("effort") if stored else None


def refused_send(page, sid, status=400, text="refused"):
    """One send the server refuses with `status`, waited out until the
    refusal was answered."""
    answered = []

    def refuse(route):
        if route.request.method == "POST" and not answered:
            answered.append(route.request.post_data)
            route.fulfill(status=status, content_type="application/json",
                          body=json.dumps({"error": "refused for the test"}),
                          headers={"Access-Control-Allow-Origin": "*"})
        else:
            route.continue_()
    page.route(f"**/sessions/{sid}/turns", refuse)
    with page.expect_response(lambda r: r.url.endswith(f"/sessions/{sid}/turns") and r.status == status):
        run_command(page, text)
    page.unroute(f"**/sessions/{sid}/turns")
    return json.loads(answered[0])


def replayed(page, title):
    """Waits until the open session's log replayed (its first message, the
    quiet session's `<title> task`, shows), so its `route` items were read:
    the chip is drawn from the picker first and only then from the replay."""
    page.wait_for_function(
        "t => (document.getElementById('transcript')?.textContent ?? '').includes(t)",
        arg=f"{title} task",
        timeout=10000,
    )


def switch_away_and_back(page, sid, other, title):
    page.click(f".session-row[data-id='{other}']")
    page.wait_for_selector(f".session-row[data-id='{other}'][aria-current='true']")
    replayed(page, f"{title} away")
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    replayed(page, title)


def chip_reads(page, text):
    page.wait_for_function(
        "t => document.querySelector('.effort-chip')?.textContent === t", arg=text, timeout=10000
    )


def next_effort(page, sid):
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "and then")
    return json.loads(sent.value.post_data).get("effort")


@pytest.mark.parametrize("back", ["switch", "reload"])
def test_a_failed_send_after_a_one_turn_effort_keeps_the_pickers_effort(page, back):
    """A send that fails after a one turn `/effort`
    keeps the picker's own effort, so once the log replays (a switch away
    and back, or a reload) neither the chip, the stored pick nor the next
    turn takes the one turn's Low."""
    sid = quiet_session(f"Failed send {back}")
    other = quiet_session(f"Failed send {back} away")
    one_turn_low(page, sid)
    refused_send(page, sid)
    if back == "switch":
        switch_away_and_back(page, sid, other, f"Failed send {back}")
    else:
        open_session(page, sid)
        replayed(page, f"Failed send {back}")
    chip_reads(page, "High")
    assert picker_effort(page, sid) == "high"
    assert next_effort(page, sid) == "high"


def test_a_pick_in_another_tab_reaches_the_kept_effort(page):
    """The kept picker effort is read from
    localStorage each time, so a pick in a second tab on the same session
    is what this tab's replay keeps, not its own stale copy."""
    sid = quiet_session("Two tabs")
    other = quiet_session("Two tabs away")
    one_turn_low(page, sid)
    second = page.context.new_page()
    second.goto(UI)
    second.click(f".session-row[data-id='{sid}']")
    second.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    second.click(".model-chip")
    second.locator(".effort-pill", has_text="Medium").click()
    second.locator(".effort-chip", has_text="Medium").wait_for()
    second.close()
    switch_away_and_back(page, sid, other, "Two tabs")
    chip_reads(page, "Medium")


def test_a_refused_one_turn_send_puts_the_kept_effort_back(page):
    """The restore branch itself. After a one turn
    Low ran (the picker's High kept), a one turn Medium the server refuses
    puts the kept High back rather than dropping it, so a replay keeps it."""
    sid = quiet_session("Refused one turn")
    other = quiet_session("Refused one turn away")
    one_turn_low(page, sid)
    run_command(page, "/effort medium")
    page.locator(".effort-chip", has_text="Medium").wait_for()
    assert refused_send(page, sid)["effort"] == "medium"
    switch_away_and_back(page, sid, other, "Refused one turn")
    chip_reads(page, "High")
    assert picker_effort(page, sid) == "high"
    assert next_effort(page, sid) == "high"


def test_a_one_turn_send_queued_by_a_409_goes_out_with_its_effort(page):
    """A one turn send answered 409 is queued, keeps
    the kept picker effort, and goes out from the queue at the one turn's
    level once the row reads idle; the picker's own stays after it."""
    sid = quiet_session("Queued one turn")
    other = quiet_session("Queued one turn away")
    one_turn_low(page, sid)
    run_command(page, "/effort medium")
    page.locator(".effort-chip", has_text="Medium").wait_for()
    refused_send(page, sid, status=409, text="queued ask")
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        # A row change for the idle session flushes its queue.
        call("POST", f"/sessions/{sid}/rename", {"title": "Queued one turn, renamed"})
    assert json.loads(sent.value.post_data).get("effort") == "medium"
    page.wait_for_selector("#stop-turn", state="hidden", timeout=60000)
    switch_away_and_back(page, sid, other, "Queued one turn")
    chip_reads(page, "High")
    assert picker_effort(page, sid) == "high"


def test_a_one_turn_send_whose_answer_is_lost_keeps_the_pickers_effort(page):
    """Sweep closing set: the server takes a one turn post but the client
    sees a network error, not an answer; the kept picker effort stays, so
    the taken turn's route never stores the one turn's level as the pick."""
    sid = quiet_session("Lost answer")
    other = quiet_session("Lost answer away")
    page.goto(UI)
    page.evaluate(
        "sid => localStorage.setItem('omnix:model-picker:' + sid, JSON.stringify("
        "{provider: null, model: 'claude-sonnet-5', effort: 'high'}))",
        sid,
    )
    open_session(page, sid)
    run_command(page, "/effort low")
    page.locator(".effort-chip", has_text="Low").wait_for()
    taken = []

    def lose(route):
        if route.request.method == "POST" and not taken:
            taken.append(route.fetch().status)
            route.abort()
        else:
            route.continue_()
    page.route(f"**/sessions/{sid}/turns", lose)
    run_command(page, "go on")
    for _ in range(100):
        if taken:
            break
        page.wait_for_timeout(50)
    assert taken == [202], taken
    page.unroute(f"**/sessions/{sid}/turns")
    # The server logged the taken turn's route, at the one turn's level.
    routes = [i["data"] for i in call("GET", f"/sessions/{sid}") if i.get("item") == "route"]
    assert routes and routes[-1].get("effort") == "low", routes
    # The client took the lost answer as a failed send and said so.
    page.wait_for_function(
        "() => /fetch/i.test(document.getElementById('transcript')?.textContent ?? '')", timeout=10000
    )
    switch_away_and_back(page, sid, other, "Lost answer")
    chip_reads(page, "High")
    assert picker_effort(page, sid) == "high"


def test_notify_turns_every_notification_on_or_off(page):
    sid = quiet_session("Notify")
    open_session(page, sid)
    run_command(page, "/notify off")
    page.locator(".flash-notice", has_text="Notifications off").wait_for()
    saved = call("GET", "/dev/desktop-settings")["notifications"]
    assert all(saved[k] is False for k in ("park", "turn_end", "child_done", "routine")), saved
    run_command(page, "/notify on")
    page.locator(".flash-notice", has_text="Notifications on").wait_for()
    saved = call("GET", "/dev/desktop-settings")["notifications"]
    assert all(saved[k] is True for k in ("park", "turn_end", "child_done", "routine")), saved
    run_command(page, "/notify")
    page.locator(".flash-notice", has_text="Notifications on; /notify on or /notify off").wait_for()


def test_mode_sets_the_next_turns_mode_in_the_terminals_words(page):
    sid = quiet_session("Mode")
    open_session(page, sid)
    # A bare `/mode` and Enter runs `/mode`, not the
    # `/model` listed before it.
    run_command(page, "/mode")
    page.locator(".flash-notice", has_text="/mode <mode>: ask, auto, edits, plan or bypass").wait_for()
    run_command(page, "/mode sideways")
    page.locator(".flash-notice", has_text="/mode <mode>: ask, auto, edits, plan or bypass").wait_for()
    run_command(page, "/mode edits")
    page.locator(".flash-notice", has_text="Mode: edits (acceptEdits) from the next turn").wait_for()
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith(f"/sessions/{sid}/turns")) as sent:
        run_command(page, "go")
    assert json.loads(sent.value.post_data)["mode"] == "acceptEdits"


def test_rewind_forks_before_the_nth_last_message_with_its_text_back(page):
    sid = quiet_session("Rewind", [
        {"item": "user", "data": {"text": "second ask"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
    ])
    open_session(page, sid)
    before = {r["id"] for r in call("GET", "/sessions")}
    run_command(page, "/rewind")
    page.wait_for_function(
        "() => document.querySelector('#composer textarea')?.value === 'second ask'", timeout=15000
    )
    after = {r["id"] for r in call("GET", "/sessions")}
    assert len(after - before) == 1, after - before
    run_command(page, "/rewind 9")
    page.locator(".flash-notice", has_text="There is no message 9 back").wait_for()


def test_copy_puts_the_nth_last_reply_on_the_clipboard(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        context = browser.new_context(viewport={"width": 1280, "height": 860})
        context.grant_permissions(["clipboard-read", "clipboard-write"], origin=f"http://127.0.0.1:{UI_PORT}")
        page = context.new_page()
        sid = quiet_session("Copy", [
            {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "first reply"}]}},
            {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "last reply"}]}},
        ])
        open_session(page, sid)
        run_command(page, "/copy")
        page.locator(".flash-notice", has_text="Copied the last reply").wait_for()
        assert page.evaluate("() => navigator.clipboard.readText()") == "last reply"
        run_command(page, "/copy 2")
        page.locator(".flash-notice", has_text="Copied the reply 2 back").wait_for()
        assert page.evaluate("() => navigator.clipboard.readText()") == "first reply"
        browser.close()


def test_a_fork_whose_session_was_left_mid_read_forks_nothing(page):
    """`/fork <n>` reads the log of the session it
    was typed in; once the person opened another while that read was out,
    nothing is forked, from either session."""
    sid = quiet_session("Left mid read", [
        {"item": "user", "data": {"text": "second ask"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
    ])
    other = quiet_session("Opened instead", [
        {"item": "user", "data": {"text": "other ask"}},
        {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "2"}},
    ])
    open_session(page, sid)
    held = []
    page.route(f"**/sessions/{sid}", lambda route: held.append(route))
    forks = []
    page.on("request", lambda r: forks.append(r.url) if r.url.endswith("/fork") else None)
    run_command(page, "/fork 1")
    for _ in range(100):
        if held:
            break
        page.wait_for_timeout(50)
    assert held, "the log read never went out"
    page.click(f".session-row[data-id='{other}']")
    page.wait_for_selector(f".session-row[data-id='{other}'][aria-current='true']")
    for route in list(held):
        route.continue_()
    page.wait_for_timeout(1500)
    assert forks == [], forks
    assert page.locator("#composer textarea").input_value() not in ("second ask", "other ask")


def test_a_log_that_cannot_be_read_is_said_for_copy_rewind_and_fork(page):
    """`/copy`, `/rewind` and `/fork <n>` read the log
    through one helper that says why it could not be read."""
    sid = quiet_session("Unreadable")
    open_session(page, sid)
    page.route(f"**/sessions/{sid}", lambda route: route.fulfill(
        status=500, content_type="application/json",
        body=json.dumps({"error": "the log is locked"}),
        headers={"Access-Control-Allow-Origin": "*"}))
    for command in ("/copy", "/rewind", "/fork 1"):
        run_command(page, command)
        page.locator(".flash-notice", has_text="The session could not be read").wait_for(timeout=5000)
        page.evaluate("() => { const f = document.querySelector('.flash-notice'); if (f) f.textContent = ''; }")
