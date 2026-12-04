"""From the user's side: the plugin slots where they meet the
core's own code, against the real fake_server.py (with the real hello
bundle) and the real ui/ in Chromium. dev/plugin_slots_test.mjs pins the
loader itself; this file pins what only the real page can show.

The composer's "/" menu: text after "/<name> " is a plugin command's arguments, so only that exact
plugin name stays in the menu, and Enter runs it with them. A core command
takes none, so args close the menu. Arguments are one line: Shift+Enter is
still a newline, and a second line closes the menu, so a pasted message is
never run as a command.

Run: python -m pytest dev/test_plugin_page.py (from apps/omnix-desktop).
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
API_PORT = 31571
UI_PORT = 8571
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
def field(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        page.goto(UI)
        # The menu lists plugin commands once hello has loaded.
        page.wait_for_selector('[data-plugin="hello"][data-plugin-slot="sidebar"]')
        yield page.get_by_role("textbox", name="Message")
        browser.close()


def menu_names(page):
    menu = page.locator(".slash-row")
    return [menu.nth(i).locator(".slash-name").inner_text() for i in range(menu.count())]


def test_args_keep_only_that_plugin_command_and_enter_runs_it_with_them(field):
    page = field.page
    field.fill("/hello world")
    page.wait_for_selector(".slash-row")
    assert menu_names(page) == ["/hello"]
    with page.expect_request(lambda r: "/plugins/hello/greet" in r.url) as sent:
        field.press("Enter")
    assert sent.value.url.endswith("greet?name=world")
    assert field.input_value() == ""


def test_a_core_command_with_args_closes_the_menu(field):
    page = field.page
    field.fill("/model")
    page.wait_for_selector(".slash-row")
    field.fill("/model x")
    page.wait_for_selector(".slash-row", state="detached")
    assert menu_names(page) == []


def hello_frames_greeted(page):
    """Whether every hello sidebar and pane slot on the page has a frame
    whose greeting line holds its first greeting: each asks `greet` on its
    own as it renders, so a frame that has not drawn its line yet, or whose
    line is still empty, has not greeted."""
    slots = page.query_selector_all('[data-plugin="hello"][data-plugin-slot="sidebar"],'
                                    ' [data-plugin="hello"][data-plugin-slot="pane"]')
    if not slots:
        return False
    for slot in slots:
        frame_el = slot.query_selector("iframe")
        frame = frame_el.content_frame() if frame_el else None
        if frame is None:
            return False
        try:
            lines = frame.evaluate("[...document.querySelectorAll('.hello-line')].map((l) => l.textContent)")
        except Exception:
            return False
        if not lines or any(not text for text in lines):
            return False
    return True


def test_shift_enter_is_a_newline_and_closes_the_menu(field):
    page = field.page
    # Boot opens the first session without waiting for the plugin list,
    # so the hello frames' own first `greet` requests can
    # still be in flight here; they are let finish before listening, and
    # only a greet sent after that point counts as the command running.
    deadline = time.time() + 10
    while not hello_frames_greeted(page):
        assert time.time() < deadline, "the hello frames never greeted"
        page.wait_for_timeout(50)
    page.wait_for_timeout(200)
    greets = []
    page.on("request", lambda r: greets.append(r.url) if "/plugins/hello/greet" in r.url else None)
    field.fill("/hello")
    page.wait_for_selector(".slash-row")
    field.press("Shift+Enter")
    assert field.input_value() == "/hello\n"
    page.wait_for_selector(".slash-row", state="detached")
    page.wait_for_timeout(200)
    assert greets == []


def test_a_pasted_multi_line_message_never_opens_the_menu(field):
    page = field.page
    field.fill("/hello there\nand a second line")
    page.wait_for_timeout(200)
    assert menu_names(page) == []


def test_a_plugin_pane_close_closes_the_column_as_a_core_panel_does(field):
    """rightcol.js wraps the pane builder so the pane's close is the
    column's own; the node test stubs that wrapper, so only the page pins it."""
    page = field.page
    shell = page.locator(".rightcol-open")
    if not shell.count():
        page.get_by_role("button", name="Toggle the browser pane").click()
    shell.wait_for()
    pane = page.locator('#rightcol [data-plugin="hello"][data-plugin-slot="pane"]')
    pane.get_by_role("button", name="Close").click()
    shell.wait_for(state="detached")
    page.get_by_role("button", name="Toggle the browser pane").click()
    shell.wait_for()
    assert pane.is_visible(), "reopening the column shows the pane again"


