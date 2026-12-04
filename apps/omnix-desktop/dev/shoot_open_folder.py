"""Captures File > Open
folder (and the sidebar's own folder row use the same path) in dev mode,
where there is no native picker, so `api.pickFolder()` falls back to a
`prompt()`; entering a path there creates a session and its own project
group appears, selected. Not part of the app or its gates. Requires
apps/omnix-desktop/dev/fake_server.py already running on 31777 and ui/
served over plain HTTP on 8420 (never file://).

Usage: python dev/shoot_open_folder.py (from apps/omnix-desktop).
"""
from playwright.sync_api import sync_playwright

UI = "http://127.0.0.1:8420/index.html"
NEW_PATH = "C:/work/a-brand-new-project"


def handle_dialogs(dialog):
    if dialog.type == "prompt" and "project folder" in dialog.message:
        dialog.accept(NEW_PATH)
    elif dialog.type == "prompt" and "Capability" in dialog.message:
        dialog.accept("default")
    else:
        dialog.dismiss()


with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    page.on("dialog", handle_dialogs)
    page.goto(f"{UI}?port=31777&token=devtoken")
    page.wait_for_selector("text=Open folder", timeout=10000)

    # File > Open folder: the same picker (a path prompt in dev) the
    # sidebar's own folder row opens, its chosen cwd creating a session
    # whose project group appears, selected.
    page.click("text=File")
    page.click("text=Open folder")
    page.wait_for_selector(f"text=a-brand-new-project", timeout=5000)
    page.screenshot(path="dev/screenshots/open-folder-new-group.png")

    browser.close()

print("wrote dev/screenshots/open-folder-new-group.png")
