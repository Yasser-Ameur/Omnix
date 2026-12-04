"""Proof screenshots for the tool cards, the apply_patch diff and the mode picker
against fake_server.py, both
themes, 1:1 with Playwright. Not part of the app or its gates.

Usage: python dev/shoot_tool_cards.py (from apps/omnix-desktop), with a plain
HTTP server already serving ui/ at http://127.0.0.1:8940.
"""
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

PORT = 31881
BASE = f"http://127.0.0.1:{PORT}"
UI = "http://127.0.0.1:8940/index.html"
OUT = os.environ.get(
    "TOOL_CARDS_PROOF_DIR",
    os.path.join(tempfile.gettempdir(), "omnix-proof", "ui-proof/tool-cards"),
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


# `sidebar.js`'s own search (`filterRows`) matches a row's title (its
# session's first user message, not the session id) or its id when no
# title exists; the two apply_patch fixtures fall later than the fold
# threshold in `example-project`'s own row list (its "Show N more"), so a
# search substring drawn from each one's own user text is what finds it.
SEARCH_TEXT = {
    "multi-file-patch": "backoff",
    "streak-finished": "stray import",
}


def open_session(page, sid, theme):
    page.goto(f"{UI}?port={PORT}&token=devtoken")
    row = page.locator(f"[data-id='{sid}']")
    try:
        row.wait_for(state="visible", timeout=1500)
    except Exception:
        page.click("[aria-label*='Search']")
        page.fill(".project-search-input", SEARCH_TEXT.get(sid, sid))
        page.wait_for_timeout(150)
        row.wait_for(state="visible", timeout=5000)
    row.click()
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.wait_for_timeout(250)


server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ("dark", "light"):
            # Right column open by default: a fresh page (its own
            # isolated context, so no remembered toggle) at 1600 wide.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "tool-card-kinds", theme)
            rightcol_open = page.evaluate(
                "document.getElementById('rightcol').classList.contains('open') "
                "|| !document.getElementById('rightcol').hidden"
            )
            print(f"{theme} right column open by default: {rightcol_open}")
            page.screenshot(path=f"{OUT}/full_window_{theme}_1600.png")
            page.close()

            # No status line and no background-tasks chip (items 6/9).
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "tool-card-kinds", theme)
            no_status = page.evaluate("document.getElementById('status-line') === null")
            no_chip = page.evaluate(
                "!Array.from(document.querySelectorAll('#composer *'))"
                ".some(el => /background task/i.test(el.textContent || ''))"
            )
            print(f"{theme} no #status-line: {no_status}, no background-tasks chip: {no_chip}")
            page.screenshot(path=f"{OUT}/no_status_no_chip_{theme}.png")
            page.close()

            # Tool cards opened: Edit, Write, apply_patch's own single-file
            # diff (tool-card-kinds), plus the subagent card (its own Agent
            # call) and spawn_agent's result ("Started agent <link>").
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "tool-card-kinds", theme)
            page.click(".activity-summary-line")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/tool_cards_edit_write_patch_{theme}.png")
            page.close()

            # apply_patch's own multi-file diff: one path header
            # plus diff pair per file, in one card. Its own "files changed"
            # summary shows folded by default; the streak line underneath
            # (the same "Edited a file" folded row) opens the tool card.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "multi-file-patch", theme)
            page.click(".activity-summary-line")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/apply_patch_multi_file_{theme}.png")
            page.close()

            # A streak with an error while it is still running (the fixture's own
            # Bash call never resolves, its Grep already errored).
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "tool-card-kinds", theme)
            page.click(".activity-summary-line")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/streak_error_while_running_{theme}.png")
            page.close()

            # The same kind of streak once it finishes: only its "N failed"
            # fragment is red.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "streak-finished", theme)
            page.screenshot(path=f"{OUT}/streak_error_finished_{theme}.png")
            page.close()

            # The mode popover on the composer's permission chip.
            page = browser.new_page(viewport={"width": 1600, "height": 1000})
            open_session(page, "tool-card-kinds", theme)
            page.click(".permission-chip")
            page.wait_for_timeout(200)
            page.screenshot(path=f"{OUT}/mode_popover_{theme}.png")
            page.close()

            # 800 wide, no horizontal overflow.
            page = browser.new_page(viewport={"width": 800, "height": 900})
            open_session(page, "tool-card-kinds", theme)
            page.screenshot(path=f"{OUT}/no_overflow_800_{theme}.png")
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
