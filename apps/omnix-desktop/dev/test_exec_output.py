"""From the reader's side: every exec-like tool card shows a head
and tail preview (first 5, last 5 lines, Codex's TOOL_CALL_MAX_LINES) with a
"… +N lines" toggle that expands in place, reads "Failed (exit N)" and its
duration on a nonzero exit, shows a muted duration on success, wraps a long
single line, and never shows a raw ANSI escape.

Drives the real ui/ in headless Chromium (Playwright) against
dev/fake_server.py's exec output session, whose fixtures are the shapes
a real log carries: Omnix's `run_command`, Claude Code's delegated `Bash`
and Codex's delegated `command_execution`.

Run: python -m pytest dev/test_exec_output.py (from apps/omnix-desktop).
"""
import json
import re
import subprocess
import sys
import time
import unittest
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
API_PORT = 31512
UI_PORT = 31513
SID = "exec-cards"
DURATION = re.compile(r"\d+ms|\d+(\.\d)?s|\d+m \d+s")


def _wait(url):
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"{url} never came up")


class ExecOutputTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.procs = [
            subprocess.Popen(
                [sys.executable, str(HERE / "fake_server.py"), str(API_PORT)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ),
            subprocess.Popen(
                [sys.executable, "-m", "http.server", str(UI_PORT), "--bind", "127.0.0.1"],
                cwd=HERE.parent / "ui",
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ),
        ]
        _wait(f"http://127.0.0.1:{API_PORT}/health")
        _wait(f"http://127.0.0.1:{UI_PORT}/index.html")
        cls.pw = sync_playwright().start()
        cls.browser = cls.pw.chromium.launch()
        cls.page = cls.browser.new_page(viewport={"width": 1200, "height": 800})
        cls.page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
        cls.page.click(f"[data-id='{SID}']", timeout=5000)
        cls.page.click(".activity-summary-line", timeout=5000)
        cls.page.wait_for_selector(".tool-card .tool-card-result:not([hidden])", timeout=5000)

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.pw.stop()
        for proc in cls.procs:
            proc.terminate()
            proc.wait(timeout=5)

    def card(self, command):
        """The one tool card whose command block names `command`."""
        cards = self.page.locator(".tool-card").filter(
            has=self.page.locator(".command-block", has_text=command)
        )
        self.assertEqual(cards.count(), 1, f"one card for {command!r}")
        return cards.first

    def output(self, card):
        return card.locator(".tool-card-result").inner_text()

    def toggle(self, card):
        return card.locator(".tool-card-result").get_by_role("button", name=re.compile(r"\+\d+ lines"))

    def header(self, card):
        return card.locator(".tool-card-header").inner_text()

    def test_three_lines_show_whole_with_no_toggle(self):
        card = self.card("git status --short")
        out = self.output(card)
        for line in ("M src/a.rs", "M src/b.rs", "?? src/c.rs"):
            self.assertIn(line, out)
        self.assertEqual(self.toggle(card).count(), 0, "3 lines fit the preview whole")

    def test_twelve_lines_show_head_and_tail_and_expand_in_place(self):
        card = self.card("cargo test -p omnix retry")
        out = self.output(card)
        for n in (1, 5, 8, 12):
            self.assertIn(f"case_{n:02}", out, "first 5 and last 5 lines")
        for n in (6, 7):
            self.assertNotIn(f"case_{n:02}", out, "the middle is folded")
        toggle = self.toggle(card)
        self.assertEqual(toggle.inner_text().strip(), "… +2 lines")
        toggle.click()
        out = self.output(card)
        for n in range(1, 13):
            self.assertIn(f"case_{n:02}", out, "expanded in the same card")

    def test_five_thousand_lines_fold_to_ten_and_name_what_the_server_dropped(self):
        # The server's own shape: middle truncated, the banner, which names
        # the dropped lines, in place of the middle. The toggle's one count
        # takes in the folded rows and the lines the server never kept.
        card = self.card("seq -f 'line %g' 1 5000")
        lines = [l for l in self.output(card).splitlines() if l.startswith("line ")]
        self.assertEqual(
            lines,
            [f"line {n}" for n in (1, 2, 3, 4, 5, 4996, 4997, 4998, 4999, 5000)],
        )
        self.assertNotIn("Warning: truncated", self.output(card), "the banner is folded too")
        toggle = self.toggle(card)
        self.assertEqual(toggle.inner_text().strip(), "… +4990 lines")
        toggle.click()
        out = self.output(card)
        for line in ("line 800", "line 4201", "… 3400 lines not kept"):
            self.assertIn(line, out)
        self.assertNotIn("Warning: truncated", out, "one wording for the cut, no byte count")
        banner_muted = card.evaluate(
            """(el) => {
                const span = [...el.querySelectorAll('.exec-muted')]
                  .find((n) => n.textContent.includes('lines not kept'));
                return !!span && getComputedStyle(span).color
                  !== getComputedStyle(el.querySelector('.exec-output')).color;
            }"""
        )
        self.assertTrue(banner_muted, "the banner reads as meta, not output")
        banner_face = card.evaluate(
            """(el) => {
                const span = [...el.querySelectorAll('.exec-muted')]
                  .find((n) => n.textContent.includes('lines not kept'));
                const style = getComputedStyle(span);
                return [style.fontFamily === getComputedStyle(document.body).fontFamily, style.fontSize];
            }"""
        )
        self.assertEqual(banner_face, [True, "12px"], "the cut marker is a sans note, not mono output")
        # The fold control sits under the output's scroll box, never inside
        # it, so folding 5000 lines back needs no scrolling to their end.
        less = card.locator(".tool-card-result").get_by_role("button", name="Show less")
        self.assertEqual(less.count(), 1)
        self.assertFalse(less.evaluate("(b) => !!b.closest('.exec-scroll')"))
        self.assertTrue(less.is_visible())
        less.click()
        self.assertEqual(self.toggle(card).count(), 1, "folded back")

    def test_own_loop_exit_127_reads_failed_with_code_and_duration(self):
        card = self.card("nosuchcmd --version")
        header = self.header(card)
        self.assertIn("Failed (exit 127)", header)
        self.assertRegex(header, DURATION)
        out = self.output(card)
        self.assertIn("nosuchcmd: command not found", out)
        self.assertNotIn("Exit code", out, "the lead moved into the header")

    def test_claude_code_bash_exit_127_reads_failed_with_code(self):
        card = self.card("nosuchtool --help")
        self.assertIn("Failed (exit 127)", self.header(card))
        self.assertIn("command not found", self.output(card))

    def test_codex_command_execution_is_an_exec_card_with_its_exit_code(self):
        card = self.card("npm run lint")
        self.assertIn("Failed (exit 2)", self.header(card), "the logged verdict and its code")
        self.assertIn("2.6s", self.header(card), "started to completed, the real run")
        out = self.output(card)
        self.assertIn("'x' is defined but never used", out)
        self.assertNotIn("aggregated_output", out, "output, not a field dump")

    def test_success_shows_a_muted_duration_and_no_failed_word(self):
        card = self.card("git status --short")
        header = self.header(card)
        self.assertNotIn("Failed", header)
        self.assertIn("1.2s", header)
        muted, ink = card.evaluate(
            """(el) => {
                const head = el.querySelector('.tool-card-header');
                const leaf = [...head.querySelectorAll('*')].find(
                  (n) => n.children.length === 0 && n.textContent.trim() === '1.2s');
                return [getComputedStyle(leaf).color, getComputedStyle(head).color];
            }"""
        )
        self.assertNotEqual(muted, ink, "the duration is muted against the header ink")

    def test_ansi_codes_are_never_shown_raw(self):
        card = self.card("cargo build --color=always")
        out = self.output(card)
        self.assertIn("Compiling", out)
        self.assertIn("Finished", out)
        self.assertNotIn("\x1b", out)
        self.assertNotRegex(out, r"\[\d+(;\d+)*m")

    def test_a_long_single_line_wraps_inside_the_card(self):
        card = self.card("cat dist/app.min.js")
        overflow = card.evaluate(
            """(el) => [el, ...el.querySelectorAll('.tool-card-result, .tool-card-result *')]
                 .filter((n) => n.scrollWidth > n.clientWidth + 1).length"""
        )
        self.assertEqual(overflow, 0, "no horizontal overflow anywhere in the card")

    def test_the_streak_counts_every_failed_command_by_its_exit_code(self):
        line = self.page.locator(".activity-summary-line").first
        # nosuchcmd, nosuchtool, Codex's exit 2, the legacy make check (exit
        # 1, logged is_error false), the truncated seq failure, the bridged
        # cargo fmt, the batched cargo clippy and the earlier bridged make
        # lint once each, though a real log holds each twice, and the failed
        # Read; never the search's exit 1, the JSON with its own exit_code
        # key, or a command that was denied and never ran.
        self.assertIn("9 failed", line.inner_text())
        line_colour, failed_colour = line.evaluate(
            """(el) => [getComputedStyle(el).color,
                        getComputedStyle(el.querySelector('.activity-failed')).color]"""
        )
        self.assertNotEqual(line_colour, failed_colour, "only the count is red, the line stays muted")

    def test_a_result_logged_before_exec_previews_replays_as_output_with_its_exit_code(self):
        card = self.card("make check")
        self.assertIn("Failed (exit 1)", self.header(card))
        out = self.output(card)
        self.assertEqual(out.strip().splitlines(), ["checking", "make: *** [check] Error 1"])

    def test_escapes_other_than_colour_vanish_and_a_redrawn_line_keeps_its_last_draw(self):
        card = self.card("npm install")
        out = self.output(card)
        self.assertEqual(
            out.strip().splitlines(),
            ["progress 100%", "deprecated inflight@1.0.6", "added 12 packages"],
        )
        self.assertNotIn("Failed", self.header(card))

    def test_ansi_red_and_green_render_as_colour_tokens(self):
        card = self.card("cargo build --color=always")
        classes = card.evaluate(
            """(el) => [...el.querySelectorAll('.exec-output span')]
                 .map((s) => s.className + ':' + s.textContent.trim())"""
        )
        self.assertIn("ansi-bold ansi-green:Compiling", classes)
        self.assertIn("ansi-bold ansi-yellow:warning", classes)

    def test_a_256_colour_red_renders_as_the_same_red_token(self):
        classes = self.card("npm install").evaluate(
            """(el) => [...el.querySelectorAll('.exec-output span')]
                 .map((s) => s.className + ':' + s.textContent.trim())"""
        )
        self.assertIn("ansi-red:deprecated", classes)

    def test_an_unterminated_osc_never_swallows_the_lines_after_it(self):
        card = self.card("ls --hyperlink=always")
        rows = [row.rstrip() for row in self.output(card).strip().splitlines()]
        self.assertEqual(rows, ["unterminated", "next line", "third"])

    def test_the_toggle_is_a_sans_control_and_the_name_reads_at_prose_size(self):
        card = self.card("cargo test -p omnix retry")
        font = self.toggle(card).evaluate("(el) => getComputedStyle(el).fontFamily")
        self.assertNotIn("Mono", font)
        size = card.evaluate("(el) => getComputedStyle(el.querySelector('.tool-card-name')).fontSize")
        self.assertEqual(size, "15px", "the tool name is drawn at the prose size")


    def test_output_that_is_json_shows_whole_and_never_fails(self):
        card = self.card("cat package.json")
        self.assertIn('"name": "omnix-desktop"', self.output(card))
        self.assertNotIn("Failed", self.header(card))
        card = self.card("cat ci-result.json")
        self.assertIn('{"exit_code": 3, "ok": true}', self.output(card))
        self.assertNotIn("Failed", self.header(card), "a payload's exit_code is not the call's")

    def test_a_bridged_run_command_reads_its_text_blocks(self):
        card = self.card("cargo fmt --check")
        self.assertIn("Failed (exit 1)", self.header(card))
        out = self.output(card)
        self.assertIn("Diff in src/main.rs", out)
        self.assertNotIn("[object Object]", out)
        self.assertNotIn("Exit code", out, "the lead moved into the header")

    def test_a_search_with_no_match_is_muted_not_failed(self):
        card = self.card("rg needle src")
        header = self.header(card)
        self.assertNotIn("Failed", header)
        self.assertIn("exit 1", header)
        self.assertNotIn("(exit 1)", header, "a muted code needs no brackets")
        self.assertEqual(card.locator(".tool-card-failed").count(), 0)
        self.assertEqual(self.output(card).strip(), "No output")

    def test_a_command_with_no_output_says_so_in_sans_outside_the_output(self):
        card = self.card("mkdir build")
        self.assertEqual(self.output(card).strip(), "No output")
        note = card.locator(".exec-note")
        self.assertEqual(note.count(), 1)
        font = note.evaluate("(n) => getComputedStyle(n).fontFamily.toLowerCase()")
        self.assertNotIn("mono", font)
        self.assertEqual(card.locator(".exec-output pre").count(), 0, "no output box")

    def test_a_success_keeps_its_own_exit_code_line(self):
        card = self.card("./harness --child")
        self.assertEqual(self.output(card).strip().splitlines(), ["Exit code 5", "child reported"])
        self.assertNotIn("exit", self.header(card).lower())

    def test_headers_read_words_not_internal_names(self):
        names = self.page.locator(".tool-card-name").all_inner_texts()
        for raw in ("run_command", "command_execution", "mcp__omnix__run_command"):
            self.assertNotIn(raw, names)
        self.assertIn("Shell", names)
        self.assertIn("via Codex", self.header(self.card("npm run lint")))

    def test_a_long_single_line_previews_as_ten_rows(self):
        card = self.card("cat dist/app.min.js")
        self.assertLess(len(self.output(card)), 6000, "folded, not a wall of text")
        self.assertEqual(self.toggle(card).count(), 1)
        self.assertRegex(self.toggle(card).inner_text(), r"^… \+\d+ lines$",
                         "wrapped rows count as lines, as Codex counts them")

    def test_short_durations_read_in_milliseconds(self):
        self.assertIn("80ms", self.header(self.card("nosuchcmd --version")))

    def test_output_is_drawn_in_secondary_ink_under_prose(self):
        # In the Claude desktop app at 1:1: output and the header's name share one ink, a step
        # quieter than the prose ink.
        card = self.card("git status --short")
        output, name, prose = card.evaluate(
            """(el) => {
                const probe = document.createElement('div');
                probe.style.color = 'var(--ink)';
                document.body.append(probe);
                const prose = getComputedStyle(probe).color;
                probe.remove();
                return [getComputedStyle(el.querySelector('.exec-output pre')).color,
                        getComputedStyle(el.querySelector('.tool-card-name')).color, prose];
            }"""
        )
        self.assertEqual(output, name)
        self.assertNotEqual(output, prose)

    def test_a_truncated_failure_counts_what_it_hides_without_its_lead(self):
        card = self.card("seq 1 5000; exit 1")
        self.assertIn("Failed (exit 1)", self.header(card))
        rows = self.output(card).splitlines()
        self.assertEqual(rows[0], "1", "the lead moved into the header")
        toggle = self.toggle(card)
        # 1599 kept head rows and 1600 tail rows, ten shown, 1801 dropped:
        # 4990 hidden of 5000.
        self.assertEqual(toggle.inner_text().strip(), "… +4990 lines")

    def test_meta_in_the_header_is_sans_never_mono(self):
        card = self.card("nosuchcmd --version")
        fonts = card.evaluate(
            """(el) => ['.tool-card-name', '.tool-card-failed', '.elapsed']
                 .map((s) => getComputedStyle(el.querySelector(s)).fontFamily)"""
        )
        self.assertEqual(len(set(fonts)), 1, fonts)
        self.assertNotIn("Mono", fonts[0])

    def test_a_failed_card_keeps_the_quiet_frame(self):
        failed = self.card("nosuchcmd --version").evaluate("(el) => getComputedStyle(el).borderTopColor")
        passed = self.card("git status --short").evaluate("(el) => getComputedStyle(el).borderTopColor")
        self.assertEqual(failed, passed, "the red header word carries the state")

    def test_the_preview_is_ten_rows_on_screen_at_any_width(self):
        for width in (1200, 800):
            page = self.browser.new_page(viewport={"width": width, "height": 900})
            try:
                page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
                page.click(f"[data-id='{SID}']", timeout=5000)
                page.click(".activity-summary-line", timeout=5000)
                card = page.locator(".tool-card").filter(
                    has=page.locator(".command-block", has_text="cat dist/app.min.js")
                )
                page.wait_for_function(
                    """() => [...document.querySelectorAll('.exec-output')].every((w) => w.isConnected)"""
                )
                page.wait_for_timeout(200)
                rows = card.evaluate(
                    """(el) => [...el.querySelectorAll('.exec-output > pre')].map((pre) => {
                        const one = document.createElement('pre');
                        one.textContent = 'x';
                        pre.after(one);
                        const row = one.getBoundingClientRect().height;
                        one.remove();
                        return Math.round(pre.getBoundingClientRect().height / row);
                    })"""
                )
                self.assertEqual(rows, [5, 5], f"head and tail at {width}px")
            finally:
                page.close()

    def test_escapes_with_intermediates_and_keypad_modes_vanish_whole(self):
        # `tput sgr0` under xterm is ESC ( B then ESC [ m; DECSC and DECRC
        # are ESC 7 and ESC 8; keypad mode is ESC = and ESC >.
        card = self.card("sh ./colors.sh")
        self.assertEqual(self.output(card).strip().splitlines(), ["red after", "saved", "keypad", "AB"])
        classes = card.evaluate(
            """(el) => [...el.querySelectorAll('.exec-output span')]
                 .map((s) => s.className + ':' + s.textContent)"""
        )
        self.assertIn("ansi-bold ansi-red:B", classes, "a colon-form colour is not a reset")

    def spans(self, command):
        """The command box's highlighted spans as (class, text, parent class)."""
        return self.card(command).evaluate(
            """(el) => [...el.querySelectorAll('.command-block span')]
                 .map((s) => [s.className, s.textContent, s.parentElement.className])"""
        )

    def test_a_quoted_script_is_one_string(self):
        self.assertIn(["tok-string", '"seq -f \'line %g\' 1 5000"', ""], self.spans("seq -f 'line %g' 1 5000"))
        self.assertIn(["tok-string", '"seq 1 5000; exit 1"', ""], self.spans("seq 1 5000; exit 1"))

    def test_the_command_box_reads_8png_colours(self):
        spans = self.spans("git worktree add")
        keywords = [text for cls, text, _ in spans if cls == "tok-keyword"]
        self.assertEqual(keywords, ["git", "git", "wc", "head", "ls", "ls"], "every stage's command word")
        self.assertNotIn("WT", "".join(text for cls, text, _ in spans if cls == "tok-keyword"))
        self.assertIn(["tok-string", '"/c/work/wt/ui-pass"', ""], spans, "the assigned value is a string")
        self.assertIn(["tok-var", "$WT", "tok-string"], spans, "a variable inside quotes stays orange")
        self.assertIn(["tok-var", "$USERPROFILE", "tok-string"], spans)
        self.assertIn(["tok-var", "$HOME", ""], spans)

    def test_a_failed_tool_that_is_not_a_command_says_failed(self):
        card = self.card_by_chip("missing.rs")
        header = self.header(card)
        self.assertIn("Failed", header)
        colour, danger = card.evaluate(
            """(el) => {
                const probe = document.createElement('div');
                probe.style.color = 'var(--danger)';
                document.body.append(probe);
                const danger = getComputedStyle(probe).color;
                probe.remove();
                return [getComputedStyle(el.querySelector('.tool-card-failed')).color, danger];
            }"""
        )
        self.assertEqual(colour, danger, "the failure word is red")

    def card_by_chip(self, text):
        cards = self.page.locator(".tool-card").filter(has_text=text)
        self.assertEqual(cards.count(), 1, f"one card for {text!r}")
        return cards.first

    def test_batched_bridged_commands_fold_to_one_card_each(self):
        clippy = self.page.locator(".tool-card").filter(
            has=self.page.locator(".command-block", has_text="cargo clippy")
        )
        doc = self.page.locator(".tool-card").filter(has=self.page.locator(".command-block", has_text="cargo doc"))
        self.assertEqual(clippy.count(), 1)
        self.assertEqual(doc.count(), 1)
        self.assertIn("Failed (exit 1)", self.header(clippy.first))
        self.assertNotIn("Failed", self.header(doc.first))

    def test_the_toggle_names_the_output_it_controls(self):
        card = self.card("cargo test -p omnix retry")
        controlled = self.toggle(card).evaluate(
            "(b) => document.getElementById(b.getAttribute('aria-controls'))?.classList.contains('exec-output')"
        )
        self.assertTrue(controlled)

    def test_the_command_and_its_output_share_one_size(self):
        sizes = self.card("git status --short").evaluate(
            """(el) => ['.command-block pre', '.exec-output pre']
                 .map((s) => getComputedStyle(el.querySelector(s)).fontSize)"""
        )
        self.assertEqual(sizes[0], sizes[1])

    def test_the_toggle_keeps_focus_and_folds_back_from_the_keyboard(self):
        card = self.card("cargo test -p omnix retry")
        toggle = self.toggle(card)
        toggle.focus()
        self.page.keyboard.press("Enter")
        focused = self.page.evaluate("() => document.activeElement.textContent")
        self.assertEqual(focused, "Show less", "focus stays on the toggle")
        self.page.keyboard.press("Enter")
        focused = self.page.evaluate("() => document.activeElement.textContent")
        self.assertEqual(focused, "… +2 lines", "folded back, focus still on it")
        self.assertNotIn("case_06", self.output(card))

    def test_blank_rows_at_the_preview_edges_still_draw(self):
        card = self.card("sh ./groups.sh")
        rows = card.evaluate(
            """(el) => [...el.querySelectorAll('.exec-output > pre')].map((pre) => {
                const one = document.createElement('pre');
                one.textContent = 'x';
                pre.after(one);
                const row = one.getBoundingClientRect().height;
                one.remove();
                return Math.round(pre.getBoundingClientRect().height / row);
            })"""
        )
        self.assertEqual(rows, [5, 5], "a blank fifth row and a blank last row are rows")
        self.assertEqual(self.toggle(card).inner_text().strip(), "… +2 lines")

    def test_a_bridged_command_from_before_exec_previews_replays_as_output(self):
        card = self.card("make lint")
        self.assertIn("Failed (exit 2)", self.header(card))
        self.assertEqual(self.output(card).strip().splitlines(), ["linting", "make: *** [lint] Error 2"])
        self.assertNotIn("via", self.header(card), "Omnix ran it through its bridge")

    def test_a_denied_command_reads_denied_not_failed(self):
        for command in ("rm -rf target", "rm -rf build"):
            card = self.card(command)
            header = self.header(card)
            self.assertIn("Denied", header, command)
            self.assertEqual(card.locator(".tool-card-failed").count(), 0, command)
            self.assertNotIn("denied by the operator", card.inner_text(), "no reason drawn as output")
            self.assertEqual(card.locator(".exec-output").count(), 0, command)
        # The denial reads once, in its streak's line, never as the tool's key.
        lines = self.page.locator(".activity-summary-line").all_inner_texts()
        self.assertTrue(any("denied" in line.lower() for line in lines), lines)
        self.assertFalse([line for line in lines if "run_command" in line], lines)

    def test_read_and_grep_output_share_the_exec_treatment(self):
        card = self.card_by_chip("missing.rs")
        self.assertEqual(card.locator(".exec-output").count(), 1)

    def test_a_running_command_names_what_runs_never_run_command(self):
        page = self.browser.new_page(viewport={"width": 1600, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click("[data-id='exec-card-running']", timeout=5000)
            line = page.locator(".activity-summary-line").first
            line.wait_for(timeout=5000)
            # One ellipsis character, as every other cut in the UI, never three dots.
            self.assertIn("Running cargo build --release…", line.inner_text())
            self.assertNotIn("run_command", line.inner_text())
            line.click()
            header = page.locator(".tool-card-header").first.inner_text()
            self.assertRegex(header, r"Running \d+")
            page.click(f"[data-id='{SID}']", timeout=5000)
            page.wait_for_timeout(300)
            rail = page.locator(".bg-card-activity").all_inner_texts()
            self.assertTrue(rail, "the running session shows in the rail")
            self.assertNotIn("run_command", " ".join(rail))
        finally:
            page.close()

    # --- more exec card cases ---

    def drive(self, script):
        """Feeds log items to a fresh Transcript in the page and returns
        what `script` reads back; `t` and `host` are in scope."""
        return self.page.evaluate(
            """async (script) => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
              try {
                return await (new Function('t', 'host', 'sleep', 'return (async () => {' + script + '})()'))(t, host, sleep);
              } finally {
                host.remove();
              }
            }""",
            script,
        )

    def test_an_aborted_turn_settles_an_open_exec_card_and_an_open_agent_group(self):
        # settlePendingCalls is the one settle path for cards: the exec card
        # reads Interrupted with no duration, and the agent group still
        # closes as Interrupted, never Failed.
        got = self.drive(
            """
            t.apply('user', { text: 'Go.' });
            t.apply('tool.call', { id: 'x1', name: 'run_command', input: { command: ['cargo', 'test'] }, ts: 1000 });
            t.apply('tool.call', { id: 'g1', name: 'Agent', input: { description: 'Scout', prompt: 'look' }, ts: 1000 });
            t.apply('turn.done', { stop: { type: 'other', reason: 'aborted' }, ts: 5 });
            const card = host.querySelector('.tool-card');
            return {
              exits: [...card.querySelectorAll('.tool-card-exit')].map((e) => e.textContent),
              elapsed: card.querySelector('.elapsed').textContent,
              group: host.querySelector('.agent-group-status').textContent,
              groupDone: host.querySelector('.agent-group').classList.contains('is-done'),
              groupFailed: host.querySelector('.agent-group').classList.contains('is-failed'),
            };
            """
        )
        self.assertEqual(got["exits"], ["Interrupted"], got)
        self.assertEqual(got["elapsed"], "", got)
        self.assertEqual(got["group"], "Interrupted", got)
        self.assertTrue(got["groupDone"], got)
        self.assertFalse(got["groupFailed"], got)

    def test_a_codex_item_closed_by_omnix_reads_as_a_note_not_output(self):
        # codex died before item.completed: the server closes the item with
        # its own reason as a plain string, which is not the command's
        # output and must not sit in the mono output box.
        got = self.drive(
            """
            t.apply('user', { text: 'Lint it.' });
            t.apply('tool.call', { id: 'item_7', name: 'command_execution', delegated: true,
              input: { id: 'item_7', type: 'command_execution', command: 'npm run lint', status: 'in_progress' }, ts: 1000 });
            t.apply('tool.result', { id: 'item_7', delegated: true, is_error: true,
              content: 'Codex stopped before this item completed (exit code 3)', closed: 'exited', ts: 1500 });
            const note = host.querySelector('.tool-card-result .exec-note');
            return {
              note: note?.textContent,
              font: note ? getComputedStyle(note).fontFamily.toLowerCase() : '',
              pres: host.querySelectorAll('.tool-card-result .exec-output pre').length,
              header: host.querySelector('.tool-card-header').textContent,
              summary: host.querySelector('.activity-summary-text')?.textContent,
            };
            """
        )
        self.assertEqual(got["note"], "Codex stopped before this item completed (exit code 3)", got)
        self.assertNotIn("mono", got["font"], got)
        self.assertEqual(got["pres"], 0, got)
        # The same event reads the same way whoever closed it: a muted
        # Interrupted, as settlePendingCalls writes at a turn's end.
        self.assertIn("Interrupted", got["header"], got)
        self.assertNotIn("Failed", got["header"], got)
        self.assertIn("Interrupted", got["summary"] or "", got)

    def test_the_closed_field_decides_a_close_not_the_words(self):
        # The server marks its own closes with `closed`; a delegated tool
        # whose own error text is `aborted` or a close reason is a failure.
        got = self.drive(
            """
            t.apply('user', { text: 'Go.' });
            const run = (id, result) => {
              t.apply('tool.call', { id, name: 'Bash', delegated: true, input: { command: 'x' }, ts: 1000 });
              t.apply('tool.result', { id, delegated: true, is_error: true, ts: 1500, ...result });
            };
            run('c1', { content: 'upstream went away', closed: 'lost' });
            run('c2', { content: 'aborted' });
            run('c3', { content: 'Codex stopped before this item completed (exit code 3)' });
            run('c4', { content: 'aborted', closed: 'aborted' });
            return [...host.querySelectorAll('.tool-card-header')].map((h) =>
              h.textContent.includes('Interrupted') ? 'I' : h.textContent.includes('Failed') ? 'F' : '?');
            """
        )
        self.assertEqual(got, ["I", "F", "F", "I"], got)

    def test_any_call_a_cli_left_unanswered_reads_interrupted_with_a_note(self):
        # Not only commands: a Codex file_change and a Claude Code Read the
        # server closed, one as aborted, read as interrupted with the
        # reason as a sans note, never Failed and never output.
        got = self.drive(
            """
            t.apply('user', { text: 'Edit and read.' });
            t.apply('tool.call', { id: 'item_8', name: 'file_change', delegated: true,
              input: { id: 'item_8', type: 'file_change', changes: [{ path: 'a.txt', kind: 'update' }] }, ts: 1000 });
            t.apply('tool.call', { id: 't9', name: 'Read', delegated: true, input: { file_path: 'b.txt' }, ts: 1000 });
            t.apply('tool.result', { id: 'item_8', delegated: true, is_error: true,
              content: 'Codex ended the turn before this item completed', closed: 'exited', ts: 1500 });
            t.apply('tool.result', { id: 't9', delegated: true, is_error: true, content: 'aborted', closed: 'aborted', ts: 1500 });
            const cards = [...host.querySelectorAll('.tool-card')];
            return {
              headers: cards.map((c) => c.querySelector('.tool-card-header').textContent),
              notes: cards.map((c) => c.querySelector('.exec-note')?.textContent ?? null),
              summary: host.querySelector('.activity-summary-text')?.textContent,
            };
            """
        )
        self.assertEqual(len(got["headers"]), 2, got)
        for header in got["headers"]:
            self.assertIn("Interrupted", header, got)
            self.assertNotIn("Failed", header, got)
        # A bare `aborted` repeats the header and the turn's notice: no note.
        self.assertEqual(got["notes"], ["Codex ended the turn before this item completed", None], got)
        self.assertNotIn("failed", got["summary"] or "", got)

    def test_every_claude_code_close_reason_reads_interrupted(self):
        # The three closes `claude_code.rs` writes, each with its `closed`
        # word; the reason is only shown, so a rewording changes no verdict.
        got = self.drive(
            """
            const reasons = [
              'Claude Code ended the turn before this call returned',
              'Claude Code stopped before this call returned (exit code 1)',
              'Claude Code was lost before this call returned: broken pipe',
            ];
            const closed = ['exited', 'exited', 'lost'];
            t.apply('user', { text: 'Run them.' });
            reasons.forEach((r, n) => {
              t.apply('tool.call', { id: `c${n}`, name: 'Bash', delegated: true, input: { command: 'make' }, ts: 1000 });
              t.apply('tool.result', { id: `c${n}`, delegated: true, is_error: true, content: r, closed: closed[n], ts: 1500 });
            });
            const cards = [...host.querySelectorAll('.tool-card')];
            return {
              reasons,
              headers: cards.map((c) => c.querySelector('.tool-card-header').textContent),
              notes: cards.map((c) => c.querySelector('.exec-note')?.textContent ?? null),
            };
            """
        )
        self.assertEqual(len(got["headers"]), 3, got)
        for header in got["headers"]:
            self.assertIn("Interrupted", header, got)
            self.assertNotIn("Failed", header, got)
        self.assertEqual(got["notes"], got["reasons"], got)

    def test_the_close_note_is_keyed_on_the_closed_field_not_the_words(self):
        # Only an `aborted` close drops its note; an `exited` close whose
        # reason happens to read `aborted` keeps it.
        got = self.drive(
            """
            t.apply('user', { text: 'Run them.' });
            t.apply('tool.call', { id: 'e1', name: 'Bash', delegated: true, input: { command: 'make' }, ts: 1000 });
            t.apply('tool.result', { id: 'e1', delegated: true, is_error: true, content: 'aborted', closed: 'exited', ts: 1500 });
            t.apply('tool.call', { id: 'a1', name: 'Bash', delegated: true, input: { command: 'make' }, ts: 1600 });
            t.apply('tool.result', { id: 'a1', delegated: true, is_error: true, content: 'Stopped by the user', closed: 'aborted', ts: 1700 });
            return [...host.querySelectorAll('.tool-card')].map((c) => c.querySelector('.exec-note')?.textContent ?? null);
            """
        )
        self.assertEqual(got, ["aborted", None], got)

    # Prose, an allowed call and its group, prose, a denied call with a note
    # and its group, prose: the flow the spacing tests below measure.
    FLOW = """
        const mid = (el) => { const r = document.createRange(); r.selectNodeContents(el); const b = r.getBoundingClientRect(); return b.top + b.height / 2; };
        const cmd = { command: ['rm', '-rf', 'build dir'] };
        t.apply('user', { text: 'Go.' });
        t.apply('text.delta', { text: 'Building first.' });
        t.apply('tool.call', { id: 'a1', name: 'run_command', input: { command: ['cargo', 'build'] }, ts: 1000 });
        t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: { command: ['cargo', 'build'] } });
        t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: false });
        t.apply('tool.result', { id: 'a1', is_error: false, exit_code: 0, content: 'ok', ts: 1500 });
        t.apply('text.delta', { text: 'Committed.' });
        t.apply('tool.call', { id: 'd1', name: 'run_command', input: cmd, ts: 1600 });
        t.apply('approval.needed', { approval_id: 'ap2', tool_call_id: 'd1', name: 'run_command', input: cmd });
        t.apply('decision', { tool_call_id: 'd1', name: 'run_command', allow: false, note: 'keep the build dir' });
        t.apply('tool.result', { id: 'd1', is_error: true, content: 'denied', ts: 1700 });
        t.apply('text.delta', { text: 'After.' });
        t.apply('turn.done', { stop: { type: 'end_turn' } });
    """

    def test_a_decision_line_steps_evenly_between_prose_and_its_group(self):
        # The Claude desktop app alternates 34 and 36 px middle to middle; the line sat 30.5
        # under prose and 38.5 over its group.
        got = self.drive(
            self.FLOW
            + """
            const deny = host.querySelector('.line.decision.is-denied');
            const para = [...host.querySelectorAll('.line.paragraph')].find((p) => p.textContent === 'Committed.');
            const line = deny.nextElementSibling.querySelector('.activity-summary-text');
            return { up: mid(deny) - mid(para), down: mid(line) - mid(deny) };
            """
        )
        self.assertLessEqual(abs(got["up"] - got["down"]), 2, got)
        self.assertLessEqual(abs(got["up"] - 34), 3, got)

    def test_a_denial_note_follows_its_chip_with_no_gap(self):
        got = self.drive(
            self.FLOW
            + """
            const code = host.querySelector('.line.decision.is-denied code');
            const r = document.createRange();
            r.setStart(code.nextSibling, 0);
            r.setEnd(code.nextSibling, 1);
            return { text: code.nextSibling.textContent, gap: r.getBoundingClientRect().left - code.getBoundingClientRect().right };
            """
        )
        self.assertEqual(got["text"], ': "keep the build dir"', got)
        self.assertLess(abs(got["gap"]), 1, got)

    def test_an_open_card_sits_as_far_above_prose_as_the_reference(self):
        # The Claude desktop app sits about 27 to 31 px from a card's bottom edge
        # to the next line's middle; the line's own margin left 19.
        got = self.drive(
            self.FLOW
            + """
            host.querySelectorAll('.activity-summary-line').forEach((l) => l.click());
            await sleep(50);
            const card = host.querySelector('.line.tool-card');
            const next = [...host.querySelectorAll('.line.paragraph')].find((p) => p.textContent === 'Committed.');
            return mid(next) - card.getBoundingClientRect().bottom;
            """
        )
        self.assertGreaterEqual(got, 25, got)
        self.assertLessEqual(got, 33, got)

    def test_an_own_tool_error_in_a_close_reasons_words_still_fails(self):
        # Only a result the server marked `closed` is a close; an own tool
        # failing with the same text is a failure. (The server's own Stop
        # result, as `docs/omnix.md` 4.10 describes an abort, carries `closed` set to aborted for
        # any call, so it reads Interrupted even on an own tool.)
        got = self.drive(
            """
            t.apply('user', { text: 'Read it.' });
            t.apply('tool.call', { id: 'o1', name: 'read_file', input: { path: 'a.txt' }, ts: 1000 });
            t.apply('tool.result', { id: 'o1', is_error: true,
              content: 'Claude Code ended the turn before this call returned', ts: 1500 });
            t.apply('tool.call', { id: 'o2', name: 'run_command', input: { command: ['sh', 'x'] }, ts: 1600 });
            t.apply('tool.result', { id: 'o2', is_error: true, exit_code: 1,
              content: 'Codex stopped before this item completed (exit code 1)', ts: 1700 });
            return [...host.querySelectorAll('.tool-card-header')].map((h) => h.textContent);
            """
        )
        self.assertEqual(len(got), 2, got)
        for header in got:
            self.assertIn("Failed", header, got)
            self.assertNotIn("Interrupted", header, got)

    def test_a_killed_codex_item_reads_interrupted_once_with_no_contract_word(self):
        page = self.browser.new_page(viewport={"width": 1600, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click("[data-id='exec-card-aborted']", timeout=5000)
            line = page.locator(".activity-summary-line").first
            line.wait_for(timeout=5000)
            line.click()
            card = page.locator(".tool-card").first
            self.assertIn("Interrupted", card.locator(".tool-card-header").inner_text())
            self.assertEqual(card.locator(".exec-note").count(), 0)
            self.assertNotIn("aborted", card.inner_text())
        finally:
            page.close()

    def test_a_tool_group_sits_as_far_under_prose_as_prose_under_it(self):
        # The Claude desktop app steps from words to a summary line as evenly as from the
        # line to the next words, about 32 px top to top; the
        # copy row drawn inside the turn made the first step 54.
        got = self.drive(
            """
            t.apply('user', { text: 'Run the gate.' });
            t.apply('text.delta', { text: 'While the gate runs, here is the plan.' });
            t.apply('tool.call', { id: 'c1', name: 'run_command', input: { command: ['cargo', 'test'] }, ts: 1000 });
            t.apply('tool.result', { id: 'c1', is_error: false, exit_code: 0, content: 'ok', ts: 1500 });
            t.apply('text.delta', { text: 'Committed.' });
            t.apply('turn.done', { stop: { type: 'end_turn' } });
            const text = (el) => { const r = document.createRange(); r.selectNodeContents(el); return r.getBoundingClientRect(); };
            const prose = [...host.querySelectorAll('.line.paragraph')].map(text);
            const line = text(host.querySelector('.activity-summary-text'));
            const rows = [...host.querySelectorAll('.assistant-actions')].map((r) => getComputedStyle(r).display);
            return { down: Math.round(line.top - prose[0].top), up: Math.round(prose[1].top - line.top), rows };
            """
        )
        self.assertLessEqual(abs(got["down"] - got["up"]), 3, got)
        self.assertGreaterEqual(got["down"], 28, got)
        self.assertLessEqual(got["down"], 36, got)
        # The copy row under the turn's last words stays.
        self.assertEqual(got["rows"], ["none", "flex"], got)

    def test_prose_sits_as_far_above_an_allow_line_as_above_a_streak_line(self):
        # The allow line sits above the call it allowed, so it follows prose
        # directly; it kept the paragraph's and the copy row's full gaps, 46
        # px of blank where a streak line under the same prose has 26.
        got = self.drive(
            """
            const gap = (follow) => {
              host.innerHTML = '';
              t.resetSession();
              t.apply('user', { text: 'Commit it.' });
              t.apply('text.delta', { text: 'Committing the fix.' });
              follow();
              const text = (el) => { const r = document.createRange(); r.selectNodeContents(el); return r.getBoundingClientRect(); };
              const prose = text(host.querySelector('.line.paragraph'));
              const next = host.querySelector('.line.decision') ?? host.querySelector('.activity-summary-text');
              return Math.round(text(next).top - prose.top);
            };
            const cmd = { command: ['git', 'commit', '-m', 'fix'] };
            return {
              decision: gap(() => {
                t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
                t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
                t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: false });
              }),
              streak: gap(() => {
                t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
                t.apply('tool.result', { id: 'a1', is_error: false, exit_code: 0, content: 'ok', ts: 1500 });
              }),
            };
            """
        )
        self.assertLessEqual(abs(got["decision"] - got["streak"]), 1, got)

    def test_a_decision_on_a_streak_newer_items_closed_lands_at_the_end(self):
        # Above its group only while that group is still the open streak:
        # once prose has closed it, the line goes under the prose, in time
        # order, never above newer content.
        got = self.drive(
            """
            const cmd = { command: ['rm', '-rf', 'build'] };
            t.apply('user', { text: 'Clean.' });
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
            t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
            t.apply('text.delta', { text: 'Meanwhile, the plan.' });
            t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: false });
            const kinds = [...host.querySelectorAll('.line.decision, .activity-summary, .line.paragraph')]
              .map((e) => e.classList.contains('decision') ? 'D' : e.classList.contains('paragraph') ? 'P' : 'G');
            return kinds;
            """
        )
        self.assertEqual(got, ["G", "P", "D"], got)

    def test_the_summary_chevron_is_full_size_and_centred_on_the_x_height(self):
        # The Claude desktop app's `>` stands as tall as the x-height and centres on it; a
        # font's `›` sat small and near the baseline.
        got = self.drive(
            """
            t.apply('user', { text: 'go' });
            t.apply('tool.call', { id: 'a', name: 'run_command', input: { command: ['ls'] }, ts: 1 });
            t.apply('tool.result', { id: 'a', is_error: false, exit_code: 0, content: 'x', ts: 2 });
            const line = host.querySelector('.activity-summary-line');
            const mark = line.querySelector('.chevron path').getBoundingClientRect();
            const probe = document.createElement('span');
            probe.style.cssText = 'display:inline-block;width:1px;height:1ex;vertical-align:baseline';
            line.querySelector('.activity-summary-text').appendChild(probe);
            const ex = probe.getBoundingClientRect();
            return { mid: (mark.top + mark.bottom) / 2 - (ex.top + ex.bottom) / 2, tall: mark.height - ex.height };
            """
        )
        self.assertLessEqual(abs(got["mid"]), 1, got)
        self.assertGreaterEqual(got["tall"], 0, got)

    def test_the_approval_command_is_coloured_like_the_tool_cards(self):
        # The approval card drew `rm -rf "build dir"` in plain ink while the
        # tool card above it coloured the same command.
        got = self.page.evaluate(
            """async () => {
              const { ApprovalCard } = await import('./js/approval.js');
              const bodyEl = document.createElement('div');
              ApprovalCard.prototype.renderBody.call({ bodyEl }, 'run_command', { command: ['rm', '-rf', 'build dir'] });
              return {
                text: bodyEl.textContent,
                verb: bodyEl.querySelector('.tok-keyword')?.textContent,
                string: bodyEl.querySelector('.tok-string')?.textContent,
              };
            }"""
        )
        self.assertEqual(got, {"text": '$ rm -rf "build dir"', "verb": "rm", "string": '"build dir"'})

    def layout(self, items):
        """Feeds `items` to a Transcript, then replays them after a reset as
        a session select does; returns both layouts, each top-level line as
        D (decision line) or G<cards> (a group and its card count)."""
        return self.drive(
            """
            const items = %s;
            const shape = () => [...host.children].flatMap((n) =>
              n.classList.contains('decision') ? ['D']
              : n.classList.contains('activity-summary') ? ['G' + n.querySelectorAll('.tool-card').length]
              : []);
            for (const [type, data] of items) t.apply(type, data);
            const live = shape();
            host.innerHTML = "";
            t.resetSession();
            for (const [type, data] of items) t.apply(type, data);
            return { live, replay: shape() };
            """
            % json.dumps(items)
        )

    @staticmethod
    def ask(call_id, command, allow, remember=False, ts=1000):
        """One command call parked on its approval and decided."""
        call = {"command": command}
        return [
            ["tool.call", {"id": call_id, "name": "run_command", "input": call, "ts": ts}],
            ["approval.needed", {"approval_id": "ap-" + call_id, "tool_call_id": call_id, "name": "run_command", "input": call}],
            ["decision", {"tool_call_id": call_id, "name": "run_command", "allow": allow, "remember": remember}],
        ]

    @staticmethod
    def ran(call_id, command, ts=500):
        """One command call that ran and finished."""
        return [
            ["tool.call", {"id": call_id, "name": "run_command", "input": {"command": command}, "ts": ts}],
            ["tool.result", {"id": call_id, "is_error": False, "exit_code": 0, "content": "ok", "ts": ts + 100}],
        ]

    def test_a_lone_allow_reads_before_the_command_it_allowed(self):
        # The line sat under the group that ran the command, so the
        # transcript read "Ran a command" and only then the approval that
        # came first. Codex writes the approval before the exec cell.
        items = [
            ["user", {"text": "Commit it."}],
            *self.ask("a1", ["git", "commit", "-m", "fix: done"], True),
            ["tool.result", {"id": "a1", "is_error": False, "exit_code": 0, "content": "[main 1a2b3c] fix: done", "ts": 1500}],
            *self.ran("a2", ["git", "log", "-1"], ts=2000),
        ]
        got = self.layout(items)
        self.assertEqual(got["live"], ["D", "G2"], got)
        self.assertEqual(got["replay"], got["live"], got)

    def test_an_allow_mid_streak_keeps_the_streak_whole_under_its_line(self):
        # The allow cut one run of three commands in two, "Ran a command",
        # the line, "Ran 2 commands"; the Claude desktop app reads the three as one line.
        items = [
            ["user", {"text": "Build, commit, then log."}],
            *self.ran("a0", ["cargo", "build"]),
            *self.ask("a1", ["git", "commit", "-m", "fix: done"], True),
            ["tool.result", {"id": "a1", "is_error": False, "exit_code": 0, "content": "ok", "ts": 1500}],
            *self.ran("a2", ["git", "log", "-1"], ts=2000),
        ]
        got = self.layout(items)
        self.assertEqual(got["live"], ["D", "G3"], got)
        self.assertEqual(got["replay"], got["live"], got)
        got = self.drive(
            """
            for (const [type, data] of %s) t.apply(type, data);
            return {
              groups: [...host.querySelectorAll('.activity-summary')].map((g) => [
                g.querySelectorAll('.tool-card').length,
                g.querySelector('.activity-summary-text').textContent,
              ]),
              linesInOrder: t.lines.filter((l) => ['decision', 'activity-summary'].includes(l.kind)).map((l) => l.kind),
            };
            """
            % json.dumps(items)
        )
        self.assertEqual(got["groups"], [[3, "Ran 3 commands"]], got)
        self.assertEqual(got["linesInOrder"], ["decision", "activity-summary"], got)

    def test_an_allow_on_a_read_mid_run_leaves_the_run_and_its_group_whole(self):
        # An allow on a Read in the middle of a run of reads, with id-less
        # commands around it: one group, every card counted once.
        got = self.drive(
            """
            const read = (id, file) => {
              t.apply('tool.call', { id, name: 'Read', delegated: true, input: { file_path: file }, ts: 1000 });
            };
            const done = (id) => t.apply('tool.result', { id, delegated: true, is_error: false, content: 'x', ts: 1500 });
            const bare = (cmd) => t.apply('tool.call', { name: 'run_command', input: { command: [cmd] }, ts: 1000 });
            t.apply('user', { text: 'Read them.' });
            read('r1', 'a.rs');
            read('r2', '.env');
            read('r3', 'c.rs');
            done('r1');
            done('r3');
            bare('ls');
            t.apply('approval.needed', { approval_id: 'ap', tool_call_id: 'r2', name: 'Read', input: { file_path: '.env' } });
            t.apply('decision', { tool_call_id: 'r2', name: 'Read', allow: true, remember: false });
            done('r2');
            bare('pwd');
            bare('whoami');
            return {
              groups: [...host.querySelectorAll('.activity-summary')].map((g) => g.querySelector('.activity-summary-text').textContent),
              before: host.querySelector('.line.decision')?.nextElementSibling?.classList.contains('activity-summary'),
            };
            """
        )
        self.assertEqual(got["groups"], ["Read 3 files, ran 3 commands"], got)
        self.assertTrue(got["before"], got)

    def test_a_streak_line_sets_its_command_as_the_decision_line_does(self):
        # One command, one treatment: the decision line's chip, on the
        # waiting, running and interrupted streak lines too.
        got = self.drive(
            """
            const chip = () => {
              const code = host.querySelector('.activity-summary-text code');
              if (!code) return null;
              const c = getComputedStyle(code);
              return [code.textContent, c.fontFamily.toLowerCase().includes('mono'), c.fontSize, c.borderTopWidth];
            };
            const out = {};
            const cmd = { command: ['rm', '-rf', 'build'] };
            t.apply('user', { text: 'Clean.' });
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
            out.running = chip();
            t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
            out.waiting = chip();
            t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: false });
            t.apply('turn.done', { stop: { reason: 'aborted' } });
            out.interrupted = chip();
            out.text = host.querySelector('.activity-summary-text').textContent;
            const d = getComputedStyle(host.querySelector('.line.decision code'));
            out.decision = ['rm -rf build', d.fontFamily.toLowerCase().includes('mono'), d.fontSize, d.borderTopWidth];
            return out;
            """
        )
        for key in ("running", "waiting", "interrupted"):
            self.assertEqual(got[key], got["decision"], got)
        self.assertEqual(got["text"], "Interrupted while running rm -rf build", got)

    def test_a_waiting_streak_still_counts_what_already_ran(self):
        got = self.drive(
            """
            t.apply('user', { text: 'Build, then clean.' });
            t.apply('tool.call', { id: 'a0', name: 'run_command', input: { command: ['ls'] }, ts: 500 });
            t.apply('tool.result', { id: 'a0', is_error: false, exit_code: 0, content: 'src', ts: 600 });
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: { command: ['cargo', 'build'] }, ts: 700 });
            t.apply('tool.result', { id: 'a1', is_error: false, exit_code: 0, content: 'ok', ts: 800 });
            const cmd = { command: ['rm', '-rf', 'build'] };
            t.apply('tool.call', { id: 'a2', name: 'run_command', input: cmd, ts: 1000 });
            t.apply('approval.needed', { approval_id: 'ap', tool_call_id: 'a2', name: 'run_command', input: cmd });
            const text = host.querySelector('.activity-summary-text');
            return [text.textContent, text.querySelector('code')?.textContent];
            """
        )
        self.assertEqual(got, ["Ran 2 commands · waiting for approval: rm -rf build", "rm -rf build"], got)

    def test_a_denial_sits_above_its_group_as_an_allow_does(self):
        # Every decision line sits above its call's group, and the denied
        # call its line names leaves the group's words: no "1 denied".
        items = [
            ["user", {"text": "List, then clean."}],
            *self.ran("a0", ["ls"]),
            *self.ask("a1", ["rm", "-rf", "build"], False),
            ["tool.result", {"id": "a1", "is_error": True, "content": "denied", "ts": 1500}],
            *self.ran("a2", ["ls", "build"], ts=2000),
        ]
        got = self.layout(items)
        self.assertEqual(got["live"], ["D", "G3"], got)
        self.assertEqual(got["replay"], got["live"], got)
        got = self.drive(
            """
            for (const [type, data] of %s) t.apply(type, data);
            return host.querySelector('.activity-summary-text').textContent;
            """
            % json.dumps(items)
        )
        self.assertEqual(got, "Ran 2 commands", got)

    def test_an_allowed_line_is_sans_with_only_its_command_in_mono(self):
        # The sentence is sans with only the command in mono; the group the
        # allowed call starts is still running while its command runs.
        got = self.drive(
            """
            const cmd = { command: ['git', 'commit', '-m', 'fix: done'] };
            t.apply('user', { text: 'Clean and rebuild.' });
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
            t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
            t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: false });
            const running = host.querySelector('.activity-summary-line').textContent.trim();
            const spinner = !!host.querySelector('.activity-summary-line .activity-spinner');
            return {
              decisions: [...host.querySelectorAll('.line.decision')].map((n) => n.textContent.trim()),
              running,
              spinner,
              mono: [...host.querySelectorAll('.line')].filter((n) =>
                !n.classList.contains('activity-summary') && getComputedStyle(n).fontFamily.toLowerCase().includes('mono')).length,
            };
            """
        )
        self.assertEqual(got["decisions"], ['✔ Allowed running git commit -m "fix: done" this time'])
        self.assertTrue(got["running"].startswith('Running git commit'), got)
        self.assertTrue(got["spinner"], got)
        self.assertEqual(got["mono"], 0, "no mono line outside a card")

    def test_a_remembered_allow_mid_streak_sits_above_its_whole_group(self):
        # A standing rule changes every later call, so its record survives
        # a replay. The line sits above the group holding the decided call,
        # and the calls before and after it stay in that one group.
        got = self.drive(
            """
            const cmd = { command: ['cargo', 'test'] };
            t.apply('user', { text: 'Test it, then build twice.' });
            t.apply('tool.call', { id: 'a0', name: 'run_command', input: { command: ['ls'] }, ts: 500 });
            t.apply('tool.result', { id: 'a0', is_error: false, exit_code: 0, content: 'src', ts: 600 });
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
            t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
            t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: true, remember: true });
            t.apply('tool.result', { id: 'a1', is_error: false, exit_code: 0, content: 'ok', ts: 1500 });
            t.apply('tool.call', { id: 'a2', name: 'run_command', input: { command: ['cargo', 'build'] }, ts: 2000 });
            t.apply('tool.result', { id: 'a2', is_error: false, exit_code: 0, content: 'ok', ts: 2500 });
            t.apply('tool.call', { id: 'a3', name: 'run_command', input: { command: ['cargo', 'build', '--release'] }, ts: 3000 });
            const line = host.querySelector('.line.decision');
            const groups = [...host.querySelectorAll('.activity-summary')];
            return {
              decisions: [...host.querySelectorAll('.line.decision')].map((n) => n.textContent.trim()),
              groupCards: groups.map((g) => g.querySelectorAll('.tool-card').length),
              lineBeforeGroup: !!line && line.nextElementSibling === groups[0],
              cardOrder: [...(groups[0]?.querySelectorAll('.tool-card .command-block') ?? [])].map((c) => c.textContent.replace(/^[$] /, '').trim()),
              inLines: !!line && t.lines.some((l) => l.el === line),
              linesInOrder: t.lines.filter((l) => groups.includes(l.el) || l.el === line).map((l) => l.el === line ? 'D' : 'G'),
              lineFont: line ? getComputedStyle(line).fontFamily.toLowerCase() : '',
              codes: line ? [...line.querySelectorAll('code')].map((n) => [n.textContent, getComputedStyle(n).fontFamily.toLowerCase()]) : [],
              lineInk: line ? getComputedStyle(line).color : '',
              codeInk: line?.querySelector('code') ? getComputedStyle(line.querySelector('code')).color : '',
            };
            """
        )
        self.assertEqual(got["decisions"], ["✔ Allowed running cargo test for this session"], got)
        # The sentence is sans; only the command it names is mono, in the
        # line's own ink.
        self.assertNotIn("mono", got["lineFont"], got)
        self.assertEqual(len(got["codes"]), 1, got)
        self.assertEqual(got["codes"][0][0], "cargo test")
        self.assertIn("mono", got["codes"][0][1], got)
        self.assertEqual(got["codeInk"], got["lineInk"], got)
        # One group of four cards, in call order, under the line.
        self.assertEqual(got["groupCards"], [4], got)
        self.assertTrue(got["lineBeforeGroup"], got)
        self.assertEqual(got["cardOrder"], ["ls", "cargo test", "cargo build", "cargo build --release"], got)
        self.assertTrue(got["inLines"], got)
        self.assertEqual(got["linesInOrder"], ["D", "G"], got)

    def test_the_decision_line_matches_the_streak_line_above_it(self):
        # Both are flow lines: one size, one line height, one muted ink, and
        # the command chip takes the prose chip's step.
        got = self.drive(
            """
            t.apply('user', { text: 'go' });
            t.apply('tool.call', { id: 'a0', name: 'run_command', input: { command: ['ls'] }, ts: 500 });
            t.apply('tool.result', { id: 'a0', is_error: false, exit_code: 0, content: 'src', ts: 600 });
            const cmd = { command: ['rm', '-rf', 'build'] };
            t.apply('tool.call', { id: 'a1', name: 'run_command', input: cmd, ts: 1000 });
            t.apply('approval.needed', { approval_id: 'ap1', tool_call_id: 'a1', name: 'run_command', input: cmd });
            t.apply('decision', { tool_call_id: 'a1', name: 'run_command', allow: false, remember: false });
            t.apply('turn.done', { stop: { reason: 'aborted' } });
            const s = getComputedStyle(host.querySelector('.activity-summary-line'));
            const d = getComputedStyle(host.querySelector('.line.decision'));
            const code = host.querySelector('.line.decision code');
            const c = getComputedStyle(code);
            const notice = host.querySelector('.line.notice');
            const pick = (x) => [x.fontSize, x.lineHeight, x.color];
            const probe = document.createElement('div');
            probe.className = 'line paragraph';
            probe.innerHTML = 'a <code>b</code>';
            host.appendChild(probe);
            const words = code.previousSibling.textContent;
            return {
              summary: pick(s),
              decision: pick(d),
              notice: notice ? getComputedStyle(notice).fontSize : null,
              chip: c.fontSize,
              prose: getComputedStyle(probe.querySelector('code')).fontSize,
              margin: parseFloat(c.marginLeft),
              words,
            };
            """
        )
        self.assertEqual(got["decision"], got["summary"], got)
        if got["notice"] is not None:
            self.assertEqual(got["notice"], got["summary"][0], got)
        self.assertEqual(got["chip"], got["prose"], got)
        self.assertGreaterEqual(got["margin"], 2, got)

    def test_a_smaller_caps_banner_still_reads_as_the_servers_cut(self):
        # A run with output_cap_bytes 1024 keeps about 1 KiB around its
        # banner; a fixed 16 KiB threshold showed that banner raw.
        got = self.drive(
            """
            const head = Array.from({ length: 20 }, (_, i) => `head ${i}`).join(`\n`);
            const tail = Array.from({ length: 20 }, (_, i) => `tail ${i}`).join(`\n`);
            const banner = 'Warning: truncated output (original size: 90000 bytes, 7000 lines dropped)';
            t.apply('user', { text: 'Build.' });
            t.apply('tool.call', { id: 'c1', name: 'run_command', input: { command: ['make'] }, ts: 1000 });
            t.apply('tool.result', { id: 'c1', is_error: false, exit_code: 0, content: `${head}\n${banner}\n${tail}`, ts: 1500 });
            const out = host.querySelector('.exec-output');
            return { text: out.textContent, toggle: out.querySelector('button')?.textContent ?? '' };
            """
        )
        self.assertNotIn("Warning: truncated", got["text"], got)
        self.assertIn("7030", got["toggle"], got)

    def test_a_banner_the_command_printed_itself_stays_its_text(self):
        # `cat` of an older omnix log prints a banner line of its own. On
        # the output's edge it is never the server's (the server keeps a
        # head and a tail around its cut); inside a cut output, the banner
        # nearest the middle is the server's and the other stays text.
        got = self.drive(
            """
            const rows = (tag, n) => Array.from({ length: n }, (_, i) => `${tag} ${i}`).join(`\n`);
            const own = 'Warning: truncated output (original size: 90000 bytes, 400 lines dropped)';
            const cut = 'Warning: truncated output (original size: 95000 bytes, 7000 lines dropped)';
            const { renderExecOutput } = await import('./js/exec.js');
            const show = (text) => {
              const out = renderExecOutput(text);
              host.appendChild(out);
              out.querySelector('button')?.click();
              return { text: out.textContent, toggle: out.querySelector('button')?.textContent ?? '' };
            };
            const edge = show(`${own}\n${rows('line', 3)}`);
            const both = show(`${rows('top', 3)}\n${own}\n${rows('head', 14)}\n${cut}\n${rows('tail', 22)}`);
            return { edge, both };
            """
        )
        self.assertIn("400 lines dropped", got["edge"]["text"], got)
        self.assertNotIn("not kept", got["edge"]["text"], got)
        self.assertIn("7000 lines not kept", got["both"]["text"], got)
        self.assertIn("400 lines dropped", got["both"]["text"], got)

    def settled_after(self, closing_kind, closing_data):
        return self.drive(
            f"""
            t.apply('user', {{ text: 'Lint it.' }});
            t.apply('tool.call', {{ id: 'item_7', name: 'command_execution', delegated: true,
              input: {{ id: 'item_7', type: 'command_execution', command: 'npm run lint', status: 'in_progress' }}, ts: Date.now() - 3000 }});
            t.apply({closing_kind!r}, {closing_data});
            await sleep(1100);
            const header = () => host.querySelector('.tool-card-header').textContent.trim();
            const first = header();
            await sleep(1100);
            return {{
              first, second: header(),
              spinners: host.querySelectorAll('.activity-spinner').length,
              streak: host.querySelector('.activity-summary-line').textContent.trim(),
              output: host.querySelectorAll('.exec-output').length,
            }};
            """
        )

    def test_a_call_with_no_result_settles_when_its_turn_ends(self):
        # codex died before `item.completed`: the log holds the call, then
        # `turn.done`. The card stops ticking at once and says the call was
        # cut, as Claude Code's tool row reads once a turn is interrupted;
        # it invents no output.
        got = self.settled_after("turn.done", "{ stop: { type: 'other', reason: 'error' } }")
        self.assertNotIn("Running", got["first"], got)
        self.assertIn("Interrupted", got["first"], got)
        self.assertEqual(got["first"], got["second"], "no timer ticks on")
        self.assertEqual(got["spinners"], 0)
        self.assertFalse(got["streak"].startswith("Running"), got["streak"])
        self.assertEqual(got["output"], 0, "nothing is drawn as output")

    def test_a_turn_ended_on_an_error_says_so_once(self):
        # A turn.done with stop reason `error` and no `error` item showed
        # nothing but the muted card word; with an `error` item first, its
        # own notice is the only one, and both read in the error ink.
        got = self.drive(
            """
            const notices = () => [...host.querySelectorAll('.line.notice')].map((n) => n.textContent.trim());
            t.apply('user', { text: 'Lint it.' });
            t.apply('turn.done', { stop: { type: 'other', reason: 'error' } });
            const bare = notices();
            const ink = (n) => getComputedStyle(n).color;
            const bareInk = ink(host.querySelector('.line.notice'));
            t.apply('user', { text: 'Again.' });
            t.apply('error', { message: 'Codex stopped (exit code 3)' });
            t.apply('turn.done', { stop: { type: 'other', reason: 'error' } });
            const errorInk = ink([...host.querySelectorAll('.line.notice')].pop());
            return { bare, both: notices(), bareInk, errorInk };
            """
        )
        self.assertEqual(got["bare"], ["The turn ended with an error."], got)
        # Both error endings take the one error notice ink.
        self.assertEqual(got["bareInk"], got["errorInk"], got)
        self.assertEqual(got["both"], ["The turn ended with an error.", "Error: Codex stopped (exit code 3)"], got)

    def test_a_bridged_pair_with_no_result_settles_once(self):
        # The CLI's call and the bridge's own share one card and one state
        # under two ids; the cut names it once, as one interrupted call.
        got = self.drive(
            """
            const cmd = { command: ['npm', 'run', 'lint'] };
            t.apply('user', { text: 'Lint it.' });
            t.apply('tool.call', { id: 'toolu_1', name: 'mcp__omnix__run_command', delegated: true, input: cmd, ts: Date.now() });
            t.apply('tool.call', { id: 'c1', name: 'run_command', input: cmd, ts: Date.now() });
            t.apply('turn.done', { stop: { type: 'other', reason: 'error' } });
            return {
              cards: host.querySelectorAll('.tool-card').length,
              words: [...host.querySelectorAll('.tool-card-exit')].map((n) => n.textContent),
              streak: host.querySelector('.activity-summary-line').textContent.trim(),
            };
            """
        )
        self.assertEqual(got["cards"], 1, got)
        self.assertEqual(got["words"], ["Interrupted"], got)
        self.assertIn("Interrupted while running npm run lint", got["streak"])

    def test_a_call_with_no_result_settles_on_a_turn_error(self):
        got = self.settled_after("error", "{ message: 'Codex stopped before the turn finished (exit code 3)' }")
        self.assertNotIn("Running", got["first"], got)
        self.assertIn("Interrupted", got["first"], got)
        self.assertEqual(got["first"], got["second"], "no timer ticks on")
        self.assertEqual(got["spinners"], 0)
        self.assertFalse(got["streak"].startswith("Running"), got["streak"])

    def test_a_card_its_turn_settles_states_no_duration_either_way(self):
        # turn.done's ts is whole seconds: a call logged at .200 of that
        # second read -200 ms, clamped to "0ms", while an error, which
        # carries no ts, read nothing. Both cuts now read alike.
        got = self.drive(
            """
            const cut = (type, data) => {
              const box = document.createElement('div');
              host.appendChild(box);
              const u = new t.constructor(box, () => {});
              u.apply('user', { text: 'Build.' });
              u.apply('tool.call', { id: 'c1', name: 'run_command', input: { command: ['cargo', 'build'] }, ts: 1790589343200 });
              u.apply(type, data);
              return box.querySelector('.tool-card-header').textContent.trim();
            };
            return [
              cut('turn.done', { stop: { type: 'other', reason: 'error' }, ts: '1790589343' }),
              cut('error', { message: 'Codex stopped (exit code 3)' }),
            ];
            """
        )
        self.assertEqual(got[0], got[1], got)
        self.assertIn("Interrupted", got[0], got)
        self.assertIsNone(DURATION.search(got[0]), got)

    def test_a_call_stamped_on_one_end_only_states_no_duration(self):
        # On a replay: a copied call whose items carry no `ts`
        # drains both ends in the same instant, which read "0ms".
        got = self.drive(
            """
            const card = (call, result) => {
              const box = document.createElement('div');
              host.appendChild(box);
              const u = new t.constructor(box, () => {});
              u.apply('user', { text: 'Look.' });
              u.apply('tool.call', { id: 'c1', name: 'Grep', input: { pattern: 'x' }, ...call });
              u.apply('tool.result', { id: 'c1', name: 'Grep', is_error: false, content: 'a.rs:1:x', ...result });
              return box.querySelector('.tool-card-header .elapsed').textContent;
            };
            return [
              card({}, {}),
              card({ ts: 1000 }, {}),
              card({}, { ts: 1000 }),
              card({ ts: 1000 }, { ts: 1080 }),
            ];
            """
        )
        self.assertEqual(got, ["", "", "", "80ms"])

    def test_a_write_the_fork_closed_names_its_target_in_the_header(self):
        got = self.drive(
            """
            t.apply('user', { text: 'Fix it.' });
            t.apply('tool.call', { id: 'e1', name: 'Edit', input: { file_path: 'src/lib.rs', old_string: 'a', new_string: 'b' }, ts: 1000 });
            t.apply('tool.result', { id: 'e1', name: 'Edit', is_error: true, content: 'Not run: the session was forked before this call finished.', forked: 'not_run', ts: 1000 });
            const name = host.querySelector('.tool-card-name');
            const toggle = host.querySelector('.tool-card-toggle');
            return [name.textContent, toggle.textContent,
              host.querySelectorAll('.tool-card-path').length,
              toggle.lastElementChild.className];
            """
        )
        # The header names the one file, so the opened diff does not again,
        # and the toggle ends in the chevron every result toggle has.
        self.assertEqual(got, ["Edit src/lib.rs", "Show the attempted change", 0, "chevron"])

    def test_a_background_child_the_fork_copied_reports_to_the_source(self):
        got = self.drive(
            """
            t.apply('user', { text: 'Scout.' });
            t.apply('tool.call', { id: 'd1', name: 'agent_done', input: { child_id: 'k1' }, ts: 1000 });
            t.apply('tool.result', { id: 'd1', name: 'agent_done', is_error: true, forked: 'source', ts: 1000,
              content: 'This background agent belongs to the source session: its result reaches that session, never this fork.' });
            const line = host.querySelector('.agent-done');
            return [line.querySelector('.verb').textContent, line.querySelector('.verb').title, !!line.querySelector('.agent-summary')];
            """
        )
        self.assertEqual(got[0], "Agent reports to the source session")
        self.assertTrue(got[1].startswith("This background agent belongs to the source session"), got)
        self.assertFalse(got[2], "the reason is said once, in the tooltip")

    def test_the_fork_marker_sits_one_gap_under_a_card_and_under_the_copy_row(self):
        got = self.drive(
            """
            const gap = (items) => {
              const box = document.createElement('div');
              host.appendChild(box);
              const u = new t.constructor(box, () => {});
              u.apply('user', { text: 'Go.' });
              for (const [kind, data] of items) u.apply(kind, data);
              u.apply('fork', { source: 's1', at_item: 3, title: 'Source' });
              const marker = box.querySelector('.line.notice.is-fork');
              let prev = marker.previousElementSibling;
              while (prev && prev.getBoundingClientRect().height === 0) prev = prev.previousElementSibling;
              return [prev.className, getComputedStyle(prev).display, Math.round(marker.getBoundingClientRect().top - prev.getBoundingClientRect().bottom)];
            };
            return [
              gap([
                ['text.delta', { text: 'Done.' }],
                ['assistant', { role: 'assistant', content: [{ type: 'text', text: 'Done.' }] }],
              ]),
              gap([
                ['tool.call', { id: 'c1', name: 'run_command', input: { command: ['ls'] }, ts: 1000 }],
                ['tool.result', { id: 'c1', name: 'run_command', is_error: false, content: 'a', ts: 1080 }],
              ]),
            ];
            """
        )
        # Under words the copied reply keeps its Copy row, a turn's last
        # words, and the marker sits one gap under it.
        self.assertEqual(got[0], ["assistant-actions", "flex", 12], got)
        self.assertEqual(got[1][2], 12, got)


if __name__ == "__main__":
    unittest.main()
