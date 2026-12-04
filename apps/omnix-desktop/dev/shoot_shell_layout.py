"""Proof screenshots for the window shell layout against fake_server.py, both
themes, 1:1 with Playwright. Not part of the app or its gates.

Usage: python dev/shoot_shell_layout.py (from apps/omnix-desktop), with a plain
HTTP server already serving ui/ at http://127.0.0.1:8940.
"""
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31880
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8940/index.html"
OUT = os.environ.get(
    "SHELL_LAYOUT_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-proof/shell-layout"),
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


def open_session(page, sid, theme):
    page.goto(f"{UI}?port={PORT}&token=devtoken")
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.click(f"[data-id='{sid}']")
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.wait_for_timeout(250)


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            # Full window, sidebar darker than main, hairline
            # dividers, the new ramp.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "ses_dev0001", theme)
            page.screenshot(path=f"{OUT}/full_window_{theme}_1600.png")
            page.close()

            # Right column open on the Browser panel, with
            # Background tasks above it: separate floating bordered cards,
            # Servers collapsed by default.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "ses_dev0001", theme)
            page.click("[aria-label='Toggle the browser pane']")
            page.wait_for_timeout(250)
            page.screenshot(path=f"{OUT}/rightcol_panels_{theme}.png")
            page.close()

            # The terminal pane in the same stack, native looking.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "ses_dev0001", theme)
            page.click("[aria-label='Terminal']")
            page.wait_for_selector(".term-screen", timeout=5000)
            page.wait_for_timeout(300)
            page.screenshot(path=f"{OUT}/terminal_pane_{theme}.png")
            page.close()

            # Sidebar density, search and filter.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "ses_dev0001", theme)
            page.click("[aria-label*='Search']")
            page.wait_for_timeout(150)
            page.fill(".project-search-input", "dev")
            page.wait_for_timeout(150)
            page.screenshot(path=f"{OUT}/sidebar_search_{theme}.png")
            page.close()

            # 800px wide, header and right column collapse, no overflow.
            page = browser.new_page(viewport={"width": 800, "height": 900})
            open_session(page, "ses_dev0005", theme)
            page.click("[aria-label='Toggle the browser pane']")
            page.wait_for_timeout(250)
            page.screenshot(path=f"{OUT}/no_overflow_800_{theme}.png")
            overflow = page.evaluate(
                "document.documentElement.scrollWidth > document.documentElement.clientWidth"
            )
            print(f"{theme} 800px horizontal overflow: {overflow}")
            page.close()

            # 600px wide.
            page = browser.new_page(viewport={"width": 600, "height": 900})
            open_session(page, "ses_dev0001", theme)
            page.screenshot(path=f"{OUT}/width_600_{theme}.png")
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