def test_a_plugin_pane_expand_names_its_pane_and_says_restore_while_expanded(field):
    page = field.page
    if not page.locator(".rightcol-open").count():
        page.get_by_role("button", name="Toggle the browser pane").click()
    pane = page.locator('#rightcol [data-plugin="hello"][data-plugin-slot="pane"]')
    pane.get_by_role("button", name="Expand the Hello pane").click()
    restore = pane.get_by_role("button", name="Restore the Hello pane")
    assert restore.get_attribute("title") == "Restore the Hello pane"
    restore.click()
    pane.get_by_role("button", name="Expand the Hello pane").wait_for()


# The calls a plugin frame makes of the page.
OPENER = """
const said = (api, text) => api.request("GET", "greet?name=" + encodeURIComponent(text));
window.omnix.plugins.register({
  id: "hello",
  headerActions: [
    { label: "Open mine", async run(api) {
      await api.openSession("hello-echo-demo");
      const active = await api.activeSession();
      await said(api, "on " + active.id + " " + Object.keys(active).join(","));
    } },
    { label: "Open theirs", async run(api) { await api.openSession("some-other-session"); } },
  ],
  composerActions: [{ label: "Draft", run: (api) => api.composer.set("Please review the release") }],
});
"""


@pytest.fixture
def opener(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={"width": 1280, "height": 860})
        page.route(
            f"{API}/plugins/hello/ui/plugin.js",
            lambda route: route.fulfill(status=200, content_type="text/javascript", body=OPENER),
        )
        page.goto(UI)
        page.wait_for_selector('[data-plugin="hello"][data-plugin-slot="header"] button')
        yield page
        browser.close()


def test_open_session_opens_only_a_session_the_plugin_drives(opener):
    page = opener
    with page.expect_request(lambda r: "greet?name=on" in r.url) as said:
        page.get_by_role("button", name="Open mine").click()
    assert "on%20hello-echo-demo%20id%2Ccwd" in said.value.url
    page.wait_for_selector('#sidebar .session-row[data-id="hello-echo-demo"][aria-current="true"]')
    page.get_by_role("button", name="Open theirs").click()
    page.get_by_text("Open theirs: the hello plugin neither created this session nor started a turn in it").wait_for()
    assert page.locator('#sidebar .session-row[data-id="hello-echo-demo"][aria-current="true"]').count() == 1


def test_a_plugin_draft_waits_in_the_composer_tagged_until_edited(opener):
    page = opener
    sent = []
    page.on("request", lambda r: sent.append(r.url) if r.method == "POST" and ("/turns" in r.url or "/steer" in r.url) else None)
    field = page.get_by_role("textbox", name="Message")
    page.locator('[data-plugin="hello"][data-plugin-slot="composer"] button').click()
    page.wait_for_function("document.querySelector('#turn-input').value === 'Please review the release'")
    tag = page.locator(".composer-plugin-tag")
    assert tag.inner_text() == "from Hello"
    assert tag.is_visible()
    page.wait_for_timeout(300)
    assert sent == []
    field.press("End")
    field.type("!")
    assert not tag.is_visible()
    assert field.input_value() == "Please review the release!"
    # The user's own text is never replaced by a later draft.
    page.locator('[data-plugin="hello"][data-plugin-slot="composer"] button').click()
    page.get_by_text("Draft: the composer holds the user's own text").wait_for()
    assert field.input_value() == "Please review the release!"


# The chat slots and columns.toggle on the real page.
CHATTY = """
window.omnix.plugins.register({
  id: "hello",
  chatEmpty: { render(el) { el.textContent = "Nothing said here yet"; } },
  chatEnd: {
    async render(el, api) {
      el.textContent = "The end of this chat";
      const button = document.createElement("button");
      button.textContent = "Toggle here";
      button.addEventListener("click", () => api.columns.toggle("right"));
      el.append(button);
      const unasked = await api.columns.toggle("right").then(() => "toggled", (err) => err.message);
      el.append(" unasked: " + unasked);
    },
  },
  headerActions: [{ label: "Column", run: (api) => api.columns.toggle("right") }],
});
"""


@pytest.fixture
def chatty(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={"width": 1280, "height": 860})
        page.route(
            f"{API}/plugins/hello/ui/plugin.js",
            lambda route: route.fulfill(status=200, content_type="text/javascript", body=CHATTY),
        )
        page.goto(UI)
        page.wait_for_selector('[data-plugin="hello"][data-plugin-slot="header"] button')
        yield page
        browser.close()


