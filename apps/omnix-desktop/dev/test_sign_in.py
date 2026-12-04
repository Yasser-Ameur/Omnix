"""Sign-in from the user's side: the Providers pane signs in to and
out of the claude and codex CLIs, shows the URL as a link the browser
opens, a device code with Copy, Cancel and the final state, and the
sidebar's account row refreshes once a sign in is done. Against
fake_server.py (its fake_settings.py plays the login routes with a
scripted flow that `POST /dev/login-finish` ends) and the real ui/ in
Chromium; no real CLI runs.

Run: python -m pytest dev/test_sign_in.py (from apps/omnix-desktop).
"""
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31633
UI_PORT = 8633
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
    call("POST", "/dev/account", {"providers": []})
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        context = browser.new_context(viewport={"width": 1280, "height": 860})
        context.grant_permissions(["clipboard-read", "clipboard-write"], origin=f"http://127.0.0.1:{UI_PORT}")
        # The sign in URLs are the fake's; nothing leaves the machine.
        context.route("https://**/*", lambda route: route.fulfill(status=200, body="fake sign in page"))
        yield context.new_page()
        browser.close()


def providers(page):
    page.goto(UI)
    page.locator(".sidebar-footer").wait_for()
    page.keyboard.press("Control+,")
    page.locator(".settings-nav-row", has_text="Providers").first.click()
    page.locator(".settings-content h2", has_text="Providers").wait_for()


