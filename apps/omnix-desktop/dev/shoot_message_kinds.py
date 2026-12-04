"""Captures the message kinds: the kitchen sink
session (`ses_dev0005` in fake_server.py) carries every kind
that the live canned turn (`ses_dev0001`) does not reach on its own
(a decision line for both an allow and a deny, a route change, compaction,
a context edit, an aborted turn, a background notification card, and the
collapsed activity summary). Not part of the app or its tests; writes
images to dev/screenshots/ for a person to look over.

Usage: python dev/shoot_message_kinds.py (from apps/omnix-desktop), with a
plain HTTP server already serving ui/ at http://127.0.0.1:8420.
"""
import subprocess
import sys
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31778
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8420/index.html"
SINK_ID = "ses_dev0005"
LIVE_ID = "ses_dev0001"


def wait_for_health():
    for _ in range(50):
        try:
            urllib.request.urlopen(f"{BASE}/health", timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("fake_server.py did not come up")


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()

        for theme, name in [("dark", "dark_1200.png"), ("light", "light_1200.png")]:
            page = browser.new_page(viewport={"width": 1200, "height": 1400})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector(f"[data-id='{SINK_ID}']", timeout=5000)
            page.click(f"[data-id='{SINK_ID}']")
            page.wait_for_selector(".notification-card", timeout=5000)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_timeout(200)
            page.screenshot(path=f"dev/screenshots/message_kinds_{name}", full_page=True)
            if theme == "dark":
                # The collapsed activity summary, expanded: the
                # same rows, unfolded, to prove the fold hid nothing.
                page.click(".activity-summary-line")
                page.wait_for_timeout(150)
                page.screenshot(path="dev/screenshots/message_kinds_activity_expanded.png", full_page=True)
            page.close()

        # The live canned turn's own agent group and delegated rows, for
        # the provider mark / CLI badge and the agent group fold.
        page = browser.new_page(viewport={"width": 1200, "height": 1000})
        page.goto(f"{UI}?port={PORT}&token=devtoken")
        page.wait_for_selector(f"[data-id='{LIVE_ID}']", timeout=5000)
        page.click(f"[data-id='{LIVE_ID}']")
        page.wait_for_selector(".line.agent-group", timeout=5000)
        page.wait_for_timeout(1500)
        page.click(".agent-group-header")
        page.wait_for_timeout(150)
        page.screenshot(path="dev/screenshots/message_kinds_agent_group.png", full_page=True)
        page.close()

        browser.close()
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
