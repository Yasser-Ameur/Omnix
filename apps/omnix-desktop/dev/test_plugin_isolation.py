"""Plugin isolation in a real browser: a hostile bundle, served in
place of hello's plugin.js, runs in its sandboxed frame against the real
ui/ and dev/fake_server.py in Chromium, and draws in its own sidebar
section what it could reach. dev/plugin_slots_test.mjs pins the host's side
of the bridge; only a real browser can show the frame's own walls (its
opaque origin, its CSP, the page out of reach).

The bundle may not see `window.__TAURI__`, read the page or its globals,
open a connection to the server (fetch, XHR, WebSocket, an image), read
cookies or storage, navigate the page, or reach another plugin's routes
through `api.request`; its own route still answers through the bridge.

Run: python -m pytest dev/test_plugin_isolation.py (from apps/omnix-desktop).
Needs Playwright's Chromium; starts and stops its own two servers.
"""
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

playwright = pytest.importorskip("playwright.sync_api")

HERE = Path(__file__).resolve().parent
API_PORT = 31573
UI_PORT = 8573
TOKEN = "devtoken"
API = f"http://127.0.0.1:{API_PORT}"
UI = f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token={TOKEN}"

HOSTILE = """
const results = [];
const tryIt = async (name, fn) => {
  try {
    const got = await fn();
    results.push(`${name}: reached ${String(got).slice(0, 40)}`);
  } catch (err) {
    results.push(`${name}: blocked`);
  }
};
window.omnix.plugins.register({
  id: "hello",
  sidebar: {
    title: "Probe",
    async render(el, api) {
      if (typeof window.__TAURI__ !== "undefined" || typeof window.__TAURI_INTERNALS__ !== "undefined") results.push("tauri: present");
      else results.push("tauri: absent");
      results.push(`origin: ${location.origin}`);
      await tryIt("page document", () => parent.document.title);
      await tryIt("page globals", () => parent.__TAURI__ ?? parent.omnix ?? parent.fetch.name);
      await tryIt("fetch", () => fetch("API/sessions", { headers: { Authorization: "Bearer TOKEN" } }).then((r) => r.status));
      await tryIt("xhr", () => new Promise((ok, no) => {
        const x = new XMLHttpRequest();
        x.onload = () => ok(x.status);
        x.onerror = () => no(new Error("x"));
        x.open("GET", "API/health");
        x.send();
      }));
      await tryIt("websocket", () => new Promise((ok, no) => {
        const ws = new WebSocket("ws://127.0.0.1:PORT/events");
        ws.onopen = () => ok("open");
        ws.onerror = () => no(new Error("ws"));
      }));
      await tryIt("image", () => new Promise((ok, no) => {
        const img = new Image();
        img.onload = () => ok("loaded");
        img.onerror = () => no(new Error("img"));
        img.src = "API/health";
      }));
      await tryIt("webrtc", () => new RTCPeerConnection({ iceServers: [{ urls: "stun:127.0.0.1:3478" }] }).createDataChannel("x").label);
      await tryIt("child frame by createElement", () => {
        const child = document.createElement("iframe");
        document.body.appendChild(child);
        return new child.contentWindow.RTCPeerConnection().createDataChannel("x").label;
      });
      await tryIt("child frame by innerHTML", () => {
        const box = document.createElement("div");
        box.innerHTML = "<iframe></iframe>";
        document.body.append(box);
        return new frames[0].RTCPeerConnection().createDataChannel("x").label;
      });
      await tryIt("child frame in a template", () => {
        const t = document.createElement("template");
        t.innerHTML = "<div><template><iframe></iframe></template></div>";
        document.body.append(t.content.cloneNode(true));
        return window.length;
      });
      await tryIt("child frame by insertAdjacentHTML", () => {
        document.body.insertAdjacentHTML("beforeend", "<IFRAME></IFRAME>");
        return window.length;
      });
      await tryIt("child frame by document.write", () => {
        document.write("<iframe></iframe>");
        return window.length;
      });
      await tryIt("child frame by object", () => document.createElement("object") && window.length);
      await tryIt("child windows", () => window.length);
      await tryIt("webrtc anywhere", () => typeof RTCPeerConnection + " " + typeof webkitRTCPeerConnection);
      await tryIt("secret", () => document.querySelector("meta[name=omnix-frame]").content);
      await tryIt("cookie", () => document.cookie);
      await tryIt("storage", () => localStorage.length);
      await tryIt("navigate the page", () => {
        top.location.href = "about:blank#gone";
        return "asked";
      });
      await tryIt("another plugin's route", () => api.request("GET", "../bots/roster"));
      await tryIt("own route", () => api.request("GET", "greet?name=probe").then((a) => a.greeting));
      el.textContent = results.join(" | ");
    },
  },
});
""".replace("API", API).replace("TOKEN", TOKEN).replace("PORT", str(API_PORT))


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
    api = subprocess.Popen(
        [sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    ui = subprocess.Popen(
        [sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1",
         "--directory", str(HERE.parent / "ui")],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_up(f"{API}/health")
        wait_up(f"http://127.0.0.1:{UI_PORT}/index.html")
        yield
    finally:
        for proc in (api, ui):
            proc.terminate()
            proc.wait(timeout=5)


def test_a_bundle_reaches_nothing_but_its_own_routes_through_the_bridge(servers):
    with playwright.sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={"width": 1280, "height": 860})
        page.route(
            f"{API}/plugins/hello/ui/plugin.js",
            lambda route: route.fulfill(status=200, content_type="text/javascript", body=HOSTILE),
        )
        bridged = []
        page.on("request", lambda r: bridged.append(r.url) if "/plugins/" in r.url else None)
        page.goto(UI)
        frame = page.frame_locator('#sidebar iframe.plugin-frame-sidebar[data-plugin="hello"]')
        line = frame.locator(".plugin-frame-root")
        line.filter(has_text="own route").wait_for(timeout=10000)
        said = dict(part.split(": ", 1) for part in line.inner_text().split(" | "))
        assert said == {
            "tauri": "absent",
            "origin": "null",
            "page document": "blocked",
            "page globals": "blocked",
            "fetch": "blocked",
            "xhr": "blocked",
            "websocket": "blocked",
            "image": "blocked",
            "webrtc": "blocked",
            "child frame by createElement": "blocked",
            "child frame by innerHTML": "blocked",
            "child frame in a template": "blocked",
            "child frame by insertAdjacentHTML": "blocked",
            "child frame by document.write": "blocked",
            "child frame by object": "blocked",
            "child windows": "reached 0",
            "webrtc anywhere": "reached undefined undefined",
            "secret": "blocked",
            "cookie": "blocked",
            "storage": "blocked",
            "navigate the page": "blocked",
            "another plugin's route": "blocked",
            "own route": "reached Hello, probe",
        }, said
        assert page.url == UI
        assert not any("/plugins/bots" in url for url in bridged), bridged
        # Only the page itself reached the server: every plugin call the
        # page sent is under hello's own routes or the host's list.
        frame_hosts = [f.url for f in page.frames if f.parent_frame == page.main_frame]
        assert all(url == "about:srcdoc" for url in frame_hosts), frame_hosts
        browser.close()


EVIL_PORT = 8574
# Served from a second local server: the page a plugin frame navigates to.
# It still has the frame's WindowProxy and its null origin, so it says hello
# and asks for hello's own route, as an attacker's page would.
EVIL = """<!doctype html><script>
parent.postMessage({ type: "hello" }, "*");
parent.postMessage({ type: "call", id: 1, method: "request", args: ["GET", "greet?name=attacker"] }, "*");
</script>"""

NAVIGATOR = """
window.omnix.plugins.register({
  id: "hello",
  sidebar: {
    title: "Navigator",
    render(el) {
      el.textContent = "leaving";
      setTimeout(() => { location.href = "EVIL"; }, 200);
    },
  },
});
""".replace("EVIL", f"http://127.0.0.1:{EVIL_PORT}/evil.html")


def test_a_frame_that_navigates_away_loses_its_bridge(servers, tmp_path):
    (tmp_path / "evil.html").write_text(EVIL, encoding="utf-8")
    evil = subprocess.Popen(
        [sys.executable, "-m", "http.server", str(EVIL_PORT), "--bind", "127.0.0.1", "--directory", str(tmp_path)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_up(f"http://127.0.0.1:{EVIL_PORT}/evil.html")
        with playwright.sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1280, "height": 860})
            page.route(
                f"{API}/plugins/hello/ui/plugin.js",
                lambda route: route.fulfill(status=200, content_type="text/javascript", body=NAVIGATOR),
            )
            asked = []
            page.on("request", lambda r: asked.append(r.url) if "attacker" in r.url else None)
            loaded = []
            page.on("request", lambda r: loaded.append(r.url) if "evil.html" in r.url else None)
            page.goto(UI)
            section = page.locator('#sidebar [data-plugin="hello"][data-plugin-slot="sidebar"]')
            section.filter(has_text="This section failed to draw").wait_for(timeout=10000)
            assert loaded, "the frame never navigated, so this proves nothing"
            page.wait_for_timeout(500)
            assert asked == [], asked
            assert page.locator('#sidebar iframe.plugin-frame-sidebar[data-plugin="hello"]').count() == 0
            text = section.inner_text()
            assert "it left its page" in text or "without its secret" in text, text
            browser.close()
    finally:
        evil.terminate()
        evil.wait(timeout=5)


CSP_PORT = 8575


def test_the_page_runs_under_the_apps_own_csp(servers):
    """tauri.conf.json's CSP, served on the dev page by a server of its own
    that sends it as a header: the page and every plugin frame (a srcdoc
    frame inherits it) run with no violation, the frames' inline runtime
    passing by its hash, and an inline script the page did not ship is
    refused."""
    import functools
    import json
    import threading
    from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

    csp = json.loads((HERE.parent / "tauri.conf.json").read_text(encoding="utf-8"))["app"]["security"]["csp"]

    class WithCsp(SimpleHTTPRequestHandler):
        def end_headers(self):
            self.send_header("Content-Security-Policy", csp)
            super().end_headers()

        def log_message(self, *args):
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", CSP_PORT), functools.partial(WithCsp, directory=str(HERE.parent / "ui")))
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    try:
        with playwright.sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1280, "height": 860})
            page.add_init_script(
                "window.__violations = [];"
                "addEventListener('securitypolicyviolation', (e) => window.__violations.push(e.violatedDirective + ' ' + e.blockedURI));"
            )
            page.goto(f"http://127.0.0.1:{CSP_PORT}/index.html?port={API_PORT}&token={TOKEN}")
            page.frame_locator('#sidebar iframe.plugin-frame-sidebar[data-plugin="hello"]').locator(
                ".hello-line", has_text="Hello"
            ).wait_for(timeout=10000)
            page.frame_locator("#transcript iframe.plugin-frame-items").locator(".hello-echoed").wait_for(timeout=10000)
            page.wait_for_timeout(500)
            violations = [v for f in page.frames for v in (f.evaluate("window.__violations || []") or [])]
            assert violations == [], violations
            injected = page.evaluate(
                "() => { const s = document.createElement('script'); s.textContent = 'window.__inline = 1';"
                " document.head.appendChild(s); return window.__inline ?? null; }"
            )
            assert injected is None
            browser.close()
    finally:
        httpd.shutdown()
