"""The shared harness of the page tests (test_tool_grouping.py,
test_read_run_cuts.py): dev/fake_server.py and the real ui/ served on the class's
own ports, one headless Chromium page opened on the class's session.

A subclass sets API_PORT, UI_PORT, SID and READY, the selector that is
attached once the session's log has drawn.
"""
import re
import subprocess
import sys
import time
import unittest
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent

# The visible direct rows of one streak's opened body, each as its text.
ROWS_JS = """(body) => Array.from(body.children)
  .filter((row) => !row.hidden && row.offsetParent !== null)
  .map((row) => row.innerText.trim())"""


def _wait(url):
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


class SessionPageTest(unittest.TestCase):
    API_PORT: int
    UI_PORT: int
    SID: str
    READY: str

    @classmethod
    def setUpClass(cls):
        cls.procs = [
            subprocess.Popen(
                [sys.executable, str(HERE / "fake_server.py"), str(cls.API_PORT)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ),
            subprocess.Popen(
                [sys.executable, "-m", "http.server", str(cls.UI_PORT), "--bind", "127.0.0.1"],
                cwd=HERE.parent / "ui",
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ),
        ]
        _wait(f"http://127.0.0.1:{cls.API_PORT}/health")
        _wait(f"http://127.0.0.1:{cls.UI_PORT}/index.html")
        cls.pw = sync_playwright().start()
        cls.browser = cls.pw.chromium.launch()
        cls.page = cls.browser.new_page(viewport={"width": 1200, "height": 900})
        cls.page.goto(f"http://127.0.0.1:{cls.UI_PORT}/index.html?port={cls.API_PORT}&token=devtoken")
        cls.page.click(f"[data-id='{cls.SID}']", timeout=5000)
        cls.page.wait_for_selector(cls.READY, state="attached", timeout=5000)

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.pw.stop()
        for proc in cls.procs:
            proc.terminate()
            proc.wait(timeout=5)

    def summary(self, n):
        return self.page.locator(".activity-summary").nth(n)

    def line_text(self, n):
        """Streak `n`'s summary line, its chevron glyph dropped."""
        text = self.summary(n).locator(".activity-summary-line").inner_text()
        return re.sub(r"[^\w)]+$", "", text.strip())

    def rows(self, n):
        """Opens streak `n` and returns its visible rows' text."""
        wrapper = self.summary(n)
        line = wrapper.locator(".activity-summary-line")
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        return wrapper.locator(".activity-summary-body").evaluate(ROWS_JS)
