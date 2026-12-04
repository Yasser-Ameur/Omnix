"""Polish from the user's side: the small native habits. A toast the
OS cannot report a click on leaves a notice in the page with "Jump to it",
the app's keys (Ctrl+N, Ctrl+W, Ctrl+Shift+W, Ctrl+,) do what the title
bar's menus say they do, and the menus show those keys. Against
fake_server.py and the real ui/ in Chromium; the built app's Rust side
emits the `omnix://notified` event this test plays as `omnix:notified`.

Run: python -m pytest dev/test_polish.py (from apps/omnix-desktop).
"""
import itertools
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31641
UI_PORT = 8641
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
    with urllib.request.urlopen(req, timeout=20) as resp:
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
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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
        context = browser.new_context(viewport={"width": 1280, "height": 860})
        yield context.new_page()
        browser.close()


def session(title):
    """A finished session in a folder of its own."""
    cwd = f"C:/work/polish-{next(FOLDERS)}"
    sid = call("POST", "/sessions", {"capability": "default", "cwd": cwd})["id"]
    items = [{"item": "user", "data": {"text": f"Hello from {title}"}},
             {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}},
             {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}}]
    call("POST", "/dev/publish", {"session": sid, "items": items})
    call("POST", f"/sessions/{sid}/rename", {"title": title})
    return sid, cwd


def open_session(page, sid):
    page.goto(UI)
    page.locator(f"[data-id='{sid}']").first.click()
    shown(page, sid)


def shown(page, sid):
    page.locator(f"[data-id='{sid}'][aria-current='true']").first.wait_for(timeout=8000)
    page.locator(".user-turn").first.wait_for(timeout=8000)


def test_a_toast_leaves_a_notice_whose_jump_opens_its_session(page):
    first, _ = session("Notice first")
    second, _ = session("Notice second")
    open_session(page, first)
    # What `events.rs` emits beside each toast, as the page hears it.
    page.evaluate("""(id) => document.dispatchEvent(new CustomEvent("omnix:notified", {detail: {
        session: id, title: "Omnix needs a decision", body: "Notice second is waiting on you"}}))""", second)
    notice = page.locator(".notices-list .notice-item")
    notice.wait_for()
    assert "Notice second is waiting on you" in notice.inner_text()
    notice.get_by_role("button", name="Jump to it").click()
    shown(page, second)
    assert page.locator(".notices-list .notice-item").count() == 0, "a jump clears its notice"
    page.evaluate("""(id) => document.dispatchEvent(new CustomEvent("omnix:notified", {detail: {
        session: id, title: "Omnix finished a turn", body: "Notice first is done"}}))""", first)
    notice.get_by_role("button", name="Dismiss").click()
    assert page.locator(".notices-list .notice-item").count() == 0
    page.locator(f"[data-id='{second}'][aria-current='true']").first.wait_for()


def notify(page, session, kind, body):
    page.evaluate("""([session, kind, body]) => document.dispatchEvent(new CustomEvent("omnix:notified", {detail: {
        session, kind, title: "Omnix", body}}))""", [session, kind, body])


def test_notices_sit_under_the_header_go_on_escape_or_when_their_session_opens_and_keep_decisions(page):
    first, _ = session("Cards first")
    second, _ = session("Cards second")
    open_session(page, first)
    cards = page.locator(".notices-list .notice-item")
    notify(page, second, "park", "second parked")
    cards.first.wait_for()
    header = page.locator("#header").bounding_box()
    assert page.locator(".notices-list").bounding_box()["y"] >= header["y"] + header["height"], "below the header"
    page.locator(f"[data-id='{second}']").first.click()
    shown(page, second)
    assert cards.count() == 0, "opening the session from the sidebar takes its card"
    notify(page, first, "park", "first parked")
    notify(page, first, "turn_end", "first done")
    page.keyboard.press("Escape")
    assert cards.all_inner_texts() and "first parked" in cards.first.inner_text(), "Escape takes the newest"
    page.keyboard.press("Escape")
    assert cards.count() == 0
    notify(page, first, "park", "decide 1")
    notify(page, first, "routine", "routine 1")
    for n in range(2, 6):
        notify(page, first, "park", f"decide {n}")
    texts = " ".join(cards.all_inner_texts())
    assert cards.count() == 5 and "routine 1" not in texts and "decide 1" in texts, texts


