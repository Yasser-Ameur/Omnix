"""Proof shots: a user card's hover "Fork from here", a fork
opened from it (the "Forked from" line and the message back in the
composer), the title menu's Fork, and a whole fork of a session parked on
an approval (its apply_patch card reading Not run, no approval card), in
both themes, against the real fake_server.py and ui/ in Chromium.

Run: python dev/shoot_session_fork.py [out dir] (from apps/omnix-desktop).
Starts and stops its own two servers; writes session-fork-<shot>-<theme>.png.
"""
import base64
import json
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
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "screenshots"


def call(method, path, body=None):
    req = urllib.request.Request(
        f"{API}{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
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


def source():
    """A session titled "Plan the release" with two short turns."""
    sid = call("POST", "/sessions", {"capability": "default", "cwd": "C:/work/release"})["id"]
    call("POST", f"/sessions/{sid}/rename", {"title": "Plan the release"})
    note = base64.b64encode(b"release notes").decode()
    for text in ("List what changed since 0.2", "Draft the notes for 0.3"):
        call("POST", f"/sessions/{sid}/turns",
             {"text": text, "attachments": [{"name": "notes.txt", "mime": "text/plain", "data": note}]})
    return sid


def open_row(page, sid):
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")
    page.locator(".user-turn", has_text="Draft the notes").wait_for()


def selected_fork(page, before):
    page.wait_for_function(
        "before => { const id = document.querySelector(\".session-row[aria-current='true']\")"
        "?.dataset.id; return id && !before.includes(id); }",
        arg=list(before),
    )
    page.locator(".line.notice", has_text="Forked from").wait_for()
    page.wait_for_timeout(300)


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
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1280, "height": 860})
            for theme in ("light", "dark"):
                sid = source()
                page.goto(UI)
                page.evaluate("t => document.documentElement.setAttribute('data-theme', t)", theme)
                open_row(page, sid)
                card = page.locator(".user-turn", has_text="Draft the notes")
                card.hover()
                card.locator(".user-fork").hover()
                page.wait_for_timeout(300)
                page.screenshot(path=str(OUT / f"session-fork-hover-fork-{theme}.png"))
                box = card.bounding_box()
                page.screenshot(
                    path=str(OUT / f"session-fork-hover-fork-zoom-{theme}.png"),
                    clip={"x": box["x"] - 60, "y": box["y"] - 10,
                          "width": box["width"] + 80, "height": box["height"] + 20},
                )

                before = {r["id"] for r in call("GET", "/sessions")}
                card.locator(".user-fork").click()
                selected_fork(page, before)
                page.screenshot(path=str(OUT / f"session-fork-fork-opened-{theme}.png"))

                # The source parks on the canned apply_patch approval; its
                # whole fork drops the card and closes the call as Not run.
                open_row(page, sid)
                for _ in range(150):
                    if next(r for r in call("GET", "/sessions") if r["id"] == sid)["awaiting"]:
                        break
                    time.sleep(0.1)
                page.locator("#approval-card:not([hidden])").wait_for()
                page.click(".title-chevron")
                page.get_by_role("menu").wait_for()
                page.screenshot(path=str(OUT / f"session-fork-title-menu-{theme}.png"))
                before = {r["id"] for r in call("GET", "/sessions")}
                page.get_by_role("menuitem", name="Fork", exact=True).click()
                selected_fork(page, before)
                page.locator(".activity-summary-line").last.click()
                page.locator(".tool-card.not-applied").scroll_into_view_if_needed()
                page.wait_for_timeout(300)
                page.screenshot(path=str(OUT / f"session-fork-parked-fork-{theme}.png"))
                # The attempted change opened: the toggle stays above it and
                # the diff keeps its signs but no green or red.
                notrun = page.locator(".tool-card.not-applied")
                notrun.locator(".tool-card-toggle").click()
                page.evaluate("""() => document.querySelector('.tool-card.not-applied .inline-diff')
                                 .scrollIntoView({block: 'center'})""")
                page.wait_for_timeout(200)
                box = notrun.bounding_box()
                page.screenshot(
                    path=str(OUT / f"session-fork-notrun-open-{theme}.png"),
                    clip={"x": box["x"] - 10, "y": box["y"] - 10,
                          "width": box["width"] + 20, "height": box["height"] + 20},
                )
            browser.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait(timeout=5)
    print(f"wrote proof shots to {OUT}")


if __name__ == "__main__":
    main()
