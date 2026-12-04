# guard

Refuses a recursive forced removal in Bash (`rm -rf` and its spellings:
quoted, escaped, grouped, under `sh -c`, long flags and their prefixes),
and refuses the call too if its own check fails. Best effort: a command
built at run time (`rm${IFS}-rf`, `$'rm'`) passes it. It also notes each
PreToolUse it sees in the transcript.

- Run: `omnix serve --mod-dir mods/guard`.
- Check: `omnix mods validate mods/guard`.
- Test: `omnix mods test mods/guard`.
