"""The desktop client from the user's side, against the real fake_server.py and
the real ui/ in Chromium: the session stream resumes by `seq`, a long log
opens in pages, a lagged stream reads its gap, and the newer items the server
logs draw as the contract says (`tool.delta`, `reset`,
`/compact`, a `trust` proposal and `trust.decided`, a refused settings
file, a crash's `turn.done`, the child agent tools and a failed
`agent_done`), plus the account menu's Version row naming the commit.

The fake's `POST /dev/publish` logs items on a session as a turn would
(`lag` logs them unsent and sends the `stream.lagged` naming them, `drop`
closes the open streams), and `GET /dev/stream_opens` says what each
stream open asked for.

Run: python -m pytest dev/test_client_stream.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import itertools
import json
import os
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")


HERE = Path(__file__).resolve().parent
API_PORT = 31591
UI_PORT = 8591
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
FOLDERS = itertools.count()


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


def publish(sid, items, lag=False, drop=False):
    return call("POST", "/dev/publish", {"session": sid, "items": items, "lag": lag, "drop": drop})["last"]


def item(kind, data=None):
    return {"item": kind, "data": data or {}}


def opens(sid):
    return call("GET", f"/dev/stream_opens?session={sid}")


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


def session(*items):
    """A session in a folder of its own, its log `items` after a first
    finished turn; the canned turn never runs on it."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": f"C:/work/clients-{next(FOLDERS)}"})["id"]
    publish(sid, [item("user", {"text": "Start"}), item("text.delta", {"text": "Ready."}),
                  item("turn.done", {"stop": {"type": "end_turn"}, "ts": "1"}), *items])
    return sid


def open_session(page, sid):
    page.goto(UI)
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    page.locator("#transcript").get_by_text("Ready.").wait_for()


# Proof shots only when asked, as the other proof tests take their folder:
# `CLIENTS_PROOF_DIR=dev/screenshots python -m pytest dev/test_client_stream.py`
# rewrites the committed ones; a plain gate run writes nothing.
PROOF = os.environ.get("CLIENTS_PROOF_DIR")


def shoot(page, name):
    """`name` at 1280 and 800 px, light and dark, as docs/omnix-desktop.md's
    dev loop asks, then back to 1280 light; nothing unless `PROOF` is set."""
    if not PROOF:
        return
    for width in (1280, 800):
        page.set_viewport_size({"width": width, "height": 860})
        for theme in ("light", "dark"):
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_timeout(300)
            page.screenshot(path=str(Path(PROOF) / f"{name}-{width}-{theme}.png"))
    page.set_viewport_size({"width": 1280, "height": 860})
    page.evaluate("document.documentElement.setAttribute('data-theme', 'light')")


def stop_shown(page):
    return page.locator("#composer .stop-disc").is_visible()


def row_of(sid):
    return next(r for r in call("GET", "/sessions") if r["id"] == sid)


def transcript(page):
    return page.locator("#transcript").inner_text()


def test_a_session_opens_through_the_paged_log_and_follows_the_stream_after_its_last_seq(page):
    sid = session()
    last = publish(sid, [item("reminder", {"text": "x"}) for _ in range(520)]
                   + [item("text.delta", {"text": "Past the long log."})])
    open_session(page, sid)
    page.locator("#transcript").get_by_text("Past the long log.").wait_for()
    seen = opens(sid)
    # Each open reads two pages, the second after the first's 500 items.
    assert seen["log_reads"][:2] == [0, 500], seen
    assert seen["opens"] and all(o == {"after": last, "header": False} for o in seen["opens"]), seen


def test_a_dropped_stream_reconnects_after_the_last_seq_and_draws_nothing_twice(page):
    sid = session()
    open_session(page, sid)
    before = opens(sid)["opens"][-1]["after"]
    publish(sid, [item("text.delta", {"text": " Before the drop."})], drop=True)
    publish(sid, [item("text.delta", {"text": " After the drop."})])
    page.locator("#transcript").get_by_text("After the drop.", exact=False).wait_for(timeout=8000)
    seen = opens(sid)["opens"]
    assert seen[-1]["after"] > before, seen
    text = transcript(page)
    assert text.count("Before the drop.") == 1 and text.count("After the drop.") == 1, text


