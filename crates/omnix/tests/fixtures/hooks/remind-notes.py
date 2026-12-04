"""Stop hook: asks once for a note when the session edited files.

Reads Claude Code's Stop input on stdin and the transcript it names. When
the transcript shows a Write, Edit or MultiEdit and no Bash command that
ran save_note.py, it exits 2 with the reason on stderr, so the turn goes
on; a stop with stop_hook_active set passes. Stdlib only.
"""

import json
import sys

data = json.load(sys.stdin)
if data.get("stop_hook_active"):
    sys.exit(0)
edited = saved = False
with open(data["transcript_path"], encoding="utf-8") as f:
    for line in f:
        content = json.loads(line).get("message", {}).get("content")
        for block in content if isinstance(content, list) else []:
            if block.get("type") != "tool_use":
                continue
            if block.get("name") in ("Write", "Edit", "MultiEdit"):
                edited = True
            command = str(block.get("input", {}).get("command", ""))
            if block.get("name") == "Bash" and "save_note.py" in command:
                saved = True
if edited and not saved:
    print("remind-notes: this session edited files and saved no note", file=sys.stderr)
    sys.exit(2)
