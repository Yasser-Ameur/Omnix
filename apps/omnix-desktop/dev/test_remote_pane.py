"""Settings > Remote in Chromium against
fake_server.py, the `/remote` routes played by this file through
Playwright's request routing with the real server's shapes: the switch
turns the listener on and off, Show pairing code draws the link as a QR
that decodes back to the link (a decoder written here, apart from qr.js),
a scanned code raises `Pair <name>?` with the approve box unticked, Pair
and Refuse send the desktop's answer, and the phones table revokes one or
all.

Set PROOF_DIR to also write the proof shots: the pane with a code shown,
a confirm card and two phones, 1600 and 800 px, both themes.

Run: python -m pytest dev/test_remote_pane.py (from apps/omnix-desktop).
"""
import json
import os
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31652
UI_PORT = 8652
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"
FP = "3f9a" * 16
URL = "https://192.168.1.20:31340/"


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
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        yield
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


class FakeRemote:
    """`omnix serve`'s `/remote` routes, in their contract shapes."""

    def __init__(self):
        self.enabled = False
        self.devices = []
        self.pending = []
        self.calls = []
        self.code = None

    def view(self):
        on = self.enabled
        return {
            "enabled": on,
            "bind": "192.168.1.20" if on else None,
            "port": 31340 if on else None,
            "plain": False if on else None,
            "url": URL if on else None,
            "fingerprint": FP if on else None,
            "devices": self.devices,
            "pending": self.pending if on else [],
            "error": None,
        }

    def handle(self, route):
        req = route.request
        path = req.url.split(str(API_PORT), 1)[1].split("?")[0]
        body = json.loads(req.post_data) if req.post_data else None
        self.calls.append((req.method, path, body))
        status, answer = 200, None
        if req.method == "GET" and path == "/remote":
            answer = self.view()
        elif req.method == "POST" and path == "/remote":
            self.enabled = body["enabled"]
            answer = self.view()
        elif req.method == "POST" and path == "/remote/pair/start":
            self.code = "7e" * 16
            answer = {"code": self.code, "url": f"{URL}pair#fp={FP}&code={self.code}", "fingerprint": FP, "expires_in": 120}
        elif req.method == "POST" and path.endswith("/confirm"):
            pid = path.split("/")[3]
            match = [p for p in self.pending if p["id"] == pid]
            self.pending = [p for p in self.pending if p["id"] != pid]
            if not match:
                status, answer = 404, {"error": "no phone is waiting under this pairing id; it may have expired"}
            elif body["allow"]:
                scope = ["read", "steer"] + (["approve"] if body["approve"] else [])
                device = {"id": f"d{len(self.devices)}", "name": match[0]["name"], "scope": scope,
                          "created": int(time.time()), "last_seen": int(time.time())}
                self.devices.append(device)
                answer = {"device": device}
            else:
                answer = {"refused": True}
        elif req.method == "DELETE" and path == "/remote/devices":
            answer = {"revoked": [d["id"] for d in self.devices]}
            self.devices = []
        elif req.method == "DELETE" and path.startswith("/remote/devices/"):
            did = path.rsplit("/", 1)[1]
            self.devices = [d for d in self.devices if d["id"] != did]
            answer = {"revoked": [did]}
        else:
            status, answer = 404, {"error": "unknown"}
        route.fulfill(status=status, content_type="application/json", body=json.dumps(answer),
                      headers={"Access-Control-Allow-Origin": f"http://127.0.0.1:{UI_PORT}"})


@pytest.fixture
def pane(servers):
    fake = FakeRemote()
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={"width": 1600, "height": 1000})
        page.route(f"{API}/remote**", fake.handle)
        page.goto(UI)
        page.locator(".sidebar-footer").wait_for()
        page.keyboard.press("Control+,")
        page.locator(".settings-nav-row", has_text="Remote").first.click()
        page.locator(".settings-content h2", has_text="Remote").wait_for()
        page.locator(".remote-pane .settings-switch").wait_for()
        page.fake = fake
        yield page
        browser.close()


# --- a QR decoder, apart from qr.js: format bits, the function pattern
# map, the zigzag read, the blocks and their Reed-Solomon syndromes, and
# the byte mode segment (ISO/IEC 18004:2015). ---

