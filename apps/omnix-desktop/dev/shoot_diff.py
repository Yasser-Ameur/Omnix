"""Captures the files
changed card (a delegated Edit plus an apply_patch in one turn) and the
Review pane's unified diff for that same Edit. Not part of the app or its
gates. Requires apps/omnix-desktop/dev/fake_server.py already running on
31777 and ui/ served over plain HTTP on 8420 (never file://).

Usage: python dev/shoot_diff.py (from apps/omnix-desktop).
"""
import time

from playwright.sync_api import sync_playwright

UI = "http://127.0.0.1:8420/index.html"

with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    page.goto(f"{UI}?port=31777&token=devtoken")
    # The visible session (first sidebar row, the fixed canned SESSION_ID)
    # parks on its own apply_patch approval; clicking its Allow button is
    # what lets the turn reach turn.done and the files changed card render.
    page.wait_for_selector("text=needs your decision", timeout=10000)
    time.sleep(0.3)
    page.click("text=Allow", timeout=5000)
    page.wait_for_selector("text=2 files changed +3 -2", timeout=5000)
    time.sleep(0.2)
    page.screenshot(path="dev/screenshots/files-changed-card.png")

    page.click('[aria-label="Open the diff review pane"]')
    page.wait_for_selector("text=Review", timeout=5000)
    time.sleep(0.2)
    page.screenshot(path="dev/screenshots/review-pane.png")

    browser.close()

print("wrote dev/screenshots/files-changed-card.png and review-pane.png")
