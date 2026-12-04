"""SessionStart hook: prints a project rule as plain text.

Claude Code hands a SessionStart hook's plain stdout to the model as
context. Stdlib only.
"""

print("session-brief: read NOTES.md before changing code")
