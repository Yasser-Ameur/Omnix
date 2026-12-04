# Writes assets/readme/hero-dark.png, hero-light.png, hero-dark@2x.png and hero-light@2x.png.
"""The README's hero pair: the desktop window on a finished session.

Runs readme_seed.py's session (the real `omnix serve` over a scripted model,
every home in a scratch folder), then opens the real ui/ in headless
Chromium at 1280 x 1100, once at device scale 1 and once at 2 per theme, with
the right column closed so the transcript has the width and the turn's
tool rows opened: the reads folded into one row, then the patch's diff. At
1100 px tall the transcript ends right after the second file's diff, so no
file's diff is cut part way through.

Run: python dev/shoot_readme_hero.py (from apps/omnix-desktop). Needs
Playwright with Chromium and an `omnix` binary (see readme_seed.py).
"""
import sys
from pathlib import Path

from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent))
from readme_seed import PROMPT, TITLE, Seed

OUT = Path(__file__).resolve().parents[3] / "assets" / "readme"
WIDTH, HEIGHT = 1280, 1100


def open_session(browser, seed, sid, theme, scale):
    page = browser.new_page(viewport={"width": WIDTH, "height": HEIGHT},
                            device_scale_factor=scale, color_scheme=theme)
    page.goto(seed.url)
    page.wait_for_selector(f"[data-id='{sid}']", timeout=10000)
    page.click(f"[data-id='{sid}']")
    page.evaluate(f"document.documentElement.setAttribute('data-theme', '{theme}')")
    page.wait_for_selector(".files-changed-card", timeout=10000)
    return page


def compose(page):
    # The right column gives its width to the transcript.
    if page.locator("#rightcol").is_visible():
        page.click("[aria-label='Toggle the browser pane']")
    page.wait_for_timeout(300)
    # The turn's tool rows, opened: the reads folded into one row, the
    # patch's card with its diff, the test run.
    page.click(".activity-summary-line")
    page.wait_for_timeout(300)
    page.evaluate("document.activeElement && document.activeElement.blur()")
    page.mouse.move(WIDTH - 2, HEIGHT // 2)
    page.evaluate("document.querySelector('#transcript').scrollTo(0, 0)")
    page.wait_for_timeout(600)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    with Seed("hero") as seed:
        seed.seed_earlier()
        sid = seed.start(PROMPT)
        seed.run_through(sid)
        seed.rename(sid, TITLE)
        # The open session reads as seen in all four shots, as it would for
        # a person reading it: no unread dot that only the first shot shows
        # before its own window marks it read.
        last = max(i.get("seq", 0) for i in seed.items(sid))
        seed.call("POST", f"/sessions/{sid}/read", {"seq": last})
        with sync_playwright() as pw:
            browser = pw.chromium.launch()
            for theme in ("dark", "light"):
                for scale, suffix in ((1, ""), (2, "@2x")):
                    page = open_session(browser, seed, sid, theme, scale)
                    compose(page)
                    if page.locator(".jump-to-latest").is_visible():
                        raise RuntimeError("the Jump to latest pill is over the hero")
                    path = OUT / f"hero-{theme}{suffix}.png"
                    page.screenshot(path=str(path))
                    print("wrote", path)
                    page.close()
            browser.close()


if __name__ == "__main__":
    main()