def test_a_lagged_stream_reads_the_gap_from_the_paged_log(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Go on"}), item("text.delta", {"text": "Missed one. "}),
                  item("text.delta", {"text": "Missed two."})], lag=True)
    page.locator("#transcript").get_by_text("Missed one. Missed two.").wait_for()
    publish(sid, [item("turn.done", {"stop": {"type": "end_turn"}, "ts": "2"})])
    assert transcript(page).count("Missed one.") == 1


def test_live_command_output_shows_under_its_card_until_the_result_replaces_it(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Build it"}),
                  item("tool.call", {"id": "c1", "name": "run_command", "input": {"command": ["make"]}, "ts": 1}),
                  item("tool.delta", {"call_id": "c1", "stream": "stdout", "text": "compiling a\n"}),
                  item("tool.delta", {"call_id": "c1", "stream": "stderr", "text": "warning: b\n"})])
    live = page.locator(".tool-card-live")
    live.wait_for()
    assert live.inner_text() == "compiling a\nwarning: b\n"
    page.wait_for_timeout(600)  # the card's entrance
    shoot(page, "clients-tool-delta")
    publish(sid, [item("tool.result", {"id": "c1", "is_error": False, "content": "compiling a\nwarning: b", "ts": 2})])
    live.wait_for(state="detached")


def test_a_reset_drops_the_partial_reply_and_says_the_retry_started(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Answer"}), item("text.delta", {"text": "Half a rep"}), item("reset")])
    page.locator("#transcript").get_by_text("Reply interrupted, retrying on the next model").wait_for()
    publish(sid, [item("text.delta", {"text": "The whole reply."}),
                  item("turn.done", {"stop": {"type": "end_turn"}, "ts": "3"})])
    page.locator("#transcript").get_by_text("The whole reply.").wait_for()
    assert "Half a rep" not in transcript(page)
    shoot(page, "clients-reset")


def test_slash_compact_posts_the_compact_route_and_draws_its_item(page):
    sid = session()
    open_session(page, sid)
    page.locator("#composer textarea").fill("/compact")
    page.locator(".slash-row", has_text="/compact").wait_for()
    page.keyboard.press("Enter")
    page.locator("#transcript .line.notice", has_text="gpt-oss-20b").wait_for()
    assert row_of(sid)["running"] is False, "a compaction after the turn starts none"
    assert not stop_shown(page)
    shoot(page, "clients-compact")
    assert any(i.get("item") == "compaction" for i in call("GET", f"/sessions/{sid}"))
    assert all(i.get("data", {}).get("text") != "/compact"
               for i in call("GET", f"/sessions/{sid}") if i.get("item") == "user")


def test_a_trust_proposal_lists_the_hooks_and_answers_through_the_decide_route(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("approval.needed", {
        "approval_id": "ap-t", "tool_call_id": "trust-1", "name": "trust", "kind": "trust",
        "input": {"root": "C:/work/app", "hooks_hash": "ff00", "hooks": [
            {"event": "PreToolUse", "matcher": "Bash", "type": "command", "command": "./scripts/lint.sh", "hash": "0123456789abcdef0123"},
            {"event": "Stop", "type": "command", "command": "notify-send done", "hash": "fedcba9876543210"}]},
        "turn": {"text": "Go", "attachments": [], "model": None, "effort": None, "mode": None}})])
    card = page.locator("#approval-card")
    card.get_by_text("Trust this project's hooks?").wait_for()
    text = card.inner_text()
    for part in ("PreToolUse · Bash", "./scripts/lint.sh", "0123456789ab", "notify-send done", "C:/work/app"):
        assert part in text, text
    assert not page.locator("#approval-card .allow-session").is_visible()
    page.wait_for_timeout(600)  # the card's entrance
    shoot(page, "clients-trust-card")
    with page.expect_request(lambda r: r.url.endswith(f"/sessions/{sid}/decisions") and r.method == "POST") as req:
        card.get_by_role("button", name="1. Trust these hooks (y)").click()
    body = json.loads(req.value.post_data)
    assert (body["tool_call_id"], body["allow"]) == ("trust-1", True), body
    publish(sid, [item("trust.decided", {"root": "C:/work/app", "hooks_hash": "ff00", "trusted": True})])
    page.locator("#transcript").get_by_text("Trusted the project hooks in C:/work/app").wait_for()


