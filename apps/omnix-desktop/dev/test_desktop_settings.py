"""The Settings page from the user's side: every Settings section, the
account menu, the title bar and the header's More menu do what they say,
and none is a dead control. Against fake_server.py (its fake_settings.py
plays the Settings routes) and the real ui/ in Chromium, then against the
real `omnix serve` (`OMNIX_BIN`, or the repo's target/debug binary) for
the routes the page reads, which skips, saying so, without a binary.

Run: python -m pytest dev/test_desktop_settings.py (from apps/omnix-desktop).
"""
import itertools
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent.parent
API_PORT = 31597
UI_PORT = 8597
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
FOLDERS = itertools.count()


def call(method, path, body=None, base=API, token=TOKEN):
    req = urllib.request.Request(
        f"{base}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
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
    call("POST", "/dev/settings-reset", {})
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        context = browser.new_context(viewport={"width": 1280, "height": 860}, accept_downloads=True)
        context.grant_permissions(["clipboard-read", "clipboard-write"], origin=f"http://127.0.0.1:{UI_PORT}")
        yield context.new_page()
        browser.close()


def session(title=None):
    """A finished session in a folder of its own; the canned turn never runs."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": f"C:/work/settings-{next(FOLDERS)}"})["id"]
    items = [{"item": "user", "data": {"text": "Fix the flaky test"}},
             {"item": "tool.call", "data": {"id": "c1", "name": "run_command", "input": {"command": "cargo test"}}},
             {"item": "tool.result", "data": {"id": "c1", "name": "run_command", "content": "ok"}},
             {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "It passes now."}]}},
             {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}}]
    call("POST", "/dev/publish", {"session": sid, "items": items})
    if title:
        call("POST", f"/sessions/{sid}/rename", {"title": title})
    return sid


def open_session(page, sid):
    page.goto(UI)
    page.locator(f"[data-id='{sid}']").first.click()
    page.locator(f"[data-id='{sid}'][aria-current='true']").first.wait_for(timeout=8000)
    page.locator(".user-turn").first.wait_for(timeout=8000)


def open_settings(page, section):
    page.keyboard.press("Control+,")
    page.locator(".settings-nav-row", has_text=section).first.click()
    page.locator(".settings-content h2", has_text=section).wait_for()


def test_every_settings_section_draws_without_a_not_built_row_or_a_disabled_control(page):
    open_session(page, session())
    for section in ["General", "Appearance", "Notifications", "Voice", "Mascot", "Keyboard shortcuts",
                    "Usage", "About", "Providers", "Routes", "Plugins", "Permissions", "Hooks"]:
        open_settings(page, section)
        page.wait_for_timeout(150)
        content = page.locator(".settings-content")
        assert "Not built yet" not in content.inner_text(), section
        assert content.locator("select:disabled, input[type=checkbox]:disabled").count() == 0, section
        page.keyboard.press("Escape")


def test_a_notification_toggle_is_saved_to_the_desktop_settings_file(page):
    open_session(page, session())
    open_settings(page, "Notifications")
    routine = page.locator("input[data-notify=routine]")
    assert routine.is_checked()
    routine.click()
    page.wait_for_timeout(200)
    saved = call("GET", "/dev/desktop-settings")["notifications"]
    assert saved == {"park": True, "turn_end": True, "child_done": True, "routine": False}


def test_voice_shows_the_engine_saves_it_and_a_test_recording_reports_what_it_heard(page):
    open_session(page, session())
    open_settings(page, "Voice")
    content = page.locator(".settings-content")
    content.get_by_text("installed (cpu), models tiny.en").wait_for()
    content.get_by_role("button", name="OpenAI").click()
    content.get_by_role("button", name="Save engine").click()
    content.get_by_text("Dictation engine set to openai.").wait_for()
    assert call("GET", "/doctor")["dictation"]["engine"] == "openai"
    content.get_by_role("button", name="Record a 3 second test").click()
    content.get_by_text('Heard "Testing one two three." in 0.41 s.').wait_for()
    assert content.locator(".settings-display-row", has_text="Shortcut").inner_text().endswith("Change")


def test_the_push_to_talk_shortcut_takes_the_keys_pressed_and_the_app_keys_are_listed(page):
    open_session(page, session())
    open_settings(page, "Keyboard shortcuts")
    content = page.locator(".settings-content")
    content.get_by_role("button", name="Change").click()
    page.keyboard.press("Alt+F9")
    content.get_by_text("Push to talk is now Alt+F9.").wait_for()
    assert call("GET", "/dev/desktop-settings")["shortcut"] == "Alt+F9"
    content.locator(".settings-shortcut-row", has_text="Open Settings").wait_for()


def test_a_key_is_typed_into_a_password_field_sent_in_the_body_and_never_in_a_url(page):
    open_session(page, session())
    urls = []
    page.on("request", lambda r: urls.append(r.url))
    open_settings(page, "Providers")
    card = page.locator(".settings-card", has_text="Anthropic API")
    card.get_by_text("store a key here or run omnix setup anthropic").wait_for()
    field = card.locator("input[type=password]")
    field.fill("sk-ant-secret-123")
    card.get_by_role("button", name="Save key").click()
    card.get_by_text("Omnix routes through it from its next start").wait_for()
    assert field.input_value() == ""
    card.get_by_role("button", name="Probe").click()
    card.get_by_text("Reachable: the endpoint answered.").wait_for()
    assert not any("sk-ant-secret-123" in u for u in urls)
    calls = call("POST", "/dev/settings-reset", {})["calls"]
    assert calls == [{"route": "/setup/key", "provider": "anthropic"}]
    page.locator(".settings-card", has_text="Codex").get_by_text("run omnix setup codex").wait_for()
    deepseek = page.locator(".settings-card", has_text="DeepSeek API")
    deepseek.get_by_text("store a key here or run omnix setup deepseek").wait_for()
    deepseek.locator("input[type=password]").fill("sk-ds-secret")
    deepseek.get_by_role("button", name="Save key").click()
    deepseek.get_by_text("Stored in the OS keyring").wait_for()


def test_general_lists_the_five_modes_in_the_pickers_words_and_says_what_a_refused_file_does_to_auto(page):
    open_session(page, session())
    open_settings(page, "General")
    content = page.locator(".settings-content")
    content.locator(".settings-mode").first.wait_for()
    labels = content.locator(".settings-mode-label").all_inner_texts()
    assert labels == ["Ask", "Auto", "Accept edits", "Plan", "Bypass permissions"]
    auto = content.locator(".settings-mode", has_text="Auto").first
    assert auto.locator(".settings-mode-desc").inner_text() == "Claude Code's classifier decides, risky calls still ask"
    current = content.locator(".settings-mode[aria-current='true'] .settings-mode-label").all_inner_texts()
    assert current == ["Ask"]
    content.get_by_text("A refused settings file runs every mode as Ask on Omnix's own loop and as Don't ask on the claude_code route, Auto included; disableAutoMode runs Auto as Ask.").wait_for()


def test_permissions_show_each_file_switch_the_sandbox_and_revoke_a_trusted_project(page):
    sid = session()
    open_session(page, sid)
    open_settings(page, "Permissions")
    content = page.locator(".settings-content")
    content.locator(".settings-card", has_text="Project").get_by_text("Bash(rm -rf:*)").wait_for()
    content.locator(".settings-display-row", has_text="Default mode for this folder").get_by_text("acceptEdits").wait_for()
    content.get_by_role("button", name="read-only").click()
    content.get_by_text("Sandbox: read-only").wait_for()
    other = content.locator(".settings-display-row", has_text="C:/work/other")
    other.get_by_role("button", name="Revoke").click()
    content.get_by_text("Revoked: C:/work/other's hooks ask again on its next turn.").wait_for()
    assert call("GET", "/trust") == {"projects": {}}


def test_hooks_list_each_level_and_trusting_the_project_lets_its_hooks_run(page):
    sid = session()
    open_session(page, sid)
    open_settings(page, "Hooks")
    content = page.locator(".settings-content")
    content.locator(".settings-card", has_text="Project").get_by_text("held until trusted").wait_for()
    content.get_by_role("checkbox", name="Trust the project hooks").click()
    content.get_by_text("Trusted: they run from the next turn.").wait_for()
    cwd = next(r["cwd"] for r in call("GET", "/sessions") if r["id"] == sid)
    assert cwd in call("GET", "/trust")["projects"]


def test_the_usage_breakdown_opens_a_table_with_one_row_per_session(page):
    sid = session("Usage row")
    open_session(page, sid)
    page.locator(".sidebar-footer").click()
    page.locator(".account-menu").get_by_role("button", name="Usage", exact=True).click()
    breakdown = page.get_by_role("button", name="See detailed breakdown")
    assert breakdown.is_enabled()
    breakdown.click()
    table = page.locator(".settings-table")
    table.locator("td", has_text="Usage row").wait_for()
    assert table.locator("tbody tr").count() == len(call("GET", "/sessions"))


def test_get_help_opens_about_with_the_version_and_the_rendered_docs(page):
    open_session(page, session())
    page.locator(".sidebar-footer").click()
    menu = page.locator(".account-menu")
    assert menu.locator("button:disabled").count() == 0
    assert menu.get_by_role("button", name="Quit").count() == 0, "the dev harness has no app to quit"
    menu.get_by_role("button", name="Get help").click()
    content = page.locator(".settings-content")
    head = content.locator(".about-head")
    head.get_by_text("Commit abc1234").wait_for()
    assert head.locator("svg.rail-mark").count() == 1
    assert head.locator(".about-name").inner_text() == "Omnix"
    assert head.locator(".about-line").all_inner_texts() == ["Version 0.0.0-dev", "Commit abc1234"]
    content.locator(".settings-docs h1", has_text="The desktop app").wait_for()
    # A code span keeps its underscores, and a wrapped paragraph reads whole.
    content.locator(".settings-docs code", has_text="ensure_server").first.wait_for()
    assert content.locator(".settings-docs p br").count() == 0


def test_help_names_the_version_and_documentation_and_no_title_bar_row_is_disabled(page):
    open_session(page, session())
    page.locator(".titlebar-menu-item button", has_text="Help").click()
    rows = page.locator(".titlebar-dropdown-row")
    assert [rows.nth(i).inner_text() for i in range(rows.count())] == ["Documentation", "Version 0.0.0-dev (abc1234)"]
    rows.nth(1).click()
    page.get_by_text("Copied Omnix 0.0.0-dev (abc1234)").wait_for()
    assert page.evaluate("navigator.clipboard.readText()") == "Omnix 0.0.0-dev (abc1234)"
    page.locator(".titlebar-menu-item button", has_text="File").click()
    assert page.locator(".titlebar-dropdown-row:disabled").count() == 0


def test_share_copies_and_exports_the_transcript_as_markdown(page):
    sid = session("Flaky test")
    open_session(page, sid)
    page.locator("#header").get_by_role("button", name="More", exact=True).click()
    page.get_by_role("menuitem", name="Copy as Markdown").click()
    page.get_by_text("Copied the transcript as Markdown").wait_for()
    # The system clipboard on Windows hands text back with CRLF.
    copied = page.evaluate("navigator.clipboard.readText()").replace("\r\n", "\n")
    assert copied.startswith("# Flaky test\n\n## You\n\nFix the flaky test\n\n**run_command** `cargo test`")
    assert "## Omnix\n\nIt passes now." in copied
    assert "**run_command** `cargo test`\n\nresult: ok" in copied
    page.locator("#header").get_by_role("button", name="More", exact=True).click()
    with page.expect_download() as got:
        page.get_by_role("menuitem", name="Export as Markdown").click()
    download = got.value
    assert download.suggested_filename == "flaky-test.md"
    assert Path(download.path()).read_text(encoding="utf-8") == copied


def test_back_and_forward_walk_the_sessions_opened_in_this_window(page):
    first, second = session("First"), session("Second")
    open_session(page, first)
    back = page.locator("#titlebar").get_by_role("button", name="Back", exact=True)
    forward = page.locator("#titlebar").get_by_role("button", name="Forward", exact=True)
    assert forward.is_disabled()
    page.locator(f"[data-id='{second}']").first.click()
    page.locator("#titlebar [aria-label='Back']:not([disabled])").wait_for()
    back.click()
    page.locator(f"[data-id='{first}'][aria-current='true']").first.wait_for()
    assert forward.is_enabled()
    page.keyboard.press("Alt+ArrowRight")
    page.locator(f"[data-id='{second}'][aria-current='true']").first.wait_for()
    page.locator("#titlebar [aria-label='Forward'][disabled]").wait_for()
    assert back.is_enabled()


# --- the real server ---

def _binary():
    named = os.environ.get("OMNIX_BIN")
    if named:
        return Path(named)
    return REPO / "target" / "debug" / ("omnix.exe" if os.name == "nt" else "omnix")


@pytest.fixture(scope="module")
def real():
    binary = _binary()
    if not binary.exists():
        pytest.skip(f"no omnix binary at {binary}; build it with `cargo build -p omnix-app`")
    root = Path(tempfile.mkdtemp(prefix="omnix-settings-"))
    home, uhome, ws = root / "home", root / "uhome", root / "ws"
    for d in (home, uhome, ws / ".claude"):
        d.mkdir(parents=True)
    (ws / ".claude" / "settings.json").write_text(json.dumps({
        "permissions": {"deny": ["Bash(rm:*)"]},
        "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo done"}]}]},
    }))
    env = dict(os.environ, OMNIX_HOME=str(home), OMNIX_USER_HOME=str(uhome))
    proc = subprocess.Popen([str(binary), "serve", "--port", "0"], env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.time() + 15
        while not (home / "serve.json").exists():
            if time.time() > deadline:
                raise RuntimeError("omnix serve never wrote serve.json")
            time.sleep(0.1)
        time.sleep(0.2)
        serve = json.loads((home / "serve.json").read_text())
        yield {"base": f"http://127.0.0.1:{serve['port']}", "token": serve["token"], "ws": ws}
    finally:
        proc.terminate()
        proc.wait(timeout=5)


def test_the_real_server_answers_the_doctor_settings_and_docs_routes(real):
    base, token = real["base"], real["token"]
    doctor = call("GET", "/doctor", base=base, token=token)
    ids = [p["id"] for p in doctor["providers"]]
    assert ids == ["anthropic", "openai", "deepseek", "local", "claude_code", "codex"]
    assert doctor["providers"][4]["fix"] == "run omnix setup claude_code"
    assert "engine" in doctor["dictation"]
    cwd = urllib.request.quote(str(real["ws"]))
    s = call("GET", f"/settings?cwd={cwd}", base=base, token=token)
    project = next(level for level in s["levels"] if level["scope"] == "project")
    assert project["permissions"]["deny"] == ["Bash(rm:*)"]
    assert project["hooks"][0]["command"] == "echo done"
    assert project["runs"] is False and s["project"]["trusted"] is False
    docs = call("GET", "/docs", base=base, token=token)
    assert docs["markdown"].startswith("# The desktop app")


def test_the_real_server_refuses_a_key_for_a_cli_without_echoing_it(real):
    with pytest.raises(urllib.error.HTTPError) as refused:
        call("POST", "/setup/key", {"provider": "codex", "key": "sk-never-echoed"},
             base=real["base"], token=real["token"])
    assert refused.value.code == 400
    assert "sk-never-echoed" not in refused.value.read().decode()
