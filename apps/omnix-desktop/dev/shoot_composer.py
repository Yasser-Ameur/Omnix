"""Proof screenshots for the composer, against fake_server.py and the
standalone composer.test.html harness, in both themes at 1:1 with
Playwright. Not part of the app or its gates.

Usage: python dev/shoot_composer.py (from apps/omnix-desktop), with a plain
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

PORT = 31779
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8420/index.html"
HARNESS = "http://127.0.0.1:8420/composer.test.html"
OUT = os.environ.get(
    "COMPOSER_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-proof/composer"),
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


def set_theme(page, theme):
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.wait_for_timeout(200)


def shoot_app(page, sid, theme, name, before=None):
    page.goto(f"{UI}?port={PORT}&token=devtoken")
    page.wait_for_selector(f"[data-id='{sid}']", timeout=5000)
    page.click(f"[data-id='{sid}']")
    page.wait_for_timeout(300)
    set_theme(page, theme)
    if before:
        before(page)
    page.screenshot(path=f"{OUT}/{name}")


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            # The composer field, attachment strip empty, the control row
            # with a real model, effort and (once the session's own usage
            # lands) context ring: the showcase session's own route and
            # usage fixtures.
            page = browser.new_page(viewport={"width": 1200, "height": 500})
            shoot_app(page, "composer-showcase", theme, f"composer_field_{theme}_1200.png")
            page.close()

            # The model + effort picker popover, opened from the model chip.
            page = browser.new_page(viewport={"width": 1200, "height": 700})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector("[data-id='composer-showcase']", timeout=5000)
            page.click("[data-id='composer-showcase']")
            page.wait_for_timeout(300)
            set_theme(page, theme)
            page.click(".model-chip")
            page.wait_for_selector(".model-picker", timeout=3000)
            page.screenshot(path=f"{OUT}/model_effort_popover_{theme}_1200.png")
            page.close()

            # The slash menu: type "/" into the field.
            page = browser.new_page(viewport={"width": 1200, "height": 700})
            page.goto(f"{UI}?port={PORT}&token=devtoken")
            page.wait_for_selector("[data-id='composer-showcase']", timeout=5000)
            page.click("[data-id='composer-showcase']")
            page.wait_for_timeout(300)
            set_theme(page, theme)
            page.click("#turn-input")
            page.keyboard.type("/")
            page.wait_for_selector(".slash-menu", timeout=3000)
            page.screenshot(path=f"{OUT}/slash_menu_{theme}_1200.png")
            page.close()

            # No horizontal overflow at 800 px wide.
            page = browser.new_page(viewport={"width": 800, "height": 900})
            shoot_app(page, "composer-showcase", theme, f"no_overflow_800_{theme}.png")
            overflow = page.evaluate(
                "document.documentElement.scrollWidth > document.documentElement.clientWidth"
            )
            print(f"{theme} 800px horizontal overflow: {overflow}")
            page.close()

            # Full window.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            shoot_app(page, "composer-showcase", theme, f"full_window_1600_{theme}.png")
            page.close()

            # The bar above the composer, the Create PR split button's
            # dropdown, and the model/effort/ring row at full width: the
            # standalone harness (composer.test.html), see its own comment
            # for why fake_server.py cannot show a real branch in a browser.
            page = browser.new_page(viewport={"width": 1200, "height": 500})
            page.goto(HARNESS)
            page.wait_for_timeout(200)
            set_theme(page, theme)
            page.screenshot(path=f"{OUT}/diff_bar_{theme}_1200.png")
            page.click(".create-pr-caret")
            page.wait_for_timeout(150)
            page.screenshot(path=f"{OUT}/create_pr_dropdown_{theme}_1200.png")
            page.close()
        browser.close()
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
