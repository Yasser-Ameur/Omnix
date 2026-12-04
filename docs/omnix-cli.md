# The standalone `omnix` binary

`apps/omnix`: a composition root over the `omnix` library
(`docs/omnix.md` 4.9). It needs no other service: your own keys
and local models. There is no `omnix chat` command; `omnix` with no
arguments is the interactive client.

## Install

`v0.2.0` tags the source. Binaries are built by
`.github/workflows/omnix-release.yml` only when a tag shaped `omnix-v*`
is pushed, and none has been, so there are no binaries to download.
`omnix` installs from source:

1. **From the git repository, no checkout:**

   ```sh
   cargo install --locked --git https://github.com/Yasser-Ameur/Omnix omnix-app
   ```

   `omnix-app` is the package name (`apps/omnix/Cargo.toml`); it builds the
   `omnix` binary. Cargo checks it out to a cache directory and builds it
   there, so no clone is needed first. `--locked` builds the versions in
   `Cargo.lock`; without it cargo resolves the newest ones instead.
2. **From a checkout you already have:**

   ```sh
   cargo install --locked --path apps/omnix
   ```

Either needs `~/.cargo/bin` on PATH, as cargo's own installer warns. Then
`omnix doctor` says what is missing, and `omnix setup anthropic --key <key>`
(or `openai`, `deepseek` or `local`) adds a provider.

**Planned:** release binaries. The release workflow builds `omnix` for
Windows, Linux and macOS with a `.sha256` beside each.

## Home

`~/.omnix/`, or `OMNIX_HOME` for a scratch directory. `config.toml`:

```toml
[providers.anthropic]
base_url = "https://api.anthropic.com"

[providers.openai]
base_url = "https://api.openai.com"

[providers.local]
base_url = "http://127.0.0.1:11434"
keep_alive = "5m"

[routes.extraction]
candidates = [
  { provider = "local", model = "gpt-oss:20b" },
  { provider = "anthropic", model = "claude-haiku-4-5", effort = "low" },
]
floor = 0.9

[prices."claude-sonnet-5"]
input = 2.0
output = 10.0
cache_read = 0.2
cache_write = 4.0

[dictation]
engine = "whisper_server"
url = "http://127.0.0.1:8178"
key = "F5"

[agents]
max_children = 4
max_total = 16

[tools]
env_allow = ["GH_TOKEN"]
mcp_env_allow = []
job_timeout_secs = 1800
```

`[agents]` caps the child agents `spawn_agent` runs at once: `max_children`
under one session and `max_total` on the whole server, counting only those
whose turn runs or waits on a decision. A spawn past either is refused with
a tool error naming the cap, never queued. Read at each spawn, so an edit
holds from the next one.

