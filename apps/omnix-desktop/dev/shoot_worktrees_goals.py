"""Proof shots for worktrees and goals, against fake_server.py and the
real ui/ in Chromium, in both themes: the new session form with its
worktree switch, a child card naming its branch, a best of N's compare
card, the goal bar over the loops strip, and the delete dialog's discard
box on a worktree session.

Run: PROOF_DIR=<folder> python dev/shoot_worktrees_goals.py (from
apps/omnix-desktop). Each shot waits for its subject to be fully drawn.
"""
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import test_worktrees_goals as t  # noqa: E402
from playwright.sync_api import sync_playwright  # noqa: E402

OUT = Path(os.environ.get("PROOF_DIR", HERE / "screenshots" / "worktrees-goals"))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    api = subprocess.Popen([sys.executable, str(HERE / "fake_server.py"), str(t.API_PORT)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ui = subprocess.Popen([sys.executable, "-m", "http.server", str(t.UI_PORT), "--bind", "127.0.0.1",
                           "--directory", str(HERE.parent / "ui")],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        t.wait_up(f"{t.API}/health")
        t.wait_up(f"http://127.0.0.1:{t.UI_PORT}/index.html")
        anchor = t.quiet_session("Tokenizer fix")
        parent = t.quiet_session("Split the parser across agents")
        child = t.call("POST", "/dev/worktree_child", {"parent": parent, "title": "Move the lexer"})["id"]
        content = {"child_id": child, "text": "Moved the lexer into src/lex.rs", "aborted": False,
                   "branch": f"omnix/{child}", "changed_files": ["src/lex.rs", "src/lib.rs"], "output": {"ok": True}}
        t.call("POST", "/dev/publish", {"session": parent, "items": [
            {"item": "tool.call", "data": {"id": "done1", "name": "agent_done", "input": {"child_id": child}}},
            {"item": "tool.result", "data": {"id": "done1", "name": "agent_done", "is_error": False, "content": content}},
        ]})
        best = t.quiet_session("Fix the off by one in the tokenizer")
        t.call("POST", f"/sessions/{best}/best-of", {"n": 3})
        goal = t.quiet_session("Make every parser test pass")
        t.call("POST", f"/sessions/{goal}/goal", {"text": "every test in tests/parse.rs passes", "round": 3})
        t.call("POST", f"/sessions/{goal}/loops", {"interval_secs": 300, "prompt": "check the CI run and say what broke"})
        tree = t.quiet_session("Lexer in a worktree", worktree=True)
        with sync_playwright() as p:
            browser = p.chromium.launch()
            for theme in ("light", "dark"):
                page = browser.new_context(viewport={"width": 1280, "height": 860}, color_scheme=theme).new_page()
                page.goto(t.UI)
                page.evaluate("(t) => document.documentElement.setAttribute('data-theme', t)", theme)
                # The new session form, its switch shown for a git folder.
                t_open(page, anchor)
                page.get_by_role("button", name="New session in goals-project").click()
                form = page.get_by_role("dialog", name="New session")
                form.get_by_role("switch").wait_for()
                form.get_by_role("switch").check()
                page.wait_for_timeout(250)
                page.screenshot(path=str(OUT / f"new-session-form-{theme}.png"))
                page.keyboard.press("Escape")
                # A child card with its branch, files and checked answer.
                t_open(page, parent)
                if not page.locator(".rightcol-open").count():
                    page.locator(".titlebar-menu-item button", has_text="View").click()
                    page.locator(".titlebar-dropdown-row", has_text="Toggle right column").click()
                page.locator(".bg-done-row").click()
                branch = page.locator(".bg-card-branch", has_text="2 files changed")
                branch.wait_for()
                branch.scroll_into_view_if_needed()
                page.wait_for_timeout(250)
                page.screenshot(path=str(OUT / f"child-card-branch-{theme}.png"))
                # The compare card.
                t_open(page, best)
                page.locator(".compare-card .compare-row").nth(2).wait_for()
                page.locator(".compare-card").scroll_into_view_if_needed()
                page.wait_for_timeout(250)
                page.screenshot(path=str(OUT / f"compare-card-{theme}.png"))
                # The goal bar over the loops strip.
                t_open(page, goal)
                page.locator(".goal-bar").wait_for()
                page.locator(".loop-strip").wait_for()
                page.wait_for_timeout(250)
                page.screenshot(path=str(OUT / f"goal-bar-{theme}.png"))
                # The delete dialog with its discard box.
                page.locator(f".session-row[data-id='{tree}']").click(button="right")
                page.get_by_role("menuitem", name="Delete").click()
                dialog = page.get_by_role("alertdialog")
                dialog.get_by_role("checkbox", name="Discard its worktree and branch").wait_for()
                page.wait_for_timeout(250)
                page.screenshot(path=str(OUT / f"delete-dialog-{theme}.png"))
                dialog.get_by_role("button", name="Cancel").click()
                page.context.close()
            browser.close()
    finally:
        api.terminate()
        ui.terminate()
    print(f"shots in {OUT}")


def t_open(page, sid):
    page.click(f".session-row[data-id='{sid}']")
    page.wait_for_selector(f".session-row[data-id='{sid}'][aria-current='true']")


if __name__ == "__main__":
    main()
