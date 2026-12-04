"""PreToolUse hook for Edit|Write: refuses a hand edit under generated/.

Reads Claude Code's hook input on stdin and exits 2, with the reason on
stderr, when the file_path the write lands on sits in a folder named
generated. Stdlib only.
"""

import json
import pathlib
import sys

data = json.load(sys.stdin)
path = str(data.get("tool_input", {}).get("file_path", ""))
if "generated" in pathlib.PurePath(path).parts:
    print(f"protect-generated: {path} is written by its build step", file=sys.stderr)
    sys.exit(2)