def test_claude_signs_out_then_in_through_the_browser_and_the_account_row_refreshes(page):
    urls = []
    page.on("request", lambda r: urls.append(r.url))
    providers(page)
    assert page.locator(".footer-plan").count() == 0
    card = page.locator(".settings-card", has_text="Claude Code")
    card.get_by_role("button", name="Sign out").click()
    card.get_by_text("Signed out of Claude Code.").wait_for()
    card.get_by_role("button", name="Sign in").click()
    link = card.locator(".settings-login-url")
    link.wait_for()
    assert link.inner_text() == "https://claude.ai/oauth/authorize?fake=1"
    assert card.get_by_role("button", name="Cancel").is_visible()
    assert not card.get_by_role("button", name="Sign in").is_visible()
    card.get_by_text("Waiting for the browser...").wait_for()
    with page.expect_popup() as popup:
        link.click()
    assert popup.value.url == "https://claude.ai/oauth/authorize?fake=1"
    popup.value.close()
    # The CLI now says signed in; the pane's done must make the row ask.
    call("POST", "/dev/account", {"providers": [
        {"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True}]})
    call("POST", "/dev/login-finish", {"state": "done"})
    card.get_by_text("Signed in to Claude Code.").wait_for()
    assert not card.locator(".settings-login-url").is_visible()
    assert card.get_by_role("button", name="Sign out").is_visible()
    page.locator(".footer-plan", has_text="Max").wait_for(timeout=4000)
    assert sum("/login/claude_code" in u for u in urls) == 1


def test_codex_shows_its_device_code_copies_it_and_cancels(page):
    providers(page)
    card = page.locator(".settings-card", has_text="Codex")
    card.get_by_role("button", name="Sign in").click()
    code = card.locator("input[aria-label='One-time code']")
    code.wait_for()
    assert code.input_value() == "FAKE-0042"
    assert card.locator(".settings-login-url").inner_text() == "https://auth.openai.com/codex/device"
    card.get_by_role("button", name="Copy").click()
    card.get_by_role("button", name="Copied").wait_for()
    assert page.evaluate("navigator.clipboard.readText()") == "FAKE-0042"
    card.get_by_role("button", name="Cancel").click()
    card.get_by_text("The sign in was cancelled.").wait_for()
    assert card.get_by_role("button", name="Sign in").is_visible()
    assert not code.is_visible()


def test_a_failed_sign_in_says_why(page):
    providers(page)
    card = page.locator(".settings-card", has_text="Codex")
    card.get_by_role("button", name="Sign in").click()
    card.locator(".settings-login-url").wait_for()
    call("POST", "/dev/login-finish", {"state": "failed", "message": "state mismatch"})
    card.get_by_text("The sign in failed: state mismatch").wait_for()
    assert card.get_by_role("button", name="Sign in").is_visible()


def test_a_code_the_browser_shows_is_sent_back_in_the_body_only(page):
    urls = []
    page.on("request", lambda r: urls.append(r.url))
    providers(page)
    card = page.locator(".settings-card", has_text="Claude Code")
    card.get_by_role("button", name="Sign out").click()
    card.get_by_role("button", name="Sign in").click()
    field = card.locator("input[aria-label='Sign in code']")
    field.wait_for()
    field.fill("abc#123")
    card.get_by_role("button", name="Send code").click()
    card.get_by_text("Code sent. Waiting for the CLI...").wait_for()
    assert field.input_value() == ""
    assert not any("abc" in u for u in urls)
    assert {"route": "/login/{id}/code"} in call("POST", "/dev/settings-reset", {})["calls"]
    codex = page.locator(".settings-card", has=page.locator(".settings-card-name", has_text="Codex"))
    codex.get_by_role("button", name="Sign in").click()
    codex.locator(".settings-login-url").wait_for()
    assert codex.locator("input[aria-label='Sign in code']").count() == 0


def test_a_silent_claude_login_waits_for_the_browser_and_shows_the_link_on_request(page):
    call("POST", "/dev/login-silent", {"silent": True})
    providers(page)
    card = page.locator(".settings-card", has_text="Claude Code")
    card.get_by_role("button", name="Sign out").click()
    card.get_by_role("button", name="Sign in").click()
    card.get_by_text("The browser should have opened to sign in to Claude Code.").wait_for()
    assert card.locator(".settings-login-url").count() == 0
    show = card.get_by_role("button", name="Show me the link")
    show.click()
    # Sent once, and gone once the server's message says the link is asked for.
    card.get_by_role("button", name="Show me the link").wait_for(state="detached")
    link = card.locator(".settings-login-url")
    link.wait_for()
    assert link.inner_text() == "https://claude.ai/oauth/authorize?fake=1"
    assert {"route": "/login/{id}/terminal"} in call("POST", "/dev/settings-reset", {})["calls"]
    call("POST", "/dev/login-silent", {"silent": False})


def test_the_fake_refuses_a_terminal_ask_once_a_url_shows(servers):
    call("POST", "/dev/settings-reset", {})
    call("POST", "/logout/codex", {})
    lid = call("POST", "/login/claude_code")["id"]
    for _ in range(50):
        if call("GET", f"/login/{lid}").get("url"):
            break
    try:
        call("POST", f"/login/{lid}/terminal")
        raise AssertionError("a terminal ask with a URL shown was taken")
    except urllib.error.HTTPError as e:
        assert e.code == 409
    call("POST", f"/login/{lid}/cancel")


def test_a_saved_token_refreshes_the_card_and_the_account_row(page):
    providers(page)
    assert page.locator(".footer-plan").count() == 0
    card = page.locator(".settings-card", has_text="Claude Code")
    card.get_by_role("button", name="Sign out").click()
    card.get_by_role("button", name="Sign in").wait_for()
    call("POST", "/dev/account", {"providers": [
        {"id": "claude_code", "kind": "plan", "plan": "max", "logged_in": True}]})
    card.locator("input[aria-label='Claude Code OAuth token']").fill("sk-ant-oat01-row")
    card.get_by_role("button", name="Save token").click()
    card.get_by_text("Token saved.").wait_for()
    assert card.get_by_role("button", name="Sign out").is_visible()
    assert not card.get_by_role("button", name="Sign in").is_visible()
    page.locator(".footer-plan", has_text="Max").wait_for(timeout=4000)


def test_a_pasted_token_goes_in_the_body_only(page):
    urls = []
    page.on("request", lambda r: urls.append(r.url))
    providers(page)
    card = page.locator(".settings-card", has_text="Claude Code")
    field = card.locator("input[aria-label='Claude Code OAuth token']")
    field.fill("sk-ant-oat01-secret")
    card.get_by_role("button", name="Save token").click()
    card.get_by_text("covers model requests only").wait_for()
    assert field.input_value() == ""
    assert not any("sk-ant-oat01-secret" in u for u in urls)
    assert call("POST", "/dev/settings-reset", {})["calls"] == [{"route": "/login/claude_code/token"}]