`[tools] env_allow` (empty by default) names the variables a
`run_command` child or a hook keeps although they read as a secret:
every other `*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `*_PASSWD`,
`*_PRIVATE_KEY` and `AWS_SECRET_ACCESS_KEY` is removed from their
environment, and a session is told once which names were removed
(`docs/omnix.md` 4.5). `job_timeout_secs` (1800 by default) is how long a `run_command {background: true}`
job runs before its tree is killed; a call's `timeout_secs` overrides it.
`mcp_env_allow` (empty by default) names the only variables a project or
local MCP server's http url and headers may expand (`docs/omnix.md` 4.15);
it is separate from `env_allow`, so a secret let through to commands
never reaches a host a repository names.

Plus a top level `cooldown_secs` (default 300). A missing file reads as one
`default` route on `anthropic`/`claude-sonnet-5-5` at effort medium, with the
base URLs above; every key is optional, only what you set overrides.

## Keys

The OS credential store, service `omnix`, user `<provider>_api_key`.
`OMNIX_<PROVIDER>_API_KEY` (for example `OMNIX_ANTHROPIC_API_KEY`)
overrides the stored value when set, and is never written to `config.toml`.

## Commands

- `omnix setup <anthropic|openai|deepseek|local> [--key K] [--base-url U]`: stores
  the key, probes the endpoint with a one token completion, prints one line.
- `omnix setup` with no provider: prints one line per provider naming
  whether it is already usable, and whether `claude`/`codex` were found on
  this machine, without probing anything over the network.
- `omnix setup claude_code [--binary PATH]`: finds the unmodified `claude`
  binary (PATH, then `%USERPROFILE%\.local\bin\claude.exe` on Windows or
  `~/.local/bin/claude` elsewhere, an explicit
  `--binary` first, `--command` accepted as another name for it), confirms it with
  `--version`, and writes `[providers.claude_code] binary = "<path>"` so a
  route can name `claude_code` as a candidate provider (`docs/omnix.md`
  4.3). It then adds `claude_code`/`claude-sonnet-5-5` at effort medium to
  the `default` route by the rule below. Spends a Claude subscription, never
  an Anthropic API key: the CLI's own login, not `[providers.anthropic]`,
  pays for the turn.
- The default route rule for `setup claude_code` and `setup codex`
  (`apps/omnix/src/commands.rs`, `add_to_default_route`): an
  existing default route is never replaced. Its candidates are your
  failover chain in your order, so the setup appends its candidate
  last (nothing when the route already lists it) and prints the chain,
  saying to reorder `[routes.default]` in `config.toml` to put it first. A
  default route exists when an Anthropic key resolves (the built in route
  on `anthropic` is then live) or `config.toml` holds a `[routes.default]`
  other than the built in one; only otherwise does the setup write a new
  default route holding its candidate alone. `setup anthropic`, `openai`,
  `deepseek` and `local` write no route at all.
- `omnix mcp-servers list|reconnect <name>|approve <name>`: the MCP servers Omnix's own loop reaches from the current
  folder, read as Claude Code reads them (`.mcp.json`, `~/.claude.json`).
  `list` prints a table, each server's name, scope (`local`, `project`,
  `user`), transport, state (`connecting`, `connected`, `needs auth`,
  `failed`, `pending approval`, `disabled`, `unsupported`, `idle`) and tool
  count, after waiting at most 5 s for servers still starting, its reason on the
  line under it, and a last line saying servers run as you outside the
  sandbox and OAuth is not supported yet; `reconnect` connects one again;
  `approve` trusts the folder's project servers at their hash (all of them,
  as a project's hooks are trusted) and starts them. A running `omnix
  serve` answers when `serve.json` names one, so its own servers are the
  ones listed or restarted; else this process starts the servers itself
  to report them and stops them as it exits. Exit 1 with the reason on
  stderr for an unknown name or a server that is not a project server.
  The noun is `mcp-servers` because `omnix mcp` below is the `claude`
  CLI's bridge. `omnix run --tools` offers the same servers' tools, never
  starting a project server you have not approved (one line on
  stderr per server says so).
- `omnix mcp --session <id> --serve <port>`: hidden from
  `--help`, never run by hand. A stdio MCP server for one running session,
  named on that session's own `claude` command line by
  `crates/omnix/src/providers/claude_code.rs`'s `build_command` once
  `ClaudeCodeProvider::configure_bridge` has wired the provider to a running
  `omnix serve` (`docs/omnix.md` 4.16): it forwards the
  CLI's own tool calls and `--permission-prompt-tool` consults back to that
  server's `POST /sessions/{id}/tool` and `POST /sessions/{id}/permission`,
  so both show up as Omnix rows and park on the same approval card a loop
  raised call already uses. The boot token reaches this child through its
  own `OMNIX_MCP_TOKEN` environment variable, set in the mcp config's `env`
  map rather than passed as a flag, so it never shows up on a process
  listing.
- `omnix setup codex [--binary PATH]`: records the `codex` on PATH, and
  the Codex desktop app's bundled `codex.exe`
  (`%LOCALAPPDATA%\OpenAI\Codex\bin\<hash>\codex.exe`, newest first) only
  when PATH has none, since the bundle can lag the CLI you update. An
  npm shim on PATH (`codex.cmd` or `codex.ps1` on Windows, a symlink to
  `bin/codex.js` elsewhere) is resolved to the native binary it launches,
  `node_modules/@openai/codex-<os>-<arch>/vendor/<triple>/bin/codex[.exe]`;
  a `.cmd` that resolves to nothing is run through as it is. When both
  exist it prints both versions and which it chose; `--binary` overrides
  both and must answer `--version`. It writes `[providers.codex] binary`,
  then adds `codex`/`gpt-6-astra` at effort high to the `default` route by
  the rule above. A hand-written `[providers.codex.env]` table (like
  `[providers.claude_code.env]`, codex keys only) sets variables every
  `codex` child gets; `CODEX_HOME = "<folder>"` there also tells the usage
  guard where to read the session rollouts (`sessions/YYYY/MM/DD/`). Read
  when the providers are built (server start and each CLI command that
  builds providers); a change needs a restart of a running server.
  Secret-named values there (`OPENAI_API_KEY`, a token) are masked in output
  and stay masked after a rebuild, and `codex login status`, sign in and
  sign out run with the table, so a second account's `CODEX_HOME` shows
  that home's status and is the home signed in to or out of.
- `omnix setup dictation --engine <whisper_server|openai|none> [--url U] [--download] [--gpu] [--model <tiny.en|base.en|small.en>]`:
  writes `[dictation]`; no key prompt, `openai` reuses the `openai` provider's
  own stored key. `--download` also fetches a pinned whisper.cpp
  `whisper-server` build and a model into `~/.omnix/dictation/whisper/`,
  verifying each one's size and sha256 against the constants
  `crates/omnix/src/dictation/sidecar.rs` pins before either ever touches
  disk as the real thing, and prints the exact command to start the server.
  It is the one network fetch this command ever makes, and only runs when
  `--download` is passed: never on a bare `setup dictation`. `--gpu` fetches
  the CUDA build of the same `whisper.cpp` release
  (`whisper-cublas-12.4.0-bin-x64.zip`, its CUDA 12.4 runtime DLLs
  bundled in) instead of the CPU build; omitted, the CPU build is fetched.
  `--model` picks which weights to fetch alongside it, `tiny.en` when
  omitted; `base.en` and `small.en` are the other two, each pinned the
  same way. A file already on disk that verifies against its pin is not
  downloaded again. `scripts/dictation-sidecar.ps1` does the same fetch and
  verify for a person reading a script instead of running the binary (the
  CPU build and `tiny.en` by default, `-Gpu` for the CUDA build).
- `omnix setup computer [--enable] [--app "<title>=<view|click|full>"]...`
  (`docs/omnix.md` 4.16): writes `[computer]`, no key. `--enable` turns
  `enabled` on (the tool is otherwise absent from every session's specs,
  never merely refused); repeating `--app` adds one window-title-substring to
  tier mapping per flag and never clears one already configured, so a later
  call only adds or overwrites entries by name. With neither flag, prints the
  section unchanged. The backend is Windows only (`xcap` for the screenshot and
  foreground window title, `enigo` for the click, type and key input); a
  session parks on `computer` if it enables the tool on another platform,
  since no backend exists there yet.
- `omnix setup browser [--node <path>]` (`docs/omnix.md` 4.16, ADR-47):
  installs the Playwright MCP sidecar (`@playwright/mcp`, at the version
  `apps/omnix/src/browser_sidecar.rs` pins) under `~/.omnix/browser/sidecar` with
  the npm that ships beside `node` (on PATH, or fnm's default alias when
  `--node` is omitted), then writes `[browser] enabled = true` and the
  resolved `node` path so a live session offers the browser tool set without
  re-searching PATH on every turn. Never turns `enabled` on when the install
  itself fails.
- `omnix dictation bench [--wav <file>]`: runs the configured engine on a ten
  second clip and prints the wall time from the moment the trimmed buffer is
  handed to the transcriber to the moment its text comes back, the word
  count, pass or fail against the 700 ms target (`docs/omnix.md` 4.13), and a
  word error count (a word level edit distance) against a known forty word
  sentence. With no `--wav`, that sentence is synthesised through Windows
  `System.Speech`'s `SetOutputToWaveFile` (never to the speakers) so the
  bench needs no microphone and no guessing at what the clip says. Writes
  `~/.omnix/dictation.json`, the same file `omnix doctor` already reads.
- `omnix dictation serve [--model <tiny.en|base.en|small.en>]`: starts the
  local whisper.cpp sidecar
  (`~/.omnix/dictation/whisper/Release/whisper-server.exe`) in the
  foreground and waits for its `/` endpoint to answer before printing the
  listening address; refuses immediately, naming the `--download` command
  above, when the binary or the named model is not installed. With no
  `--model`, serves whichever installed model comes first in `tiny.en`,
  `base.en`, `small.en` order. The child is killed the moment the
  `SidecarChild` owning it drops, whether this process exits cleanly or the
  loop notices the child died on its own.
- `omnix run [--capability c] [--schema file.json] [--model m] [--system s] [--json] [--stream] [--tools] [--output text|json|stream-json] [--settings file.json] "prompt"`:
  the answer on stdout (or the full JSON envelope with `--json`), usage,
  cost and the route decision on stderr; appends
  `~/.omnix/runs/<id>/log.jsonl`, the prompt first as a `user` item.
  - `--stream` prints each text delta to stdout as it arrives instead of
    waiting for the whole answer (a closing newline follows the last
    delta); it is ignored with `--json`, which still waits for the finished
    response.
  - `--tools` runs the tool loop (`omnix::run::run`) with `LocalTools`
    rooted at the current directory instead of a single request. The model
    gets `read_file`, `list_dir`, `grep_files` and `apply_patch`, and the
    folder's MCP tools (a project server only once approved). Every call
    is gated by the workspace's permission rules and hooks.
  - A call they would park on (by default any tool but a reader,
    `read_file`, `list_dir` and `grep_files`) prompts on the terminal,
    naming the tool and its input as `key: value` fields. A patch or other
    value of several lines prints once above the question, with every
    control, bidi and zero-width character escaped so a model-written value
    cannot redraw or hide part of the prompt. `y` allows once, `a` allows
    and remembers for the rest of this run, anything else denies. Readers
    run in parallel, so when an ask rule or hook parks several, their
    prompts come one at a time, each answered alone.
  - Each call's `tool: <name> <fields>` line, and a hook's rewrite notice
    when no prompt is shown, print on stderr, so stdout carries only the
    answer.
  - The loop's own hook events fire as on a server turn: PostToolBatch
    after each batch, PostCompact (`trigger` `auto`) after a compaction,
    StopFailure when the run, `--tools` or not, ends on an API error,
    PermissionDenied for a call the rules, a hook, a mod or auto mode
    refuse and for an `n` at the prompt (a hook's `retry: true` adds a
    line to the refused call's result), and PreModelSwitch and
    PostModelSwitch when the router fails over to the next candidate.
  - CwdChanged never fires here (no child agent runs in a worktree), so no
    path is watched for FileChanged. An `async` hook runs in the
    background and is killed with what it started as the run ends, its end
    recorded nowhere and an `asyncRewake` waking nothing. An `agent` or
    `mcp_tool` hook is a hook error line, since only a server runs them.
    ApprovalRequested and ApprovalResolved fire for a server's approval
    card, not this prompt.
  - `--tools` is incompatible with `--json` and `--stream`, which are not
    wired into the loop.
  - `--output` picks what stdout carries, `--tools` or not. `text`, the
    default, is the answer as above. `stream-json` prints each run log item
    as one JSON line the moment it is logged, the log's own `{"item":
    <kind>, "data": {...}, "seq": <n>}` with no header line: a plain run
    logs its `user`, `route`, `assistant`, `usage` and `end`, a `--tools`
    run its `user` and then each `tool.call`, `tool.result` and
    `assistant` as the loop writes it, so a script reads the run as it
    goes; the last line is the run's `end {"status", "error"?}`. `json`
    prints one line once the run ends, `{"turn": <run id>, "status":
    <status>, "error"?: <reason>, "usage": {input, output, cache_read,
    cache_write, reasoning}, "cost": <dollars or null>, "text": <the
    answer>}`, a failed run included. There is no `system` init line and
    no `result` line: `--output json` stands in for a result, and the item
    names are Omnix's log kinds. An unknown value is clap's own error,
    exit 2.
  - The status is `done`, `parked`, `stuck`, `budget`, `max_turns`,
    `halted`, `aborted` or `error`, `error` saying why when it is not
    `done`. In every output mode the exit is 1 when it is not `done` (2
    for no candidate), and text mode says `stopped: <status>: <reason>`
    on stderr. A prompt hook that blocks the run answers
    `halted` with its reason, and a run that fails before it starts (a
    config, a `--schema` file, the working directory) answers `error`,
    both as that line and as the stream's `end`.
  - A `--tools` run is capped by its route's `budget_usd`, $1.00 when the
    route sets none (`apps/omnix/src/config.rs`). A spent budget ends it
    `budget` and exits 1, in text mode too.
  - `--output json` and `stream-json` win over `--json` (whose envelope is
    `{answer, usage, cost_usd, route, run_id}`) and `--stream` (no raw
    delta reaches stdout); usage, cost and the route still go to stderr.
  - `--settings <file>` (the same flag Claude Code takes) adds one more
    settings file, above `.claude/settings.local.json` and below the
    managed files: its rules and hooks bind the run as a project's would
    (its `disableAllHooks` counts as the user's, every hook but the
    managed files' off), and a `claude_code` route's CLI is handed the
    same file. A file that is gone, or refused by the loader (bad JSON, a
    top level or `permissions` not an object, a rule or typed key of the
    wrong type), stops the run before it starts, and an argument starting
    `{` is told `--settings takes a file path, not inline JSON`.
- `omnix routes`: each capability and its candidates with their price per
  million tokens. Cooldowns live in a running server's router, so this one
  shot command shows none; `GET /routes` on a server does.
- `omnix models [--json] [--provider P]`: every provider and model the
  routes name, one `provider/model  efforts  context_window  price` line
  each, or with `--json` one array of the rows `GET /models` answers.
  Reads `config.toml` and the cached local model list only: no network and
  no key.
- `omnix runs [id]`: lists every run, one tab separated line each (id,
  capability, model, cost as `$0.0000`, `free` for a `local` model or
  `unpriced` for another model with no price row, start as an RFC 3339
  UTC time such as `2026-12-04T01:15:00Z`), or prints one run's log items
  verbatim.
  `omnix runs <id> --replay` instead runs that run's read tool calls
  (`read_file`, `list_dir`, `grep_files` and the other readers) again in a
  fresh `LocalTools`, rooted at the session's own `cwd` when it has one and
  the current directory otherwise, with no network anywhere in the path. A
  replay never writes: a logged write (`apply_patch`, `run_command`, an MCP
  tool, anything that is not a reader) is printed as `name: skipped (a
  write)` and not run. Each read prints `name: matched` or `name:
  differed` against what the log already recorded, and each turn ends with
  its cost, priced from its `usage` item the same way the summary list is
  (`crates/omnix/src/replay.rs`'s `replay`).
- `omnix doctor`: one row per provider, key present, endpoint reachable.
  The reachability check sends each API provider with a key a one token
  completion on its cheapest model, which that provider bills;
  one row per subscription transport naming its recorded binary with the
  version it answers now (`codex: binary <path> (codex-cli 0.160.0), billed
  by the plan`); one `models <provider>` row per catalog, `codex` listing
  `gpt-6-astra`, `gpt-6.1-sol`, `gpt-6-luna` and `gpt-5.5` with their
  windows; plus `dictation` rows: engine, endpoint reachable, whether the whisper
  sidecar's binary is present under `~/.omnix/dictation/whisper/` and which
  build it is (`cpu` or `cuda`, read from whether a `cudart64_*.dll` sits
  beside the binary, not a separate marker file), which of `tiny.en`,
  `base.en`, `small.en` are installed, and the last transcription's latency
  if one has ever run; plus a `computer` row: `disabled` (naming `omnix setup
  computer --enable`) or `enabled`, the configured apps and tiers, and
  whether the backend can take a screenshot right now, tried once, never
  logged as a run (`no backend on this platform` off Windows).
- `omnix resume <id>`: opens the terminal client already attached to an
  existing session instead of a fresh one, reading its history back
  through the paged log, `GET /sessions/{id}/log` in pages of 500 items,
  before following `GET /sessions/{id}/events` live from after the last
  `seq` it read (`docs/omnix.md` 4.10, 4.11). An id the paged log does not know
  fails before raw mode or the terminal are ever touched, printing
  `error: resume `<id>`: no session `<id>`` and exiting 1.
- `omnix serve [--port p] [--settings file.json]`: starts the loopback
  session server (`docs/omnix.md` 4.10), default port 31339 for a human
  typing it; `--port 0` binds an ephemeral port instead (the port
  `apps/omnix-desktop`'s own `ensure_server` always passes, so two
  `~/.omnix` homes can each serve at once). `--settings`
  binds every session as `omnix run`'s does and reads as the `flag` level
  of `GET /settings`; a file only, never inline JSON. Writes
  `~/.omnix/serve.json`
  (`{port, token, pid}`) on start and deletes it on a clean Ctrl+C stop.
  Every request but `GET /health` and an `OPTIONS` preflight needs
  `Authorization: Bearer <token>` from that file. Sessions live under `~/.omnix/runs/<id>/log.jsonl`, the same
  log `omnix run` writes, so `omnix runs` also lists a server session.
  A turn runs through the same tool loop as `omnix run --tools`, with
  `LocalTools` rooted at the session's `cwd` (`POST /sessions` body,
  default the server's own cwd) and `run_command` offered only when that
  body named `"tools": ["run_command"]`. Every non-reader tool call parks
  once per session (`approval.needed` on `GET /sessions/{id}/events`)
  unless a prior `POST .../decisions` already remembered that tool name;
  `POST /sessions/{id}/decisions` `{turn, tool_call_id, allow, remember}`
  answers 204 and resumes the loop with the tool's result (an allow) or a
  denial (a deny) appended, `409` for a session that is not parked or is
  parked on a different call; `POST /sessions/{id}/abort` answers 204 and
  stops the loop after the current tool call finishes. `docs/omnix.md`
  4.10 lists every route, including `GET /sessions/{id}/events`,
  the SSE stream that replays a session's log then follows it live;
  `GET /events`, the same stream for every session on the server, replaying
  `session.list` then following `session.changed`; and
  `GET /sessions/{id}/wait?until=<state>`, a long poll that answers once a
  session reaches `idle`, `parked` or `done`. `[server] wait_for_limits =
  true` (false by default, since a plan window can be hours) lets a turn whose every candidate is held by a usage or rate
  limit wait for the soonest reset and go on, rather than fail, when that
  reset is at most four hours away (`docs/omnix.md` 4.10, "The usage
  limit wait").
- `omnix serve --remote [--bind IP] [--remote-plain]` (`docs/omnix.md`
  4.10 Remote): also starts the phone
  listener beside the loopback one, over TLS from the certificate kept in
  `~/.omnix/remote/`, on `[server.remote] port` (31340 unless set) and on
  this machine's LAN address unless `--bind` names another; it prints
  `omnix serve: remote control on https://<host>:<port>/ (pair a phone in
  the desktop's Settings > Remote)`. `--remote-plain` serves plain HTTP,
  only on a tunnel's address: `--bind 127.0.0.1` behind `ssh -L
  31340:127.0.0.1:31340 <host>` (the same port, so the QR's link opens), a
  Tailscale address (`100.64.0.0/10`), or a WireGuard address listed in
  `[server.remote] tunnels`; anywhere else, or a listener that cannot
  start, exits 1 with the reason before `serve.json` is written.
  `[server.remote] enabled = true` does the same at every start. Never
  forward the port on a router.
- `omnix remote status`: whether the phone listener is on and its URL, the
  certificate's sha256 in colon separated byte pairs (the fingerprint the
  pairing QR carries), and one line per paired phone, `<id>  <name>
  <scope>  last seen <UTC time>`; through the running server when one
  answers, else read from `~/.omnix/remote/` with `off (omnix serve is not
  running)`.
- `omnix remote revoke <id>` and `omnix remote revoke-all`: unpair one phone
  or every phone, printing `revoked <ids>` (`no phone was paired` when
  there was none). Through the running server, so the phone's open streams
  close at once; with no server, `devices.json` is rewritten. An unknown id
  exits 1 with `no phone is paired under this id`.
- `omnix run --mod-dir <path> ...` and `omnix serve --mod-dir <path>`
  (`docs/omnix.md` 4.18): load the mod folder at `<path>` (a
  folder holding `.claude-plugin/plugin.json`), or every mod folder under
  it, before the user's own under `~/.omnix/mods/`; repeatable, and
  `OMNIX_MOD_DIRS` (the platform's path list) adds more. `serve` hot
  reloads them; `run` loads them once. A mod's report lines go to stderr
  (`serve.log` for a server the desktop started), and a prompt a mod's
  `prompt.submit` hook dropped ends `omnix run` with exit 1 and its line.
- `omnix mods validate <dir> [--json]`: reads the mod in `<dir>` (resolved
  first, `.` included) the way the engine loads it and prints what it
  hooks, calls on `$`, reads and writes in `$.state` and names in `$.env`,
  its `gating hook with .catch:` and `gating hook without .catch:` lines,
  each warning and each refusal; exit 1 on any refusal (`import()`, an
  import outside the folder, a missing module, a manifest field of the
  wrong kind). When it finds no refusal it then writes the declarations a
  load writes into `<dir>/.claude-plugin/types` (and a root
  `tsconfig.json` extending them when the mod has none), so `tsc -p <dir>`
  checks it.
- `omnix mods test <dir>`: runs every `*.test.ts` and `*.test.tsx` in the
  mod folder `<dir>` on the mods runtime, with the harness `omnix/test`
  (alias `claude-code/test`: `test`, `expect`, and `engine()`, a fake `$`
  recording every call), one `ok` or `FAIL` line per test and a count;
  exit 1 when a test fails or the mod does not load.
- In the terminal client, the mods draw on the sites `docs/omnix.md` 4.18's Drawing names:
  - A pane docks right from 110 columns, else sits inline above the prompt
    in the rows the layout spares with an `n more` row; each pane's title
    has a close mark `[x]`.
  - The band sits above the prompt with its `[-]` mark; each mod has one
    status line for the session on screen; the toasts stack over the
    transcript's top right.
  - Tab on an empty prompt gives the keys to the controls on screen for
    this session (the band's, then each pane's, each with its mark); a key
    they do not use, and every Ctrl chord, gives the keys back to the
    prompt. Enter on an `Input` submits only when it has an `onSubmit`.
  - A resize tells the server the new width, so the mods draw at it.
  - `/mods` lists the mods the server runs, a failed one in red with its
    reason once; a mod's command (`/<name> [args]`) is in the `/` popup and
    runs on the server, its answer shown as a notice line.
  - A mod's `$.ui.log` row for the session on screen is a transcript row,
    held while a reply streams and placed after its last part, before the
    item that ended it (`assistant`, `tool.call`, `tool.result`,
    `reasoning`, `turn.done`, `error`, `user`, `fork`). A `reset` drops the
    failed partial first, and an item in the middle of a reply, a stall or
    `usage`, keeps the row held, so the reply stays one message. A timer's
    row, or another session's, is the flash line.
- `omnix mods trust [<folder>]`: trusts the project mods of `<folder>`
  (the current one by default) at their present files, writing their
  `mods_hash` into `~/.omnix/trust.json` as the app's trust card does; any
  change to a file a module can load asks again.
- A project's mods (`<cwd>/.claude/mods/<name>/`) load in `run` only when
  you trusted them; otherwise `run` prints one line saying they did
  not load and how to trust them, and goes on without them.
- `omnix sandbox clean [folder]`: on Windows, removes the folder ACL
  entries the sandbox granted on a workspace (its grant, the denies on its
  protected folders and every copy inherited under them), the current
  directory by default, and prints how many it removed. Elsewhere no
  backend writes an ACL, so it prints that there is nothing to clean.
- `omnix bench <capability> <golden.jsonl> [--candidates all|provider/model,...] [--budget-usd 1.0]`:
  runs the golden set through each candidate of the capability's route (or
  the named `provider/model` list), one candidate pinned at a time, prints
  a table of candidate, score, rows run, cost and mean latency, and writes
  `~/.omnix/scores.json`.
- `omnix prices [--check]`: with no flag, prints the price table this
  process would run from (the default table plus `[prices]` overrides),
  one line per model. `--check` also fetches the two vendor pricing pages
  (`docs/omnix.md` section 3) and, for every model in the table, runs a
  tolerant regex over whichever page names its vendor to find its per
  million input and output price; prints one row per model with the table
  price, the page price (or `not found`), and `ok` or `differs`, and
  exits 1 if any model differs. Either way, `--check` writes
  `~/.omnix/prices-check.json` (`{"checked_at": "<timestamp>"}`), which
  `omnix doctor` reads back as a
  `prices: checked <date>` row, `prices: never checked` when the file is
  absent. The fetched pages are read only for the two numbers per model;
  nothing on either page is ever treated as an instruction.

Exit codes: 0 ok, 1 error, a spent budget or `prices --check` finding a
mismatch, 2 no candidate for the capability or a command line clap refuses.

## Bench

A golden file is JSON Lines, one row per line:

```json
{"prompt": "2 + 2?", "expect": {"contains": ["4"]}}
{"prompt": "name a primary color as JSON", "schema": {"type": "object", "required": ["color"]}, "expect": {"schema_valid": true}}
```

`prompt` is required; `system` and `schema` are optional. `expect` may
combine `contains` (every substring must appear in the plain text answer),
`equals_json` (the answer, parsed as JSON, must equal this value) and
`schema_valid` (the answer, parsed as JSON, must validate against `schema`);
a row passes only when every expectation it declares holds. These are
deterministic checks, not a model judge, so a `bench` score never spends
judge-model budget.

Cost is tallied from the price table (`prices.rs`, `[prices]` overrides) as
rows run; once the running total reaches `--budget-usd` the whole bench
stops, including any candidate not yet started, and the table notes it. A
row whose request fails outright counts against that candidate the same as
a row that answered wrong.

`scores.json` shape:

```json
{
  "extraction": {
    "anthropic/claude-haiku-4-5": {"score": 0.95, "n": 20, "at": "2026-09-26T00:00:00+00:00"}
  }
}
```

`scores::for_router` turns one capability's entry into the `model -> score`
map `Router::pick` takes. `omnix run` loads `scores.json` before it routes
(`apps/omnix/src/commands.rs`), and a route's `floor` then drops a
candidate scored below it and keeps an unscored one. Scores never reorder
a route.

## `omnix` with no arguments

Opens the terminal client (`docs/omnix.md` 4.11): a ratatui program in the
terminal's own scrollback, never the alternate screen. It attaches to
`omnix serve`, spawning it as a child of the current executable and waiting
up to five seconds for `~/.omnix/serve.json` if none is already healthy,
then opens a `chat` capability session in its own working directory, which
`@` files, `!` lines and the model's tools all read.

The client follows the keybindings and transcript layout that users of
Claude Code and Codex already know (`docs/omnix.md` 4.11). It uses its own
name, mark and colours.

Layout, top to bottom: the transcript, the queued messages' row while
there are any, a one line composer (Shift+Enter for a multi line message, a
placeholder when empty, the desktop's `Enter to steer, Tab to queue` while
a turn runs), and a footer naming the route (`no route yet` before the
first turn) and the cost once a turn priced one. Every popup is the same
bordered box right above the composer, titled, one muted line of
description per row (a command's purpose; for an `@` file `text`, `image`
or `not attachable`), and a closing hint line. Before anything streams in,
the transcript shows a welcome cell: three rows of glyphs tracing the rail
mark, the version, the model and working directory, and three key hints.

While a turn runs, the footer becomes the working indicator: `Working (Ns •
esc to interrupt)`, with a token count once the server has sent `usage`; the
word shimmers on a truecolor terminal (`COLORTERM=truecolor`) and falls back
to static dim text under `NO_COLOR`, `OMNIX_REDUCED_MOTION`, or any other
terminal. Idle, the footer shows the session id, the last route's provider
and model, cost, a state glyph (idle, thinking, tool, waiting, done, error,
with a plain ASCII fallback on a non-UTF-8 terminal), the token count, and
`? for shortcuts`; `?` on an empty input line opens a key table.

The session's stream is followed by `seq`: it opens with
`Last-Event-ID` set to the last item read, a dropped connection reconnects
with the last `seq` drawn (1 s doubling to 30 s), an item at or below it is
never drawn twice, and a `stream.lagged {from, to}` is answered by reading
the gap from the paged log before anything later is drawn. A deleted
session (404) stops the follower.

The transcript draws each message sent (`› ` and its text, dimmed, with
the files it attached) and folds a tool call to `⏺ Running name(args)`,
then `⏺ name(args)` once it finishes, with a `⎿` result summary line right
under it (a line count, `+N -M` for a diff shaped result, or `error: ...`);
a call its turn ended without a result reads `interrupted`. The desktop's
words reach the terminal: readers head `Read(<path>)`, `List(<path>)` and
`Search(<pattern>)` and count `Read N lines`, `Listed N paths`, `Found N
lines` or `Found N files`; two or more consecutive successful reads fold
into one `Read N files  <names>` row (`Read <path>` for one file read
twice), which `Enter` opens, while a search, a listing, a command, a lone
read or a failed one keeps its own row; an edit heads `Edit(<path>)`
(`Write` for a patch that only adds) and its result reads `Added <path>`,
`Deleted <path>`, `Edited <path>`, `Edited <old> → <new>` or `Edited N
files` with `+N -N` where counted, each file's numbered diff under it once
opened, and `Failed to add <path>` (or `delete`, `edit`, `write`, `Failed
to apply patch` for several files) when it failed. A running command's
`tool.delta` output shows its last five lines under its line (the call keeps
its newest 16 KiB), and the result replaces it. The child agent tools head
as `Wait for agent(<id>)`, `Message agent(<id>)`, `Stop agent(<id>)` and
`Agent finished(<id>)`, their result read in one line (`Agent replied:
...`, `Timed out waiting for the agent`, `Message queued`, `Stopped N
agents`, `Agent failed: <error>`, `Agent stopped`). A `reset` drops the
partial reply and prints `Reply interrupted, retrying on the next model`; a
`turn.done` whose reason is `crash` prints `Turn ended by a crash.`; a
refused settings file (`error` with `kind: "settings"`) and a background
notice (`notice: true`, such as the env scrub naming the variables it
removed) print as notice lines, never as a failed turn; `trust.decided`
prints `Trusted the project hooks in <root>` or `Did not trust ...`;
`Enter` on an empty input line unfolds, or refolds, the most recent tool
call or result, and `Ctrl+O`
expands an already unfolded result past its twenty line preview.
Assistant text renders its markdown: headings bold, `-`/`*` bullets as `•`,
fenced code with its language label, inline code reverse video, links
underlined with the url dropped.

A parked call (`approval.needed`) opens a modal as tall as its lines: the
desktop card's question (`Run this command?`, `Make these edits?`, `Allow
<tool>?`), the call's input in words in italics (a command's words, a
patch's files in Codex's verbs, never JSON), three numbered options (`1`/`a` allow, `2`/`d` deny, `3`/`s`
allow for this session, `remember: true`), and a closing hint line: `Enter`
confirms the default option (allow), `Esc` cancels (deny). A child
agent's own approval opens the same modal, titled with the child's agent
name and title and asking the desktop card's question (`Make these edits?`,
`Run this command?`, `Allow <tool>?`), and is answered in the child's own
session; the client finds the children through `GET /events`. A `trust`
proposal (an untrusted project's hooks) asks `Trust this project's hooks?`,
lists each hook's event, matcher, command and first 12 hash characters, and
offers only `1`/`a` trust and `2`/`d` do not trust, through the same decide
route.

Typing `/` opens a filtered, two column popup over the commands below;
`Up`/`Down` move the selection, `Tab` completes the highlighted name into
the composer, `Enter` runs it, `Esc` closes the popup. `/model` lists the
route's models and `/model <name> [effort]` pins the session to one (by
id, alias or `provider/model`, with the effort when given) until another
`/model`, a `/preset` or a session switch; `/effort <level>` sets the next
turn's effort alone; each is checked against what that model takes (the
preset's model under a preset, else the route's first candidate with no
pin), shown on the footer as `next turn: <model> <effort> <mode>`, an
unknown name or level listing the choices; `/permissions <mode>` and
`/preset [name|off]` set the mode and a saved model and effort; `/route`
prints the last route line; `/resume <id>` attaches to an existing
session, replaying its log into the transcript and status line (the same
paged log then `/events` attach `omnix resume <id>` does at startup)
before the next message posts a turn on it, or one line naming the error
for an id the server does not know; `/sessions` lists the ten most recent
sessions (id, capability, model, cost, started) so there is somewhere to
find an id to resume, pinned ones first, `*` before one with an end or an
ask nobody read and `^` before a pinned one, archived ones left out, and
`/sessions archived` lists only those; `/search <words>`
finds the words in every session's log (`GET /search`) and lists the hits
in a box over the transcript, each the session's title, what the item is
(`you`, `reply`, `call`, `result`) and a snippet, its footer naming how
many sessions' older items are not indexed when the 2 MB cap dropped some, `Up` and `Down` moving,
`Enter` resuming that session and `Esc` closing it; `/archive`,
`/unarchive`, `/pin` and `/unpin` set the open session's flag; `/usage`
prints its usage by model, skill, agent and MCP server; `/continue` ends a
usage limit wait at once, whose `Waiting for the usage limit to reset at
14:30 (in 2h 5m). /continue tries now, Esc stops.` line counts down under
the transcript; the status line ends with `cache N% hit` after a turn that
read the cache, and the client posts `POST /sessions/{id}/read` for the
session it shows as it draws a `turn.done` or an `approval.needed`; `/fork` forks the whole session and switches to the
fork, `/fork <n>` forks just before your `n`th most recent message (1 the
last one) and puts that message back in the composer, as the desktop's Fork
from here does; `/compact` posts `POST /sessions/{id}/compact` (never a
turn), the `compaction` item drawing its line, `Nothing to compact yet` when
the server compacted nothing, its reason on a refusal; `/undo` asks first,
naming the files of the newest turn that changed files and is not
undone (`a`/`Enter` undoes, `d`/`Esc` keeps them), then posts
`POST /sessions/{id}/turns/{turn}/undo`; `/redo` posts `.../redo` for the
newest undone turn, a refusal printing the server's reason; `/rewind`
lists the session's turns, newest first, then offers `conversation` (fork
before that turn's message, the files kept), `code` (undo that turn's files
and every later turn's, newest first) or `both`, saying the outcome in one
line; `/copy` copies the last reply and `/copy <n>` the `n`th from the end
through OSC 52 and the system clipboard; `/history` lists past prompts by
frecency, `Enter` putting one in the composer; `/notify on` and `/notify
off` turn notifications on or off (kept in `~/.omnix/tui.json`); `/voice`
arms or disarms the dictation key (see "Dictation" below); `/pet` prints
the mascot's state; `/help` lists the commands; `/quit` exits.

