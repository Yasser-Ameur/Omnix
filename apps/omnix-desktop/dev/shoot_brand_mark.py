"""Proof shots of the rail mark in the title bar and the
account row, the sessions list's empty state and the About page, at 1280
and 800 px in both themes, against fake_server.py into
dev/screenshots/brand-<surface>-<width>-<theme>.png.

Run: python dev/shoot_brand_mark.py (from apps/omnix-desktop). Starts and
stops its own fake server and its own ui/ server.
"""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31611
UI_PORT = 8611
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken"
OUT = HERE / "screenshots"


def call(method, path, body=None):
    req = urllib.request.Request(f"{API}{path}", method=method,
                                 data=json.dumps(body).encode() if body is not None else None,
                                 headers={"Authorization": "Bearer devtoken", "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as resp:
        text = resp.read().decode()
    return json.loads(text) if text else None


def wait_up(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


def show_sidebar(page):
    """At 800 px the sidebar is an overlay the title bar's toggle opens."""
    if not page.locator(".sidebar-footer").is_visible():
        page.get_by_role("button", name="Toggle sidebar").click()
        page.locator(".sidebar-footer").wait_for()
    page.wait_for_timeout(250)


def no_sessions(route):
    """Answers the session list and the firehose with no session at all."""
    if route.request.method != "GET":
        route.continue_()
    elif route.request.url.split("?")[0].endswith("/events"):
        route.fulfill(status=200, headers={"Content-Type": "text/event-stream"},
                      body='data: {"type":"session.list","data":[]}\n\n')
    else:
        route.fulfill(status=200, content_type="application/json", body="[]")


def main():
    OUT.mkdir(exist_ok=True)
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        sid = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/omnix"})["id"]
        call("POST", f"/sessions/{sid}/rename", {"title": "Fix the flaky test"})
        with sync_playwright() as p:
            browser = p.chromium.launch()
            for width, height in ((1280, 860), (800, 700)):
                for theme in ("light", "dark"):
                    tag = f"{width}-{theme}"
                    page = browser.new_page(viewport={"width": width, "height": height}, color_scheme=theme)
                    page.goto(UI)
                    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
                    page.locator(f"[data-id='{sid}']").first.wait_for(state="attached")
                    page.locator(".footer-plan").wait_for(state="attached")
                    show_sidebar(page)
                    page.screenshot(path=str(OUT / f"brand-window-{tag}.png"))
                    page.locator("#titlebar").screenshot(path=str(OUT / f"brand-titlebar-{tag}.png"))
                    page.locator(".sidebar-footer-wrap").screenshot(path=str(OUT / f"brand-account-{tag}.png"))

                    page.keyboard.press("Control+,")
                    page.locator(".settings-nav-row", has_text="About").first.click()
                    page.locator(".about-head .about-line", has_text="Commit").wait_for()
                    page.wait_for_timeout(250)
                    page.screenshot(path=str(OUT / f"brand-about-{tag}.png"))
                    page.close()

                    page = browser.new_page(viewport={"width": width, "height": height}, color_scheme=theme)
                    page.route(f"{API}/sessions", no_sessions)
                    page.route(f"{API}/events", no_sessions)
                    page.goto(UI)
                    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
                    show_sidebar(page)
                    page.locator(".sessions-empty").wait_for()
                    page.wait_for_timeout(200)
                    page.screenshot(path=str(OUT / f"brand-empty-{tag}.png"))
                    page.close()
            browser.close()
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)
    print("done")


if __name__ == "__main__":
    main()
