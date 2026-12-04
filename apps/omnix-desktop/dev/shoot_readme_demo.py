# Writes assets/readme/demo.gif (and its scene PNGs under the scratch folder).
"""The README's walkthrough: one task in the desktop window, six still scenes.

Runs readme_seed.py's session live (the real `omnix serve` over a scripted
model, every home in a scratch folder) and drives the real ui/ in headless
Chromium, dark theme, 1280 x 1100 (the hero's height, so the diff
scene ends between two files, never inside one): the prompt is typed into the composer and
sent with Enter, each approval is given by clicking the card's Allow row, and
a scene is captured at each state a user would pause on. The installed
server's event stream may not match this tree's client, so every scene
reloads the page and reads the session's log, as a replay does.

The scenes are assembled with Pillow, 3 s each and the last held 5 s, at
their own 1280 px width. demo-caption.md says what each one shows.

Run: python dev/shoot_readme_demo.py (from apps/omnix-desktop). Needs
Playwright with Chromium and an `omnix` binary (see readme_seed.py).
"""
import json
import sys
import time
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent))
from readme_seed import MODEL, PROMPT, Seed

OUT = Path(__file__).resolve().parents[3] / "assets" / "readme" / "demo.gif"
WIDTH, HEIGHT = 1280, 1100
HOLD_MS, LAST_MS = 3000, 5000


def count(seed, sid, kind):
    return sum(1 for i in seed.items(sid) if i.get("item") == kind)


def wait_until(test, timeout=60):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if test():
            return
        time.sleep(0.15)
    raise TimeoutError("the session never reached the next scene")


class Window:
    def __init__(self, browser, seed, sid):
        self.seed, self.sid = seed, sid
        self.page = browser.new_page(viewport={"width": WIDTH, "height": HEIGHT}, color_scheme="dark")
        # Settings > Appearance's usage panel off: a scratch home's history
        # (a few minutes of seeded sessions) is not one anyone keeps.
        self.page.add_init_script("localStorage.setItem('omnix:start-usage', '0')")
        # The model the route will pick, chosen in the composer's model chip
        # before the first turn, as a user would; otherwise a fresh session's
        # chip reads "no route yet" in the first scene.
        choice = json.dumps({"provider": "local", "model": MODEL, "effort": None})
        self.page.add_init_script(
            f"localStorage.setItem({json.dumps('omnix:model-picker:' + sid)}, {json.dumps(choice)})")

    def load(self):
        page = self.page
        page.goto(self.seed.url)
        page.wait_for_selector(f"[data-id='{self.sid}']", timeout=10000)
        page.click(f"[data-id='{self.sid}']")
        page.evaluate("document.documentElement.setAttribute('data-theme', 'dark')")
        page.wait_for_timeout(900)
        if page.locator("#rightcol").is_visible():
            page.click("[aria-label='Toggle the browser pane']")
            page.wait_for_timeout(300)

    def settle(self, scroll="bottom"):
        page = self.page
        page.mouse.move(WIDTH - 2, HEIGHT // 2)
        top = "1e6" if scroll == "bottom" else str(scroll)
        page.evaluate(f"document.querySelector('#transcript').scrollTo(0, {top})")
        page.wait_for_timeout(500)

    def card_to_end(self):
        # The approval card is capped at 45% of the window and scrolls inside
        # itself; a three file patch is taller, so the scene shows its end:
        # the last file's diff and the card's three choices.
        self.page.evaluate("document.querySelectorAll('#approval-card, #approval-card *')"
                           ".forEach(e => { e.scrollTop = e.scrollHeight; })")
        # Then back up to a line boundary, so no row shows cut in half at
        # the top: the scroller moves up by what of the cut row is hidden.
        self.page.evaluate("""() => {
          for (const s of document.querySelectorAll('#approval-card, #approval-card *')) {
            if (s.scrollHeight <= s.clientHeight || s.scrollTop === 0) continue;
            const top = s.getBoundingClientRect().top;
            let hidden = 0;
            for (const row of s.querySelectorAll('*')) {
              const r = row.getBoundingClientRect();
              if (r.height > 0 && r.height <= 30 && r.top < top && r.bottom > top) {
                hidden = Math.max(hidden, top - r.top);
              }
            }
            s.scrollTop -= Math.ceil(hidden);
          }
        }""")
        self.page.wait_for_timeout(200)

    def shot(self, scenes, name):
        # A frame with the transcript's floating pill over it is not a state
        # anyone pauses on.
        if self.page.locator(".jump-to-latest").is_visible():
            raise RuntimeError(f"scene {name}: the Jump to latest pill is showing")
        path = scenes / f"{len(list(scenes.glob('*.png'))) + 1:02d}-{name}.png"
        self.page.screenshot(path=str(path))
        print("scene", path.name)


def main():
    with Seed("demo") as seed:
        seed.seed_earlier()
        scenes = seed.root / "scenes"
        scenes.mkdir()
        sid = seed.call("POST", "/sessions", {"capability": "default", "cwd": str(seed.ws),
                                              "tools": ["run_command"]})["id"]
        with sync_playwright() as pw:
            browser = pw.chromium.launch()
            win = Window(browser, seed, sid)
            page = win.page

            # 1. The prompt, typed into the composer.
            win.load()
            field = page.locator("#composer textarea").first
            field.click()
            field.type(PROMPT, delay=4)
            page.mouse.move(WIDTH - 2, HEIGHT // 2)
            page.wait_for_timeout(300)
            win.shot(scenes, "prompt")
            field.press("Enter")

            # 2. The agent has read the three files it needs, all shown, so
            # the folded row's count is the reads on screen.
            wait_until(lambda: count(seed, sid, "tool.result") >= 3)
            win.load()
            page.click(".activity-summary-line")
            win.settle()
            win.shot(scenes, "reading")

            # 3. The patch parks on the approval card.
            wait_until(lambda: count(seed, sid, "approval.needed") >= 1)
            win.load()
            page.wait_for_selector("#approval-card:not([hidden])", timeout=10000)
            win.settle()
            win.card_to_end()
            win.shot(scenes, "approval")

            # 4. Allowed: the edit lands and the test run asks next.
            page.click("#approval-card .allow")
            wait_until(lambda: count(seed, sid, "approval.needed") >= 2)
            win.load()
            page.wait_for_selector("#approval-card:not([hidden])", timeout=10000)
            win.settle()
            win.shot(scenes, "allowed")

            # 5. Allowed again; the turn ends. The tool rows opened on the diff.
            page.click("#approval-card .allow")
            wait_until(lambda: count(seed, sid, "turn.done") >= 1)
            win.load()
            page.click(".activity-summary-line")
            win.settle(scroll=0)
            win.shot(scenes, "diff")

            # 6. The answer, the files changed and what the turn took.
            win.load()
            win.settle()
            win.shot(scenes, "answer")
            browser.close()

    frames = [Image.open(p).convert("RGB") for p in sorted(scenes.glob("*.png"))]
    paletted = [f.quantize(colors=256, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE) for f in frames]
    durations = [HOLD_MS] * (len(frames) - 1) + [LAST_MS]
    OUT.parent.mkdir(parents=True, exist_ok=True)
    paletted[0].save(OUT, save_all=True, append_images=paletted[1:], duration=durations, loop=0, optimize=True)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
