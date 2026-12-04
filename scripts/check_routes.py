"""Checks that every route `omnix serve` answers is listed in docs/omnix.md 4.10.

Reads the router in apps/omnix/src/serve.rs: the `(method, [segments])`
arms of `route`, and the paths `handle` answers before it. A segment that
binds a name is a placeholder, written `{...}` in the docs; a route whose
segments end in `..` is matched by its prefix. Prints each route missing from
the section and exits 1 when there is one.

    py scripts/check_routes.py
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SERVE = ROOT / "apps" / "omnix" / "src" / "serve.rs"
DOC = ROOT / "docs" / "omnix.md"
METHODS = "GET|POST|PUT|DELETE|PATCH"


def segments(body):
    """The alternatives of one `[...]` pattern, each a list of segments."""
    paths = [[]]
    for part in [p.strip() for p in body.split(",") if p.strip()]:
        literals = re.findall(r'"([^"]*)"', part)
        if part == "..":
            choices = ["*"]
        elif literals:
            choices = literals
        else:
            choices = ["{}"]
        paths = [p + [c] for p in paths for c in choices]
    return paths


def routes():
    src = SERVE.read_text(encoding="utf-8")
    found = set()
    arm = re.compile(r'\(\s*("(?:' + METHODS + r')"|_)\s*,\s*\[([^\]]*)\]\s*,?\s*\)\s*(?:if [^=]*)?=>', re.S)
    for method, body in arm.findall(src):
        for path in segments(body):
            found.add((method.strip('"') if method != "_" else "ANY", "/" + "/".join(path)))
    early = re.compile(r'method == "(' + METHODS + r')"\s*&&\s*(?:segments\.as_slice\(\) ==|matches!\(segments\.as_slice\(\),)\s*\[([^\]]*)\]')
    for method, body in early.findall(src):
        for path in segments(body):
            found.add((method, "/" + "/".join(path)))
    for method, path in re.findall(r'req\.method\.eq_ignore_ascii_case\("(' + METHODS + r')"\)\s*&&\s*req\.path == "([^"]+)"', src):
        found.add((method, path))
    found.add(("GET", "/launch-config"))
    for prefix in ("plugins", "remote", "mods"):
        found.add(("ANY", f"/{prefix}/*"))
    return sorted(found, key=lambda r: (r[1], r[0]))


def section():
    text = DOC.read_text(encoding="utf-8")
    start = text.index("### 4.10 The server")
    end = text.index("### 4.11", start)
    return re.sub(r"\{[^}/]*\}", "{}", text[start:end])


def listed(method, path, doc):
    if path.endswith("/*"):
        return path[:-1] in doc or path[:-2] + "/" in doc
    for line in doc.splitlines():
        cells = line.replace("\\|", "")
        # A row names a path whole, or as `/verb` after an earlier path of the
        # same row (`/sessions/{id}/archive`, `/unarchive`).
        head, _, last = path.rpartition("/")
        named = path in cells or (f"`/{last}`" in cells and head + "/" in cells)
        if named and (method == "ANY" or method in cells or "<any route>" in cells):
            return True
    return False


def main():
    doc = section()
    found = routes()
    missing = [(m, p) for m, p in found if not listed(m, p, doc)]
    for m, p in missing:
        print(f"missing from 4.10: {m} {p}")
    print(f"{len(found)} routes, {len(missing)} missing")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
