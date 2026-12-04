"""Captures the thread
header's own cost/plan label, the status line's "plan" reading and the
"Worked for ..., N cached" divider, against the fake server's dedicated
ses_dev0004 fixture (a finished turn on the claude_code subscription
route). Not part of the app or its gates.

Usage: python dev/shoot_plan_and_cached.py (from apps/omnix-desktop), with
fake_server.py already running on 31777 and ui/ served on 8420.
"""
from playwright.sync_api import sync_playwright

UI = "http://127.0.0.1:8420/index.html"

with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    page.goto(f"{UI}?port=31777&token=devtoken")
    page.click("text=Summarize this turn's own token accounting")
    page.wait_for_selector("text=plan", timeout=5000)
    page.wait_for_selector("text=cached", timeout=5000)
    page.screenshot(path="dev/screenshots/plan-and-cached.png")
    browser.close()

print("wrote dev/screenshots/plan-and-cached.png")