def menu_rows(page, word):
    page.locator(".titlebar-menu-item button", has_text=word).click()
    rows = page.locator(".titlebar-dropdown-row")
    texts = {rows.nth(i).get_attribute("aria-label"): rows.nth(i).locator(".menu-shortcut").all_inner_texts()
             for i in range(rows.count())}
    page.keyboard.press("Escape")
    return texts


def test_the_title_bar_menus_show_each_keys_hint(page):
    sid, _ = session("Hints")
    open_session(page, sid)
    file_rows = menu_rows(page, "File")
    assert file_rows["New session"] == ["Ctrl+N"]
    assert file_rows["Close session"] == ["Ctrl+W"]
    view = menu_rows(page, "View")
    assert view["Close right column"] == ["Ctrl+Shift+W"]
    assert view["Settings"] == ["Ctrl+,"]
    page.locator(".titlebar-menu-item button", has_text="View").click()
    assert page.get_by_role("menuitem", name="Close right column").get_attribute("aria-keyshortcuts") == "Control+Shift+W"
    page.keyboard.press("Escape")
    page.keyboard.press("Control+,")
    page.locator(".settings-nav-row", has_text="Keyboard shortcuts").first.click()
    content = page.locator(".settings-content")
    content.get_by_text("Close the right column").wait_for()
    text = content.inner_text()
    for keys in ["Ctrl+N", "Ctrl+W", "Ctrl+Shift+W", "Ctrl+,"]:
        assert keys in text, keys


def test_ctrl_n_starts_a_session_in_the_current_folder(page):
    sid, cwd = session("Folder home")
    open_session(page, sid)
    before = {r["id"] for r in call("GET", "/sessions")}
    page.keyboard.press("Control+n")
    # The new session form, its capability
    # `default`, taken with Enter.
    page.get_by_role("dialog", name="New session").wait_for()
    page.keyboard.press("Enter")
    for _ in range(80):
        new = [r for r in call("GET", "/sessions") if r["id"] not in before]
        if new:
            break
        time.sleep(0.1)
    assert [r["cwd"] for r in new] == [cwd]
    page.locator(f"[data-id='{new[0]['id']}'][aria-current='true']").first.wait_for()


def test_ctrl_w_closes_the_view_and_keeps_the_session(page):
    sid, _ = session("Kept")
    open_session(page, sid)
    page.keyboard.press("Control+w")
    page.locator(f"[data-id='{sid}'][aria-current='true']").first.wait_for(state="detached")
    assert page.locator(".user-turn").count() == 0
    assert page.locator(f"[data-id='{sid}']").count() > 0, "the row stays in the sidebar"
    assert sid in {r["id"] for r in call("GET", "/sessions")}, "nothing was deleted"
    page.locator(f"[data-id='{sid}']").first.click()
    shown(page, sid)
    page.locator("#composer textarea").click()
    page.keyboard.press("Control+w")
    page.keyboard.press("Control+,")
    page.locator(".settings-content h2").first.wait_for()
    page.keyboard.press("Control+w")
    page.wait_for_timeout(200)
    assert page.locator(f"[data-id='{sid}'][aria-current='true']").count() > 0, "a field and Settings keep Ctrl+W"


def test_ctrl_shift_w_closes_the_right_column_and_ctrl_comma_opens_settings(page):
    sid, _ = session("Column")
    open_session(page, sid)
    if not page.locator(".rightcol-open").count():
        page.locator(".titlebar-menu-item button", has_text="View").click()
        page.locator(".titlebar-dropdown-row", has_text="Toggle right column").click()
    page.wait_for_selector(".rightcol-open")
    page.keyboard.press("Control+Shift+W")
    page.wait_for_selector(".rightcol-open", state="detached")
    shown(page, sid)
    page.keyboard.press("Control+,")
    page.locator(".settings-content h2").first.wait_for()


