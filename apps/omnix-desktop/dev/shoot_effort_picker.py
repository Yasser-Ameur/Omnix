"""Captures the composer's model/effort picker
against fake_server.py; not part of the
app or its gates. Spawns its own fake_server.py so this never depends on one
already being up on 31777.

Usage: python dev/shoot_effort_picker.py (from apps/omnix-desktop), with a
plain HTTP server already serving ui/ at http://127.0.0.1:8420.
"""
import json
import subprocess
import sys
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31777
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8420/index.html"
SESSION_ID = "ses_dev0001"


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
        requests_log = []

        for theme, name in [("dark", "effort-picker-dark.png"), ("light", "effort-picker-light.png")]:
            page = browser.new_page(viewport={"width": 900, "height": 700})
            page.on(
                "request",
                lambda req: requests_log.append({"url": req.url, "body": req.post_data})
                if req.url.endswith("/turns")
                else None,
            )
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector(f"[data-id='{SESSION_ID}']", timeout=5000)
            page.click(f"[data-id='{SESSION_ID}']")
            page.wait_for_timeout(800)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_timeout(200)
            # Open the picker (anchored above the chip, candidates plus
            # an effort row under the selected one).
            page.click(".model-chip")
            page.wait_for_selector(".model-picker", timeout=5000)
            page.wait_for_timeout(150)
            page.screenshot(path=f"dev/screenshots/{name}")

            if theme == "dark":
                # Pick a different candidate's High pill, closing the popover,
                # then capture the chip reflecting the choice.
                page.click(".model-picker-row:has-text('gpt-5')")
                page.wait_for_selector(".effort-pill:has-text('High')", timeout=5000)
                page.click(".effort-pill:has-text('High')")
                page.wait_for_timeout(150)
                page.screenshot(path="dev/screenshots/effort-picker-chip-after-choice.png")

                # No overflow at 800: the composer's control row must not
                # force horizontal scroll at the narrowest width the layout
                # supports.
                page.set_viewport_size({"width": 800, "height": 600})
                page.wait_for_timeout(150)
                overflow = page.evaluate(
                    "document.documentElement.scrollWidth > document.documentElement.clientWidth"
                )
                if overflow:
                    raise RuntimeError("composer control row overflows at 800px width")
                page.screenshot(path="dev/screenshots/effort-picker-800-no-overflow.png")

                # Send a turn so the picker's choice rides along; the network
                # log below is the proof, not this screenshot.
                page.set_viewport_size({"width": 900, "height": 700})
                page.fill("#turn-input", "Try again with more effort")
                page.press("#turn-input", "Enter")
                page.wait_for_timeout(300)

            page.close()

        browser.close()

    with open("dev/screenshots/effort-picker-turn-request.json", "w") as f:
        json.dump(requests_log, f, indent=2)
    print(json.dumps(requests_log, indent=2))
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
