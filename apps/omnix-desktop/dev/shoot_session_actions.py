"""Proof shots: the sidebar row's hover button and menu, its
inline rename, the header's inline rename and the delete dialog, in both
themes, against the real fake_server.py and ui/ in Chromium.

Run: python dev/shoot_session_actions.py [out dir] (from apps/omnix-desktop).
Starts and stops its own two servers; writes session-actions-<shot>-<theme>.png.
"""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31562
UI_PORT = 8562
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "screenshots"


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


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    procs = [
        subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
        subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                          "--directory", str(HERE.parent / "ui")],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
    ]
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        ids = []
        for name in ("Plan the release", "Fix the flaky retry test", "Write the changelog"):
            sid = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/release"})["id"]
            call("POST", f"/sessions/{sid}/rename", {"title": name})
            ids.append(sid)
        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1280, "height": 860})
            for theme in ("light", "dark"):
                page.goto(UI)
                page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
                row = page.locator(f".session-row[data-id='{ids[1]}']")
                row.click()
                # The boot selects the first row on its own; wait until the
                # header names the row picked here, not that one.
                page.wait_for_function(
                    "() => document.querySelector('.thread-title')?.textContent"
                    " === 'Fix the flaky retry test'"
                )
                page.wait_for_timeout(300)

                kebab = page.locator(f"li:has(> .session-row[data-id='{ids[0]}']) .session-kebab")
                kebab.hover()
                page.screenshot(path=str(OUT / f"session-actions-kebab-hover-{theme}.png"))

                row.hover()
                page.locator(f"li:has(> .session-row[data-id='{ids[1]}']) .session-kebab").click()
                page.get_by_role("menu").wait_for()
                page.keyboard.press("ArrowDown")
                page.keyboard.press("ArrowDown")
                page.screenshot(path=str(OUT / f"session-actions-row-menu-{theme}.png"))
                page.keyboard.press("Escape")

                page.locator(f".session-row[data-id='{ids[0]}']").click(button="right")
                page.get_by_role("menuitem", name="Rename").click()
                page.get_by_role("textbox", name="Session title").fill("Plan the 0.3 release")
                page.screenshot(path=str(OUT / f"session-actions-row-rename-{theme}.png"))
                page.keyboard.press("Escape")

                page.click(".title-chevron")
                page.get_by_role("menu").wait_for()
                page.screenshot(path=str(OUT / f"session-actions-header-menu-{theme}.png"))
                page.get_by_role("menuitem", name="Rename").click()
                page.screenshot(path=str(OUT / f"session-actions-header-rename-{theme}.png"))
                page.keyboard.press("Escape")
                # Focus is back on the chevron, its ring inside the button.
                page.screenshot(path=str(OUT / f"session-actions-after-header-rename-{theme}.png"))

                page.locator(f".session-row[data-id='{ids[2]}']").click(button="right")
                page.get_by_role("menuitem", name="Delete").click()
                page.get_by_role("alertdialog").wait_for()
                page.screenshot(path=str(OUT / f"session-actions-delete-dialog-{theme}.png"))
                page.keyboard.press("Escape")
            browser.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait(timeout=5)
    print(f"wrote proof shots to {OUT}")


if __name__ == "__main__":
    main()