def test_chat_end_sits_under_the_last_item_and_chat_empty_shows_only_before_a_message(chatty):
    page = chatty
    page.locator('#sidebar .session-row[data-id="hello-echo-demo"]').first.click()
    end = page.frame_locator('#transcript .plugin-slot-chat-end iframe.plugin-frame-chat-end')
    end.get_by_text("The end of this chat").wait_for(timeout=10000)
    assert page.evaluate("document.querySelector('#transcript').lastElementChild.className") == "plugin-chat"
    assert page.locator("#transcript .plugin-slot-chat-empty").is_hidden()
    created = call("POST", "/sessions", {})
    session = created["id"]
    # No canned turn: the session stays empty until the test logs a message.
    call("POST", "/dev/publish", {"session": session, "items": []})
    page.wait_for_selector(f'#sidebar .session-row[data-id="{session}"]', timeout=10000)
    page.locator(f'#sidebar .session-row[data-id="{session}"]').first.click()
    page.frame_locator("#transcript .plugin-slot-chat-empty iframe.plugin-frame-chat-empty").get_by_text(
        "Nothing said here yet"
    ).wait_for(timeout=10000)
    assert page.locator("#transcript .plugin-slot-chat-empty").is_visible()
    call("POST", "/dev/publish", {"session": session, "items": [{"item": "user", "data": {"text": "first words"}}]})
    page.locator("#transcript .plugin-slot-chat-empty").wait_for(state="hidden", timeout=10000)
    assert page.evaluate("document.querySelector('#transcript').lastElementChild.className") == "plugin-chat"


def test_columns_toggle_is_the_headers_own_toggle(chatty):
    page = chatty
    shell = page.locator("#shell")
    was = "rightcol-open" in (shell.get_attribute("class") or "")
    page.get_by_role("button", name="Column").click()
    page.wait_for_function(
        f"document.querySelector('#shell').classList.contains('rightcol-open') === {str(not was).lower()}"
    )
    # Once a second at most: a second click within it changes nothing.
    page.get_by_role("button", name="Column").click()
    page.get_by_text("Column: columns.toggle runs once a second").wait_for()
    page.wait_for_timeout(1100)
    page.get_by_role("button", name="Column").click()
    page.wait_for_function(
        f"document.querySelector('#shell').classList.contains('rightcol-open') === {str(was).lower()}"
    )


def test_a_frame_toggles_the_column_only_on_the_persons_click(chatty):
    page = chatty
    page.locator('#sidebar .session-row[data-id="hello-echo-demo"]').first.click()
    end = page.frame_locator("#transcript .plugin-slot-chat-end iframe.plugin-frame-chat-end")
    end.get_by_text("unasked: columns.toggle needs a click in the plugin").wait_for(timeout=10000)
    was = "rightcol-open" in (page.locator("#shell").get_attribute("class") or "")
    page.wait_for_timeout(1100)
    end.get_by_role("button", name="Toggle here").click()
    page.wait_for_function(
        f"document.querySelector('#shell').classList.contains('rightcol-open') === {str(not was).lower()}"
    )


def test_a_plugin_pane_takes_only_the_height_the_core_panels_leave(field):
    """The pane takes only the height the core panels leave, never growing
    to its content to squeeze them; its frame fills the pane's body."""
    page = field.page
    if "rightcol-open" not in (page.locator("#shell").get_attribute("class") or ""):
        page.get_by_role("button", name="Toggle the browser pane").click()
    pane = page.locator('#rightcol [data-plugin="hello"][data-plugin-slot="pane"]')
    pane.wait_for()
    terminal = page.locator("#rightcol .terminal-panel, #rightcol [aria-label='Terminal']").first
    sizes = page.evaluate(
        """() => {
          const pane = document.querySelector('#rightcol [data-plugin-slot="pane"]');
          const body = pane.querySelector('.panel-body');
          const frame = body.querySelector('iframe');
          return { body: body.clientHeight, frame: frame.getBoundingClientRect().height };
        }"""
    )
    assert abs(sizes["body"] - sizes["frame"]) <= 1, sizes
    assert sizes["body"] >= 80, sizes


# ---- Sessions and a plugin's tab atop the sidebar ----------

TAB_API_PORT = 31573
TAB_UI_PORT = 8573
TAB_API = f"http://127.0.0.1:{TAB_API_PORT}"
TAB_UI = f"http://127.0.0.1:{TAB_UI_PORT}/index.html?port={TAB_API_PORT}&token={TOKEN}"


