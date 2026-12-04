"""The cuts of a read run that test_tool_grouping.py leaves out.

Only consecutive successful reads merge (Codex's `exec_cell/render.rs`):
reads on both sides of a search are two runs, never one run of four, and a
read a Stop cut off keeps its own row beside the run it would have joined.
The summary line still counts every file read, in Claude desktop's words.

Drives the real ui/ in headless Chromium (Playwright) against
dev/fake_server.py's read cuts session, one turn per case.

Run: python -m pytest dev/test_read_run_cuts.py (from apps/omnix-desktop).
"""
import unittest

from session_page_harness import SessionPageTest

API_PORT = 31516
UI_PORT = 31517
SID = "grouping-run-cuts"


class ReadRunCutsTest(SessionPageTest):
    API_PORT = API_PORT
    UI_PORT = UI_PORT
    SID = SID
    READY = ".activity-summary >> nth=1"

    def test_reads_on_both_sides_of_a_search_are_two_runs(self):
        rows = self.rows(0)
        self.assertEqual(len(rows), 3, rows)
        self.assertTrue(rows[0].startswith("Read 2 files"), rows[0])
        self.assertIn("a.rs, b.rs", rows[0])
        self.assertIn("fn parse", rows[1])
        self.assertTrue(rows[2].startswith("Read 2 files"), rows[2])
        self.assertIn("c.rs, d.rs", rows[2])

    def test_a_split_run_still_counts_every_file_in_the_summary(self):
        self.assertEqual(self.line_text(0), "Read 4 files, searched code")

    def test_a_read_a_stop_cut_off_keeps_its_own_row(self):
        rows = self.rows(1)
        self.assertEqual(len(rows), 2, rows)
        self.assertTrue(rows[0].startswith("Read 2 files"), rows[0])
        self.assertIn("lex.rs, token.rs", rows[0])
        self.assertIn("span.rs", rows[1])
        self.assertFalse(rows[1].startswith("Read 3 files"), rows[1])
        self.assertNotIn("lex.rs", rows[1])
        self.assertIn("Interrupted", rows[1])
        self.assertNotIn("Failed", rows[1])


if __name__ == "__main__":
    unittest.main()