def link(page, detail):
    """What `deeplink.rs` hands the page, as the page hears it."""
    page.evaluate("(d) => document.dispatchEvent(new CustomEvent('omnix:deep-link', {detail: d}))", detail)


def test_a_session_link_opens_it_an_open_link_starts_one_there_and_a_refused_one_says_why(page):
    first, _ = session("Link first")
    second, _ = session("Link second")
    open_session(page, first)
    link(page, {"kind": "session", "id": second})
    shown(page, second)
    form = page.get_by_role("dialog", name="New session")
    before = {r["id"] for r in call("GET", "/sessions")}
    link(page, {"kind": "open", "folder": "C:/work/linked"})
    card = page.get_by_role("alertdialog")
    assert "A link asks to open C:/work/linked. Open it?" in card.inner_text()
    card.get_by_role("button", name="Cancel").click()
    page.wait_for_timeout(300)
    assert form.count() == 0 and {r["id"] for r in call("GET", "/sessions")} == before, "Cancel does nothing"
    link(page, {"kind": "open", "folder": "C:/work/linked"})
    card.get_by_role("button", name="Open").click()
    # The capability is asked after Open, in the new session form.
    form.wait_for()
    page.keyboard.press("Enter")
    for _ in range(80):
        new = [r for r in call("GET", "/sessions") if r["id"] not in before]
        if new:
            break
        time.sleep(0.1)
    assert [r["cwd"] for r in new] == ["C:/work/linked"]
    link(page, {"kind": "refused", "link": "omnix://run?command=calc", "reason": "only open and session links exist"})
    page.get_by_text("Refused omnix://run?command=calc: only open and session links exist").wait_for()


def test_a_link_card_takes_the_keyboard_and_queues_the_next_and_a_long_path_keeps_its_buttons(page):
    sid, _ = session("Cards")
    open_session(page, sid)
    form = page.get_by_role("dialog", name="New session")
    before = {r["id"] for r in call("GET", "/sessions")}
    card = page.get_by_role("alertdialog")
    link(page, {"kind": "open", "folder": "C:/work/one"})
    assert page.evaluate("document.activeElement.textContent") == "Cancel", "Cancel is focused first"
    for keys in ["Control+,", "Control+n", "Control+w", "Control+Shift+W"]:
        page.keyboard.press(keys)
    assert not page.locator(".settings-content h2").first.is_visible() and form.count() == 0
    assert page.locator(f"[data-id='{sid}'][aria-current='true']").count() > 0, "the keys stay behind the card"
    page.keyboard.press("Escape")
    assert card.count() == 0
    link(page, {"kind": "open", "folder": "C:/work/two"})
    page.mouse.click(5, 5)
    assert card.count() == 0
    link(page, {"kind": "open", "folder": "C:/work/three"})
    link(page, {"kind": "open", "folder": "C:/work/four"})
    assert card.count() == 1 and "C:/work/three" in card.inner_text()
    card.get_by_role("button", name="Cancel").click()
    assert card.count() == 1 and "C:/work/four" in card.inner_text(), "the next card after the first settles"
    card.get_by_role("button", name="Cancel").click()
    assert card.count() == 0
    assert {r["id"] for r in call("GET", "/sessions")} == before and form.count() == 0, "nothing opened"
    long = "C:/" + "/".join(f"folder-{n:03d}-with-a-long-name" for n in range(120))
    link(page, {"kind": "open", "folder": long})
    view = page.viewport_size
    for name in ["Cancel", "Open"]:
        box = card.get_by_role("button", name=name).bounding_box()
        assert box["y"] >= 0 and box["y"] + box["height"] <= view["height"], name
    body = card.locator(".confirm-dialog-body")
    assert body.evaluate("(el) => el.scrollHeight > el.clientHeight && getComputedStyle(el).overflowY === 'auto'")
    assert long in body.text_content(), "the whole path is there to scroll"
    page.keyboard.press("Escape")


def test_a_toast_about_the_session_on_screen_leaves_no_card_while_focused(page):
    sid, _ = session("On screen")
    open_session(page, sid)
    notify(page, sid, "park", "on screen parked")
    page.wait_for_timeout(200)
    assert page.locator(".notices-list .notice-item").count() == 0
