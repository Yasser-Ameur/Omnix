"""Renders the rail mark (DESIGN.md "Motif and mark") from assets/rail.svg
as the app icon, in the --pet amber: icons/icon.ico (the Windows exe
resource and the window and taskbar icon), icons/32x32.png and
icons/icon.png, the three files tauri.conf.json names, and
icons/tray-32.rgba, the tray icon's raw pixels. The geometry is read
from the SVG itself (its M, H and C path commands, its circles, each part's
stroke width), so the icon cannot drift from the mark; no SVG renderer is
added to the Rust build, this runs once, offline, at dev time, from
apps/omnix-desktop: `python dev/make_icon.py`.
"""
import re
from pathlib import Path

from PIL import Image, ImageDraw

AMBER = (0xE0, 0xA6, 0x3A, 255)
SVG = Path(__file__).resolve().parents[3] / "assets" / "rail.svg"
SUPER = 8  # drawn this many times larger, then downsampled, for smooth edges


def parts(svg: str):
    """Yields ("stroke", points, width) and ("dot", (cx, cy), r) in the
    32 unit viewBox."""
    for tag, body in re.findall(r"<(path|circle) ([^>]*?)/>", svg):
        attrs = dict(re.findall(r'([\w-]+)="([^"]*)"', body))
        if tag == "circle":
            yield "dot", (float(attrs["cx"]), float(attrs["cy"])), float(attrs["r"])
            continue
        tokens = re.findall(r"[MHC]|-?\d+(?:\.\d+)?", attrs["d"])
        points, i, cmd = [], 0, None
        while i < len(tokens):
            if tokens[i] in "MHC":
                cmd, i = tokens[i], i + 1
                continue
            if cmd == "M":
                points.append((float(tokens[i]), float(tokens[i + 1])))
                i += 2
            elif cmd == "H":
                points.append((float(tokens[i]), points[-1][1]))
                i += 1
            elif cmd == "C":
                p0 = points[-1]
                c1, c2, p3 = [(float(tokens[i + k]), float(tokens[i + k + 1])) for k in (0, 2, 4)]
                for n in range(1, 25):
                    t = n / 24
                    u = 1 - t
                    points.append(tuple(
                        u**3 * p0[a] + 3 * u * u * t * c1[a] + 3 * u * t * t * c2[a] + t**3 * p3[a]
                        for a in (0, 1)
                    ))
                i += 6
        yield "stroke", points, float(attrs["stroke-width"])


def draw_rail(size: int, svg: str) -> Image.Image:
    big = size * SUPER
    scale = big / 32
    img = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    for kind, geo, w in parts(svg):
        if kind == "dot":
            (cx, cy), r = geo, w * scale
            d.ellipse([cx * scale - r, cy * scale - r, cx * scale + r, cy * scale + r], fill=AMBER)
            continue
        # A thin stroke never drops under one output pixel, so the two
        # skipped candidates still read at 16 px.
        width = max(w * scale, SUPER)
        pts = [(x * scale, y * scale) for x, y in geo]
        d.line(pts, fill=AMBER, width=round(width), joint="curve")
        r = width / 2
        for x, y in (pts[0], pts[-1]):  # round caps, as the SVG's linecap
            d.ellipse([x - r, y - r, x + r, y + r], fill=AMBER)
    return img.resize((size, size), Image.LANCZOS)


def main() -> None:
    svg = SVG.read_text(encoding="utf-8")
    sizes = [16, 24, 32, 48, 64, 128, 256]
    images = {s: draw_rail(s, svg) for s in sizes}
    images[256].save("icons/icon.ico", sizes=[(s, s) for s in sizes], append_images=[images[s] for s in sizes[:-1]])
    images[256].save("icons/icon.png")
    images[32].save("icons/32x32.png")
    # The tray's own pixels, straight RGBA rows, which `src/tray.rs` embeds
    # with `include_bytes!`, so the tray needs no image decoder.
    Path("icons/tray-32.rgba").write_bytes(images[32].tobytes())
    print("wrote icons/icon.ico, icons/32x32.png, icons/icon.png and icons/tray-32.rgba from", SVG.name)


if __name__ == "__main__":
    main()
