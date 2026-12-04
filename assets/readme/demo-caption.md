# demo.gif, scene by scene

1. A new session in the `atlas` project, its two earlier sessions in the sidebar. The new session is titled `default`, the name of the route it runs on, as any session is until its first message gives it a title; the prompt asking to rank search hits by score and add a `--limit` flag is typed into the composer. The model chip reads `qwen3 coder:30B`, the route's model, picked in the chip before the first turn. The usage panel is off in Settings, since a scratch home has no history worth showing.
2. Sent, the agent reads `src/atlas/search.py`, `src/atlas/cli.py` and `tests/test_search.py`, all three shown opened under the `Read 3 files` row.
3. Its patch to three files parks on the approval card, which shows each file's diff before anything is written; the card scrolls, and the scene shows its end, its first visible line whole: the last file, `tests/test_search.py`, and the card's three choices, `Yes`, `Yes, for this session` and `No, and tell the model what to do instead`.
4. The edit is allowed and applied, and the test run, `python -m pytest -q`, asks for its own approval.
5. Allowed again, the turn ends; its tool rows open on the applied diff of `search.py` and `cli.py`. The gutter gives a removed line its old number and every other line its number in the new file.
6. The answer, the files changed card with each file's `+N -N`, and the line saying how long the turn worked and how many tokens it used (`Worked for 15s, 7.2k tokens, 0 cached` in this take).

The window, the server, the tools, the files, the diff and the test run are real: `omnix serve` ran the session in a scratch home, and pytest really passed. The model did not: the route names a local model, and a script on loopback (`apps/omnix-desktop/dev/readme_seed.py`) plays its replies one step at a time.
