"""End to end: the real `omnix serve`, not a fixture.

Runs the built `omnix` binary against a scripted Chat Completions provider
(one tool call per request, a plain answer to end a turn) in a scratch
workspace, then drives the real ui/ in headless Chromium and asserts what
a user reads: the streak summaries, the merged read run, each reader's
count and opened output, and every files changed card's title and per-file
+N -N. A fixture can only prove what it was told the server logs; this
proves what the server logs.

The binary is `OMNIX_BIN`, or the repo's `target/debug/omnix(.exe)`
(`cargo build -p omnix-app`); the test skips, saying so, when neither
exists (a Linux CI job builds no Windows binary), and fails when the
repo's binary is older than any crate source it is built from.

Run: python -m pytest dev/test_real_server.py (from apps/omnix-desktop).
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent.parent
UI_PORT = 31623


def _patch(*body):
    return {"patch": "\n".join(["*** Begin Patch", *body, "*** End Patch"])}


# One entry per provider request: a tool call, or TEXT to end the turn.
STEPS = [
    ("read_file", {"path": "src/a.rs"}),
    ("read_file", {"path": "src/b.rs"}),
    ("read_file", {"path": "src/c.rs"}),
    ("grep_files", {"pattern": "fn"}),
    ("list_dir", {"path": "src"}),
    ("read_file", {"path": "src/missing.rs"}),
    ("read_file", {"path": "src/a.rs"}),
    ("apply_patch", _patch("*** Add File: x.txt", "+x", "*** Update File: y.txt", "@@", "-y", "+Y")),
    "TEXT",
    ("apply_patch", _patch("*** Add File: notes.txt", "+first", "+second")),
    "TEXT",
    ("apply_patch", _patch("*** Delete File: stale.txt")),
    "TEXT",
    ("apply_patch", _patch("*** Update File: keep.txt", "@@", " one", "-tow", "+two", " three")),
    "TEXT",
    ("apply_patch", _patch("*** Update File: old.txt", "*** Move to: new.txt", "@@", "-alpha", "+ALPHA", " beta")),
    "TEXT",
    # Both results are over the 16 KiB output cap, so the log holds their
    # cut JSON text, not the object.
    ("read_file", {"path": "big.rs"}),
    ("grep_files", {"pattern": "big_"}),
    "TEXT",
]
TURNS = ("look", "add notes", "delete stale", "fix typo", "rename old", "read big")
BIG_LINES = 900
# Long enough that even grep_files's 200 match limit is over the cap.
PAD = "keeps the file and its matches past the output cap " * 2


def _sse(chunks):
    return "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"


class ScriptedProvider(BaseHTTPRequestHandler):
    step = 0

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        cls = type(self)
        step = STEPS[cls.step] if cls.step < len(STEPS) else "TEXT"
        cls.step += 1
        usage = {"choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}
        if step == "TEXT":
            chunks = [{"choices": [{"delta": {"content": "Done."}}]},
                      {"choices": [{"delta": {}, "finish_reason": "stop"}]}, usage]
        else:
            name, args = step
            call = f"call{cls.step}"
            chunks = [
                {"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": call, "function": {"name": name, "arguments": ""}}]}}]},
                {"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "function": {"arguments": json.dumps(args)}}]}}]},
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
                usage,
            ]
        data = _sse(chunks).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def _binary():
    named = os.environ.get("OMNIX_BIN")
    if named:
        return Path(named)
    exe = "omnix.exe" if os.name == "nt" else "omnix"
    return REPO / "target" / "debug" / exe


# What `omnix-app` is built from (its tests are not): a binary older than
# any of these runs stale code, and a stale binary would keep this test green
# while the server was wrong.
SOURCES = (
    "crates/omnix/src", "crates/omnix/Cargo.toml",
    "apps/omnix/src", "apps/omnix/build.rs", "apps/omnix/Cargo.toml",
    "Cargo.toml", "Cargo.lock",
)


def _stale_source(binary, repo=REPO):
    """The first crate source newer than `binary`, or None."""
    built = binary.stat().st_mtime
    for name in SOURCES:
        root = repo / name
        files = [root] if root.is_file() else (f for f in root.rglob("*") if f.is_file())
        for f in files:
            if f.stat().st_mtime > built:
                return f
    return None


def _strip(text):
    """A line's text without its trailing chevron glyph."""
    return re.sub(r"[^\w)]+$", "", text.strip())


class StaleBinaryTest(unittest.TestCase):
    def test_a_binary_older_than_a_crate_source_is_refused(self):
        root = Path(tempfile.mkdtemp(prefix="omnix-t2-stale-"))
        try:
            src = root / "crates" / "omnix" / "src" / "lib.rs"
            src.parent.mkdir(parents=True)
            src.write_text("")
            binary = root / "omnix"
            binary.write_text("")
            now = time.time()
            os.utime(src, (now, now))
            os.utime(binary, (now + 60, now + 60))
            self.assertIsNone(_stale_source(binary, root))
            os.utime(src, (now + 120, now + 120))
            self.assertEqual(_stale_source(binary, root), src)
        finally:
            shutil.rmtree(root, ignore_errors=True)


class RealServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        binary = _binary()
        if not binary.exists():
            raise unittest.SkipTest(f"no omnix binary at {binary}; build it with `cargo build -p omnix-app`")
        # A binary named by OMNIX_BIN is the caller's choice; the repo's own
        # is refused when any crate source is newer than it.
        newer = None if os.environ.get("OMNIX_BIN") else _stale_source(binary)
        if newer is not None:
            raise AssertionError(
                f"{binary} is older than {newer}; rebuild it with `cargo build -p omnix-app`"
            )
        from playwright.sync_api import sync_playwright

        cls.root = Path(tempfile.mkdtemp(prefix="omnix-t2-"))
        home, uhome, ws = cls.root / "home", cls.root / "uhome", cls.root / "ws"
        for d in (home, uhome, ws / "src"):
            d.mkdir(parents=True)
        for name in ("a", "b", "c"):
            (ws / "src" / f"{name}.rs").write_text(f"fn {name}() {{}}\n")
        (ws / "y.txt").write_text("y\n")
        (ws / "stale.txt").write_text("1\n2\n3\n")
        (ws / "keep.txt").write_text("one\ntow\nthree\n")
        (ws / "old.txt").write_text("alpha\nbeta\n")
        (ws / "big.rs").write_text("".join(f"let big_{i} = {i}; // {PAD}\n" for i in range(BIG_LINES)))
        cls.ws = ws

        ScriptedProvider.step = 0
        cls.llm = ThreadingHTTPServer(("127.0.0.1", 0), ScriptedProvider)
        threading.Thread(target=cls.llm.serve_forever, daemon=True).start()
        origin = f"http://127.0.0.1:{UI_PORT}"
        (home / "config.toml").write_text(
            f'[providers.local]\nbase_url = "http://127.0.0.1:{cls.llm.server_address[1]}/v1"\n\n'
            '[routes.default]\ncandidates = [{ provider = "local", model = "test-model" }]\n\n'
            f'[server]\norigins = ["{origin}"]\n'
        )
        env = dict(os.environ, OMNIX_HOME=str(home), OMNIX_USER_HOME=str(uhome))
        cls.procs = [
            subprocess.Popen([str(binary), "serve", "--port", "0"], env=env,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
            subprocess.Popen([sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1"],
                             cwd=HERE.parent / "ui", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL),
        ]
        deadline = time.time() + 15
        while not (home / "serve.json").exists():
            if time.time() > deadline:
                raise RuntimeError("omnix serve never wrote serve.json")
            time.sleep(0.1)
        time.sleep(0.2)
        serve = json.loads((home / "serve.json").read_text())
        cls.port, cls.token = serve["port"], serve["token"]

        sid = cls.call("POST", "/sessions", {"capability": "default", "cwd": str(ws)})["id"]
        for text in TURNS:
            cls.call("POST", f"/sessions/{sid}/turns", {"text": text, "mode": "bypassPermissions"})
            cls.call("GET", f"/sessions/{sid}/wait?until=idle&timeout=30")
        cls.items = cls.call("GET", f"/sessions/{sid}")

        cls.pw = sync_playwright().start()
        cls.browser = cls.pw.chromium.launch()
        cls.page = cls.browser.new_page(viewport={"width": 1200, "height": 1000})
        cls.page.goto(f"{origin}/index.html?port={cls.port}&token={cls.token}")
        cls.page.click(f"[data-id='{sid}']", timeout=8000)
        cls.page.wait_for_selector(".files-changed-card >> nth=4", state="attached", timeout=8000)

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.pw.stop()
        for proc in cls.procs:
            proc.terminate()
            proc.wait(timeout=5)
        cls.llm.shutdown()
        shutil.rmtree(cls.root, ignore_errors=True)

    @classmethod
    def call(cls, method, path, body=None):
        request = urllib.request.Request(
            f"http://127.0.0.1:{cls.port}{path}", method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {cls.token}", "Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=40) as response:
            return json.loads(response.read() or b"null")

    def first_streak_cards(self):
        streak = self.page.locator(".activity-summary").first
        line = streak.locator(".activity-summary-line")
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        return streak.locator(".activity-summary-body > .tool-card")

    def test_the_server_logs_an_own_tools_object_result_as_an_object(self):
        results = {i["data"]["id"]: i["data"] for i in self.items if i.get("item") == "tool.result"}
        deleted = [r for r in results.values() if r.get("name") == "apply_patch" and r["content"].get("deleted")]
        self.assertEqual(deleted[0]["content"], {"applied": ["stale.txt"], "deleted": [{"path": "stale.txt", "lines": 3}], "replaced": []})
        grep = next(r for r in results.values() if r.get("name") == "grep_files")
        self.assertTrue(all(not m.startswith(("//?/", "\\\\?\\")) for m in grep["content"]["matches"]), grep)

    def test_summaries_name_what_ran(self):
        lines = [_strip(el) for el in self.page.locator(".activity-summary-line").all_inner_texts()]
        self.assertEqual(
            lines,
            [
                "Read 3 files, searched code, listed a folder, edited 2 files · 1 failed",
                "Added notes.txt",
                "Deleted stale.txt",
                "Edited keep.txt",
                "Edited old.txt → new.txt",
                "Read a file, searched code",
            ],
        )

    def test_a_capped_reader_result_reads_as_text_with_a_true_count(self):
        results = [i["data"] for i in self.items if i.get("item") == "tool.result"]
        capped = [r for r in results if r.get("name") in ("read_file", "grep_files") and not r["is_error"] and isinstance(r["content"], str)]
        self.assertEqual(len(capped), 2, "both big results should be logged as cut JSON text")
        streak = self.page.locator(".activity-summary").nth(5)
        line = streak.locator(".activity-summary-line")
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        cards = streak.locator(".activity-summary-body > .tool-card")
        read, search = cards.nth(0), cards.nth(1)
        self.assertEqual(_strip(read.locator(".tool-output-count").inner_text()), f"Read {BIG_LINES} lines")
        read.locator(".tool-output-count").click()
        # A search's lost matches were never counted, so it claims no count
        # and shows its text at once.
        self.assertEqual(search.locator(".tool-output-count").count(), 0)
        for card, first in ((read, "let big_0 = 0;"), (search, "big.rs:1:let big_0 = 0;")):
            body = card.locator(".tool-card-result").inner_text()
            self.assertIn(first, body)
            for raw in ('{"', '":', "\\n", '"content"', '"matches"', "total_lines"):
                self.assertNotIn(raw, body)
        # The cut keeps the file's tail, unescaped too.
        self.assertIn(f"let big_{BIG_LINES - 1} = {BIG_LINES - 1};", read.locator(".tool-card-result").inner_text())

    def test_readers_count_their_results_and_open_onto_text(self):
        cards = self.first_streak_cards()
        search, listing = cards.nth(0), cards.nth(1)
        self.assertEqual(_strip(search.locator(".tool-output-count").inner_text()), "Found 3 lines")
        self.assertEqual(_strip(listing.locator(".tool-output-count").inner_text()), "Listed 3 paths")
        for card in (search, listing):
            card.locator(".tool-output-count").click()
            opened = card.locator(".tool-card-result").inner_text()
            self.assertFalse([k for k in ('"matches"', '"entries"') if k in opened], opened)
        self.assertIn("src/a.rs:1:fn a() {}", search.inner_text())
        self.assertNotIn("?", search.locator(".tool-card-result").inner_text())

    def test_the_merged_read_run_and_a_lone_read_open_onto_the_file_text(self):
        streak = self.page.locator(".activity-summary").first
        self.first_streak_cards()
        run = streak.locator(".read-run").first
        self.assertIn("Read 3 files", run.inner_text())
        lone = self.first_streak_cards().nth(3)
        self.assertEqual(_strip(lone.locator(".tool-output-count").inner_text()), "Read 1 line")
        lone.locator(".tool-output-count").click()
        result = lone.locator(".tool-card-result").inner_text()
        self.assertIn("fn a() {}", result)
        self.assertNotIn("total_lines", result)

    def test_every_files_changed_card_titles_and_counts_each_file(self):
        cards = self.page.locator(".files-changed-card")
        got = []
        for i in range(cards.count()):
            card = cards.nth(i)
            stat = card.locator(".files-changed-stat")
            rows = card.locator(".file-row")
            got.append((
                card.locator(".files-changed-title").inner_text().strip(),
                stat.inner_text().strip() if stat.is_visible() else None,
                [(rows.nth(j).locator(".path-chip").inner_text().strip(),
                  rows.nth(j).locator(".file-row-counts").inner_text().strip())
                 for j in range(rows.count())],
            ))
        self.assertEqual(
            got,
            [
                ("Edited 2 files", "+2 -1", [("x.txt", "+1 -0"), ("y.txt", "+1 -1")]),
                # One file is its own header row, with no row repeating it.
                ("Added notes.txt", "+2 -0", []),
                ("Deleted stale.txt", "+0 -3", []),
                ("Edited keep.txt", "+1 -1", []),
                ("Edited old.txt → new.txt", "+1 -1", []),
            ],
        )
        self.assertTrue((self.ws / "new.txt").exists())
        self.assertFalse((self.ws / "old.txt").exists())


if __name__ == "__main__":
    unittest.main()
