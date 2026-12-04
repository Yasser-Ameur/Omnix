# Changelog

All notable changes to this project are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.2.0] - 2026-12-04

The first public version. The tag `v0.2.0` marks the source; no prebuilt binaries are published for it.

### Added

- A native agent loop with Anthropic, OpenAI, DeepSeek and local providers, and the `claude_code` and `codex` subscription transports that run the vendor's own CLI.
- A router with ordered candidates per capability, a quality floor, per provider cooldowns, a price table and a JSONL run log, with `omnix bench` and `omnix prices --check`.
- A local server (`omnix serve`), a terminal client and a Tauri desktop client over the same server. The server keeps each session's row in `runs/index.jsonl` and coalesces streamed deltas.
- An OS sandbox for `run_command` and `apply_patch`, with three modes and an `enforcement` report per backend.
- An MCP client for the loop, project and user settings, permission rules and hooks read as Claude Code reads them, and mods that run in an embedded JavaScript runtime.
- Child agents as sessions, git worktree isolation, goals, a `monitor` tool and prompt slots.
- Idle compaction, which sends the summariser the transcript fenced as data and cut to its window, run folder retention, per candidate compaction thresholds and effort presets.
- A usage panel and history in the desktop client, a usage window guard, and a mascot that follows the run's state.
- A plugin host, with `plugins/hello` as the example, and three example mods under `mods/`.
- Local dictation with a bench command.
- Secret values masked in command output before it is kept, spilled or streamed, and in `request-prefix.json`.
