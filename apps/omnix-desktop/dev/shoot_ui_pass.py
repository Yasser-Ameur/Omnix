"""Proof screenshots for the UI polish pass, against fake_server.py,
in both themes at 1:1 with Playwright. Not part of the app or its gates.

Usage: python dev/shoot_ui_pass.py (from apps/omnix-desktop), with a plain
HTTP server already serving ui/ at http://127.0.0.1:8420 (never a file://
URL). Output lands under the system temp folder, or the folder the env var names.
"""
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31778
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8420/index.html"
OUT = os.environ.get(
    "UI_PASS_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-pass-proof"),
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


def shoot(page, sid, theme, name, width=1200, height=800, wait_selector=None, before_shot=None):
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
            # Stop control: SESSION_ID_2 (ses_dev0002) is already `running`
            # with nothing parked, so the composer should show the outlined
            # Stop control in place of the send disc.
            page = browser.new_page(viewport={"width": 1200, "height": 800})
            shoot(page, "ses_dev0002", theme, f"stop_control_{theme}_1200.png")
            page.close()

            # Approval card max height: the big-diff session's card body
            # should scroll internally, with the Allow/Deny row still on
            # screen at the bottom of the viewport.
            page = browser.new_page(viewport={"width": 1200, "height": 800})
            shoot(
                page,
                "ses_dev0007",
                theme,
                f"approval_max_height_{theme}_1200.png",
                wait_selector="#approval-card:not([hidden])",
            )
            page.close()

            # spawn_agent dedup: the delegated mcp__omnix__spawn_agent and
            # Omnix's own spawn_agent should render as one row, with readable
            # fields (not raw JSON) once unfolded.
            page = browser.new_page(viewport={"width": 1200, "height": 800})
            shoot(
                page,
                "ses_dev0006",
                theme,
                f"spawn_agent_folded_{theme}_1200.png",
            )
            page.click(".line.tool-call")
            page.wait_for_timeout(150)
            page.screenshot(path=f"{OUT}/spawn_agent_unfolded_{theme}_1200.png")
            page.close()

            # No horizontal overflow at 800 px wide, on the session with the
            # most going on (the kitchen sink), each theme.
            page = browser.new_page(viewport={"width": 800, "height": 900})
            shoot(page, "ses_dev0005", theme, f"no_overflow_800_{theme}.png")
            overflow = page.evaluate(
                "document.documentElement.scrollWidth > document.documentElement.clientWidth"
            )
            print(f"{theme} 800px horizontal overflow: {overflow}")
            page.close()
        browser.close()
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
