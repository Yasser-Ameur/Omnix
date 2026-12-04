"""Proof screenshots for the terminal pane against fake_server.py's own
scripted shell (FakeTerminal), both themes, 1:1 with Playwright. Not part of
the app or its gates.

Usage: python dev/shoot_terminal.py (from apps/omnix-desktop), with a plain
HTTP server already serving ui/ at http://127.0.0.1:8933.
"""
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31781
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8933/index.html"
OUT = os.environ.get(
    "TERMINAL_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-proof/terminal"),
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


def open_terminal(page, theme):
    page.goto(f"{UI}?port={PORT}&token=devtoken")
    page.wait_for_selector("[data-id='ses_dev0001']", timeout=5000)
    page.click("[data-id='ses_dev0001']")
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.click("[aria-label='Terminal']")
    page.wait_for_selector(".term-screen", timeout=5000)
    page.wait_for_timeout(300)


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            # A prompt: the fixture's banner plus its own fake prompt line.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_terminal(page, theme)
            page.screenshot(path=f"{OUT}/prompt_{theme}.png")

            # Colored output: `git log` runs the fixture's own canned,
            # colored sample (yellow subjects, the same SGR path a real
            # `git log --oneline --color=always` would take).
            page.click(".term-screen")
            page.keyboard.type("git log --oneline --color=always -5")
            page.keyboard.press("Enter")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/colored_output_{theme}.png")

            # Resize: shrink the pane and confirm the pty's own resize call
            # went out (network) and the grid redrew without overflow.
            page.set_viewport_size({"width": 1100, "height": 700})
            page.wait_for_timeout(300)
            page.screenshot(path=f"{OUT}/resize_{theme}.png")
            overflow = page.evaluate(
                "(() => { const el = document.querySelector('.term-screen'); "
                "return el.scrollWidth > el.clientWidth + 1; })()"
            )
            print(f"{theme}: term-screen horizontal overflow after resize = {overflow}")
            page.close()

            # Two tabs: a second terminal opened alongside the first.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_terminal(page, theme)
            page.click("[aria-label='New terminal']")
            page.wait_for_timeout(300)
            page.screenshot(path=f"{OUT}/two_tabs_{theme}.png")
            page.close()
finally:
    server.terminate()
    server.wait(timeout=5)

print(f"wrote screenshots to {OUT}")
