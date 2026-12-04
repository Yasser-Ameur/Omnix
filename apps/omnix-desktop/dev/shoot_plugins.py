"""Proof shots: Settings > Plugins with the real hello bundle
loaded (its own settings panel, its icon, the switch), the same card once
disabled, and hello's own renderer for a `hello.echoed` item in the
transcript, in both themes, against dev/fake_server.py and ui/ in Chromium.

Run: python dev/shoot_plugins.py [out dir] (from apps/omnix-desktop).
Starts and stops its own two servers; writes plugins-<shot>-<theme>.png.
"""
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31563
UI_PORT = 8563
TOKEN = "devtoken"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "screenshots"


def wait_up(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


def open_plugins(page):
    page.keyboard.press("Control+,")
    page.get_by_role("button", name="Plugins", exact=True).click()
    page.wait_for_selector(".hello-settings .hello-preview:not(:empty)")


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
        wait_up(f"http://127.0.0.1:{API_PORT}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1280, "height": 860})
            for theme in ("light", "dark"):
                page.goto(UI)
                page.wait_for_selector(".sidebar-row, .session-row", timeout=10000)
                page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
                # The item as the transcript draws it: the same module the
                # app loaded, hello's own renderer.
                page.evaluate(
                    """async () => {
                        const m = await import('./js/plugins.js');
                        const el = document.createElement('div');
                        el.className = 'line plugin-line';
                        document.getElementById('transcript').appendChild(el);
                        m.pluginRenderer('hello.echoed')({text: 'ping'}, el);
                    }"""
                )
                page.screenshot(path=str(OUT / f"plugins-transcript-item-{theme}.png"))
                open_plugins(page)
                page.screenshot(path=str(OUT / f"plugins-settings-plugins-{theme}.png"))
                page.locator(".plugin-card-toggle").click()
                page.wait_for_selector(".plugin-card-toggle:not(:checked):not(:disabled)")
                page.screenshot(path=str(OUT / f"plugins-settings-disabled-{theme}.png"))
                page.locator(".plugin-card-toggle").click()
                page.wait_for_selector(".plugin-card-toggle:checked:not(:disabled)")
                page.keyboard.press("Escape")
            browser.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    main()
