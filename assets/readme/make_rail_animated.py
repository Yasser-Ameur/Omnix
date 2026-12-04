# Writes assets/readme/rail-animated.svg and assets/readme/rail-animated-preview.png.
"""The route rail, animated once: a request enters, tries the first candidate,
which ends at a dot (skipped) and dims, then switches to the next, which
answers and is drawn solid. The third candidate is never tried, so it stays a
ghost; the held last frame is the router's real outcome, one route skipped,
one answered, not the static mark's full fan. CSS inside the SVG, so it plays where GitHub
shows it as an image, with no script; one curve, DESIGN.md's
cubic-bezier(.2,.7,.2,1); under reduced motion every step takes 0.01 s.

Colour: currentColor does not reach an SVG shown as an image, so the ink is
chosen by prefers-color-scheme inside the file (DESIGN.md's ink, both themes).

The preview is a contact sheet of four moments in both themes, rendered in
headless Chromium with the animations paused at each moment.

Run: python assets/readme/make_rail_animated.py (from the repository root).
"""
import io
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
SVG = HERE / "rail-animated.svg"
PREVIEW = HERE / "rail-animated-preview.png"

TOP = "M11 16C14 16 14 8 17 8H20"
MID = "M11 16H29"
LOW = "M11 16C14 16 14 24 17 24H20"


def step(delay, duration):
    return f'style="animation-delay:{delay}s;animation-duration:{duration}s"'


MARKUP = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="128" height="128" fill="none" stroke-linecap="round" stroke-linejoin="round" role="img" aria-label="Omnix rail: a request tries one candidate, is skipped, and the next one answers">
<style>
svg{{color:#111111}}
@media (prefers-color-scheme:dark){{svg{{color:#E7E3DA}}}}
path{{stroke:currentColor}}
circle{{fill:currentColor}}
.ghost{{opacity:.18}}
.draw,.show,.dim{{animation-timing-function:cubic-bezier(.2,.7,.2,1);animation-fill-mode:both}}
.draw{{stroke-dasharray:1 2;stroke-dashoffset:1;animation-name:draw}}
.show{{opacity:0;animation-name:show}}
.dim{{animation-name:dim}}
@keyframes draw{{to{{stroke-dashoffset:0}}}}
@keyframes show{{to{{opacity:1}}}}
@keyframes dim{{to{{opacity:.45}}}}
@media (prefers-reduced-motion:reduce){{.draw,.show,.dim{{animation-duration:.01s!important;animation-delay:0s!important}}}}
</style>
<path class="ghost" d="{TOP}" stroke-width="1.25"/>
<path class="ghost" d="{MID}" stroke-width="1.25"/>
<path class="ghost" d="{LOW}" stroke-width="1.25"/>
<path class="draw" pathLength="1" d="M3 16H11" stroke-width="2.5" {step(0.2, 0.5)}/>
<g class="dim" {step(1.8, 0.4)}>
<path class="draw" pathLength="1" d="{TOP}" stroke-width="1.25" {step(0.7, 0.6)}/>
<circle class="show" cx="21.5" cy="8" r="1.25" {step(1.3, 0.24)}/>
</g>
<path class="draw" pathLength="1" d="{MID}" stroke-width="2.5" {step(1.8, 0.6)}/>
</svg>
"""

# Moments on the sheet, in seconds: entering, trying the first candidate,
# skipped at its dot, switching to the one that answers, at rest.
MOMENTS = (0.5, 1.45, 2.1, 3.0)
GROUNDS = {"dark": ("#0d1117", "#8b949e"), "light": ("#ffffff", "#57606a")}


def sheet(page, theme):
    ground, label = GROUNDS[theme]
    shipped = SVG.read_text(encoding="utf-8")  # the written file, not a second drawing
    cells = "".join(
        f'<figure><div class="mark">{shipped}</div><figcaption>{t:.2f} s</figcaption></figure>'
        for t in MOMENTS
    )
    page.set_content(
        f"""<!doctype html><html><head><style>
        body{{margin:0;background:{ground};font:14px system-ui,sans-serif;color:{label}}}
        main{{display:grid;grid-template-columns:repeat(4,320px);height:360px;align-items:center}}
        figure{{margin:0;display:flex;flex-direction:column;align-items:center;gap:20px}}
        .mark svg{{width:224px;height:224px;display:block}}
        </style></head><body><main>{cells}</main></body></html>"""
    )
    page.evaluate(
        """(moments) => document.querySelectorAll('.mark svg').forEach((svg, i) => {
            for (const a of svg.getAnimations({ subtree: true })) { a.pause(); a.currentTime = moments[i] * 1000; }
        })""",
        list(MOMENTS),
    )
    page.wait_for_timeout(200)
    return Image.open(io.BytesIO(page.screenshot()))


def main():
    SVG.write_text(MARKUP, encoding="utf-8", newline="\n")
    print("wrote", SVG, SVG.stat().st_size, "bytes")
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        rows = []
        for theme in ("dark", "light"):
            page = browser.new_page(viewport={"width": 1280, "height": 360}, color_scheme=theme)
            rows.append(sheet(page, theme))
            page.close()
        browser.close()
    out = Image.new("RGB", (1280, 720))
    for i, row in enumerate(rows):
        out.paste(row.convert("RGB"), (0, 360 * i))
    out.save(PREVIEW, optimize=True)
    print("wrote", PREVIEW, out.size)


if __name__ == "__main__":
    main()