ECC_M = [0, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26, 30, 22, 22, 24, 24, 28, 28, 26, 26, 26]
BLOCKS_M = [0, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5, 5, 8, 9, 9, 10, 10, 11, 13, 14, 16]
ALIGN = {1: [], 2: [6, 18], 3: [6, 22], 4: [6, 26], 5: [6, 30], 6: [6, 34], 7: [6, 22, 38], 8: [6, 24, 42],
         9: [6, 26, 46], 10: [6, 28, 50], 11: [6, 30, 54], 12: [6, 32, 58], 13: [6, 34, 62]}


def gf_tables():
    exp, log = [0] * 512, [0] * 256
    x = 1
    for i in range(255):
        exp[i] = x
        log[x] = i
        x <<= 1
        if x & 0x100:
            x ^= 0x11D
    for i in range(255, 512):
        exp[i] = exp[i - 255]
    return exp, log


EXP, LOG = gf_tables()


def poly_at(codeword, x):
    acc = 0
    for c in codeword:
        acc = (EXP[LOG[acc] + LOG[x]] if acc and x else 0) ^ c
    return acc


def function_map(version):
    size = version * 4 + 17
    f = [[False] * size for _ in range(size)]
    for y in range(9):
        for x in range(9):
            f[y][x] = True
    for y in range(9):
        for x in range(size - 8, size):
            f[y][x] = True
    for y in range(size - 8, size):
        for x in range(9):
            f[y][x] = True
    for i in range(size):
        f[6][i] = f[i][6] = True
    centres = ALIGN[version]
    for cy in centres:
        for cx in centres:
            if (cx, cy) in ((6, 6), (6, size - 7), (size - 7, 6)):
                continue
            for dy in range(-2, 3):
                for dx in range(-2, 3):
                    f[cy + dy][cx + dx] = True
    if version >= 7:
        for i in range(6):
            for j in range(size - 11, size - 8):
                f[i][j] = f[j][i] = True
    return f