def tab_call(method, path, body=None):
    req = urllib.request.Request(
        f"{TAB_API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        text = resp.read().decode()
    return json.loads(text) if text else None


@pytest.fixture(scope="module")
def tab_servers():
    """fake_server.py with Deck, fake_plugins.py's bundle with a `tab`."""
    import os
    api = subprocess.Popen(
        [sys.executable, str(HERE / "fake_server.py"), str(TAB_API_PORT)],
        env={**os.environ, "OMNIX_FAKE_TAB": "1"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    ui = subprocess.Popen(
        [sys.executable, "-m", "http.server", str(TAB_UI_PORT), "--bind", "127.0.0.1",
         "--directory", str(HERE.parent / "ui")],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_up(f"{TAB_API}/health")
        wait_up(f"http://127.0.0.1:{TAB_UI_PORT}/index.html")
        yield
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


@pytest.fixture
def deck(tab_servers):
    tab_call("POST", "/plugins/deck/enable", {})
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_context(viewport={"width": 1280, "height": 860}).new_page()
        page.goto(TAB_UI)
        page.wait_for_selector('.sidebar-tab[data-tab="plugin:deck"]')
        yield page
        browser.close()


def tab_states(page):
    return page.eval_on_selector_all(
        ".sidebar-tab", "(tabs) => tabs.map((t) => [t.dataset.tab, t.getAttribute('aria-selected')])")


def deck_frame(page):
    return page.locator('[data-plugin="deck"][data-plugin-slot="tab"] iframe').element_handle().content_frame()


def test_the_strip_names_sessions_and_the_plugins_tab_and_a_click_swaps_the_body(deck):
    page = deck
    strip = page.locator(".sidebar-tabs")
    assert strip.get_attribute("role") == "tablist"
    assert page.locator(".sidebar-tab").all_inner_texts() == ["SESSIONS", "DECK"]
    assert tab_states(page) == [["sessions", "true"], ["plugin:deck", "false"]]
    assert page.locator(".sidebar-search").is_visible()
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    assert tab_states(page) == [["sessions", "false"], ["plugin:deck", "true"]]
    for hidden in (".sidebar-search", ".sidebar-top", ".sidebar-projects"):
        assert not page.locator(hidden).is_visible(), hidden
    assert page.locator(".sidebar-footer").is_visible()
    frame = deck_frame(page)
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')
    # The frame fills the body between the strip and the footer, and its
    # sixty rows scroll inside it, never the sidebar.
    box = page.locator('[data-plugin="deck"][data-plugin-slot="tab"] iframe').bounding_box()
    strip_box = strip.bounding_box()
    foot = page.locator(".sidebar-footer-wrap").bounding_box()
    assert abs(box["y"] - (strip_box["y"] + strip_box["height"])) <= 2
    assert abs(box["y"] + box["height"] - foot["y"]) <= 2
    assert frame.evaluate("(() => { const r = document.querySelector('.plugin-frame-root');"
                          " return r.scrollHeight > r.clientHeight && getComputedStyle(r).overflowY === 'auto'; })()")
    assert page.evaluate("document.querySelector('#sidebar').scrollHeight <= document.querySelector('#sidebar').clientHeight")


def test_arrows_and_ctrl_digits_pick_a_tab_and_the_frame_hears_it(deck):
    page = deck
    page.locator('.sidebar-tab[data-tab="sessions"]').focus()
    page.keyboard.press("ArrowRight")
    assert tab_states(page) == [["sessions", "false"], ["plugin:deck", "true"]]
    assert page.evaluate("document.activeElement.dataset.tab") == "plugin:deck"
    frame = deck_frame(page)
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')
    page.keyboard.press("Control+1")
    assert tab_states(page) == [["sessions", "true"], ["plugin:deck", "false"]]
    frame.wait_for_selector('.plugin-frame-root[data-visible="false"]', state="attached")
    page.get_by_role("textbox", name="Message").focus()
    page.keyboard.press("Control+2")
    assert tab_states(page) == [["sessions", "false"], ["plugin:deck", "true"]]


def test_ctrl_n_on_the_plugins_tab_still_makes_a_session(deck):
    page = deck
    # Ctrl+N starts a session in the folder of the one on screen.
    page.locator(".session-row").first.click()
    page.wait_for_selector('.session-row[aria-current="true"]')
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    before = {s["id"] for s in tab_call("GET", "/sessions")}
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').focus()
    page.keyboard.press("Control+n")
    # The new session form, taken with Enter.
    page.get_by_role("dialog", name="New session").wait_for()
    page.keyboard.press("Enter")
    deadline = time.time() + 5
    while time.time() < deadline and {s["id"] for s in tab_call("GET", "/sessions")} == before:
        time.sleep(0.1)
    assert {s["id"] for s in tab_call("GET", "/sessions")} != before
    assert tab_states(page) == [["sessions", "false"], ["plugin:deck", "true"]]


def test_ctrl_f_reaches_the_search_only_on_sessions(deck):
    page = deck
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').focus()
    page.keyboard.press("Control+f")
    assert page.evaluate("document.activeElement.classList.contains('sidebar-search-input')") is False
    page.locator('.sidebar-tab[data-tab="sessions"]').click()
    page.locator('.sidebar-tab[data-tab="sessions"]').focus()
    page.keyboard.press("Control+f")
    assert page.evaluate("document.activeElement.classList.contains('sidebar-search-input')") is True


def test_the_choice_survives_a_reload_and_a_disabled_plugin_falls_back_to_sessions(deck):
    page = deck
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    assert page.evaluate("localStorage.getItem('omnix:sidebar-tab')") == "plugin:deck"
    page.reload()
    page.wait_for_selector('.sidebar-tab[data-tab="plugin:deck"][aria-selected="true"]')
    assert not page.locator(".sidebar-search").is_visible()
    tab_call("POST", "/plugins/deck/disable", {})
    try:
        page.reload()
        page.wait_for_selector('[data-plugin="hello"][data-plugin-slot="sidebar"]')
        assert not page.locator(".sidebar-tabs").is_visible()
        assert page.locator(".sidebar-search").is_visible()
        assert page.evaluate("localStorage.getItem('omnix:sidebar-tab')") == "plugin:deck"
    finally:
        tab_call("POST", "/plugins/deck/enable", {})
    page.reload()
    page.wait_for_selector('.sidebar-tab[data-tab="plugin:deck"][aria-selected="true"]')
    page.locator('.sidebar-tab[data-tab="sessions"]').click()
    page.reload()
    page.wait_for_selector('.sidebar-tab[data-tab="sessions"][aria-selected="true"]')
    assert page.locator(".sidebar-search").is_visible()


def test_a_collapsed_sidebar_tells_the_tab_it_is_hidden(deck):
    page = deck
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    frame = deck_frame(page)
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')
    toggle = page.get_by_role("button", name="Toggle sidebar", exact=True).first
    toggle.click()
    frame.wait_for_selector('.plugin-frame-root[data-visible="false"]', state="attached")
    toggle.click()
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')


def test_on_a_phone_an_open_from_the_tab_closes_the_overlay(tab_servers):
    tab_call("POST", "/plugins/deck/enable", {})
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_context(viewport={"width": 390, "height": 844}).new_page()
        page.goto(TAB_UI + "&phone=1")
        page.wait_for_selector('.sidebar-tab[data-tab="plugin:deck"]', state="attached")
        if page.evaluate("document.getElementById('shell').classList.contains('sidebar-collapsed')"):
            page.get_by_role("button", name="Toggle sidebar", exact=True).first.click()
        tab = page.locator('.sidebar-tab[data-tab="plugin:deck"]')
        assert tab.bounding_box()["height"] == 44
        tab.click()
        deck_frame(page).locator(".deck-open").click()
        page.wait_for_function("document.getElementById('shell').classList.contains('sidebar-collapsed')")
        page.wait_for_selector('.session-row[data-id="hello-echo-demo"][aria-current="true"]', state="attached")
        browser.close()


def test_a_sidebar_the_layout_hides_tells_the_tab_it_is_hidden(deck):
    """Under 800 px an open right column hides the sidebar (base.css), but
    whether it does at a given width depends on main-narrow.js; the rule
    under test is the sidebar's own box, so the page hides it the same way,
    by `display: none`, and the frame must hear it."""
    page = deck
    page.locator('.sidebar-tab[data-tab="plugin:deck"]').click()
    frame = deck_frame(page)
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')
    page.evaluate("""() => {
      const style = document.createElement('style');
      style.id = 'hide-sidebar';
      style.textContent = '#sidebar { display: none !important; }';
      document.head.append(style);
    }""")
    frame.wait_for_selector('.plugin-frame-root[data-visible="false"]', state="attached")
    page.evaluate("document.getElementById('hide-sidebar').remove()")
    frame.wait_for_selector('.plugin-frame-root[data-visible="true"]')
