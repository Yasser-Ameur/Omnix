"""Proof screenshots for the window shell (window grid, sidebar, header, right
column) against fake_server.py, both themes, 1:1 with Playwright. Not part of
the app or its gates.

Usage: python dev/shoot_window_shell.py (from apps/omnix-desktop), with a
plain HTTP server already serving ui/ at http://127.0.0.1:8931.
"""
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31779
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8931/index.html"
OUT = os.environ.get(
    "WINDOW_SHELL_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-proof/shell"),
)
os.makedirs(OUT, exist_ok=True)


def wait_for_health():
    for _ in range(50):
        try:
            urllib.request.urlopen(f"{BASE}/health", timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("fake_server.py did not come up")


def shoot(page, sid, theme, name, wait_selector=None, before_shot=None):
    page.goto(f"{UI}?port={PORT}&token=devtoken")
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.click(f"[data-id='{sid}']")
    if wait_selector:
        page.wait_for_selector(wait_selector, timeout=5000)
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.wait_for_timeout(300)
    if before_shot:
        before_shot(page)
    page.screenshot(path=f"{OUT}/{name}")


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            # Full window: sidebar, header (title chevron, project chip,
            # terminal/diff/browser/more cluster), transcript, right column.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            shoot(page, "ses_dev0001", theme, f"full_window_{theme}_1600.png")
            page.close()

            # Header cluster active states: open the right column (browser
            # icon fills), then open the diff pane (diff icon also fills).
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector("[data-id='ses_dev0001']", timeout=5000)
            page.click("[data-id='ses_dev0001']")
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.click("[aria-label='Toggle the browser pane']")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/header_browser_active_{theme}.png")
            page.click(".title-chevron")
            page.wait_for_timeout(150)
            page.screenshot(path=f"{OUT}/header_title_menu_{theme}.png")
            page.close()

            # Background tasks card with a stop square: ses_dev0001 is the
            # parent of the child agent ses_dev0003.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            shoot(
                page,
                "ses_dev0001",
                theme,
                f"bg_task_card_{theme}.png",
                before_shot=lambda p: (p.click("[aria-label='Toggle the browser pane']"), p.wait_for_timeout(200)),
            )
            page.close()

            # 800px wide: no horizontal overflow, right column collapses
            # first.
            page = browser.new_page(viewport={"width": 800, "height": 900})
            shoot(page, "ses_dev0005", theme, f"no_overflow_800_{theme}.png")
            overflow = page.evaluate(
                "document.documentElement.scrollWidth > document.documentElement.clientWidth"
            )
            print(f"{theme} 800px horizontal overflow: {overflow}")
            page.close()

            # Narrow overlay sidebar at 600px.
            page = browser.new_page(viewport={"width": 600, "height": 900})
            shoot(page, "ses_dev0001", theme, f"sidebar_overlay_600_{theme}.png")
            overflow600 = page.evaluate(
                "document.documentElement.scrollWidth > document.documentElement.clientWidth"
            )
            print(f"{theme} 600px horizontal overflow: {overflow600}")
            page.close()
        browser.close()
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
