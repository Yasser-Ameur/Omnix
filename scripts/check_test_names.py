"""Checks that every test function the docs cite by name exists.

A cited name is a backticked snake_case word of four or more parts in
README.md or docs/*.md. It passes when a Rust `fn`, a Python `def` or a
JavaScript `function` of that name exists in the repository. A word that is
no function but appears in the code (a config key, a constant) is not a test
name and is skipped. Prints each miss and exits 1 when there is one.

    py scripts/check_test_names.py
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NAME = re.compile(r"`([a-z][a-z0-9]*(?:_[a-z0-9]+){3,})`")
SKIP = {"target", ".git", "node_modules", "__pycache__"}


def sources():
    for path in ROOT.rglob("*"):
        if path.suffix in {".rs", ".py", ".mjs", ".js", ".ts", ".tsx"} and not SKIP & set(path.parts):
            yield path.read_text(encoding="utf-8", errors="replace")


def main():
    docs = [ROOT / "README.md", *sorted((ROOT / "docs").glob("*.md"))]
    cited = {}
    for doc in docs:
        for name in NAME.findall(doc.read_text(encoding="utf-8")):
            cited.setdefault(name, doc.relative_to(ROOT).as_posix())
    code = "\n".join(sources())
    defined = set(re.findall(r"\b(?:fn|def|function)\s+([a-z][a-z0-9_]*)", code))
    tests = sorted(n for n in cited if n in defined)
    misses = sorted(n for n in cited if n not in defined and n not in code)
    for name in misses:
        print(f"missing: {name} (cited in {cited[name]})")
    print(f"{len(tests)} cited test names found, {len(misses)} missing")
    return 1 if misses else 0


if __name__ == "__main__":
    sys.exit(main())
