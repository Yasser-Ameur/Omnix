# Writes assets/readme/social-preview.png (1280 x 640, for the repository's Social preview setting).
"""The light hero on the project's paper ground, with the rail mark and name.

Reads hero-light@2x.png beside this file (shoot_readme_hero.py makes it), so
run that first after a UI change. Type is the desktop's own IBM Plex Sans
from apps/omnix-desktop/ui/fonts; colours are DESIGN.md's light theme. The
hero is the real screenshot, scaled down whole to fit beside the text.

Run: python assets/readme/make_social_preview.py (from the repository root).
"""
import base64
import struct
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
FONTS = REPO / "apps" / "omnix-desktop" / "ui" / "fonts"
HERO = HERE / "hero-light@2x.png"
OUT = HERE / "social-preview.png"
MARK = (REPO / "assets" / "rail.svg").read_text(encoding="utf-8")
# The hero whole, as tall as the frame allows less a 24 px margin, right
# aligned with a 48 px margin; read from the PNG header so a reshoot at
# another height still fits.
HERO_W, HERO_H = struct.unpack(">II", HERO.read_bytes()[16:24])
SHOT_H = 640 - 2 * 24
SHOT_W = round(SHOT_H * HERO_W / HERO_H)
SHOT_LEFT = 1280 - 48 - SHOT_W


def data(path, mime):
    return f"data:{mime};base64,{base64.b64encode(path.read_bytes()).decode()}"


PAGE = f"""<!doctype html><html><head><style>
@font-face{{font-family:Plex;font-weight:400;src:url({data(FONTS / "IBMPlexSans-Regular.woff2", "font/woff2")})}}
@font-face{{font-family:Plex;font-weight:600;src:url({data(FONTS / "IBMPlexSans-SemiBold.woff2", "font/woff2")})}}
html,body{{margin:0;width:1280px;height:640px;overflow:hidden;background:#F4F1EA;color:#111111;font-family:Plex}}
.text{{position:absolute;left:64px;top:0;bottom:0;width:340px;display:flex;flex-direction:column;justify-content:center;gap:20px}}
.mark svg{{width:72px;height:72px;display:block;color:#111111}}
h1{{margin:0;font-size:60px;font-weight:600;line-height:1}}
p{{margin:0;font-size:24px;line-height:1.4;color:#4A4741}}
.shot{{position:absolute;left:{SHOT_LEFT}px;top:24px;width:{SHOT_W}px;border-radius:10px;border:1px solid #D9D4C9;
  box-shadow:0 8px 24px rgba(0,0,0,.12);overflow:hidden;background:#fff}}
.shot img{{display:block;width:100%}}
</style></head><body>
<div class="text"><div class="mark">{MARK}</div><h1>Omnix</h1>
<p>A coding agent you run on your own machine, with your own API keys or local models.</p></div>
<div class="shot"><img src="{data(HERO, "image/png")}" alt=""></div>
</body></html>"""


def main():
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        page = browser.new_page(viewport={"width": 1280, "height": 640})
        page.set_content(PAGE)
        page.wait_for_load_state("load")
        page.evaluate("document.fonts.ready")
        page.wait_for_timeout(300)
        page.screenshot(path=str(OUT))
        browser.close()
    print("wrote", OUT, OUT.stat().st_size, "bytes")


if __name__ == "__main__":
    main()
