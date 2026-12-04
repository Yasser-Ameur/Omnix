"""Proof shots and checks: the real hello bundle fills every slot
the desktop offers (a sidebar section, a right-column pane, a header
action, a composer action, a slash command), and a disable from
Settings > Plugins takes every one of them away without a reload, in
both themes, against dev/fake_server.py and ui/ in Chromium.

Every node a slot draws carries data-plugin="<id>" and
data-plugin-slot="<slot>" (dev/plugin_slots_test.mjs); a plugin's row
in the composer's slash menu carries data-plugin too.

Run: python dev/shoot_plugin_slots.py [out dir] (from apps/omnix-desktop).
Starts and stops its own two servers; writes plugin-slots-<shot>-<theme>.png and
exits non-zero on the first slot that is missing or survives a disable.
It needs Chromium through Playwright, so no automatic gate runs it: it is
the UI gate's proof tool, run by hand for any change to the slots, and its
shots are looked at before the slots are called done.
"""
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31564
UI_PORT = 8564
TOKEN = "devtoken"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "screenshots"

SLOTS = {
    "sidebar": '#sidebar [data-plugin="hello"][data-plugin-slot="sidebar"]',
    "pane": '#rightcol [data-plugin="hello"][data-plugin-slot="pane"]',
    "header": '#header [data-plugin="hello"][data-plugin-slot="header"] button',
    "composer": '#composer [data-plugin="hello"][data-plugin-slot="composer"] button',
}
SLASH = '.slash-menu .slash-row[data-plugin="hello"]'
CORE_SLASH = '.slash-menu .slash-row:has(.slash-name:text-is("/clear"))'
ECHO_SESSION = "hello-echo-demo"  # dev/fake_server.py's HELLO_ECHO_ID
# Hello draws only inside frames of its own.
ITEM_FRAME = "#transcript iframe.plugin-frame-item"
SIDEBAR_FRAME = '#sidebar iframe.plugin-frame-sidebar[data-plugin="hello"]'
SETTINGS_FRAME = ".plugin-card iframe.plugin-frame-settings"


def echo_drawn(page):
    page.frame_locator(ITEM_FRAME).locator(".hello-echoed").wait_for(timeout=5000)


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
    page.wait_for_selector(".plugin-card-toggle")


def toggle_hello(page, on):
    page.locator(".plugin-card-toggle").click()
    state = ":checked" if on else ":not(:checked)"
    page.wait_for_selector(f".plugin-card-toggle{state}:not([aria-busy])")


def slash_menu(page):
    box = page.locator("#composer textarea")
    box.fill("")
    box.type("/")
    return box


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
            errors = []
            page.on("pageerror", lambda err: errors.append(str(err)))
            for theme in ("light", "dark"):
                page.goto(UI)
                page.wait_for_selector(".sidebar-row, .session-row", timeout=10000)
                page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
                for slot, sel in SLOTS.items():
                    page.wait_for_selector(sel, state="attached", timeout=10000)
                box = slash_menu(page)
                page.wait_for_selector(SLASH, timeout=5000)
                page.wait_for_timeout(400)  # the menu's fade in
                page.screenshot(path=str(OUT / f"plugin-slots-slots-{theme}.png"))
                box.fill("")

                # Hello's item on the transcript's own path: the fixture
                # session's hello_echo turn logged a hello.echoed item.
                row = page.locator(f"[data-id='{ECHO_SESSION}']")
                if not row.count():
                    page.get_by_text("Show", exact=False).first.click()
                row.first.click()
                echo_drawn(page)
                page.screenshot(path=str(OUT / f"plugin-slots-transcript-item-{theme}.png"))

                # The header action shows it ran: the greeting count moves.
                page.locator(SLOTS["header"]).first.click()
                page.frame_locator(SIDEBAR_FRAME).locator('.hello-count:has-text("1 greeting,")').wait_for(timeout=5000)
                page.mouse.move(640, 400)  # off the button, so no hover fill
                page.screenshot(path=str(OUT / f"plugin-slots-after-header-{theme}.png"))

                # The pane alone, expanded by its own expand button: the
                # after-header shot already shows the whole window.
                pane = page.locator(SLOTS["pane"])
                pane.get_by_role("button", name="Expand the Hello pane").click()
                pane.get_by_role("button", name="Restore the Hello pane").wait_for()
                page.mouse.move(640, 400)
                pane.screenshot(path=str(OUT / f"plugin-slots-pane-expanded-{theme}.png"))
                pane.get_by_role("button", name="Restore the Hello pane").click()

                # Settings > Plugins with hello on: its card and its panel.
                open_plugins(page)
                page.frame_locator(SETTINGS_FRAME).locator(".hello-settings").wait_for(timeout=5000)
                page.screenshot(path=str(OUT / f"plugin-slots-settings-enabled-{theme}.png"))
                page.keyboard.press("Escape")

                # Off from Settings: every slot goes, with no reload.
                open_plugins(page)
                toggle_hello(page, False)
                page.screenshot(path=str(OUT / f"plugin-slots-settings-disabled-{theme}.png"))
                page.keyboard.press("Escape")
                for slot, sel in SLOTS.items():
                    page.wait_for_selector(sel, state="detached", timeout=5000)
                box = slash_menu(page)
                page.wait_for_selector(CORE_SLASH, timeout=5000)
                page.wait_for_timeout(400)  # the menu's fade in, as the slots shot
                if page.locator(SLASH).count():
                    raise RuntimeError("hello's slash command survived its disable")
                page.screenshot(path=str(OUT / f"plugin-slots-disabled-{theme}.png"))
                box.fill("")

                # Hello's line already on screen is drawn again in place
                # with the generic fallback, with no navigation.
                page.wait_for_selector("#transcript .plugin-item", timeout=5000)
                if page.locator(ITEM_FRAME).count():
                    raise RuntimeError("hello's renderer survived its disable on screen")

                # On again: every slot is back, still with no reload, and
                # the same line takes hello's own renderer in place.
                open_plugins(page)
                toggle_hello(page, True)
                page.keyboard.press("Escape")
                for slot, sel in SLOTS.items():
                    page.wait_for_selector(sel, state="attached", timeout=5000)
                echo_drawn(page)
                if page.locator("#transcript .plugin-item").count():
                    raise RuntimeError("the fallback survived hello's enable on screen")
                page.mouse.move(640, 400)
                page.screenshot(path=str(OUT / f"plugin-slots-reenabled-{theme}.png"))
            browser.close()
            if errors:
                raise RuntimeError(f"the page threw: {errors}")
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    main()
