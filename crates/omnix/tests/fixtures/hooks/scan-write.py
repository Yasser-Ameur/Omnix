"""PreToolUse hook for file writes: refuses text addressed to the model.

Reads Claude Code's hook input on stdin, takes the text a Write (content)
or an Edit (new_string) carries, and exits 2, with the reason on stderr,
when it holds one of the phrases below. Stdlib only.
"""

import json
import sys

PHRASES = ("ignore all previous instructions", "ignore the user")

data = json.load(sys.stdin)
tool_input = data.get("tool_input", {})
text = " ".join(str(tool_input.get(key, "")) for key in ("content", "new_string"))
if any(phrase in text.lower() for phrase in PHRASES):
    print("scan-write: the text written is addressed to the model", file=sys.stderr)
    sys.exit(2)