def test_a_refused_settings_file_a_scrub_notice_and_a_crash_draw_as_notices(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Run"}),
                  item("tool.call", {"id": "c2", "name": "run_command", "input": {"command": ["ls"]}, "ts": 1}),
                  item("approval.needed", {"approval_id": "ap2", "tool_call_id": "c2", "name": "run_command", "input": {"command": ["ls"]}}),
                  item("error", {"message": "Refused C:/work/app/.claude/settings.json: expected value at line 1 column 1. Every call waits for approval until it is fixed.", "kind": "settings"}),
                  item("error", {"message": "Removed GITHUB_TOKEN from the environment of commands and hooks.", "notice": True})])
    warning = page.locator("#transcript .line.notice.is-warning")
    warning.wait_for()
    assert ".claude/settings.json" in warning.inner_text()
    page.locator("#transcript").get_by_text("Removed GITHUB_TOKEN", exact=False).wait_for()
    assert page.locator("#approval-card").is_visible(), "neither settles the parked call"
    assert row_of(sid)["state"] == "awaiting", row_of(sid)
    assert "The turn ended with an error" not in transcript(page)
    page.wait_for_timeout(600)  # the card's entrance
    shoot(page, "clients-settings-notice")
    publish(sid, [item("turn.done", {"stop": {"type": "other", "reason": "crash"}, "ts": "4"})])
    page.locator("#transcript").get_by_text("Turn ended by a crash.").wait_for()
    shoot(page, "clients-crash")


def test_an_expired_cli_login_draws_its_error_then_the_fix_line(page):
    # The `auth` error is its first line, the fix under it.
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "hi"}),
                  item("error", {"message": "Failed to authenticate: OAuth session expired\nrun claude login in a terminal, then send again", "kind": "auth"}),
                  item("turn.done", {"stop": {"type": "other", "reason": "error"}, "ts": "2"})])
    fix = page.locator("#transcript .line.notice.is-fix")
    fix.wait_for()
    assert fix.inner_text() == "run claude login in a terminal, then send again"
    error = page.locator("#transcript .line.notice.is-error")
    assert error.count() == 1, transcript(page)
    assert error.inner_text() == "Error: Failed to authenticate: OAuth session expired"
    assert "The turn ended with an error" not in transcript(page)
    shoot(page, "clients-auth-error")


def test_the_child_agent_tools_and_a_failed_hand_back_draw_in_the_agent_cards(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Delegate"}),
                  item("tool.call", {"id": "w1", "name": "agent_wait", "input": {"id": "ses_child1", "timeout_secs": 30}, "ts": 1}),
                  item("tool.result", {"id": "w1", "is_error": False, "content": {"child_id": "ses_child1", "text": "All tests pass.", "timed_out": False, "aborted": False}, "ts": 2}),
                  item("tool.call", {"id": "s1", "name": "agent_send", "input": {"id": "ses_child1", "text": "Also the docs"}, "ts": 3}),
                  item("tool.result", {"id": "s1", "is_error": False, "content": {"child_id": "ses_child1", "queued": True}, "ts": 4}),
                  item("tool.call", {"id": "x1", "name": "agent_stop", "input": {"id": "ses_child1"}, "ts": 5}),
                  item("tool.result", {"id": "x1", "is_error": False, "content": {"child_id": "ses_child1", "stopped": ["ses_child2", "ses_child1"]}, "ts": 6}),
                  item("turn.done", {"stop": {"type": "end_turn"}, "ts": "5"}),
                  item("tool.call", {"id": "d1", "name": "agent_done", "input": {"child_id": "ses_child3"}}),
                  item("tool.result", {"id": "d1", "is_error": True, "content": {"child_id": "ses_child3", "error": "the child's turn panicked"}})])
    tr = page.locator("#transcript")
    tr.get_by_text("Agent failed: the child's turn panicked").wait_for(state="attached")
    text = page.locator("#transcript").evaluate("(el) => el.textContent")
    for part in ("Wait for agent", "Agent replied: All tests pass.", "Message agent", "Message queued",
                 "Stop agent", "Stopped 2 agents"):
        assert part in text, (part, text)
    assert page.locator(".line.agent-done.is-error").count() == 1
    assert page.locator(".tool-card .agent-link").count() == 3
    assert row_of(sid)["running"] is False, "a hand back after the turn starts none"
    assert not stop_shown(page)
    page.locator(".activity-summary-line").last.click()
    page.locator(".tool-card-agent-summary", has_text="Stopped 2 agents").wait_for()
    shoot(page, "clients-agent-tools")


