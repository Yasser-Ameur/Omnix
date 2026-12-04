"""PreToolUse hook for Bash|PowerShell: refuses a forced git push.

Reads Claude Code's hook input on stdin and exits 2, with the reason on
stderr, when the command pushes with --force or -f. Stdlib only.
"""

import json
import sys

data = json.load(sys.stdin)
words = str(data.get("tool_input", {}).get("command", "")).split()
if "push" in words and ("--force" in words or "-f" in words):
    print("block-force-push: a forced push rewrites shared history", file=sys.stderr)
    sys.exit(2)
