"""From the reader's side: grouping and diff wording like Codex.

Inside a streak, only consecutive successful reads merge into one "Read N
files" row; a search, a folder listing and any failed call keep their own
row, and a failure or a listing cuts a run of reads in two (Codex's
`exec_cell/render.rs`, its snapshot
`exploration_nonzero_exits_remain_visible_beside_successful_reads`). The
streak's summary line reads in Claude desktop's words, in the order the
calls ran: "Read 3 files, searched code, ran a command". A files changed
card names what happened with Codex's verbs (`diff_render.rs`): "Added
<file>", "Deleted <file>", "Edited <file>", "Edited N files", a rename as
"old → new", each file row with its own +N -N.

Drives the real ui/ in headless Chromium (Playwright) against
dev/fake_server.py's grouping session, one turn per case.

Run: python -m pytest dev/test_tool_grouping.py (from apps/omnix-desktop).
"""
import re
import unittest

from session_page_harness import SessionPageTest

API_PORT = 31514
UI_PORT = 31515
SID = "grouping-cards"


class GroupingTest(SessionPageTest):
    API_PORT = API_PORT
    UI_PORT = UI_PORT
    SID = SID
    READY = ".files-changed-card >> nth=5"

    def card(self, n):
        return self.page.locator(".files-changed-card").nth(n)

    # --- grouping ---

    def test_summary_line_reads_in_claude_desktop_words_in_call_order(self):
        text = self.summary(0).locator(".activity-summary-line").inner_text()
        text = re.sub(r"[^\w)]+$", "", text.strip())  # the chevron glyph
        # A Grep and a Glob are both one "searched code".
        self.assertEqual(text, "Read 3 files, searched code, ran a command")

    def test_consecutive_reads_merge_while_search_and_command_keep_their_rows(self):
        rows = self.rows(0)
        self.assertEqual(len(rows), 4, rows)
        self.assertTrue(rows[0].startswith("Read 3 files"), rows[0])
        self.assertIn("fn parse", rows[1])
        self.assertIn("**/*.toml", rows[2])
        self.assertIn("cargo test -q", rows[3])

    def test_claude_code_searches_count_files_from_their_own_result_text(self):
        # Grep's default files_with_matches result is `Found 2 files` over
        # its paths; a search with no hit says `No files found`.
        cards = self._direct_cards(0)
        counts = [
            re.sub(r"[^\w)]+$", "", cards.nth(i).locator(".tool-output-count").inner_text().strip())
            for i in range(2)
        ]
        self.assertEqual(counts, ["Found 2 files", "Found 0 files"])

    def test_a_failed_read_and_a_listing_stay_visible_and_cut_the_merge(self):
        rows = self.rows(1)
        self.assertEqual(len(rows), 5, rows)
        self.assertTrue(rows[0].startswith("Read 2 files"), rows[0])
        self.assertIn("missing.rs", rows[1])
        self.assertFalse(rows[1].startswith("Read 2 files"), rows[1])
        # A lone read between a failure and a listing is its own row, not a group.
        self.assertIn("four.rs", rows[2])
        self.assertFalse(rows[2].startswith("Read 1 file"), rows[2])
        self.assertNotIn("four.rs", rows[3])
        self.assertTrue(rows[4].startswith("Read 2 files"), rows[4])

    def test_a_listing_and_a_failure_read_in_the_summary_in_call_order(self):
        text = self.summary(1).locator(".activity-summary-line").inner_text()
        text = re.sub(r"[^\w)]+$", "", text.strip())
        self.assertEqual(text, "Read 5 files, listed a folder · 1 failed")

    def test_a_patch_streak_summary_reads_in_the_same_verbs_as_its_card(self):
        lines = [
            re.sub(r"[^\w)]+$", "", self.summary(n).locator(".activity-summary-line").inner_text().strip())
            for n in range(2, 7)
        ]
        self.assertEqual(
            lines,
            ["Added notes.txt", "Deleted stale.txt", "Edited keep.txt", "Edited 3 files", "Edited old.txt → new.txt"],
        )

    def test_a_merged_run_names_its_files_and_opens_onto_their_cards(self):
        self.rows(0)
        run = self.summary(0).locator(".read-run")
        self.assertEqual(run.count(), 1)
        line = run.locator(".read-run-line")
        self.assertIn("a.rs, b.rs, c.rs", line.inner_text())
        cards = run.locator(".read-run-body > .tool-card")
        self.assertEqual(cards.count(), 3)
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        self.assertTrue(cards.nth(2).is_visible())
        self.assertIn("c.rs", cards.nth(2).inner_text())

    def _direct_cards(self, n):
        self.rows(n)
        return self.summary(n).locator(".activity-summary-body > .tool-card")

    def test_a_successful_read_shows_a_count_and_opens_onto_its_output(self):
        card = self._direct_cards(1).nth(1)  # the lone four.rs read
        count = card.locator(".tool-output-count")
        self.assertEqual(re.sub(r"[^\w)]+$", "", count.inner_text().strip()), "Read 1 line")
        self.assertNotIn("fn main", card.inner_text())
        count.click()
        self.assertIn("fn main() {}", card.inner_text())

    def test_a_listing_counts_paths_and_a_failed_read_shows_its_error_at_once(self):
        cards = self._direct_cards(1)
        failed, listing = cards.nth(0), cards.nth(2)
        self.assertIn("Failed", failed.inner_text())
        self.assertIn("cannot find the file", failed.inner_text())
        self.assertIn("Listed 3 paths", listing.locator(".tool-output-count").inner_text())

    def test_omnix_readers_count_their_object_results(self):
        line = self.summary(7).locator(".activity-summary-line").inner_text()
        self.assertEqual(re.sub(r"[^\w)]+$", "", line.strip()), "Read a file, listed a folder, searched code")
        counts = [
            re.sub(r"[^\w)]+$", "", card.locator(".tool-output-count").inner_text().strip())
            for card in self._direct_cards(7).all()
        ]
        self.assertEqual(counts, ["Read 2 lines", "Listed 2 paths", "Found 1 line"])
        headers = [card.locator(".tool-card-name").inner_text().strip() for card in self._direct_cards(7).all()]
        self.assertEqual(headers, ["Read", "List", "Search"])
        labels = self._direct_cards(7).nth(0).locator(".tool-fields dt").all_inner_texts()
        self.assertEqual(labels, ["Path"])

    def test_the_approval_card_titles_each_file_in_codex_verbs(self):
        page = self.browser.new_page(viewport={"width": 1200, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click("[data-id='grouping-approval']", timeout=5000)
            page.wait_for_selector("#approval-card:not([hidden]) .tool-card-path", timeout=5000)
            titles = page.locator("#approval-card .tool-card-path").evaluate_all(
                "(els) => els.map((el) => el.firstChild.textContent.trim())"
            )
            self.assertEqual(titles, ["Added notes.txt", "Edited old.txt → new.txt", "Deleted stale.txt"])
            counts = page.locator("#approval-card .tool-card-path").evaluate_all(
                "(els) => els.map((el) => { const s = el.querySelector('.tool-card-path-stat'); return s && !s.hidden ? s.innerText.trim() : null; })"
            )
            # A deletion's lines are not in the patch, so it claims none.
            self.assertEqual(counts, ["+1 -0", "+1 -1", None])
            # The diffs are the transcript's own inline diffs, one render
            # for one change, and every file title is 15 px regular sans.
            diffs = page.locator("#approval-card .inline-diff")
            self.assertEqual(diffs.count(), 2)
            self.assertEqual(diffs.first.evaluate("(el) => getComputedStyle(el).fontSize"), "12px")
            fonts = page.locator("#approval-card .tool-card-path").evaluate_all(
                "(els) => els.map((el) => [getComputedStyle(el).fontSize, getComputedStyle(el).fontWeight])"
            )
            self.assertEqual({tuple(f) for f in fonts}, {("15px", "400")})
            running = page.locator(".activity-summary-line").last.inner_text()
            self.assertNotIn("apply_patch", running)
            self.assertIn("Edit", running)
        finally:
            page.close()

    # --- diff wording ---

    def test_card_titles_use_codex_verbs(self):
        titles = [self.card(n).locator(".files-changed-title").inner_text().strip() for n in range(5)]
        self.assertEqual(
            titles,
            [
                "Added notes.txt",
                "Deleted stale.txt",
                "Edited keep.txt",
                "Edited 3 files",
                "Edited old.txt → new.txt",
            ],
        )

    def test_a_delegated_write_that_created_its_file_reads_added(self):
        # The summary, the files changed card and the Write card's own file
        # title all name the file the same way, in the same verb.
        self.assertEqual(self.card(5).locator(".files-changed-title").inner_text().strip(), "Added docs/new.md")
        self.assertEqual(self.line_text(8), "Added docs/new.md")
        self.rows(8)
        card = self.summary(8).locator(".tool-card").first
        self.assertEqual(card.locator(".tool-card-path-text").inner_text().strip(), "Added docs/new.md")
        self.assertEqual(card.locator(".tool-card-path-stat").inner_text().strip(), "+2 -0")

    def test_a_deletion_counts_the_lines_it_removed_and_opens_onto_nothing(self):
        card = self.card(1)
        header = card.locator(".files-changed-header")
        self.assertEqual(header.locator(".files-changed-stat").inner_text().strip(), "+0 -3")
        # Nothing to open: no control, an empty chevron slot, no inline diff.
        self.assertEqual(header.evaluate("(el) => el.tagName"), "DIV")
        self.assertEqual(header.locator(".chevron").inner_text().strip(), "")
        header.click()
        self.assertEqual(card.locator(".inline-diff").count(), 0)

    def test_the_patch_tool_card_titles_its_files_in_the_same_verbs(self):
        def card_titles(n):
            self.rows(n)
            card = self.summary(n).locator(".tool-card").first
            return (
                card.locator(".tool-card-name").inner_text().strip(),
                [t.strip() for t in card.locator(".tool-card-path-text").all_inner_texts()],
            )

        # A patch that only adds files is headed Write, as the delegated
        # Write that creates one is.
        self.assertEqual(card_titles(2), ("Write", ["Added notes.txt"]))
        self.assertEqual(card_titles(3), ("Edit", ["Deleted stale.txt"]))
        self.assertEqual(card_titles(5), ("Edit", ["Added x.txt", "Edited y.txt", "Edited z.txt"]))
        self.assertEqual(card_titles(6), ("Edit", ["Edited old.txt → new.txt"]))
        stat = self.summary(3).locator(".tool-card-path-stat").inner_text().strip()
        self.assertEqual(stat, "+0 -3")

    def test_a_one_file_write_card_shows_its_count_once(self):
        # Codex states a one-file patch's (+N -N) once; the header of a
        # one-file card carries none, a card of several files its total.
        for n in (2, 3, 6):
            self.rows(n)
            card = self.summary(n).locator(".tool-card").first
            shown = card.evaluate(
                """(card) => Array.from(card.querySelectorAll('.tool-card-header-stat, .tool-card-path-stat'))
                  .filter((el) => !el.hidden && el.offsetParent !== null).length"""
            )
            self.assertEqual(shown, 1, n)
        self.rows(5)
        several = self.summary(5).locator(".tool-card").first
        self.assertEqual(several.locator(".tool-card-header-stat").count(), 1)

    def test_a_streak_of_only_reads_opens_straight_onto_its_cards(self):
        wrapper = self.summary(9)
        line = wrapper.locator(".activity-summary-line")
        self.assertEqual(re.sub(r"[^\w)]+$", "", line.inner_text().strip()), "Read 3 files")
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        self.assertFalse(wrapper.locator(".read-run-line").is_visible())
        cards = wrapper.locator(".tool-card")
        self.assertEqual(cards.count(), 3)
        for i in range(3):
            self.assertTrue(cards.nth(i).is_visible())

    def test_a_new_read_leaves_an_opened_output_scrolled_and_focused(self):
        # A read call joins the tail of its streak; the command card before it
        # is never taken out of the page, so its scroll and focus hold.
        result = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              host.style.cssText = 'position:fixed;left:0;top:0;width:900px;height:900px;overflow:auto';
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              const out = Array.from({ length: 300 }, (_, i) => `line ${i}`).join('\\n');
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'r0', name: 'Read', input: { file_path: 'a.rs' } });
              t.apply('tool.result', { id: 'r0', is_error: false, content: 'x' });
              t.apply('tool.call', { id: 'b1', name: 'Bash', input: { command: 'seq 300' } });
              t.apply('tool.result', { id: 'b1', is_error: false, content: out });
              host.querySelector('.activity-summary-line').click();
              const more = host.querySelector('.result-more');
              more.click();
              const scroll = host.querySelector('.exec-scroll');
              scroll.scrollTop = 200;
              more.focus();
              const before = [scroll.scrollTop, document.activeElement === more];
              t.apply('tool.call', { id: 'r1', name: 'Read', input: { file_path: 'b.rs' } });
              t.apply('tool.result', { id: 'r1', is_error: false, content: 'y' });
              t.apply('tool.call', { id: 'r2', name: 'Read', input: { file_path: 'c.rs' } });
              t.apply('tool.result', { id: 'r2', is_error: true, content: 'not found' });
              const after = [scroll.scrollTop, document.activeElement === more];
              host.remove();
              return { before, after };
            }"""
        )
        self.assertEqual(result["before"], [200, True])
        self.assertEqual(result["after"], [200, True])

    def test_opening_the_review_pane_at_800_px_holds_the_layout_still(self):
        for width in (800, 1000):
            page = self.browser.new_page(viewport={"width": width, "height": 900})
            try:
                page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
                page.click(f"[data-id='{SID}']", timeout=5000)
                page.wait_for_selector(".files-changed-card >> nth=5", state="attached", timeout=5000)
                page.locator(".files-changed-card").nth(3).locator(".file-row").first.click()
                widths = page.evaluate(
                    """() => new Promise((done) => {
                      const seen = [];
                      const step = () => {
                        seen.push(Math.round(document.getElementById('transcript').getBoundingClientRect().width));
                        if (seen.length < 12) requestAnimationFrame(step);
                        else done(seen.slice(4));
                      };
                      requestAnimationFrame(step);
                    })"""
                )
                self.assertEqual(len(set(widths)), 1, f"{width}px: {widths}")
            finally:
                page.close()

    def test_each_file_section_of_a_patch_card_carries_its_own_counts(self):
        self.rows(5)
        card = self.summary(5).locator(".tool-card").first
        self.assertEqual(card.locator(".tool-card-header-stat").inner_text().strip(), "+3 -1")
        counts = [t.strip() for t in card.locator(".tool-card-path-stat").all_inner_texts()]
        self.assertEqual(counts, ["+1 -0", "+1 -1", "+1 -0"])

    def test_merged_runs_in_a_mixed_streak_open_folded(self):
        # A run opens onto its cards only while it is its streak's only row;
        # among a search, a listing or a failure it folds to one line.
        page = self.browser.new_page(viewport={"width": 1200, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click(f"[data-id='{SID}']", timeout=5000)
            page.wait_for_selector(".files-changed-card >> nth=5", state="attached", timeout=5000)
            for n in (0, 1):
                runs = page.locator(".activity-summary").nth(n).locator(".read-run")
                self.assertGreater(runs.count(), 0)
                for i in range(runs.count()):
                    run = runs.nth(i)
                    self.assertEqual(run.locator(".read-run-line").get_attribute("aria-expanded"), "false")
                    self.assertTrue(run.locator(".read-run-body").evaluate("(el) => el.hidden"))
        finally:
            page.close()

    # --- the codex route ---

    def test_a_codex_file_change_reads_in_codex_verbs(self):
        self.assertEqual(self.line_text(10), "Edited 2 files")
        self.assertEqual(self.line_text(11), "Edited src/a.rs")
        self.assertEqual(self.card(6).locator(".files-changed-title").inner_text().strip(), "Edited 2 files")
        self.assertEqual(self.card(7).locator(".files-changed-title").inner_text().strip(), "Edited src/a.rs")
        self.rows(10)
        card = self.summary(10).locator(".tool-card").first
        self.assertEqual(card.locator(".tool-card-name").inner_text().strip(), "Edit")
        self.assertIn("via Codex", card.inner_text())
        self.assertEqual(
            [t.strip() for t in card.locator(".tool-card-path-text").all_inner_texts()],
            ["Added new.txt", "Deleted old.txt"],
        )
        # With no diff between them the titles keep the files changed
        # card's 26 px row pitch.
        tops = card.locator(".tool-card-path").evaluate_all(
            "(els) => els.map((el) => el.getBoundingClientRect().top)"
        )
        self.assertAlmostEqual(tops[1] - tops[0], 26, delta=1)

    def test_a_codex_file_change_claims_no_counts_it_never_measured(self):
        # `codex exec --json` sends no hunks, so no surface reads "+0 -0".
        for locator in (
            self.card(6).locator(".files-changed-stat"),
            self.card(6).locator(".file-row-counts").first,
            self.card(7).locator(".files-changed-stat"),
        ):
            self.assertFalse(locator.is_visible())
        self.rows(11)
        card = self.summary(11).locator(".tool-card").first
        self.assertFalse(card.locator(".tool-card-header-stat").is_visible())
        self.assertFalse(card.locator(".tool-card-path-stat").is_visible())

    # --- failed and denied calls ---

    def test_a_failed_or_denied_call_is_never_named_as_done(self):
        # A failed patch, a denied patch and a denied read changed and read
        # nothing. A failure names its one call verb first, as Codex's
        # "Failed to apply patch". A denial is said once, by its
        # permanent decision line; its streak names only what was asked.
        self.assertEqual(self.line_text(12), "Failed to add notes2.txt")
        # Worded so it never reads as done: "Read .env" is also how a read
        # that worked reads. The write takes its card header's verb.
        self.assertEqual(self.line_text(13), "Asked to write draft.txt")
        self.assertEqual(self.line_text(14), "Asked to read .env")
        # Its header names the lone file too, as every folded write card's.
        header = self.summary(13).locator(".tool-card-name").first.text_content().strip()
        self.assertEqual(header, "Write draft.txt")
        # Eight cards before them and turn 17's after, none of their own.
        self.assertEqual(self.page.locator(".files-changed-card").count(), 9)
        decisions = [d.strip() for d in self.page.locator(".line.decision").all_inner_texts()]
        self.assertEqual(
            [d for d in decisions if "Denied" in d],
            ["\u2718 Denied the edit to draft.txt", "\u2718 Denied reading .env"],
        )

    def test_a_denial_reads_one_way_on_a_decision_line_and_a_streak_line(self):
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              // Outside a streak (no tool call drawn for it): a decision line.
              // A decided denial is always its line; the streak's
              // own denial wording is a hook's or codex's, with no decision.
              t.apply('approval.needed', { approval_id: 'a', tool_call_id: 'x', name: 'Bash', input: { command: 'cargo test' } });
              t.apply('decision', { tool_call_id: 'x', name: 'Bash', allow: false, remember: false });
              const decision = host.querySelector('.line.decision').textContent.trim();
              // Inside a streak: the streak's own line.
              t.apply('tool.call', { id: 'y', name: 'Bash', input: { command: 'cargo test' } });
              t.apply('tool.result', { id: 'y', is_error: true, content: { status: 'declined' } });
              const lines = Array.from(host.querySelectorAll('.activity-summary-line'));
              const streak = lines.at(-1).textContent.trim();
              host.remove();
              return { decision, streak };
            }"""
        )
        self.assertEqual(got["decision"], "\u2718 Denied running cargo test")
        self.assertTrue(got["streak"].startswith("Denied running cargo test"), got)

    def test_each_file_row_carries_its_own_counts(self):
        rows = self.card(3).locator(".file-row")
        got = [
            (
                rows.nth(i).locator(".path-chip").inner_text().strip(),
                rows.nth(i).locator(".count-added").inner_text().strip(),
                rows.nth(i).locator(".count-removed").inner_text().strip(),
            )
            for i in range(rows.count())
        ]
        self.assertEqual(got, [("x.txt", "+1", "-0"), ("y.txt", "+1", "-1"), ("z.txt", "+1", "-0")])

    def test_a_rename_row_shows_old_arrow_new_with_its_counts(self):
        # The turn's `checkpoint.files` names both new.txt and old.txt; the
        # move row shows both, so neither comes back as a "no diff" row.
        # Its Undo moves the counts off the header button into the row's
        # tail, so they are read from the whole top row.
        top = self.card(4).locator(".files-changed-top")
        self.assertEqual(top.locator(".files-changed-title").inner_text().strip(), "Edited old.txt → new.txt")
        self.assertEqual(top.locator(".count-added").inner_text().strip(), "+1")
        self.assertEqual(top.locator(".count-removed").inner_text().strip(), "-1")
        self.assertEqual(self.card(4).locator(".file-row").count(), 0)

    def test_a_one_file_card_is_its_own_row(self):
        # Codex titles the one file and shows its diff; no row repeats it.
        for n in (0, 1, 2, 4, 5, 7):
            self.assertEqual(self.card(n).locator(".file-row").count(), 0, n)
        card = self.card(2)
        header = card.locator(".files-changed-header")
        header.click()  # 1200 px has no room for the Review pane: inline
        self.assertEqual(header.get_attribute("aria-expanded"), "true")
        self.assertTrue(card.locator(".inline-diff").is_visible())
        header.click()
        self.assertFalse(card.locator(".inline-diff").is_visible())

    def test_header_and_rows_share_one_pitch_and_one_column(self):
        got = self.card(3).evaluate(
            """(card) => {
              const box = (el) => el.getBoundingClientRect();
              const header = card.querySelector('.files-changed-header');
              const rows = Array.from(card.querySelectorAll('.file-row'));
              const counts = [header.querySelector('.files-changed-stat'), ...rows.map((r) => r.querySelector('.file-row-counts'))];
              const chevrons = [header, ...rows].map((el) => getComputedStyle(el.querySelector('.chevron')).color);
              return {
                heights: [header, ...rows].map((el) => Math.round(box(el).height)),
                icons: [header.querySelector('.files-changed-glyph'), ...rows.map((r) => r.querySelector('.file-icon'))].map((el) => Math.round(box(el).width)),
                names: [header.querySelector('.files-changed-title'), ...rows.map((r) => r.querySelector('.path-chip'))].map((el) => Math.round(box(el).left)),
                ends: counts.map((el) => Math.round(box(el).right)),
                chevrons,
                pad: getComputedStyle(card).paddingTop,
              };
            }"""
        )
        self.assertEqual(set(got["heights"]), {26}, got)
        self.assertEqual(len(set(got["icons"])), 1, got)
        self.assertEqual(len(set(got["names"])), 1, got)
        self.assertEqual(len(set(got["ends"])), 1, got)
        self.assertEqual(len(set(got["chevrons"])), 1, got)
        self.assertEqual(got["pad"], "4px")

    def test_a_plain_row_keeps_its_counts_in_the_column(self):
        # Codex's added and deleted rows open onto nothing; their kind words
        # still end where a counted sibling's numbers would.
        ends = self.card(6).evaluate(
            """(card) => [card.querySelector('.files-changed-header .chevron'),
                ...card.querySelectorAll('.file-row .chevron')].map((el) => Math.round(el.getBoundingClientRect().right))"""
        )
        self.assertEqual(len(set(ends)), 1, ends)

    def test_a_long_path_ellipsizes_in_a_one_file_header(self):
        page = self.browser.new_page(viewport={"width": 800, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            got = page.evaluate(
                """async () => {
                  const { Transcript } = await import('./js/transcript.js');
                  const host = document.createElement('div');
                  host.style.cssText = 'position:fixed;left:0;top:0;width:560px';
                  document.body.appendChild(host);
                  const t = new Transcript(host, () => {});
                  const path = 'crates/omnix/src/providers/some/deeply/nested/folder/with/a/very/long/file_name_indeed.rs';
                  t.apply('user', { text: 'go' });
                  t.apply('tool.call', { id: 'e', name: 'Edit', delegated: true,
                    input: { file_path: path, old_string: 'a', new_string: 'b' } });
                  t.apply('tool.result', { id: 'e', delegated: true, is_error: false, content: 'ok' });
                  t.apply('turn.done', { stop: { reason: 'end' } });
                  const card = host.querySelector('.files-changed-card');
                  const header = card.querySelector('.files-changed-header');
                  const chevron = header.querySelector('.chevron').getBoundingClientRect();
                  const out = { header: [header.scrollWidth, header.clientWidth],
                    card: [card.scrollWidth, card.clientWidth],
                    chevronInside: chevron.right <= card.getBoundingClientRect().right };
                  host.remove();
                  return out;
                }"""
            )
            self.assertEqual(got["header"][0], got["header"][1], got)
            self.assertEqual(got["card"][0], got["card"][1], got)
            self.assertTrue(got["chevronInside"], got)
        finally:
            page.close()

    def test_a_row_opens_its_diff_in_one_place(self):
        # At 1600 the Review pane has room: the row opens it, not an inline copy.
        page = self.open_review(1600, 900)
        try:
            self.assertEqual(page.locator(".files-changed-card").nth(4).locator(".inline-diff:visible").count(), 0)
        finally:
            page.close()

    def test_a_log_that_wrote_an_object_result_as_text_still_reads_its_fields(self):
        # A server from before the log kept own-tool objects whole wrote
        # their JSON text; a deletion still counts -3 and a read its lines.
        result = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'r', name: 'read_file', input: { path: 'a.rs' } });
              t.apply('tool.result', { id: 'r', name: 'read_file', is_error: false,
                content: JSON.stringify({ path: 'a.rs', content: 'x\\ny', total_lines: 2, offset: 0 }) });
              t.apply('tool.call', { id: 'p', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Delete File: stale.txt\\n*** End Patch' } });
              t.apply('tool.result', { id: 'p', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['stale.txt'], deleted: [{ path: 'stale.txt', lines: 3 }] }) });
              const out = {
                count: host.querySelector('.tool-output-count').innerText.trim(),
                stat: host.querySelector('.tool-card-path-stat').innerText.trim(),
              };
              host.remove();
              return out;
            }"""
        )
        self.assertTrue(result["count"].startswith("Read 2 lines"), result)
        self.assertEqual(result["stat"], "+0 -3")

    def test_a_file_added_then_deleted_in_one_turn_draws_no_card(self):
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'a', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Add File: n.txt\\n+n\\n*** End Patch' } });
              t.apply('tool.result', { id: 'a', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['n.txt'], deleted: [], replaced: [] }) });
              t.apply('tool.call', { id: 'd', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Delete File: n.txt\\n*** End Patch' } });
              t.apply('tool.result', { id: 'd', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['n.txt'], deleted: [{ path: 'n.txt', lines: 1 }], replaced: [] }) });
              t.apply('turn.done', { stop: { reason: 'end' } });
              const out = {
                cards: host.querySelectorAll('.files-changed-card').length,
                files: t.getFilesChanged().length,
                summary: host.querySelector('.activity-summary-text').textContent,
              };
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(got, {"cards": 0, "files": 0, "summary": "Created and deleted a file"})

    def _add_then_delete(self, replaced):
        return self.page.evaluate(
            """async (replaced) => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'a', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Add File: README.md\\n+new\\n*** End Patch' } });
              t.apply('tool.result', { id: 'a', name: 'apply_patch', is_error: false,
                content: JSON.stringify(replaced === null
                  ? { applied: ['README.md'] }
                  : { applied: ['README.md'], deleted: [], replaced }) });
              t.apply('tool.call', { id: 'd', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Delete File: README.md\\n*** End Patch' } });
              t.apply('tool.result', { id: 'd', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['README.md'], deleted: [{ path: 'README.md', lines: 1 }], replaced: [] }) });
              t.apply('turn.done', { stop: { reason: 'end' } });
              const card = host.querySelector('.files-changed-card');
              const out = {
                title: card ? card.querySelector('.files-changed-header').innerText.split('\\n')[0].trim() : null,
                files: t.getFilesChanged().map((row) => [row.relPath, row.kind]),
              };
              host.remove();
              return out;
            }""",
            replaced,
        )

    def test_an_add_over_an_existing_file_then_a_delete_still_draws_its_card(self):
        got = self._add_then_delete(["README.md"])
        self.assertTrue(got["title"].startswith("Deleted README.md"), got)
        self.assertEqual(got["files"], [["README.md", "delete"]])

    def test_an_add_from_a_log_without_replaced_is_never_netted_out(self):
        got = self._add_then_delete(None)
        self.assertTrue(got["title"].startswith("Deleted README.md"), got)
        self.assertEqual(got["files"], [["README.md", "delete"]])

    def test_a_moved_file_then_deleted_is_named_by_its_origin(self):
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'm', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Update File: a.rs\\n*** Move to: b.rs\\n@@\\n-x\\n+y\\n*** End Patch' } });
              t.apply('tool.result', { id: 'm', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['b.rs'], deleted: [], replaced: [] }) });
              t.apply('tool.call', { id: 'd', name: 'apply_patch',
                input: { patch: '*** Begin Patch\\n*** Delete File: b.rs\\n*** End Patch' } });
              t.apply('tool.result', { id: 'd', name: 'apply_patch', is_error: false,
                content: JSON.stringify({ applied: ['b.rs'], deleted: [{ path: 'b.rs', lines: 1 }], replaced: [] }) });
              t.apply('turn.done', { stop: { reason: 'end' } });
              const card = host.querySelector('.files-changed-card');
              const out = {
                title: card.querySelector('.files-changed-header').innerText.split('\\n')[0].trim(),
                stat: card.querySelector('.files-changed-stat').innerText.trim(),
                files: t.getFilesChanged().map((row) => [row.relPath, row.kind]),
              };
              host.remove();
              return out;
            }"""
        )
        self.assertTrue(got["title"].startswith("Deleted a.rs"), got)
        # The file held one line at turn start; the move's +y is gone.
        self.assertEqual(got["stat"], "+0 -1")
        self.assertEqual(got["files"], [["a.rs", "delete"]])

    def _streak(self, calls, checkpoint=None, cwd=None):
        # `calls`: [patch, result] pairs, one apply_patch call each;
        # `checkpoint`: the files a `checkpoint.files` item names before
        # `turn.done`, as the real server logs it.
        return self.page.evaluate(
            """async ([calls, checkpoint, cwd]) => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              if (cwd) t.setCwd(cwd);
              t.apply('user', { text: 'go' });
              calls.forEach(([patch, result], i) => {
                t.apply('tool.call', { id: 'c' + i, name: 'apply_patch', input: { patch } });
                t.apply('tool.result', { id: 'c' + i, name: 'apply_patch', is_error: false,
                  content: JSON.stringify(result) });
              });
              if (checkpoint) t.apply('checkpoint.files', { turn: 't1', files: checkpoint });
              t.apply('turn.done', { stop: { reason: 'end' } });
              // The Review pane over the same merged rows.
              const { DiffPane } = await import('./js/diff-pane.js');
              const paneEl = document.createElement('div');
              paneEl.innerHTML = '<button class="pane-close"></button><ul class="pane-file-list"></ul><div class="pane-diff"></div>';
              host.appendChild(paneEl);
              new DiffPane(paneEl).setFiles(t.getFilesChanged());
              const out = {
                pane: Array.from(paneEl.querySelectorAll('.pane-file-row'), (row) =>
                  Array.from(row.querySelectorAll('.path-chip, .file-row-kind, .pane-file-counts'),
                    (part) => part.textContent.replace(/\\s+/g, ' ').trim())),
                cards: host.querySelectorAll('.files-changed-card').length,
                title: host.querySelector('.files-changed-title')?.textContent.trim() ?? null,
                noDiff: host.querySelectorAll('.file-row-note').length,
                summary: host.querySelector('.activity-summary-text').textContent,
                files: t.getFilesChanged().map((row) => [row.relPath, row.kind]),
                rows: Array.from(host.querySelectorAll('.files-changed-card .file-row'), (row) =>
                  Array.from(row.querySelectorAll('.path-chip, .file-row-kind, .file-row-counts:not([hidden])'),
                    (part) => part.textContent.replace(/\\s+/g, ' ').trim())),
              };
              host.remove();
              return out;
            }""",
            [calls, checkpoint, cwd],
        )

    def test_a_chained_move_counts_every_hop_as_shown_against_checkpoint_files(self):
        # a -> b, then b -> c: the server names a, b and c; the card keeps
        # one row and draws no "no diff" row for the b it passed through.
        got = self._streak(
            [
                ["*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** End Patch",
                 {"applied": ["b.rs"], "deleted": [], "replaced": []}],
                ["*** Begin Patch\n*** Update File: b.rs\n*** Move to: c.rs\n@@\n y\n*** End Patch",
                 {"applied": ["c.rs"], "deleted": [], "replaced": []}],
            ],
            checkpoint=["a.rs", "b.rs", "c.rs"],
        )
        self.assertEqual(got["cards"], 1)
        self.assertEqual(got["title"], "Edited a.rs → c.rs")
        self.assertEqual(got["rows"], [])
        self.assertEqual(got["noDiff"], 0)

    def test_a_patch_path_spelled_with_dot_segments_matches_the_servers_relative_file(self):
        # A patch naming `./a.rs`, `src/../b.rs` or an absolute path under
        # the cwd is the server's relative `a.rs`, `b.rs`, `c.rs`, never
        # an extra uncounted row beside the counted one.
        got = self._streak(
            [
                ["*** Begin Patch\n*** Update File: ./a.rs\n@@\n-x\n+y\n*** End Patch",
                 {"applied": ["a.rs"], "deleted": [], "replaced": []}],
                ["*** Begin Patch\n*** Update File: src/../b.rs\n@@\n-x\n+y\n*** End Patch",
                 {"applied": ["b.rs"], "deleted": [], "replaced": []}],
                ["*** Begin Patch\n*** Update File: /w/c.rs\n@@\n-x\n+y\n*** End Patch",
                 {"applied": ["c.rs"], "deleted": [], "replaced": []}],
            ],
            checkpoint=["a.rs", "b.rs", "c.rs"],
            cwd="/w",
        )
        self.assertEqual(len(got["rows"]), 3, got["rows"])
        self.assertEqual(got["noDiff"], 0)

    def test_a_created_file_moved_then_deleted_reads_as_one_file(self):
        got = self._streak([
            ["*** Begin Patch\n*** Add File: x.txt\n+x\n*** End Patch",
             {"applied": ["x.txt"], "deleted": [], "replaced": []}],
            ["*** Begin Patch\n*** Update File: x.txt\n*** Move to: y.txt\n@@\n x\n*** End Patch",
             {"applied": ["y.txt"], "deleted": [], "replaced": []}],
            ["*** Begin Patch\n*** Delete File: y.txt\n*** End Patch",
             {"applied": ["y.txt"], "deleted": [{"path": "y.txt", "lines": 1}], "replaced": []}],
        ])
        self.assertEqual(
            got, {"cards": 0, "title": None, "noDiff": 0, "summary": "Created and deleted a file", "files": [],
                  "rows": [], "pane": []}
        )

    def test_a_move_onto_an_existing_file_then_its_delete_names_both_files(self):
        got = self._streak([
            ["*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** End Patch",
             {"applied": ["b.rs"], "deleted": [], "replaced": ["b.rs"]}],
            ["*** Begin Patch\n*** Delete File: b.rs\n*** End Patch",
             {"applied": ["b.rs"], "deleted": [{"path": "b.rs", "lines": 1}], "replaced": []}],
        ])
        self.assertEqual(got["files"], [["a.rs", "delete"], ["b.rs", "delete"]])
        self.assertEqual(got["summary"], "Edited 2 files")
        # Both files are gone: the counted a.rs row names it after its -N,
        # in the column the uncounted b.rs row names it in, and the Review
        # pane words both rows the same way.
        self.assertEqual(got["rows"], [["a.rs", "+0 -1", "deleted"], ["b.rs", "deleted"]])
        self.assertEqual(got["pane"], got["rows"])

    def test_writes_with_no_rows_state_no_file_count(self):
        # Two file changes that name no file: the line counts
        # files, never calls, so it states no number.
        text = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              for (const id of ['a', 'b']) {
                t.apply('tool.call', { id, name: 'apply_patch', input: { changes: [] } });
                t.apply('tool.result', { id, name: 'apply_patch', is_error: false, content: 'ok' });
              }
              const out = host.querySelector('.activity-summary-text').textContent;
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(text, "Edited files")

    def test_a_read_cut_in_place_counts_the_file_lines_it_covered(self):
        # The cap cuts a read's `content` inside valid JSON when its other
        # fields fit, so the text parses; the banner line in it marks it
        # capped and the count comes from `total_lines`, not the kept lines.
        count = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'r', name: 'read_file', input: { path: 'big.rs' } });
              const content = 'l0\\nl1\\nWarning: truncated output (original size: 9000 bytes, 896 lines dropped)\\nl898\\nl899';
              t.apply('tool.result', { id: 'r', name: 'read_file', is_error: false,
                content: JSON.stringify({ content, offset: 0, path: 'big.rs', total_lines: 900 }) });
              const out = host.querySelector('.tool-output-count').innerText.trim();
              host.remove();
              return out;
            }"""
        )
        self.assertTrue(count.startswith("Read 900 lines"), count)

    def _capped_read_count(self, content, result_fields, call_input):
        return self.page.evaluate(
            """async ([content, fields, input]) => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'r', name: 'read_file', input });
              t.apply('tool.result', { id: 'r', name: 'read_file', is_error: false,
                content: JSON.stringify({ content, path: 'big.rs', ...fields }) });
              const out = host.querySelector('.tool-output-count').innerText.trim();
              host.remove();
              return out;
            }""",
            [content, result_fields, call_input],
        )

    def test_a_read_cut_in_place_ending_on_a_blank_line_counts_the_file_lines(self):
        # read_file joins its slice with "\\n", so a slice whose last line is
        # blank ends in "\\n"; the cap's lines() loses that empty line, and
        # the kept plus dropped lines come to one short of the read.
        banner = "Warning: truncated output (original size: 9000 bytes, 896 lines dropped)"
        count = self._capped_read_count(
            f"l0\nl1\n{banner}\nl898\n", {"offset": 0, "total_lines": 900}, {"path": "big.rs"}
        )
        self.assertTrue(count.startswith("Read 900 lines"), count)

    def test_a_read_cut_in_place_with_a_limit_and_offset_counts_its_window(self):
        banner = "Warning: truncated output (original size: 9000 bytes, 296 lines dropped)"
        content = f"l100\nl101\n{banner}\nl398\nl399"
        count = self._capped_read_count(
            content, {"offset": 100, "total_lines": 900}, {"path": "big.rs", "offset": 100, "limit": 300}
        )
        self.assertTrue(count.startswith("Read 300 lines"), count)
        # read_file's as_u64 ignores a float or negative limit and reads the
        # rest of the file, so those counts never add up to the limit.
        for limit in (300.5, -1):
            count = self._capped_read_count(
                content, {"offset": 100, "total_lines": 900}, {"path": "big.rs", "offset": 100, "limit": limit}
            )
            self.assertTrue(count.startswith("Read 5 lines"), (limit, count))

    def test_a_logged_capped_read_counts_the_lines_it_covered(self):
        # The fixture's last turn, so the screenshot pass can capture it too.
        card = self.page.locator(".tool-card", has_text="src/big.rs")
        card.wait_for(state="attached", timeout=5000)
        count = card.locator(".tool-output-count").text_content().strip()
        self.assertTrue(count.startswith("Read 900 lines"), count)

    def test_an_edit_then_a_move_of_one_file_is_one_old_arrow_new_row(self):
        # The fixture's turn 17: two calls, one file, one row with both counts.
        card = self.page.locator(".files-changed-card").last
        card.wait_for(state="attached", timeout=5000)
        top = card.locator(".files-changed-top")
        self.assertEqual(top.locator(".files-changed-title").inner_text().strip(), "Edited src/p.rs → src/q.rs")
        self.assertEqual(top.locator(".files-changed-stat").inner_text().split(), ["+2", "-1"])
        # Its `checkpoint.files` names src/p.rs and src/q.rs, both shown.
        self.assertEqual(card.locator(".file-row").count(), 0)

    def test_an_uncapped_read_of_a_file_holding_the_banner_counts_its_own_lines(self):
        # A saved tool log holds the banner as one of its own lines; its
        # counts do not add up to the read, so the card counts the lines it
        # returned, not the file's `total_lines`.
        count = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'r', name: 'read_file', input: { path: 'saved.log' } });
              const content = 'head\\nWarning: truncated output (original size: 9000 bytes, 50 lines dropped)\\ntail\\n';
              t.apply('tool.result', { id: 'r', name: 'read_file', is_error: false,
                content: JSON.stringify({ content, offset: 0, path: 'saved.log', total_lines: 5000 }) });
              const out = host.querySelector('.tool-output-count').innerText.trim();
              host.remove();
              return out;
            }"""
        )
        self.assertTrue(count.startswith("Read 3 lines"), count)

    def test_a_read_whose_result_never_comes_leaves_its_run_when_the_turn_ends(self):
        # A read still out when its turn ends (an abort, a turn error, a CLI
        # that died) never gets a result: its turn's end cuts it out of the
        # run it joined at its call, so the run and the summary agree.
        for end in ("done", "error"):
            with self.subTest(end=end):
                got = self.page.evaluate(
                    """async (end) => {
                      const { Transcript } = await import('./js/transcript.js');
                      const host = document.createElement('div');
                      document.body.appendChild(host);
                      const t = new Transcript(host, () => {});
                      t.apply('user', { text: 'go' });
                      for (const id of ['r1', 'r2']) {
                        t.apply('tool.call', { id, name: 'read_file', input: { path: id + '.rs' } });
                        t.apply('tool.result', { id, name: 'read_file', is_error: false,
                          content: { content: 'fn a() {}', offset: 0, path: id + '.rs', total_lines: 1 } });
                      }
                      t.apply('tool.call', { id: 'r3', name: 'read_file', input: { path: 'r3.rs' } });
                      if (end === 'done') t.apply('turn.done', { stop: { type: 'other', reason: 'aborted' } });
                      else t.apply('error', { message: 'boom' });
                      const body = host.querySelector('.activity-summary-body');
                      const out = {
                        runs: Array.from(body.querySelectorAll('.read-run-title')).map((el) => el.textContent.trim()),
                        runCards: Array.from(body.querySelectorAll('.read-run .tool-card')).length,
                        alone: Array.from(body.querySelectorAll(':scope > .tool-card')).map((el) => el.innerText),
                        summary: host.querySelector('.activity-summary-line').textContent.trim(),
                      };
                      host.remove();
                      return out;
                    }""",
                    end,
                )
                self.assertEqual(len(got["runs"]), 1, got)
                self.assertEqual(got["runCards"], 2, got)
                self.assertEqual(len(got["alone"]), 1, got)
                self.assertIn("r3.rs", got["alone"][0])
                self.assertIn("Interrupted", got["alone"][0])
                self.assertTrue(got["summary"].startswith("Read 2 files"), got)
                self.assertIn("1 interrupted", got["summary"])

    def test_a_write_that_overwrote_its_file_claims_no_count(self):
        # Claude Code's Write over an existing file says "has been updated";
        # the old lines it removed are nowhere in the call, so no surface
        # reads "+N -0".
        result = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'w', name: 'Write', delegated: true,
                input: { file_path: 'x.md', content: 'one\\ntwo\\nthree' } });
              t.apply('tool.result', { id: 'w', delegated: true, is_error: false,
                content: 'The file x.md has been updated successfully.' });
              t.apply('turn.done', { stop: { reason: 'end' } });
              const shown = (el) => !!el && !el.hidden && el.offsetParent !== null;
              const card = host.querySelector('.files-changed-card');
              const tool = host.querySelector('.tool-card');
              const out = {
                title: card.querySelector('.files-changed-title').textContent.trim(),
                counts: [
                  card.querySelector('.files-changed-stat'),
                  card.querySelector('.file-row-counts'),
                  tool.querySelector('.tool-card-header-stat'),
                  tool.querySelector('.tool-card-path-stat'),
                ].map(shown),
                path: tool.querySelector('.tool-card-path-text').textContent.trim(),
                note: tool.querySelector('.tool-card-replaced')?.textContent ?? null,
              };
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(result["title"], "Edited x.md")
        self.assertEqual(result["path"], "Edited x.md")
        self.assertEqual(result["counts"], [False, False, False, False])
        # Its diff draws only the new lines, so the card says why.
        self.assertEqual(result["note"], "Replaced an existing file; its earlier lines are not shown")

    def test_a_run_of_one_file_names_it_as_the_summary_does(self):
        # Two reads of one file beside a search: the run's title and the
        # streak's summary both name it from the session folder.
        result = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.setCwd('C:/work');
              t.apply('user', { text: 'go' });
              for (const id of ['r1', 'r2']) {
                t.apply('tool.call', { id, name: 'Read', input: { file_path: 'C:/work/src/a.rs' } });
                t.apply('tool.result', { id, is_error: false, content: 'fn a() {}' });
              }
              t.apply('tool.call', { id: 'g', name: 'Grep', input: { pattern: 'fn' } });
              t.apply('tool.result', { id: 'g', is_error: false, content: 'Found 1 file\\nsrc/a.rs' });
              const out = {
                run: host.querySelector('.read-run-title').textContent.trim(),
                summary: host.querySelector('.activity-summary-line').textContent.trim(),
              };
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(result["run"], "Read src/a.rs")
        self.assertTrue(result["summary"].startswith("Read a file, searched code"), result)

    def test_one_folder_listed_twice_is_one_folder(self):
        text = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              for (const id of ['l1', 'l2']) {
                t.apply('tool.call', { id, name: 'list_dir', input: { path: 'src' } });
                t.apply('tool.result', { id, name: 'list_dir', is_error: false, content: { entries: ['src/a.rs'] } });
              }
              const text = host.querySelector('.activity-summary-line').textContent.trim();
              host.remove();
              return text;
            }"""
        )
        self.assertTrue(text.startswith("Listed a folder"), text)

    def test_a_bridged_patch_and_bridged_reads_read_as_their_bare_twins(self):
        page = self.browser.new_page(viewport={"width": 1200, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click("[data-id='grouping-bridge']", timeout=5000)
            page.wait_for_selector(".files-changed-card", state="attached", timeout=5000)
            line = page.locator(".activity-summary-line").first
            self.assertEqual(re.sub(r"[^\w)]+$", "", line.inner_text().strip()), "Read 2 files, created a file")
            line.click()
            body = page.locator(".activity-summary-body").first
            self.assertEqual(body.locator(".read-run").count(), 1)
            self.assertEqual(body.locator(".read-run .tool-card").count(), 2)
            cards = body.locator(":scope > .tool-card")
            self.assertEqual(cards.count(), 1)
            self.assertEqual(cards.first.locator(".tool-card-name").inner_text().strip(), "Write")
            self.assertEqual(cards.first.locator(".tool-card-path-text").inner_text().strip(), "Added notes.txt")
            self.assertNotIn("*** Begin Patch", body.inner_text())
        finally:
            page.close()

    def test_a_failed_or_denied_write_card_claims_no_verb_and_no_counts(self):
        for n, path in ((12, "notes2.txt"), (13, "draft.txt")):
            self.rows(n)
            card = self.summary(n).locator(".tool-card").first
            # The header names the lone file, so its bare
            # path title goes rather than naming it twice.
            name = card.locator(".tool-card-name").inner_text().strip()
            self.assertTrue(name.endswith(f" {path}"), name)
            self.assertEqual(card.locator(".tool-card-path").count(), 0)
            self.assertEqual(card.locator(".tool-card-header-stat").count(), 0)

    def test_every_count_is_sans_like_the_files_changed_card(self):
        self.rows(5)
        card = self.summary(5).locator(".tool-card").first
        fonts = {
            el.evaluate("(el) => getComputedStyle(el).fontFamily")
            for el in (
                card.locator(".tool-card-header-stat"),
                card.locator(".tool-card-path-stat").first,
                self.card(3).locator(".files-changed-stat"),
            )
        }
        self.assertEqual(len(fonts), 1, fonts)
        self.assertNotIn("Mono", fonts.pop())

    def test_a_codex_card_keeps_its_chevron_at_the_right_edge(self):
        for n in (3, 6):
            header = self.card(n).locator(".files-changed-header")
            right = header.evaluate("(el) => el.getBoundingClientRect().right")
            chevron = header.locator(".chevron").evaluate("(el) => el.getBoundingClientRect().right")
            self.assertLess(right - chevron, 4, n)

    def test_an_edit_or_write_approval_titles_its_file_with_a_verb_and_counts(self):
        page = self.browser.new_page(viewport={"width": 1200, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            titles = page.evaluate(
                """async () => {
                  const { ApprovalCard } = await import('./js/approval.js');
                  const card = new ApprovalCard(document.getElementById('approval-card'));
                  const read = () => Array.from(card.bodyEl.querySelectorAll('.tool-card-path'))
                    .map((el) => `${el.firstChild.textContent.trim()} ${el.querySelector('.tool-card-path-stat')?.textContent}`);
                  card.renderBody('Edit', { file_path: 'C:/work/a.txt', old_string: 'x', new_string: 'y' }, 'C:/work');
                  const edit = read();
                  card.renderBody('Write', { file_path: 'C:/work/b.txt', content: 'one\\ntwo' }, 'C:/work');
                  return [edit, read()];
                }"""
            )
            self.assertEqual(titles, [["Edited a.txt +1 -1"], ["Edited b.txt +2 -0"]])
        finally:
            page.close()


    def test_an_uncounted_codex_row_names_its_kind(self):
        kinds = [t.strip() for t in self.card(6).locator(".file-row-kind").all_inner_texts()]
        self.assertEqual(kinds, ["added", "deleted"])

    def test_an_opened_run_holds_flat_rows_at_one_type_size(self):
        self.rows(0)
        run = self.summary(0).locator(".read-run")
        sizes = run.locator(".read-run-line").evaluate(
            """(line) => ['.read-run-title', '.read-run-names'].map(
                (sel) => getComputedStyle(line.querySelector(sel)).fontSize)"""
        )
        self.assertEqual(sizes[0], sizes[1])
        border = run.locator(".read-run-body > .tool-card").first.evaluate(
            "(el) => getComputedStyle(el).borderTopStyle"
        )
        self.assertEqual(border, "none")

    def test_an_opened_run_packs_its_rows_denser_than_lone_cards(self):
        # The Claude desktop app packs an opened card: one small step between the run's rows
        # and none under the last, so each row is shorter than a lone card.
        self.rows(0)
        run = self.summary(0).locator(".read-run").first
        line = run.locator(".read-run-line")
        if line.get_attribute("aria-expanded") != "true":
            line.click()
        m = run.evaluate(
            """(run) => {
              const r = (el) => el.getBoundingClientRect();
              const cards = [...run.querySelectorAll('.read-run-body > .tool-card')];
              const lone = document.querySelector('.activity-summary-body > .tool-card');
              return { gaps: cards.slice(1).map((c, i) => r(c).top - r(cards[i]).bottom),
                       pads: cards.map((c) => getComputedStyle(c).paddingBottom),
                       rows: cards.map((c) => r(c).height), lone: r(lone).height,
                       under: r(run).bottom - r(cards.at(-1)).bottom };
            }"""
        )
        self.assertGreater(len(m["rows"]), 1, m)
        self.assertTrue(all(g == 0 for g in m["gaps"]), m)
        self.assertEqual(m["pads"][-1], "0px", m)
        self.assertLessEqual(m["under"], 10, m)
        self.assertTrue(all(h < m["lone"] - 24 for h in m["rows"]), m)
        # A hairline starts every row after the first, so where one row
        # ends and the next begins never rests on the file icon alone.
        borders = run.locator(".read-run-body > .tool-card").evaluate_all(
            "(els) => els.map((el) => getComputedStyle(el).borderTopStyle)"
        )
        self.assertEqual(borders, ["none"] + ["solid"] * (len(borders) - 1))

    def test_the_review_pane_keeps_room_and_sans_paths(self):
        page = self.browser.new_page(viewport={"width": 1600, "height": 1000})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            page.click(f"[data-id='{SID}']", timeout=5000)
            page.wait_for_selector(".files-changed-card >> nth=5", state="attached", timeout=5000)
            page.locator(".files-changed-card").nth(3).locator(".file-row").first.click()
            pane = page.locator("#diff-pane")
            pane.wait_for(state="visible", timeout=5000)
            self.assertGreaterEqual(pane.evaluate("(el) => el.getBoundingClientRect().height"), 200)
            font = pane.locator(".pane-file-row").first.evaluate("(el) => getComputedStyle(el).fontFamily")
            self.assertNotIn("Mono", font)
        finally:
            page.close()

    def open_review(self, width, height, theme="dark"):
        """A page at `width` x `height` with the rename row's Review pane open."""
        page = self.browser.new_page(viewport={"width": width, "height": height}, color_scheme=theme)
        page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
        page.click(f"[data-id='{SID}']", timeout=5000)
        page.wait_for_selector(".files-changed-card >> nth=5", state="attached", timeout=5000)
        page.locator(".files-changed-card").nth(4).locator(".files-changed-header").click()
        page.locator("#diff-pane").wait_for(state="visible", timeout=5000)
        return page

    def test_opening_review_never_crushes_the_browser_panel(self):
        for theme in ("dark", "light"):
            page = self.open_review(1600, 900, theme)
            try:
                got = page.evaluate(
                    """() => {
                      const panel = document.querySelector('.browser-panel');
                      const box = panel.getBoundingClientRect();
                      const tab = Array.from(panel.querySelectorAll('button'))
                        .find((b) => b.getAttribute('aria-label') === 'New tab' || b.title === 'New tab');
                      return { bottom: box.bottom, tab: tab.getBoundingClientRect().bottom };
                    }"""
                )
                # The tab row stays whole inside the panel.
                self.assertLessEqual(got["tab"], got["bottom"], (theme, got))
            finally:
                page.close()

    def test_the_review_pane_shows_the_selected_file_and_names_its_diff(self):
        page = self.open_review(1600, 900)
        try:
            got = page.evaluate(
                """() => {
                  const list = document.querySelector('#diff-pane .pane-file-list').getBoundingClientRect();
                  const row = document.querySelector('#diff-pane [aria-current="true"]').getBoundingClientRect();
                  const rows = Array.from(document.querySelectorAll('#diff-pane .pane-file-row'))
                    .map((el) => el.getBoundingClientRect()).map((b) => [b.top, b.bottom]);
                  return { list: [list.top, list.bottom], row: [row.top, row.bottom], rows,
                    title: document.querySelector('#diff-pane .pane-diff-title').textContent.trim() };
                }"""
            )
            self.assertGreaterEqual(got["row"][0], got["list"][0] - 0.5, got)
            self.assertLessEqual(got["row"][1], got["list"][1] + 0.5, got)
            self.assertEqual(got["title"], "old.txt \u2192 new.txt")
            # No row is left half hidden across the list's top edge.
            top = got["list"][0]
            cut = [r for r in got["rows"] if r[0] < top - 0.5 and r[1] > top + 0.5]
            self.assertEqual(cut, [], got)
            # At least three whole rows fit before the list scrolls.
            self.assertGreaterEqual(got["list"][1] - got["list"][0], 3 * 27)
        finally:
            page.close()

    def test_no_files_changed_row_widens_its_card(self):
        widths = self.card(3).locator(".files-changed-body").evaluate("(el) => [el.scrollWidth, el.clientWidth]")
        self.assertEqual(widths[0], widths[1])

    # --- gate five ---

    def test_a_changed_line_starting_with_dashes_or_pluses_is_a_change(self):
        # A removed `-- note` is `--- note` in the diff and an added `++i;`
        # is `+++i;`: both count and draw as changes, never as headers, and
        # no card falls back to the raw diff text.
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.setCwd('C:/w');
              const run = (id, name, input, content) => {
                t.apply('user', { text: 'go' });
                t.apply('tool.call', { id, name, input, delegated: name !== 'apply_patch' });
                t.apply('tool.result', { id, name, is_error: false, content });
                t.apply('turn.done', { stop: { reason: 'end' } });
              };
              run('e', 'Edit', { file_path: 'C:/w/q.sql', old_string: '-- old note\\nselect 1;', new_string: 'select 1;' },
                'The file C:/w/q.sql has been updated successfully.');
              run('m', 'Edit', { file_path: 'C:/w/a.md', old_string: '# A\\n\\n---\\n\\n# B', new_string: '# A\\n\\n# B' },
                'The file C:/w/a.md has been updated successfully.');
              run('p', 'apply_patch', { patch: '*** Begin Patch\\n*** Update File: c.c\\n@@\\n x;\\n+++i;\\n*** End Patch' },
                { applied: ['c.c'], deleted: [] });
              const cards = Array.from(host.querySelectorAll('.files-changed-card'));
              const tools = Array.from(host.querySelectorAll('.tool-card'));
              const out = {
                titles: cards.map((c) => c.querySelector('.files-changed-title').textContent.trim()),
                cardCounts: cards.map((c) => c.querySelector('.files-changed-stat').textContent.trim()),
                toolCounts: tools.map((c) => c.querySelector('.tool-card-path-stat').textContent.trim()),
                raw: host.querySelectorAll('.inline-diff pre').length,
                removed: Array.from(tools[0].querySelectorAll('.diff-removed')).map((l) => l.textContent),
                ruleLines: tools[1].querySelectorAll('.diff-removed').length,
                addedInc: Array.from(tools[2].querySelectorAll('.diff-added')).map((l) => l.textContent),
              };
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(got["titles"], ["Edited q.sql", "Edited a.md", "Edited c.c"])
        self.assertEqual(got["cardCounts"], ["+0 -1", "+0 -2", "+1 -0"])
        self.assertEqual(got["toolCounts"], ["+0 -1", "+0 -2", "+1 -0"])
        self.assertEqual(got["raw"], 0)
        self.assertEqual(got["removed"], ["1--- old note"])
        self.assertEqual(got["ruleLines"], 2)
        self.assertEqual(got["addedInc"], ["2+++i;"])

    def test_the_review_pane_reads_a_file_edited_twice_as_its_card_does(self):
        # Two Edits to one file in a turn: the card's row and the Review
        # pane's row for the file the row click names carry the same counts
        # and the same joined diff.
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.setCwd('C:/w');
              t.apply('user', { text: 'go' });
              const edit = (id, file_path, old_string, new_string) => {
                t.apply('tool.call', { id, name: 'Edit', delegated: true, input: { file_path, old_string, new_string } });
                t.apply('tool.result', { id, delegated: true, is_error: false, content: 'The file has been updated successfully.' });
              };
              edit('1', 'C:/w/a.rs', 'a\\nb\\nx', 'a\\nc\\nx');
              edit('2', './a.rs', 'c', 'd');
              t.apply('turn.done', { stop: { reason: 'end' } });
              let detail = null;
              host.addEventListener('omnix:open-diff-file', (e) => { detail = e.detail; e.detail.shown = true; });
              const card = host.querySelector('.files-changed-card');
              card.querySelector('.files-changed-header').click();
              const pane = t.getFilesChanged();
              const row = pane.find((f) => f.key === detail.key);
              const out = {
                title: card.querySelector('.files-changed-title').textContent.trim(),
                card: card.querySelector('.files-changed-stat').textContent.trim(),
                paneRows: pane.length,
                pane: row && `+${row.added} -${row.removed}`,
                diff: row && row.diff,
              };
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(got["title"], "Edited a.rs")
        self.assertEqual(got["card"], "+2 -2")
        self.assertEqual(got["paneRows"], 1)
        self.assertEqual(got["pane"], "+2 -2")
        self.assertEqual(got["diff"], " a\n-b\n+c\n x\n-c\n+d")

    def test_a_parked_call_reads_as_waiting_for_approval(self):
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              const input = { patch: '*** Begin Patch\\n*** Add File: n.txt\\n+n\\n*** End Patch' };
              t.apply('tool.call', { id: 'p', name: 'apply_patch', input });
              const line = () => host.querySelector('.activity-summary-line').textContent.trim();
              const running = line();
              t.apply('approval.needed', { approval_id: 'a', tool_call_id: 'p', name: 'apply_patch', input });
              const parked = line();
              t.apply('decision', { tool_call_id: 'p', name: 'apply_patch', allow: true, remember: false });
              const allowed = line();
              host.remove();
              return { running, parked, allowed };
            }"""
        )
        self.assertTrue(got["running"].startswith("Running Edit"), got)
        self.assertTrue(got["parked"].startswith("Waiting for approval: Edit"), got)
        self.assertFalse(got["allowed"].startswith("Waiting"), got)

    def _cut_while_running(self, cut):
        # A Bash still running when `cut` closes its streak: the summary
        # line while it runs, whether it spins, and the line after its result.
        return self.page.evaluate(
            """async (cut) => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              const input = { command: 'cargo test' };
              t.apply('tool.call', { id: 'b', name: 'Bash', input });
              if (cut === 'remember') {
                t.apply('approval.needed', { approval_id: 'a', tool_call_id: 'b', name: 'Bash', input });
                t.apply('decision', { tool_call_id: 'b', name: 'Bash', allow: true, remember: true });
              } else {
                t.apply('tool.call', { id: 'g', name: 'Agent', input: { description: 'look', prompt: 'look' } });
              }
              const line = () => host.querySelector('.activity-summary-line');
              const running = line().textContent.trim();
              const spinner = !!line().querySelector('.activity-spinner');
              t.apply('tool.result', { id: 'b', is_error: false, content: 'ok' });
              const done = line().textContent.trim();
              host.remove();
              return { running, spinner, done };
            }""",
            cut,
        )

    def test_a_remembered_allow_on_a_running_call_keeps_its_spinner(self):
        got = self._cut_while_running("remember")
        self.assertTrue(got["running"].startswith("Running cargo test"), got)
        self.assertTrue(got["spinner"], got)
        self.assertTrue(got["done"].startswith("Ran a command"), got)

    def test_an_agent_opening_beside_a_running_call_keeps_its_spinner(self):
        got = self._cut_while_running("agent")
        self.assertTrue(got["running"].startswith("Running cargo test"), got)
        self.assertTrue(got["spinner"], got)
        self.assertTrue(got["done"].startswith("Ran a command"), got)

    def test_the_card_follows_the_reply_before_its_copy_row(self):
        got = self.page.evaluate(
            """async () => {
              const { Transcript } = await import('./js/transcript.js');
              const host = document.createElement('div');
              document.body.appendChild(host);
              const t = new Transcript(host, () => {});
              t.apply('user', { text: 'go' });
              t.apply('tool.call', { id: 'w', name: 'Write', delegated: true, input: { file_path: 'n.txt', content: 'n' } });
              t.apply('tool.result', { id: 'w', delegated: true, is_error: false, content: 'File created successfully at: n.txt' });
              t.apply('text.delta', { text: 'Done.' });
              t.apply('turn.done', { stop: { reason: 'end' } });
              const card = host.querySelector('.files-changed-card');
              const out = [card.previousElementSibling?.textContent.trim(), card.nextElementSibling?.className];
              host.remove();
              return out;
            }"""
        )
        self.assertEqual(got, ["Done.", "assistant-actions"])

    def test_a_denied_chip_ends_flush_and_a_long_summary_keeps_one_line(self):
        page = self.browser.new_page(viewport={"width": 800, "height": 900})
        try:
            page.goto(f"http://127.0.0.1:{UI_PORT}/index.html?port={API_PORT}&token=devtoken")
            got = page.evaluate(
                """async () => {
                  const { Transcript } = await import('./js/transcript.js');
                  const host = document.createElement('div');
                  host.style.width = '400px';
                  document.body.appendChild(host);
                  const t = new Transcript(host, () => {});
                  t.apply('user', { text: 'go' });
                  const long = 'apps/omnix-desktop/ui/js/a-very-long-file-name-that-goes-on-forever.js';
                  t.apply('tool.call', { id: 'w', name: 'Write', delegated: true, input: { file_path: long, content: 'n' } });
                  t.apply('tool.result', { id: 'w', delegated: true, is_error: false, content: 'File created successfully' });
                  t.apply('tool.call', { id: 'd', name: 'Read', input: { file_path: '.env' } });
                  t.apply('approval.needed', { approval_id: 'a', tool_call_id: 'd', name: 'Read', input: { file_path: '.env' } });
                  t.apply('decision', { tool_call_id: 'd', name: 'Read', allow: false, remember: false });
                  t.apply('tool.result', { id: 'd', is_error: true, content: 'denied' });
                  const line = host.querySelector('.activity-summary-line');
                  line.click();
                  const cards = host.querySelectorAll('.tool-card');
                  const header = cards[cards.length - 1].querySelector('.tool-card-header');
                  const chip = header.querySelector('.tool-card-exit');
                  const out = {
                    gap: header.getBoundingClientRect().right - chip.getBoundingClientRect().right,
                    lineHeight: line.querySelector('.activity-summary-text').getBoundingClientRect().height,
                    chevron: line.querySelector('.chevron').getBoundingClientRect().right <= line.getBoundingClientRect().right + 0.5,
                  };
                  host.remove();
                  return out;
                }"""
            )
            self.assertLess(got["gap"], 1, got)
            self.assertLess(got["lineHeight"], 30, got)
            self.assertTrue(got["chevron"], got)
        finally:
            page.close()

    def test_a_several_file_header_turns_its_chevron_while_open(self):
        header = self.card(3).locator(".files-changed-header")
        turned = "(el) => getComputedStyle(el.querySelector(':scope > .chevron')).transform"
        self.assertEqual(header.get_attribute("aria-expanded"), "true")
        self.assertNotEqual(header.evaluate(turned), "none")
        header.click()
        try:
            self.page.wait_for_function(
                "() => getComputedStyle(document.querySelectorAll('.files-changed-card')[3].querySelector('.files-changed-header > .chevron')).transform === 'none'",
                timeout=2000,
            )
        finally:
            header.click()


if __name__ == "__main__":
    unittest.main()
