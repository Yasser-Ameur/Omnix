"""Proof shots: every Settings section, the account menu, the title bar's Help menu, the header's
More menu and the usage popover, at 1280 and 800 px in both themes, against
fake_server.py into dev/screenshots/settings-<surface>-<width>-<theme>.png.

Run: python dev/shoot_settings.py (from apps/omnix-desktop). Starts and
stops its own fake server and its own ui/ server.
"""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31598
UI_PORT = 8598
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken"
OUT = HERE / "screenshots"

SECTIONS = ["General", "Appearance", "Notifications", "Voice", "Keyboard shortcuts", "Usage", "About",
            "Providers", "Permissions", "Hooks"]


def call(method, path, body=None):
    req = urllib.request.Request(f"{API}{path}", method=method,
                                 data=json.dumps(body).encode() if body is not None else None,
                                 headers={"Authorization": "Bearer devtoken", "Content-Type": "application/json"})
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


def settle(page, selector):
    """Waits until `selector` is shown and every animation on it and inside
    it has finished, so a menu is shot whole, never mid fade."""
    page.locator(selector).first.wait_for()
    page.wait_for_function(
        "sel => { const el = document.querySelector(sel);"
        " return !!el && el.getAnimations({subtree: true}).every(a => a.playState === 'finished'); }",
        arg=selector,
    )
    page.wait_for_timeout(50)


def slug(text):
    return text.lower().replace(" ", "-")


def main():
    OUT.mkdir(exist_ok=True)
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        sid = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/omnix"})["id"]
        call("POST", "/dev/publish", {"session": sid, "items": [
            {"item": "user", "data": {"text": "Fix the flaky test"}},
            {"item": "assistant", "data": {"role": "assistant", "content": [{"type": "text", "text": "It passes now."}]}},
            {"item": "turn.done", "data": {"stop": {"type": "end_turn"}, "ts": "1"}},
        ]})
        call("POST", f"/sessions/{sid}/rename", {"title": "Fix the flaky test"})
        with sync_playwright() as p:
            browser = p.chromium.launch()
            for width, height in ((1280, 860), (800, 700)):
                for theme in ("light", "dark"):
                    page = browser.new_page(viewport={"width": width, "height": height})
                    page.goto(UI)
                    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
                    page.locator(f"[data-id='{sid}']").first.click()
                    page.locator(".user-turn").first.wait_for()
                    tag = f"{width}-{theme}"
                    for section in SECTIONS:
                        page.keyboard.press("Control+,")
                        page.locator(".settings-nav-row", has_text=section).first.click()
                        page.locator(".settings-content h2", has_text=section).wait_for()
                        page.wait_for_timeout(250)
                        page.screenshot(path=str(OUT / f"settings-{slug(section)}-{tag}.png"))
                        if section == "Permissions":
                            # The trust store and its Revoke sit below the fold.
                            page.locator(".settings-content button", has_text="Revoke").scroll_into_view_if_needed()
                            page.wait_for_timeout(150)
                            page.screenshot(path=str(OUT / f"settings-permissions-trust-{tag}.png"))
                        page.keyboard.press("Escape")
                    page.locator(".sidebar-footer").click()
                    settle(page, ".account-menu")
                    page.screenshot(path=str(OUT / f"settings-account-menu-{tag}.png"))
                    page.locator(".account-menu").get_by_role("button", name="Usage", exact=True).click()
                    page.locator(".usage-breakdown-link").wait_for()
                    settle(page, ".usage-popover")
                    page.screenshot(path=str(OUT / f"settings-usage-popover-{tag}.png"))
                    page.keyboard.press("Escape")
                    page.locator(".titlebar-menu-item button", has_text="Help").click()
                    settle(page, ".titlebar-dropdown")
                    page.screenshot(path=str(OUT / f"settings-help-menu-{tag}.png"))
                    page.keyboard.press("Escape")
                    page.locator("#header").get_by_role("button", name="More", exact=True).click()
                    settle(page, "#header .menu-dropdown")
                    page.screenshot(path=str(OUT / f"settings-more-menu-{tag}.png"))
                    page.close()
            browser.close()
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    main()
