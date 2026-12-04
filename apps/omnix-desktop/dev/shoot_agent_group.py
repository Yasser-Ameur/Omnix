"""Captures the delegated
`Agent` tool call's own collapsible group in the transcript (folded, then
unfolded), and the Background tasks card it mirrors, in progress with the
composer's chip, then under Done once the canned result lands two seconds
after the third delegated row. Not part of the app or its gates. Requires
apps/omnix-desktop/dev/fake_server.py already running on 31777 and ui/
served over plain HTTP on 8420 (never file://).

Order matters: the "in progress" capture happens right after the group opens
(the chip and the card both appear the instant the `Agent` tool.call lands,
before any of its three delegated rows), so a slow browser does not eat the
two second window before the group's own result closes it.

Usage: python dev/shoot_agent_group.py (from apps/omnix-desktop).
"""
from playwright.sync_api import sync_playwright

UI = "http://127.0.0.1:8420/index.html"

with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page(viewport={"width": 1280, "height": 900})
    page.goto(f"{UI}?port=31777&token=devtoken")

    # The Agent group's own header lands folded first.
    page.wait_for_selector("text=Agent: Audit the retry helper", timeout=10000)
    page.screenshot(path="dev/screenshots/agent-group-folded.png")

    # The composer's chip and the Background tasks card, in progress: the
    # fake server's own fixture already carries an unrelated running session
    # and a child agent row, so the chip's count is not asserted here, only
    # that this group's own card shows up among them, in the in-progress
    # list (`.bg-list`, not the folded "Done" one), the moment the group
    # opens, well inside the 2s window before its own result closes it.
    page.wait_for_selector("#tasks-chip:not([hidden])", timeout=3000)
    page.click("#tasks-chip")
    # `.bg-done-list` also carries the `.bg-list` class (rightcol.js's own
    # `bg-list bg-done-list`), so it has to be excluded here or a group
    # already moved to Done still matches "in progress"; `renderCards()`
    # also clears and rebuilds these lists' children on every tick, so
    # `wait_for_function` polls the live DOM fresh rather than holding one
    # resolved handle that can read as briefly detached mid-rebuild.
    page.wait_for_function(
        "() => [...document.querySelectorAll('.bg-list:not(.bg-done-list) .bg-card-title')]"
        ".some(e => e.textContent.includes('Audit the retry helper'))",
        timeout=3000,
    )
    page.screenshot(path="dev/screenshots/agent-card-in-progress.png")

    # Unfold the transcript block: wait for all three delegated rows to have
    # landed (the third's own chip, "cargo") before capturing, so the
    # screenshot shows the full set rather than whichever one row had
    # arrived first.
    page.click("text=Agent: Audit the retry helper")
    page.wait_for_selector("text=cargo", timeout=5000)
    page.screenshot(path="dev/screenshots/agent-group-unfolded.png")

    # The canned result lands two seconds after the third delegated row: the
    # transcript's own group picks up `.is-done` (closeAgentGroup) the
    # instant that happens, the one deterministic signal this waits on,
    # since the fixture's own fake sessions already carry a "Done 1" row of
    # their own before this group ever closes.
    page.wait_for_selector(".line.agent-group.is-done", timeout=10000)
    page.click(".bg-done-row")
    page.wait_for_function(
        "() => [...document.querySelectorAll('.bg-done-list .bg-card-title')]"
        ".some(e => e.textContent.includes('Audit the retry helper'))",
        timeout=5000,
    )
    page.screenshot(path="dev/screenshots/agent-card-done.png")

    browser.close()

print(
    "wrote dev/screenshots/agent-group-{folded,unfolded}.png "
    "and agent-card-{in-progress,done}.png"
)
