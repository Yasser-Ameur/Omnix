"""The phone client at 390 x 844: the pairing page
reads the QR's fragment, drops the code from the address bar, posts it,
waits for the desktop's confirm and keeps the token in localStorage, never
in a URL; then the desktop's own page runs as the phone client against the
same origin, with no horizontal scroll, 44 px targets, the sessions list
closing on a pick, and an approval answered with one tap on a full width
sheet.

`omnix serve`'s remote listener is played by a small front in this file: it
serves ui/ (`/` and `/pair` are index.html), fakes `POST /pair` and `GET
/pair/{id}` (the test confirms through `POST /dev/confirm`), and forwards
every other request to fake_server.py with the dev token in place of the
phone's, refusing any other token with a 401, as the real front does.

Set PROOF_DIR to also write the proof shots, both themes: the pairing page,
the sessions list and a transcript with its parked card.

Run: python -m pytest dev/mobile_test.py (from apps/omnix-desktop).
"""
import json
import os
import socket
import socketserver
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
UI_DIR = HERE.parent / "ui"
API_PORT = 31651
FRONT_PORT = 8651
TOKEN = "devtoken"
PHONE_TOKEN = "f0" * 32
FP = "ab" * 32
CODE = "c0de" * 8
FRONT = f"http://127.0.0.1:{FRONT_PORT}"
TYPES = {".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".woff2": "font/woff2"}


class Pairing:
    """The front's one pairing: posted, then confirmed by the test."""

    def __init__(self):
        self.lock = threading.Condition()
        self.posted = None
        self.confirmed = False

    def reset(self):
        with self.lock:
            self.posted = None
            self.confirmed = False


PAIRING = Pairing()


def respond(conn, status, body=b"", kind="application/json"):
    reason = {200: "OK", 401: "Unauthorized", 404: "Not Found", 408: "Request Timeout"}.get(status, "Error")
    head = f"HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n"
    conn.sendall(head.encode() + body)


class Front(socketserver.BaseRequestHandler):
    def handle(self):
        conn = self.request
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = conn.recv(65536)
            if not chunk:
                return
            buf += chunk
        head, body = buf.split(b"\r\n\r\n", 1)
        lines = head.decode("latin-1").split("\r\n")
        method, path, _ = lines[0].split(" ", 2)
        headers = [tuple(part.strip() for part in line.split(":", 1)) for line in lines[1:] if ":" in line]
        length = next((int(v) for k, v in headers if k.lower() == "content-length"), 0)
        while len(body) < length:
            body += conn.recv(65536)
        bare = path.split("?", 1)[0]
        if method == "GET" and bare in ("/", "/pair", "/index.html"):
            return respond(conn, 200, (UI_DIR / "index.html").read_bytes(), "text/html")
        if method == "GET" and (bare.startswith(("/js/", "/css/", "/fonts/")) or bare in ("/style.css", "/fonts.css")):
            file = UI_DIR / bare.lstrip("/")
            if not file.is_file():
                return respond(conn, 404)
            return respond(conn, 200, file.read_bytes(), TYPES.get(file.suffix, "text/plain"))
        if method == "POST" and bare == "/pair":
            sent = json.loads(body or b"{}")
            if sent.get("code") != CODE:
                return respond(conn, 401, json.dumps({"error": "this pairing code is wrong or was already used"}).encode())
            with PAIRING.lock:
                PAIRING.posted = sent
                PAIRING.lock.notify_all()
            return respond(conn, 200, json.dumps({"pending": "p1"}).encode())
        if method == "GET" and bare == "/pair/p1":
            with PAIRING.lock:
                PAIRING.lock.wait_for(lambda: PAIRING.confirmed, timeout=2)
                done = PAIRING.confirmed
            if not done:
                return respond(conn, 408, b'{"pending": true}')
            answer = {"token": PHONE_TOKEN, "device": "d1", "name": PAIRING.posted["name"], "scope": ["read", "steer", "approve"]}
            return respond(conn, 200, json.dumps(answer).encode())
        auth = next((v for k, v in headers if k.lower() == "authorization"), "")
        if auth != f"Bearer {PHONE_TOKEN}":
            return respond(conn, 401, b'{"error": "this phone is not paired"}')
        keep = [(k, v) for k, v in headers if k.lower() not in ("authorization", "host", "origin", "connection", "content-length")]
        out = f"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{API_PORT}\r\nAuthorization: Bearer {TOKEN}\r\n"
        out += "".join(f"{k}: {v}\r\n" for k, v in keep)
        out += f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
        try:
            with socket.create_connection(("127.0.0.1", API_PORT)) as up:
                up.sendall(out.encode() + body)
                while True:
                    chunk = up.recv(65536)
                    if not chunk:
                        break
                    conn.sendall(chunk)
        except OSError:
            # A stream the page closed, or the fake server going away.
            return


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True


def wait_up(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


@pytest.fixture(scope="module")
def servers():
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    front = Server(("127.0.0.1", FRONT_PORT), Front)
    threading.Thread(target=front.serve_forever, daemon=True).start()
    try:
        wait_up(f"http://127.0.0.1:{API_PORT}/health")
        wait_up(f"{FRONT}/index.html")
        yield
    finally:
        front.shutdown()
        front.server_close()
        api.terminate()
        api.wait(timeout=5)


@pytest.fixture
def phone(servers):
    PAIRING.reset()
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        context = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2,
                                      is_mobile=True, has_touch=True)
        page = context.new_page()
        urls = []
        page.on("request", lambda r: urls.append(r.url))
        page.urls = urls
        yield page
        browser.close()


def no_side_scroll(page):
    width = page.evaluate("[document.documentElement.scrollWidth, document.body.scrollWidth, innerWidth]")
    assert width[0] <= width[2] and width[1] <= width[2], width


def shoot(page, name):
    out = os.environ.get("PROOF_DIR")
    if not out:
        return
    for theme in ("dark", "light"):
        page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
        page.wait_for_timeout(250)
        page.screenshot(path=str(Path(out) / f"phone-390-{name}-{theme}.png"))
    page.evaluate("document.documentElement.removeAttribute('data-theme')")


def confirm_soon():
    def go():
        with PAIRING.lock:
            PAIRING.lock.wait_for(lambda: PAIRING.posted is not None, timeout=10)
            PAIRING.confirmed = True
            PAIRING.lock.notify_all()
    threading.Thread(target=go, daemon=True).start()


def pair(page):
    page.goto(f"{FRONT}/pair#fp={FP}&code={CODE}")
    page.locator(".pair-button").wait_for()
    return page


def test_the_pair_page_reads_the_fragment_and_keeps_the_code_out_of_the_url(phone):
    pair(phone)
    assert phone.url == f"{FRONT}/pair", "the code left the address bar"
    shown = phone.locator(".pair-fingerprint").inner_text()
    assert shown.replace(chr(0x200B), "") == ":".join(["AB"] * 32)
    assert phone.locator(".pair-name").input_value() != ""
    assert not phone.locator("#app").is_visible()
    no_side_scroll(phone)
    box = phone.locator(".pair-button").bounding_box()
    assert box["height"] >= 44 and box["width"] >= 300
    card = phone.locator(".pair-card").bounding_box()
    assert card["y"] + card["height"] - (box["y"] + box["height"]) <= 24, "dead space under Pair"
    shoot(phone, "pair")


def test_pairing_waits_for_the_desktop_then_opens_the_sessions_list(phone):
    pair(phone)
    phone.locator(".pair-name").fill("Pixel 8")
    confirm_soon()
    phone.locator(".pair-button").click()
    phone.wait_for_url(f"{FRONT}/", timeout=15000)
    assert PAIRING.posted == {"code": CODE, "name": "Pixel 8"}
    kept = json.loads(phone.evaluate("localStorage.getItem('omnix.phone')"))
    assert kept["token"] == PHONE_TOKEN and kept["name"] == "Pixel 8"
    phone.locator(".session-row").first.wait_for(timeout=10000)
    assert phone.evaluate("document.documentElement.classList.contains('phone')")
    # The token travels only in the Authorization header.
    assert not [u for u in phone.urls if PHONE_TOKEN in u or CODE in u.split("#")[0]], phone.urls
    no_side_scroll(phone)
    for row in phone.locator(".session-row").all()[:5]:
        assert row.bounding_box()["height"] >= 44
    # The window's own chrome is gone.
    assert not phone.locator("#titlebar .titlebar-menu").is_visible()
    assert not phone.locator("#mic").is_visible()
    # Settings has no Remote row: its routes answer a phone 403.
    phone.evaluate("document.getElementById('settings-page').hidden = false")
    phone.keyboard.press("Control+,")
    phone.locator(".settings-nav-row", has_text="Providers").first.wait_for()
    assert phone.locator(".settings-nav-row", has_text="Remote").count() == 0
    phone.keyboard.press("Escape")
    shoot(phone, "sessions")


def test_a_parked_card_is_a_sheet_answered_with_one_tap(phone):
    pair(phone)
    confirm_soon()
    phone.locator(".pair-button").click()
    phone.wait_for_url(f"{FRONT}/", timeout=15000)
    phone.locator(".session-row").first.wait_for(timeout=10000)
    # A pick closes the list and opens the transcript: a fake session
    # parked on an approval.
    phone.locator(".session-row", has_text="Tidy the notes").first.click()
    phone.wait_for_function("document.getElementById('shell').classList.contains('sidebar-collapsed')")
    sheet = phone.locator("#approval-card")
    sheet.wait_for(state="visible", timeout=15000)
    phone.wait_for_timeout(400)
    no_side_scroll(phone)
    box = sheet.bounding_box()
    assert box["width"] == 390 and box["y"] + box["height"] >= 843, box
    allow = sheet.locator(".allow")
    deny = sheet.locator(".deny")
    # A phone has no keys: the hints go, and the words fit their buttons.
    assert not sheet.locator(".option-key").first.is_visible()
    assert allow.inner_text().strip() == "1. Yes"
    # No hover: Fork from here shows at a thumb's size, as does the
    # streak's summary line; the project and branch chips give way.
    fork = phone.locator(".user-fork").first
    assert fork.is_visible() and fork.bounding_box()["height"] >= 44
    summary = phone.locator(".activity-summary-line").first
    assert summary.bounding_box()["height"] >= 44
    assert not phone.locator(".project-chip").is_visible()
    for b in (allow, deny):
        bb = b.bounding_box()
        assert bb["height"] >= 44 and bb["width"] >= 300, bb
    shoot(phone, "parked")
    with phone.expect_request(lambda r: r.method == "POST" and r.url.endswith("/decisions")) as sent:
        allow.tap()
    body = json.loads(sent.value.post_data)
    assert body["allow"] is True and body["remember"] is False
    assert sent.value.headers.get("authorization") == f"Bearer {PHONE_TOKEN}"
    sheet.wait_for(state="hidden", timeout=10000)


def test_an_unpaired_phone_says_how_to_pair_and_a_401_forgets_the_token(phone):
    phone.goto(f"{FRONT}/")
    phone.locator(".pair-title", has_text="This phone is not paired").wait_for()
    phone.evaluate(f"localStorage.setItem('omnix.phone', JSON.stringify({{token: 'revoked', device: 'd0'}}))")
    phone.goto(f"{FRONT}/")
    phone.locator(".pair-title", has_text="This phone is not paired").wait_for(timeout=15000)
    assert phone.evaluate("localStorage.getItem('omnix.phone')") is None