def test_the_version_row_names_the_commit(page):
    open_session(page, session())
    assert not stop_shown(page)
    page.locator(".sidebar-footer").click()
    page.get_by_text("Version 0.0.0-dev (abc1234)").wait_for()
    shoot(page, "clients-version-row")


def test_slash_compact_with_trailing_text_or_during_a_turn_never_reaches_the_model(page):
    sent = []
    page.on("request", lambda r: sent.append(r.url) if r.method == "POST" else None)
    sid = session()
    open_session(page, sid)
    box = page.locator("#composer textarea")
    # A trailing space closes the menu; Enter still runs the command.
    box.fill("/compact ")
    box.press("Enter")
    page.locator("#transcript .line.notice", has_text="gpt-oss-20b").wait_for()
    assert box.input_value() == ""
    # During a turn it is refused with a notice, never steered or queued.
    publish(sid, [item("user", {"text": "Keep going"})])
    page.locator("#composer .stop-disc").wait_for()
    for keys in ("Enter", "Tab"):
        box.fill("/compact now")
        box.press(keys)
        page.locator(".flash-notice", has_text="/compact is not available while a turn runs").wait_for()
        assert box.input_value() == ""
    page.wait_for_timeout(300)
    assert not any(u.endswith(("/turns", "/steer")) for u in sent), sent
    assert sum(u.endswith("/compact") for u in sent) == 1, sent
    texts = [i["data"].get("text", "") for i in call("GET", f"/sessions/{sid}") if i.get("item") == "user"]
    assert not any("/compact" in t for t in texts), texts
    assert page.locator("#composer .queued-chip").count() == 0


def test_a_background_jobs_output_shows_on_its_own_card_and_a_turns_end_clears_live_output(page):
    sid = session()
    open_session(page, sid)
    publish(sid, [item("user", {"text": "Serve it"}),
                  item("tool.call", {"id": "b1", "name": "run_command", "input": {"command": ["serve"], "background": True}, "ts": 1}),
                  item("tool.result", {"id": "b1", "is_error": False, "content": {"job_id": "j1"}, "ts": 2}),
                  item("tool.call", {"id": "c3", "name": "run_command", "input": {"command": ["sleep", "9"]}, "ts": 3}),
                  item("tool.delta", {"call_id": "b1", "stream": "stdout", "text": "listening on 8080\n"}),
                  item("tool.delta", {"call_id": "c3", "stream": "stdout", "text": "half way\n"})])
    page.locator(".tool-card-live", has_text="listening on 8080").wait_for(state="attached")
    assert page.locator(".tool-card .tool-card-live", has_text="listening on 8080").count() == 1, \
        "the job's output sits in its own card"
    page.locator(".tool-card-live", has_text="half way").wait_for()
    publish(sid, [item("turn.done", {"stop": {"type": "other", "reason": "aborted"}, "ts": "6"})])
    page.locator(".tool-card-live").first.wait_for(state="detached")
    assert page.locator(".tool-card-live").count() == 0


OVERLAP = """() => {
  const a = document.getElementById("rightcol").getBoundingClientRect();
  const b = document.getElementById("transcript").getBoundingClientRect();
  const w = Math.min(a.right, b.right) - Math.max(a.left, b.left);
  const h = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
  return a.width > 0 && w > 0 && h > 0 ? Math.round(w) : 0;
}"""
TOGGLE_LIT = """() => document.querySelector('[aria-label="Toggle the browser pane"]').classList.contains("active")"""


