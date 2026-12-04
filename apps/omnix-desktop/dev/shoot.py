"""Captures ui/index.html against fake_server.py, which
writes images to dev/screenshots/ for a person to look over; not part of
the app or its tests. Spawns its own fake_server.py so
running this script never depends on one already being up on 31400.

Usage: python dev/shoot.py (from apps/omnix-desktop), with a plain HTTP
server already serving ui/ at http://127.0.0.1:8420 (never a file:// URL).
"""
import subprocess
import sys
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31777
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8420/index.html"


def wait_for_health():
    for _ in range(50):
        try:
            urllib.request.urlopen(f"{BASE}/health", timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("fake_server.py did not come up")


def new_session():
    req = urllib.request.Request(
        f"{BASE}/sessions",
        method="POST",
        data=b"{}",
        headers={"Authorization": "Bearer devtoken", "Content-Type": "application/json"},
    )
    import json

    with urllib.request.urlopen(req) as resp:
        return json.load(resp)["id"]


def shoot_shell(browser):
    """The `!` shell mode in both themes, a session that replays
    two `shell` items (fake_server.py's `shell-replay` cwd), one more line
    run from the composer, and the next draft's shell mode hint."""
    import json

    for theme in ("dark", "light"):
        req = urllib.request.Request(
            f"{BASE}/sessions",
            method="POST",
            data=json.dumps({"cwd": "C:/work/shell-replay"}).encode(),
            headers={"Authorization": "Bearer devtoken", "Content-Type": "application/json"},
        )
        with urllib.request.urlopen(req) as resp:
            sid = json.load(resp)["id"]
        page = browser.new_page(viewport={"width": 1200, "height": 800})
        page.goto(f"{UI}?port={PORT}&token=devtoken")
        page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
        page.click(f"[data-id='{sid}']")
        page.locator(".shell-card").nth(1).wait_for()
        page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
        field = page.get_by_role("textbox", name="Message")
        field.fill("!echo hi")
        field.press("Enter")
        page.locator(".shell-card").nth(2).wait_for(timeout=10000)
        page.wait_for_selector(".shell-card.is-running", state="detached")
        field.fill("!git status")
        page.wait_for_timeout(300)
        page.screenshot(path=f"dev/screenshots/shell-mode-{theme}.png")
        page.close()


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()

    with sync_playwright() as p:
        browser = p.chromium.launch()

        # `python dev/shoot.py shell` takes only the shell captures.
        shoot_shell(browser)
        if sys.argv[1:] == ["shell"]:
            browser.close()
            sys.exit(0)

        # The four theme by width captures, taken mid turn
        # (1200 ms in) so the transcript, the rail and its caption, and the
        # composer's control row are all on screen at once. Each capture
        # gets its own fresh session: the canned turn only ever starts once
        # per session, on its first subscriber
        # (so a reconnect replays instead of duplicating), so a capture needs
        # its own session to see the turn run at all rather than a silent
        # replay of one that already finished.
        for width, height, theme, name in [
            (1200, 800, "dark", "dark_1200.png"),
            (800, 600, "dark", "dark_800.png"),
            (1200, 800, "light", "light_1200.png"),
            (800, 600, "light", "light_800.png"),
        ]:
            sid = new_session()
            page = browser.new_page(viewport={"width": width, "height": height})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
            page.click(f"[data-id='{sid}']")
            page.wait_for_timeout(1200)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_timeout(300)
            page.screenshot(path=f"dev/screenshots/{name}")
            page.close()

        # A fifth capture of the "files changed" card: a fresh
        # session, its apply_patch approved so the card actually renders,
        # not just the parked approval.
        sid = new_session()
        page = browser.new_page(viewport={"width": 1200, "height": 800})
        page.goto(f"{UI}?port={PORT}&token=devtoken")
        page.wait_for_timeout(500)
        page.click(f"[data-id='{sid}']")
        page.wait_for_selector("#approval-card:not([hidden])", timeout=5000)
        page.click("#approval-card .allow")
        page.wait_for_selector(".files-changed-card", timeout=5000)
        page.wait_for_timeout(200)
        page.screenshot(path="dev/screenshots/files_changed.png")

        # A sixth capture, the diff pane open:
        # same session, same approved patch, the header's "+a -b" diff stat
        # clicked so the pane's file list and rendered diff are both on
        # screen.
        page.click(".diff-stat")
        page.wait_for_selector("#shell.rightcol-open", timeout=5000)
        page.wait_for_timeout(200)
        page.screenshot(path="dev/screenshots/diff_pane.png")
        page.close()

        # The model chip's picker open, the route's candidates
        # first and then each provider's other catalog models with their
        # windows and prices, in both themes.
        for theme, width, height, name in [
            ("dark", 1200, 800, "model_picker_dark"),
            ("light", 1200, 800, "model_picker_light"),
            ("dark", 800, 600, "model_picker_dark_800"),
            ("light", 800, 600, "model_picker_light_800"),
        ]:
            sid = new_session()
            page = browser.new_page(viewport={"width": width, "height": height})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
            page.click(f"[data-id='{sid}']")
            page.wait_for_timeout(800)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.click(".model-chip")
            page.wait_for_selector(".model-picker-group", timeout=5000)
            # The Fable row's "may bill usage credits" mark, in view.
            page.locator(".model-picker-credits").first.scroll_into_view_if_needed()
            page.wait_for_timeout(200)
            page.screenshot(path=f"dev/screenshots/{name}.png")
            page.close()

        browser.close()
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