def decode(dark):
    size = len(dark)
    version = (size - 17) // 4
    bit = lambda x, y: 1 if dark[y][x] else 0
    first = [bit(8, i) for i in range(6)] + [bit(8, 7), bit(8, 8), bit(7, 8)] + [bit(14 - i, 8) for i in range(9, 15)]
    second = [bit(size - 1 - i, 8) for i in range(8)] + [bit(8, size - 15 + i) for i in range(8, 15)]
    assert first == second, "the two format copies differ"
    raw = sum(b << i for i, b in enumerate(first)) ^ 0x5412
    data = raw >> 10
    rem = data
    for _ in range(10):
        rem = (rem << 1) ^ ((rem >> 9) * 0x537)
    assert rem == raw & 0x3FF, "the format BCH does not check"
    assert data >> 3 == 0, "not error correction level M"
    mask = data & 7
    masks = [
        lambda x, y: (x + y) % 2 == 0, lambda x, y: y % 2 == 0, lambda x, y: x % 3 == 0,
        lambda x, y: (x + y) % 3 == 0, lambda x, y: (x // 3 + y // 2) % 2 == 0,
        lambda x, y: (x * y) % 2 + (x * y) % 3 == 0, lambda x, y: ((x * y) % 2 + (x * y) % 3) % 2 == 0,
        lambda x, y: ((x + y) % 2 + (x * y) % 3) % 2 == 0,
    ]
    fixed = function_map(version)
    bits = []
    col = size - 1
    upward = True
    while col > 0:
        if col == 6:
            col -= 1
        rows = range(size - 1, -1, -1) if upward else range(size)
        for y in rows:
            for x in (col, col - 1):
                if not fixed[y][x]:
                    bits.append(bit(x, y) ^ (1 if masks[mask](x, y) else 0))
        upward = not upward
        col -= 2
    words = [int("".join(map(str, bits[i:i + 8])), 2) for i in range(0, len(bits) - len(bits) % 8, 8)]
    blocks, ecc = BLOCKS_M[version], ECC_M[version]
    total = len(words)
    short = total // blocks
    shorts = blocks - total % blocks
    lens = [short - ecc + (0 if i < shorts else 1) for i in range(blocks)]
    data_blocks = [[] for _ in range(blocks)]
    at = 0
    for i in range(max(lens)):
        for b in range(blocks):
            if i < lens[b]:
                data_blocks[b].append(words[at])
                at += 1
    ecc_blocks = [[] for _ in range(blocks)]
    for i in range(ecc):
        for b in range(blocks):
            ecc_blocks[b].append(words[at])
            at += 1
    for b in range(blocks):
        cw = data_blocks[b] + ecc_blocks[b]
        assert all(poly_at(cw, EXP[i]) == 0 for i in range(ecc)), f"block {b} fails its syndromes"
    stream = "".join(f"{w:08b}" for b in data_blocks for w in b)
    assert stream[:4] == "0100", "not byte mode"
    count_bits = 8 if version < 10 else 16
    n = int(stream[4:4 + count_bits], 2)
    start = 4 + count_bits
    payload = bytes(int(stream[start + 8 * i:start + 8 * i + 8], 2) for i in range(n))
    return payload.decode("utf-8")


def reopen(page):
    """Draws the pane again from what the fake now holds."""
    page.locator(".settings-nav-row", has_text="Remote").first.click()
    page.locator(".remote-pane .settings-switch").wait_for()
    page.wait_for_timeout(200)


def matrix_of(page, text):
    return page.evaluate("async (t) => (await import('./js/qr.js')).qrMatrix(t)", text)


def test_the_encoder_round_trips_through_an_independent_decoder(pane):
    for text in ["A", "https://192.168.1.20:31340/pair#fp=" + FP + "&code=" + "7e" * 16,
                 "https://[fd7a:115c:a1e0::1]:31340/pair#fp=" + "0" * 64 + "&code=" + "f" * 32, "x" * 200]:
        m = matrix_of(pane, text)
        assert decode(m["dark"]) == text, text


def test_the_switch_turns_remote_control_on_and_shows_the_address_and_fingerprint(pane):
    fake = pane.fake
    assert "never forward this port on your router" in pane.locator(".remote-warning").inner_text()
    switch = pane.locator(".remote-pane .settings-switch")
    assert not switch.is_checked()
    switch.click()
    pane.locator(".remote-pane .row-value", has_text=URL).wait_for()
    assert ("POST", "/remote", {"enabled": True}) in fake.calls
    value = pane.locator(".remote-fingerprint")
    shown = value.inner_text().replace(chr(0x200B), "")
    assert shown == ":".join(["3F", "9A"] * 16)
    # Left aligned, broken only between four byte groups.
    assert value.evaluate("e => getComputedStyle(e).textAlign") in ("left", "start")
    assert value.evaluate("e => e.textContent.split(String.fromCharCode(0x200b)).length") == 8
    # The switch, address and fingerprint share one framed card.
    card = pane.locator(".remote-card.settings-card")
    assert card.locator(".settings-switch").count() == 1
    assert card.locator(".remote-fingerprint").count() == 1
    switch.click()
    pane.locator(".remote-pane .row-value", has_text=URL).wait_for(state="detached")
    assert ("POST", "/remote", {"enabled": False}) in fake.calls


def test_a_shown_code_is_a_qr_of_the_pairing_link_with_its_timer(pane):
    pane.fake.enabled = True
    reopen(pane)
    pane.get_by_role("button", name="Show pairing code").click()
    qr = pane.locator(".remote-qr svg")
    qr.wait_for()
    assert qr.get_attribute("aria-label") == "Pairing QR code"
    tile = pane.locator(".remote-qr")
    assert tile.evaluate("e => getComputedStyle(e).borderTopWidth") == "1px"
    link = f"{URL}pair#fp={FP}&code={pane.fake.code}"
    assert decode(matrix_of(pane, link)["dark"]) == link
    # The drawn modules are the encoder's.
    drawn = pane.evaluate("document.querySelector('.remote-qr svg path').getAttribute('d').split('M').length - 1")
    assert drawn == sum(sum(1 for d in row if d) for row in matrix_of(pane, link)["dark"])
    assert pane.locator(".remote-code-timer").inner_text() in ("Expires in 2:00", "Expires in 1:59")
    pane.get_by_role("button", name="Hide").click()
    qr.wait_for(state="detached")


def test_a_scanned_code_asks_to_pair_with_approve_unticked_and_sends_the_answer(pane):
    fake = pane.fake
    fake.enabled = True
    fake.pending = [{"id": "p1", "name": "Pixel 8", "ip": "192.168.1.31", "at": int(time.time())}]
    reopen(pane)
    card = pane.locator(".remote-confirm")
    card.wait_for()
    assert card.locator(".remote-confirm-title").inner_text() == "Pair Pixel 8?"
    assert "192.168.1.31" in card.inner_text()
    assert not card.locator("input[type=checkbox]").is_checked()
    card.get_by_role("button", name="Pair").click()
    pane.locator(".remote-devices td", has_text="Pixel 8").wait_for()
    assert ("POST", "/remote/pair/p1/confirm", {"allow": True, "approve": False}) in fake.calls
    assert pane.locator(".remote-devices tbody tr").first.inner_text().split("\t")[1] == "Read, steer"

    fake.pending = [{"id": "p2", "name": "Tablet", "ip": "192.168.1.32", "at": int(time.time())}]
    pane.locator(".remote-confirm").wait_for(timeout=7000)
    pane.locator(".remote-confirm input[type=checkbox]").check()
    pane.locator(".remote-confirm").get_by_role("button", name="Pair").click()
    pane.locator(".remote-devices td", has_text="Tablet").wait_for()
    assert ("POST", "/remote/pair/p2/confirm", {"allow": True, "approve": True}) in fake.calls

    fake.pending = [{"id": "p3", "name": "Stranger", "ip": "192.168.1.99", "at": int(time.time())}]
    pane.locator(".remote-confirm").wait_for(timeout=7000)
    pane.locator(".remote-confirm").get_by_role("button", name="Refuse").click()
    pane.locator(".settings-note", has_text="Refused Stranger.").wait_for()
    assert ("POST", "/remote/pair/p3/confirm", {"allow": False, "approve": False}) in fake.calls
    assert pane.locator(".remote-devices td", has_text="Stranger").count() == 0
    shoot_pane(pane)


def test_revoke_and_revoke_all(pane):
    fake = pane.fake
    now = int(time.time())
    fake.devices = [
        {"id": "d0", "name": "Pixel 8", "scope": ["read", "steer"], "created": now, "last_seen": now},
        {"id": "d1", "name": "Tablet", "scope": ["read"], "created": now, "last_seen": now - 3 * 86400},
        {"id": "d2", "name": "Old phone", "scope": ["read", "steer", "approve"], "created": now, "last_seen": now},
    ]
    reopen(pane)
    rows = pane.locator(".remote-devices tbody tr")
    rows.nth(2).wait_for()
    assert rows.nth(1).inner_text().split("\t")[1] == "Read"
    rows.filter(has_text="Tablet").get_by_role("button", name="Revoke").click()
    pane.locator(".settings-note", has_text="Revoked Tablet; its open streams closed.").wait_for()
    assert ("DELETE", "/remote/devices/d1", None) in fake.calls
    assert rows.count() == 2
    pane.get_by_role("button", name="Revoke all").click()
    pane.locator(".settings-note", has_text="Revoked 2 phones.").wait_for()
    assert ("DELETE", "/remote/devices", None) in fake.calls
    pane.locator(".remote-pane .settings-note", has_text="No phone is paired.").wait_for()


def shoot_pane(page):
    out = os.environ.get("PROOF_DIR")
    if not out:
        return
    fake = page.fake
    fake.pending = [{"id": "p9", "name": "Pixel 8 Pro", "ip": "192.168.1.31", "at": int(time.time())}]
    page.get_by_role("button", name="Show pairing code").click()
    page.locator(".remote-qr svg").wait_for()
    page.locator(".remote-confirm").wait_for(timeout=7000)
    for width in (1600, 800):
        page.set_viewport_size({"width": width, "height": 1000})
        for theme in ("dark", "light"):
            page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
            page.wait_for_timeout(300)
            page.screenshot(path=str(Path(out) / f"remote-pane-{width}-{theme}.png"), full_page=True)
    page.evaluate("document.documentElement.removeAttribute('data-theme')")