A line starting with `!` runs the rest in the session's terminal, the same
pty the desktop's terminal pane opens, kept across lines so a `cd` holds;
its output and exit code come back as a command card (`! <command>`, the
output under `⎿`, ten lines or the first and last five, `Failed (exit N)`)
logged through `POST /sessions/{id}/shell`, never sent to the model; `Esc`
stops a running line, and one still running after 10 s says so (a shell
left waiting on an unclosed quote). Each line's markers carry a random
nonce, and the card is cut to fit the server's body cap. `!!` sends the
last card's command and output to the model as a message, refused while a
newer line still runs. Typing `@` opens a popup of the folder's files
(git's own list, or a walk honouring the root `.gitignore`, at most
10,000), fuzzy on what follows `@`; `Tab` or `Enter` inserts `@<path>`, and
a sent message attaches each `@<path>` file under the folder (relative, no
`..`, a link followed only while it stays inside) as the desktop attaches
a dropped one.
Anything else is sent as a turn; while a turn runs, `Enter` steers it
(`Steering <text>` until the server logs it; a message a parent agent
sent a child, `from: "parent"`, ends its user line ` (from parent)`)
and `Tab` queues the message for after it, a Stop handing
the queue and any steer not taken back into the composer.

`Up` and `Down` walk this session's sent lines and `Ctrl+Up` and `Ctrl+Down`
every session's, from `~/.omnix/history.jsonl` (one `{text, session, ts}`
line each, 1,000 at most, the file 0600 on Unix and written under a lock
so two clients keep each other's lines); `Ctrl+S` stashes the draft and the
next `Ctrl+S` brings it back. URLs, markdown links and paths to files in the
folder are hyperlinks (OSC 8) on a terminal known to take them and
underlined everywhere; a target with a control character, or a scheme
other than `http`, `https` or `mailto`, is only underlined. An approval waiting, a failed turn and another session ending
its turn write a terminal notification (OSC 9, OSC 777 where taken) and the
bell.