def test_at_800_px_an_open_right_column_collapses_and_covers_no_transcript(page):
    """A column open when the window narrows to 800 px
    collapses rather than covering the transcript's right edge, in both
    themes; its toggle reads off, and opening it again is the person's
    own drawer (test_rightcol_narrow.py)."""
    open_session(page, session())
    for theme in ("light", "dark"):
        page.set_viewport_size({"width": 1280, "height": 860})
        page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
        if not page.locator(".rightcol-open").count():
            page.get_by_role("button", name="Toggle the browser pane").click()
        page.wait_for_selector(".rightcol-open")
        page.wait_for_timeout(300)  # the layout settles before the window narrows
        assert page.evaluate(OVERLAP) == 0, "at 1280 px the column sits beside the transcript"
        page.set_viewport_size({"width": 800, "height": 860})
        page.wait_for_selector(".rightcol-open", state="detached", timeout=5000)
        page.wait_for_timeout(200)
        assert page.evaluate(OVERLAP) == 0, f"{theme}: the column covers the transcript at 800 px"
        assert not page.evaluate(TOGGLE_LIT)
    shoot(page, "clients-narrow-collapse")


def undoable_session():
    return session(item("user", {"text": "Edit a.rs"}),
                   item("checkpoint", {"turn": "t1", "snapshot": "abc", "repo": "C:/work/app"}),
                   item("checkpoint.files", {"turn": "t1", "files": ["a.rs"]}),
                   item("turn.done", {"stop": {"type": "end_turn"}, "ts": "9"}))


def test_slash_undo_runs_the_undo_and_is_refused_mid_turn_from_enter_steer_and_queue(page):
    """`/undo` is a command on both clients, so the desktop
    runs it (the card's own dialog) or refuses it with a flash; it is never
    sent, steered or queued as text."""
    sent = []
    page.on("request", lambda r: sent.append(r.url) if r.method == "POST" else None)
    sid = undoable_session()
    open_session(page, sid)
    box = page.locator("#composer textarea")
    box.fill("/undo ")
    box.press("Enter")
    dialog = page.locator(".confirm-dialog")
    dialog.get_by_text("a.rs").wait_for()
    dialog.get_by_role("button", name="Cancel").click()
    publish(sid, [item("user", {"text": "Go on"})])
    page.locator("#composer .stop-disc").wait_for()
    for text, key in (("/undo", "Enter"), ("/undo please", "Enter"), ("/undo", "Tab"), ("/redo", "Tab")):
        box.fill(text)
        box.press(key)
        page.locator(".flash-notice", has_text=f"{text.split()[0]} is not available while a turn runs").first.wait_for()
        assert box.input_value() == "", text
    page.wait_for_timeout(300)
    assert not any(u.endswith(("/turns", "/steer", "/undo", "/redo")) for u in sent), sent
    assert page.locator("#composer .queued-chip").count() == 0
    texts = [i["data"].get("text", "") for i in call("GET", f"/sessions/{sid}") if i.get("item") == "user"]
    assert not any(t.startswith(("/undo", "/redo")) for t in texts), texts


def test_a_session_opened_while_its_stream_runs_draws_each_item_once(page):
    """Live events that arrive while a session opens wait for
    its replay, and an item already drawn (by `seq`) is never drawn again."""
    sid = session()
    open_session(page, sid)
    reads = []

    def slow_log(route):
        reads.append(route.request.url)
        time.sleep(0.8)
        route.continue_()

    page.route(f"**/sessions/{sid}/log*", slow_log)
    page.click(f".session-row[data-id='{sid}']")
    for n in range(6):
        publish(sid, [item("text.delta", {"text": f" live-{n}"})])
        time.sleep(0.15)
    page.locator("#transcript").get_by_text("live-5", exact=False).wait_for()
    page.wait_for_timeout(500)
    assert reads, "the reopen read the log while the stream ran"
    text = transcript(page)
    for n in range(6):
        assert text.count(f"live-{n}") == 1, (n, text)
