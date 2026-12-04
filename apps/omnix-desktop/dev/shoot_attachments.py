"""Screenshot capture for attachments against fake_server.py, for the
build report; not part of the app or its gates. Spawns its own
fake_server.py on 31777.

Usage: python dev/shoot_attachments.py (from apps/omnix-desktop), with a
plain HTTP server already serving ui/ at http://127.0.0.1:8420.
"""
import json
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
import zlib
from pathlib import Path

from playwright.sync_api import sync_playwright

PORT = 31777
BASE = f"http://127.0.0.1:{PORT}"
UI = f"http://127.0.0.1:8420/index.html?port={PORT}&token=devtoken"
SESSION_ID = "ses_dev0001"
OUT = Path("dev/screenshots")


def png(width, height, rgb):
    """A solid colour PNG, stdlib only."""
    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    row = b"\x00" + bytes(rgb) * width
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(row * height))
        + chunk(b"IEND", b"")
    )


def wait_for_health():
    for _ in range(50):
        try:
            urllib.request.urlopen(f"{BASE}/health", timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("fake_server.py did not come up")


def check(cond, message):
    if not cond:
        raise RuntimeError(message)
    print("ok:", message)


fixtures = Path(tempfile.mkdtemp())
(fixtures / "red-square.png").write_bytes(png(240, 240, (214, 48, 49)))
(fixtures / "sky-banner.png").write_bytes(png(480, 200, (70, 140, 220)))
(fixtures / "notes.md").write_text("# Notes\nThe square is red.\n", encoding="utf-8")
(fixtures / "forged.png").write_bytes(b"GIF89a not a png")
(fixtures / "archive.zip").write_bytes(b"PK\x03\x04 not really a zip")

server = subprocess.Popen([sys.executable, "dev/fake_server.py", str(PORT)])
results = {}
try:
    wait_for_health()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for theme in ["dark", "light"]:
            page = browser.new_page(viewport={"width": 1100, "height": 760})
            bodies = []
            page.on(
                "request",
                lambda req: bodies.append(json.loads(req.post_data))
                if req.url.endswith("/turns") and req.method == "POST"
                else None,
            )
            page.goto(UI)
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_selector(f"[data-id='{SESSION_ID}']", timeout=5000)
            page.click(f"[data-id='{SESSION_ID}']")
            page.wait_for_timeout(1500)

            # The plus button opens the dev file input; two images, a text
            # file, and one refused file.
            with page.expect_file_chooser() as chooser:
                page.click("#attach-files")
            chooser.value.set_files(
                [str(fixtures / n) for n in ["red-square.png", "sky-banner.png", "notes.md", "archive.zip"]]
            )
            page.wait_for_selector(".attach-refusal", timeout=5000)
            check(page.locator(".attach-tile").count() == 3, f"{theme}: three tiles in the strip")
            check(
                "archive.zip" in page.inner_text(".attach-refusal"),
                f"{theme}: the zip is refused in the strip with its reason",
            )
            page.fill("#turn-input", "What colour is this square?")
            page.locator("#composer").screenshot(path=str(OUT / f"attachments-strip-{theme}.png"))

            if theme == "dark":
                # Paste and drop reach the same strip.
                page.evaluate(
                    """() => {
                      const dt = new DataTransfer();
                      dt.items.add(new File([new Uint8Array([137,80,78,71,13,10,26,10])], "image.png", {type: "image/png"}));
                      const e = new ClipboardEvent("paste", {clipboardData: dt, bubbles: true, cancelable: true});
                      document.getElementById("turn-input").dispatchEvent(e);
                    }"""
                )
                page.wait_for_timeout(300)
                check(page.locator(".attach-tile").count() == 4, "a pasted image joins the strip")
                page.evaluate(
                    """() => {
                      const bar = document.getElementById("input-bar");
                      const dt = new DataTransfer();
                      dt.items.add(new File(["x = 1\\n"], "drop.py", {type: ""}));
                      bar.dispatchEvent(new DragEvent("dragover", {dataTransfer: dt, bubbles: true, cancelable: true}));
                      window.__dropHighlight = bar.classList.contains("drop-target");
                      bar.dispatchEvent(new DragEvent("drop", {dataTransfer: dt, bubbles: true, cancelable: true}));
                    }"""
                )
                page.wait_for_timeout(300)
                check(page.evaluate("window.__dropHighlight"), "a drag over the field highlights it")
                check(page.locator(".attach-tile").count() == 5, "a dropped file joins the strip")
                # Back to the three the screenshots show.
                page.click(".attach-tile:nth-child(5) .attach-remove")
                page.click(".attach-tile:nth-child(4) .attach-remove")
                check(page.locator(".attach-tile").count() == 3, "the remove control drops a tile")

                page.set_viewport_size({"width": 800, "height": 700})
                page.wait_for_timeout(200)
                check(
                    not page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth"),
                    "no horizontal overflow at 800 with the strip open",
                )
                page.screenshot(path=str(OUT / "attachments-strip-800.png"))
                page.set_viewport_size({"width": 1100, "height": 760})

            page.press("#turn-input", "Enter")
            page.wait_for_selector(".user-thumb img", timeout=5000)
            page.wait_for_timeout(400)
            check(page.locator(".attachment-strip").is_hidden(), f"{theme}: the strip clears after send")
            card = page.locator(".line.user-turn").last
            check(card.locator(".user-thumb img").count() == 2, f"{theme}: two thumbnails on the sent card")
            check(card.locator(".user-file-chip").count() == 1, f"{theme}: one file chip on the sent card")
            card.scroll_into_view_if_needed()
            page.locator("#transcript").screenshot(path=str(OUT / f"attachments-sent-card-{theme}.png"))

            card.locator(".user-thumb").first.click()
            page.wait_for_selector(".image-overlay img", timeout=5000)
            page.wait_for_timeout(200)
            page.screenshot(path=str(OUT / f"attachments-overlay-{theme}.png"))
            page.keyboard.press("Escape")
            page.wait_for_timeout(200)
            check(page.locator(".image-overlay").count() == 0, f"{theme}: Escape closes the overlay")

            if theme == "dark":
                # A replay draws the thumbnails again from the log alone.
                page.reload()
                page.evaluate("document.documentElement.setAttribute('data-theme', 'dark')")
                page.wait_for_selector(f"[data-id='{SESSION_ID}']", timeout=5000)
                page.click(f"[data-id='{SESSION_ID}']")
                page.wait_for_selector(".user-thumb img", timeout=5000)
                check(page.locator(".user-thumb img").count() >= 2, "a replayed session shows the thumbnails again")
                page.locator("#transcript").screenshot(path=str(OUT / "attachments-replayed-dark.png"))
                # The server's own 400 lands in the strip too: a .png whose
                # bytes are a GIF passes the browser's type check only.
                with page.expect_file_chooser() as chooser:
                    page.click("#attach-files")
                chooser.value.set_files([str(fixtures / "forged.png")])
                page.wait_for_selector(".attach-tile", timeout=5000)
                page.fill("#turn-input", "and this one?")
                page.press("#turn-input", "Enter")
                page.wait_for_selector(".attach-refusal", timeout=5000)
                check(
                    "not a valid image/png" in page.inner_text(".attach-refusal"),
                    "the server's 400 reason shows in the strip",
                )
                check(page.locator(".attach-tile").count() == 1, "a refused send keeps the strip")
                page.locator("#composer").screenshot(path=str(OUT / "attachments-server-refusal-dark.png"))
                results["turn_body"] = {
                    **bodies[0],
                    "attachments": [
                        {**a, "data": f"<{len(a['data'])} base64 chars>"} for a in bodies[0]["attachments"]
                    ],
                }
                log = json.loads(
                    urllib.request.urlopen(
                        urllib.request.Request(
                            f"{BASE}/sessions/{SESSION_ID}", headers={"Authorization": "Bearer devtoken"}
                        )
                    ).read()
                )
                results["user_item"] = [i for i in log if i.get("item") == "user"][-1]
            page.close()
        browser.close()
    (OUT / "attachments-turn.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(json.dumps(results, indent=2))
    print("done")
finally:
    server.terminate()
    server.wait(timeout=5)
