"""PostToolUse hook for Edit|Write: names a tracked file the new text copies.

Reads Claude Code's hook input on stdin, takes every `def` line of the text
written, and when a file git tracks already holds one of them, prints
additionalContext naming that file. Stdlib only.
"""

import json
import os
import subprocess
import sys

data = json.load(sys.stdin)
tool_input = data.get("tool_input", {})
written = str(tool_input.get("content") or tool_input.get("new_string") or "")
heads = {line.strip() for line in written.splitlines() if line.strip().startswith("def ")}
cwd = data.get("cwd") or os.getcwd()
listed = subprocess.run(["git", "ls-files"], capture_output=True, text=True, cwd=cwd)
for name in listed.stdout.split():
    with open(os.path.join(cwd, name), encoding="utf-8", errors="replace") as f:
        text = f.read()
    if heads and any(head in text for head in heads):
        context = f"name-copies: the new text repeats a function from {name}"
        output = {"hookEventName": "PostToolUse", "additionalContext": context}
        print(json.dumps({"hookSpecificOutput": output}))
        break