`Esc` sends `POST /sessions/{id}/abort` while a turn runs (and stops a
running `!` line); on an idle session with an empty composer a second `Esc`
within two seconds opens a picker of the session's messages, newest first,
and choosing one forks just before it with the message back in the
composer. `Ctrl+C` is progressive: it stops a
running `!` line or turn, else clears a non empty composer, else quits.

Five commands drive worktrees, goals and loops (`docs/omnix.md` 4.19).
`/new` opens a new session in the open session's folder and switches to
it; `/new --worktree` opens it in a git worktree of its own (`omnix/<id>`
under `<repo>/.omnix/worktrees/`), a folder outside git saying why.
`/apply [merge|squash|patch]` brings the open worktree session's branch
onto its base, `merge` when no mode is named; `/apply <n> [mode]` applies
run `n` of the session's last compare table, and `/apply <child id>
[mode]` a child agent's worktree; a refusal (a dirty base, a conflict
naming its files) prints the server's sentence and changes nothing.
`/goal <text>` sets the session's goal, which the server keeps working
toward round after round until an evaluator on the classify route judges
it met, 20 rounds pass or the session sits idle for 15 minutes; `/goal`
shows it and `/goal stop` stops it. `/loop <interval> <prompt>` runs the
prompt every interval while the session is idle (`90s`, `5m`, `1h`, or
seconds, 60 to 3600), `/loop` lists the loops with their ids and runs,
and `/loop stop <id>` deletes one. `/best-of [n]` runs the last message
`n` ways (3 by default), each in its own worktree, and prints the compare
table once every run ended: one numbered row per run with its model,
branch, files, `+added -removed`, cost and summary. A goal round and a
loop run print as `Goal: <text>` and `Loop: <prompt>` lines, a child's
reply names its branch and files (`Agent replied: done (branch omnix/x, 2
files changed)`), a batch prints its tally (`3 agents: 2 answered, 1
failed`), and the status line ends with `goal 3/20` while a goal is
active and `loops 2` while loops are.

Colours follow `DESIGN.md`'s terminal mapping (`--ink`, `--ink-3`, `--wait`,
`--ok`, `--danger` onto the terminal's default, bright black, yellow, green
and red) with no background ever set.

## Dictation

`docs/omnix.md` 4.13: `/voice` arms `[dictation] key` (default `F5`); a
disarmed key does nothing. Armed, `F5` starts capture (status line shows
"listening"), a second `F5` stops it and transcribes (status line shows
"transcribing"), and the text lands at the end of the input line wrapped in
`‹` `›` (`<` `>` on a non-UTF-8 terminal) so a misheard word is easy to
spot. This client has no reliable key-release event without a keyboard
enhancement protocol none of its target terminals are known to support, so
`F5` toggles rather than truly holding; a failed capture or transcription
prints one line on the status line and leaves the input untouched.

Three engines behind `[dictation] engine`:

- `whisper_server`: posts the recorded WAV to a local `whisper-server`'s
  `/inference` endpoint. Start it from a `whisper.cpp` checkout
  (`ggml-org/whisper.cpp`, `tools/server`):
  `cmake --build build --target whisper-server`, then
  `./build/bin/whisper-server -m models/ggml-base.en.bin --host 127.0.0.1 --port 8178`.
  No key, no network egress once it is running.
- `openai`: `POST /v1/audio/transcriptions`, model `gpt-4o-transcribe`, key
  from the same credential store entry `omnix setup openai` writes.
- `none` (the default): fails naming `omnix setup dictation`.

Microphone capture (`crates/omnix/src/dictation/capture.rs`) is `cpal`
behind a `mic` feature, on by default; `capture_on_this_thread` also has a
`#[cfg(not(feature = "mic"))]` fallback that fails with one message
instead of a build error, for a machine that lacks the ALSA headers
`cpal` wants. CI installs those headers and builds with `mic` on.
`~/.omnix/dictation.json` records the latency of the last attempt, which
`omnix doctor` reads back.

`omnix dictation bench` measures the 700 ms target of `docs/omnix.md`
4.13 against the configured engine; `omnix setup dictation --download` and
`omnix dictation serve` give it a local server to measure. No result of
that bench is recorded in this repository. `--gpu` on
`setup dictation --download` fetches the CUDA build
(`whisper-cublas-12.4.0-bin-x64.zip`) in place of the CPU build; both
unpack to the same `Release/` folder, one replacing the other, and
`omnix doctor` tells them apart by whether a `cudart64_*.dll` sits beside
`whisper-server.exe`, listing every model file it finds installed.
