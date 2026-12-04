"""UserPromptSubmit hook: names the checklist a prompt calls for.

Reads Claude Code's hook input on stdin and, when the prompt mentions a
release, prints the checklist's name as plain text, which Claude Code
hands to the model as context. Any other prompt prints nothing. Stdlib only.
"""

import json
import sys

data = json.load(sys.stdin)
if "release" in str(data.get("prompt", "")).lower():
    print("prompt-router: the release checklist applies to this prompt")
