"""Proof screenshots for the exec output preview (exit codes and
duration) against fake_server.py's exec output session: the system dark
theme (no `data-theme`, the case an `--ink-2` override breaks), forced
light, and the 12 line card expanded. Not part of the app or its gates.

Usage: python dev/shoot_exec_output.py (from apps/omnix-desktop). Starts its
own fake server and static server, and stops only those two.
"""
import os
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API, UI = 31522, 31523
OUT = os.environ.get("EXEC_OUTPUT_PROOF_DIR", str(HERE / "screenshots" / "exec-output"))
os.makedirs(OUT, exist_ok=True)


def wait(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


procs = [
    subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
    subprocess.Popen(
        [sys.executable, "-m", "http.server", str(UI), "--bind", "127.0.0.1"],
        cwd=HERE.parent / "ui",
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ),
]
try:
    wait(f"http://127.0.0.1:{API}/health")
    wait(f"http://127.0.0.1:{UI}/index.html")
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        for name, scheme, theme in (("system-dark", "dark", None), ("light", "light", "light")):
            page = browser.new_page(viewport={"width": 1400, "height": 1000}, color_scheme=scheme)
            page.goto(f"http://127.0.0.1:{UI}/index.html?port={API}&token=devtoken")
            if theme:
                page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.click("[data-id='exec-cards']", timeout=5000)
            page.click(".activity-summary-line", timeout=5000)
            page.wait_for_timeout(300)
            cards = page.locator(".tool-card")
            cards.nth(0).scroll_into_view_if_needed()
            page.screenshot(path=f"{OUT}/t1-{name}-top.png")
            cards.nth(4).scroll_into_view_if_needed()
            page.screenshot(path=f"{OUT}/t1-{name}-failures.png")
            cards.nth(9).scroll_into_view_if_needed()
            page.screenshot(path=f"{OUT}/t1-{name}-ansi-long.png")
            if name == "system-dark":
                cards.nth(1).get_by_role("button", name="… +2 lines").click()
                cards.nth(1).scroll_into_view_if_needed()
                page.screenshot(path=f"{OUT}/t1-{name}-expanded.png")
            page.close()
        browser.close()
finally:
    for proc in procs:
        proc.terminate()
        proc.wait(timeout=5)
print(OUT)
