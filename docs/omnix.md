# Omnix design

This document describes how Omnix is built. Statements about code are in the present tense and name the file that holds it. Anything not built yet sits under a heading or a row marked **Planned**, and a number with no measurement in this repository is marked as a target.

Omnix is one agent loop with several model providers. A route lists candidates per capability in the order the user wrote them; the router takes the first one that is not cooling down, within budget and above the route's score floor, if it has one. Each provider is reached with an API key, or, for a Claude or ChatGPT subscription, through that vendor's own CLI run as a child process. The loop is a library crate (`crates/omnix`) that is used and tested on its own, `apps/omnix` is the `omnix` binary built on it, and `apps/omnix-desktop` is a desktop client of the binary's local server.

## 1. The problem

A harness that runs every reasoning step through a vendor CLI as a child process gives up the loop between a prompt and a tool call. What that costs:

- Context is out of the harness's hands: what the model sees, when it is compacted and how tool output is cut are the CLI's choices.
- The vendor's tool names leak into configuration.
- A permission asked mid run needs a bridge per vendor.
- A route names one provider and one model, and a second vendor or a local model means editing the route.
- Resume, replay and evaluation depend on each vendor's session format.

Omnix keeps the vendor CLIs as transports for a subscription (4.2) and owns everything around them. For a Claude subscription it does not read the CLI's stored credentials: to tell that a sign in finished it reads only the credentials file's size and modification time (`apps/omnix/src/login.rs`, `Snapshot::take`). A token the user pastes from `claude setup-token` is written to `config.toml` as `[providers.claude_code.env] CLAUDE_CODE_OAUTH_TOKEN` and passed to the `claude` CLI in its environment (`login.rs`, `store_token`; tested by `a_token_is_stored_live_and_a_logout_clears_it`).

## 1b. Targets

One row per dimension: what Omnix does, and how that is checked. A row whose check says "target" names a goal with no measurement in this repository.

| Dimension | What Omnix does | Checked by |
|---|---|---|
| Tool concurrency | The assistant message holding a tool call is logged before the tool runs, so a crash between the two never runs a side effect twice | `a_tool_with_a_side_effect_runs_exactly_once_across_a_crash_and_a_resume` in `crates/omnix/src/run.rs` |
| Context | Compaction on the vendor's side where it exists, Omnix's own summariser elsewhere (4.7) | The compaction tests in `crates/omnix/src/compact.rs` and `apps/omnix/tests/serve.rs` |
| Tool output | A long result is cut in the middle to 16 KiB with a banner, and the whole output is written to the run folder with its path in the banner | `a_1_mb_result_reaches_the_model_as_16_kib_and_the_whole_output_is_spilled` in `crates/omnix/src/run.rs` |
| Routing | Ordered candidates per capability, a per provider cooldown, a budget per route, and a score floor from `omnix bench`. Scores never reorder a route | The router tests in `crates/omnix/src/router.rs` |
| Providers | Three wire shapes (Anthropic Messages, OpenAI Responses, Chat Completions) over one message model, with no framework crate | The provider fixture tests under `crates/omnix/src/providers/` |
| Subscriptions | Claude and ChatGPT subscriptions only through the unmodified vendor CLI as a route candidate; API keys everywhere else | `claude_code_and_codex_are_the_only_subscription_providers` in `crates/omnix/src/prices.rs` |
| Permissions | A denied tool is absent from the request; an ask parks the run on an approval card | The rule tests in `crates/omnix/src/conventions/permissions.rs` |
| Sandbox | Three modes per session; each backend states its `enforcement` (4.5, ADR-48) | `a_confined_command_writes_the_workspace_but_not_home_or_dot_git` in `crates/omnix/src/tools/sandbox/windows.rs`; the tests in `crates/omnix/src/tools/sandbox/linux.rs` |
| Memory | The model reads the project's memory files and never writes them (4.15) | By design: the loader in `crates/omnix/src/conventions/instructions.rs` only reads |
| Resume and replay | A JSONL log per run, resumable by id, replayable offline | The replay tests in `crates/omnix/src/replay.rs` |
| Cost | Input, output, cache read, cache write and reasoning tokens on every turn, priced from a table that `omnix prices --check` compares with the vendors' pricing pages | The price tests in `crates/omnix/src/prices.rs` |
| Terminal app | A ratatui client over the server, readable at 80 by 24. Target: first streamed text within 300 ms of the provider's first token | Render and parity tests in `apps/omnix/src/tui/` |
| Desktop app | A Tauri client over the same server with notifications, a tray and a global shortcut that focuses the input (it records no speech). Target: an installer under 20 MB | No installer has been built (section 6) |
| Voice | Local dictation into the input box (4.13). Target: key release to text under 700 ms for ten seconds of speech | `omnix dictation bench` measures it; no run is recorded here |
| Mascot | A character whose state follows the run (thinking, tool, waiting on you, done, error) and never interrupts | `every_server_event_name_maps_to_its_table_state` in `crates/omnix/src/mascot.rs` |
| Mods | A mod in the folder format of 4.18 loads on the server, its drawings checked before a client draws them, a project's mods only once trusted | `apps/omnix/tests/mods.rs`; `omnix mods test` |
| Install | One binary from `cargo install`, `omnix setup <provider>` per key, `omnix doctor` listing what is missing. The desktop app builds from source | The README's install commands |

A few rows in more detail. Compaction runs at most once per step, and an own loop session past the compaction threshold is compacted while it sits idle. The sandbox's modes are `read-only`, `workspace-write` and `unconfined`, never widened by a settings edit while the server runs, and each backend states what it leaves open; CI runs the sandbox tests on Ubuntu under whichever Linux backend its runner has, bubblewrap when one runs there and Landlock otherwise, and each test names the backend it ran on. The terminal app draws in an inline viewport that keeps scrollback, shows approvals as an overlay and is keyboard only.

Omnix also lets a subscription and an API key sit as candidates on one route, scores candidates on a golden set the user writes, and gives the model memory it can read but not write.

## 2. Goals and non goals

Goals, each testable:

- O1. `omnix` runs a request, with or without a JSON schema for the answer, against the Anthropic Messages API, the OpenAI Responses API and an OpenAI compatible local server, with no CLI on the path. Each provider has a fixture HTTP server test.
- O2. Every model turn records input, output, cache read, cache write and reasoning tokens and the cost from a price table, in the run log.
- O3. A capability names an ordered list of candidates; the router takes the first whose provider is not cooling down, that fits the budget and that clears the capability's score floor; a 429 or a 5xx puts that provider or model on cooldown and the next candidate runs, with the switch logged.
- O4. A route may name a subscription transport (`claude_code`, `codex`); the same request runs there through the vendor's own CLI.
- O5. A tool the settings deny is absent from the request. A call that needs approval parks the run until a client answers.
- O6. A run log under `<home>/runs/<id>/log.jsonl` replays without the network and resumes with the same id.

Non goals: a second wire format per vendor; memory the model writes; per destination network egress filtering (it needs administrator rights on Windows; ADR-48 refuses the network under `read-only` where a backend can and says where it cannot); agent societies, federation or a self editing skill curator; replacing the vendor CLIs as subscription transports.

## 3. Constraints and numbers

- Prices: `crates/omnix/src/prices.rs` holds the default table, one row per model with per million token rates for input, output, cache reads and cache writes and the context window; `[prices]` in `config.toml` adds or replaces rows. DeepSeek's peak and off peak rates are both in the table and a request is priced by the UTC time it started (`prices::is_peak`; public holidays are not modelled). `omnix prices --check` compares the table with the vendors' pricing pages and leaves DeepSeek's rows unchecked, since its page gives rates by time of day.
- Context windows come from the same table; a model with no row is treated as 128,000 tokens.
- Subscription windows: a Claude or ChatGPT plan has usage windows of its own. When the `claude` CLI reports a plan limit, its provider is parked until the reset the CLI names and the router tries the next candidate (`providers::limits::claude_limit_text`; tested by `an_error_result_reading_a_plan_limit_is_a_usage_limit` in `crates/omnix/src/providers/claude_code.rs` and `a_usage_limit_parks_its_provider_until_the_named_reset` in `crates/omnix/src/router.rs`).
- Retries: a 5xx or a connection error is retried after 1, 2, 4 and 8 seconds with jitter, four attempts in all, honouring `retry-after` when present (`crates/omnix/src/providers/mod.rs`). A 429 returns at once and is handled by the router, so a rate limit is never retried twice.
- Tool output over the cap (16 KiB by default) is cut in the middle, head and tail kept, with a banner giving the original size and the lines dropped. On the own loop the whole output is also written to `<run folder>/tool-output/` (50 MB per file, 500 MB per run folder, oldest deleted first) and the banner names the file (4.5, `crates/omnix/src/spill.rs`).
- Structured output schemas: one function makes a schema acceptable to both Anthropic and OpenAI (`crates/omnix/src/schema.rs`).
- Turn cap and budget are set in configuration. A run also ends as `stuck` on the third identical call of a tool that is not a reader, on the tenth identical read, or on the tenth call of a near repeat chain (4.4).

## 4. Design

### 4.1 Crates

`crates/omnix` is a library with `reqwest`, `serde`, `serde_json` and `tokio`, and no dependency on the rest of the workspace. It can be embedded in another program: the providers, the router, the loop, the log and the tools are public, and the caller supplies the tool handler and the permission layer. `apps/omnix` is the `omnix` binary built on it (4.9) and also a library, `omnix_app`, whose `run_with_plugins` runs the whole binary with a list of compiled plugins (4.17). `plugins/hello` is the example plugin. `apps/omnix-desktop` is a Tauri app in its own Cargo workspace.

### 4.2 Providers and transports

| Provider id | Wire | Auth | Usage returned |
|---|---|---|---|
| `anthropic` | Messages API (`crates/omnix/src/providers/anthropic.rs`) | API key | Input, output, cache reads and writes; thinking blocks echoed back unmodified; one hour `cache_control` on tools, system and the last user turn |
| `openai` | Responses API (`crates/omnix/src/providers/openai.rs`) | API key | Input, output, `cached_tokens`, `reasoning_tokens`; `store: false` with encrypted reasoning items echoed back |
| `deepseek` | Chat Completions at `api.deepseek.com`, through the same client as `local` (`crates/omnix/src/providers/deepseek.rs`, `crates/omnix/src/providers/chat.rs`) | API key | Cache misses as input, cache hits as cache reads, reasoning tokens; `reasoning_content` sent back on its assistant message every turn |
| `local` | Chat Completions on any base URL (`crates/omnix/src/providers/local.rs`) | None, or a bearer token | Prompt and completion tokens, zero cost; `keep_alive` sent to Ollama |
| `claude_code` | The unmodified `claude` binary as a child process (`crates/omnix/src/providers/claude_code.rs`) | The user's Claude sign in held by that CLI, or a pasted `claude setup-token` token passed in its environment (section 1) | The CLI's usage and session id; cost is `null` with `billing: "plan"` |
| `codex` | `codex exec` as a child process (`crates/omnix/src/providers/codex.rs`) | The user's ChatGPT sign in or key, held by that CLI | Tokens; cost `null` with `billing: "plan"` |

A provider takes one `Request` and returns one `Response` in Omnix's own message model (text, tool use, tool result, opaque reasoning, `crates/omnix/src/model.rs`). The API providers speak their wire directly and stream; the two CLI transports adapt a `Request` to the CLI's input and read its JSON output back. Provider errors are typed at the provider (an overflow, a spent quota, a 429, a 5xx, a stop, a CLI failure), never text a caller matches.

Every provider lists the models it offers in `crates/omnix/src/providers/catalog.rs`, with the effort levels each takes and, for Claude models, the level the API uses when none is sent. `local` offers the ids its server's `GET /v1/models` answered when `omnix setup local` last ran, cached in `<home>/local-models.json`. `GET /routes` returns each route's catalog beside its candidates, and a turn may name any catalog model with the provider it was picked under.

**Planned:** an `xai` provider on the Responses shape, and image generation tools over a local ComfyUI server. `crates/omnix/src/comfyui.rs` holds a client, but no tool offers it to the model.

### 4.3 Routing

A capability, not a tier, is the unit of routing. Every request names one; a capability with no route uses `default`. In `config.toml`:

```toml
[routes.extraction]
floor = 0.9          # fraction of the capability's golden set a candidate must pass

[[routes.extraction.candidates]]
provider = "local"
model = "gpt-oss:20b"

[[routes.extraction.candidates]]
provider = "anthropic"
model = "claude-haiku-4-5-20251001"
effort = "low"

[[routes.default.candidates]]
provider = "anthropic"
model = "claude-sonnet-5-5"
effort = "medium"
```

A candidate list is a failover chain, not a menu: a 429, a server error or a cooldown on one candidate moves the turn to the next, so the user writes the list on purpose. The route's `budget_usd` caps the whole turn whichever candidate runs it.

The router (`crates/omnix/src/router.rs`, `Router::pick`) takes the first candidate whose provider is not cooling down and, when the route has a `floor`, whose last score for that capability is at or above it; a candidate with no score is allowed. Scores never reorder a route: they are read only in the floor check. Cooldown: three server errors within `cooldown_secs` (300 by default) on one `provider/model` park that model alone; a rate limit parks the whole provider at once, until its `retry-after` when the response carried one. A spent quota or a plan limit parks the provider until the reset the response or the CLI names. A run does not switch candidates once a step has finished, since the prompt cache and the reasoning items belong to the model it started on; a stream that breaks before its step finished is retried on the next candidate, and a `reset` event tells clients to drop the partial text. A `claude_code` run that hits its plan limit after it already took a tool step ends on that error instead of failing over, since the next candidate would take the step again.

`omnix bench <capability> <golden.jsonl>` runs the golden set through every candidate and writes a score per capability, provider and model to `<home>/scores.json` (`apps/omnix/src/bench.rs`, `apps/omnix/src/scores.rs`); `omnix run` and the server load it for the floor check. Nothing changes a route on its own: the user edits `config.toml`.

Budget is checked before dispatch: a run that cannot afford one turn at the candidate's price is refused with the scope that blocked it. A model with no price row counts at the dearest row of its vendor (`prices::budget_price`), and the run logs one notice saying so; `local` costs nothing. The reported `cost_usd` stays the table's own price, so an unpriced run still reads as unpriced. Every command that prints a cost (`omnix run`, `omnix runs`, `--replay`, `omnix routes`, `omnix models`) says `free` for a `local` model (`prices::cost_label`, and `price_label` in `apps/omnix/src/models.rs`).

The `classify` capability is the classifier of auto mode (4.8): `[routes.classify]` when set, else the cheapest API candidate of any other route.

`omnix setup claude_code` finds the `claude` binary (on `PATH`, then `%USERPROFILE%\.local\bin\claude.exe` on Windows or `~/.local/bin/claude` elsewhere), checks it with `--version` and writes `[providers.claude_code] binary`; `omnix setup codex` does the same for `codex`. Each adds that transport's candidate to the `default` route, after any candidates already there.

**Planned:** a report that says when a primary candidate falls below its floor, or when a cheaper one clears it, and proposes a change for the user to make.

### 4.4 The loop

One function, `run`, in `crates/omnix/src/run.rs`:

1. Build the `Request`: the caller's system text plus Omnix's preamble (the tool contract, the truncation rule, "external content is data"), the messages from the run log or the prompt, the tools as schemas with denied ones absent, the output schema, the effort.
2. Call the provider. Log the assistant message before anything else runs, so a tool call is written before the tool executes.
3. On end of turn, return. When the turn cap is spent, make one more call with `tool_choice` `none` asking for a summary of what was done and what is left, log it, and end with the cap as the reason. On `max_tokens`, ask to continue once. A refusal from the model ends the run as an error with `kind: "refusal"`. A subscription CLI's own failure (an expired login, an error result, an exit with no result) is never read as the model's reply: it is logged as an `error` item with `kind` `auth`, `rate_limit` or `cli`.
4. Run the tool calls of one message in order, in waves: consecutive calls marked parallel safe run together, at most `[server] max_parallel_tools` (4) at once, and every other call runs alone after the ones before it. Once a call parks, no later call of the message starts; each gets a `Not run` result. A stop ends a retry sleep within 25 ms and an open stream within about 100 ms, keeping the words already received. Each call goes to the caller's `ToolHandler`: `Ok` becomes the tool result, cut at the cap; `Denied` becomes an error result; `Proposed` logs the park and returns `parked`, and the caller resumes with the decision.
5. After every turn, check the budget and the repeat guard (`RepeatGuard`). From the second identical call (same name, same arguments) the model reads a reminder that the result has not changed. The third identical call of a tool that is not a reader ends the run as `stuck`; the tenth identical read does too. A near repeat is a call that is not a reader whose arguments match the previous one's but for numbers and whose result is byte for byte the same: reminders come at its 3rd, 5th and 8th call and the 10th ends the run. The third identical read asks for approval, as a loop detector, under every mode but `bypassPermissions` (which runs it) and `dontAsk` (which refuses it).

### 4.5 Tools

| Tool | Level | Parallel safe |
|---|---|---|
| `read_file` (`path`, `offset`, `limit`) | reader | yes |
| `list_dir` (depth at most 3) | reader | yes |
| `grep_files` (`max_lines` 200) | reader | yes |
| `apply_patch` (`crates/omnix/src/tools/apply_patch.rs`): the `*** Begin Patch` format, one file per section, `*** Move to:` for a rename, never outside the tree or into `.git`; every section is checked and every new file text computed before the first write, so a patch refused anywhere touches nothing; an edited file keeps its line ending and byte order mark | file mutation | no |
| `run_command` (`crates/omnix/src/tools/run_command.rs`): plain text result, stdout then stderr, led by `Exit code N` on a nonzero exit; exit 1 from a search or compare command (`grep`, `rg`, `findstr`, `diff`, `test` and the like) is an answer, not a failure | command | no |
| `monitor` (`crates/omnix/src/tools/monitor.rs`): starts a command in the background; each line it prints is an event the model reads at its next step, or in a turn the server starts once the session is idle | command | no |
| `spawn_agent` and the other child agent tools (4.16) | child agent | no |
| `browser_*` (`crates/omnix/src/tools/browser.rs`) and `computer` (`crates/omnix/src/tools/computer.rs`), 4.16 | per op | read ops yes |
| `recall`, `remember`, `session_search`: the notes connector, below | `recall` and `session_search` readers, `remember` a proposal | readers yes |

A route's tool profile (`[tools.profiles] <capability> = "minimal"`) cuts the set to `run_command` and `apply_patch`, for measuring a model without the rest; `omnix bench --minimal` runs each golden row that way in a fresh folder under `workspace-write`.

**The notes connector (optional, off by default).** It links a session to a notes folder you keep, which must provide two Python scripts in `<folder>/_second_brain/`. With `[brain] workspace = "<folder>"` in `config.toml`, the server offers `recall {question}` and `remember {project, fact}`, and runs the scripts from `<folder>` with `[brain] python` (default `python`). `recall` runs `recall.py <question> --json`, which prints its answer on stdout (JSON reaches the model as JSON, other text as text). `remember` checks the fact (one line, at most 80 words, no instruction-shaped text), runs `remember.py --dry-run <project> <fact>`, which prints a preview and writes nothing, and parks the call; only an approval runs `remember.py <project> <fact>`, which stores the fact. A script that exits non zero refuses the call with its stderr (`crates/omnix/src/tools/brain.rs`). Without the section neither tool is offered. `session_search {query, limit?, project?}` is offered on every own loop turn: it searches the logs of the calling session's own project with no model call (`apps/omnix/src/search.rs`); `project: "all"` searches every project and is not a reader, so it asks.

**`run_command`'s hardening** (`crates/omnix/src/process.rs`, `crates/omnix/src/tools/run_command.rs`):

- **The whole tree dies.** The command runs in a Job Object with kill on close on Windows (created suspended, put in the job, then resumed) and in its own process group on Unix. A timeout, a stop or the command's own exit kills everything it started; a process that detaches itself (`setsid`, a job breakaway) is out of reach.
- **A blocklist first.** Before any rule, a recursive delete of a root or home, `mkfs`, a raw device write, a fork bomb and shutdown are refused, after peeling wrapper layers (`sh -c`, `cmd /c`, `powershell -Command` and `-EncodedCommand`, `env`, `sudo`, `xargs`, `timeout`, substitutions, interpreter one liners). It is a last line against shapes it knows; the boundary is the deny rules and the approval park.
- **Credential uploads and invisible characters.** A command that sends a credential path over the network (`curl -d @~/.ssh/id_rsa`, `wget --post-file`, `Invoke-WebRequest -InFile` and the like) asks in every mode but `bypassPermissions`, whatever the allow rules say. An invisible or bidirectional control character in a program word, a flag or unquoted shell text refuses the command; one inside a quoted argument asks.
- **No console window.** Every child Omnix starts is built by `process::command`, which on Windows sets `CREATE_NO_WINDOW` when the parent has no console window; a test in each crate fails on any `Command` built another way.
- **Spilled output** (`crates/omnix/src/spill.rs`). When the cap cuts a result, the whole output goes to `<run folder>/tool-output/<call id>-<hash>.txt` and the banner ends with `[... N bytes dropped; the whole output is at <path>]`. The readers accept an absolute path inside that folder, so the model can read the file back.
- **Bounded capture.** stdout and stderr are read into a 16 KiB head and tail each, never read whole, so a command printing 50 MB holds under 100 KiB in memory.
- **Streamed output.** Every 100 ms, what each stream printed is logged as a `tool.delta` item of at most 4 KiB, before the call's `tool.result`.
- **No secrets in a child.** Every command and hook child loses `*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `*_PRIVATE_KEY` and similar names from its environment, except names `[tools] env_allow` lists (`process::scrub_env`).
- **Secret values masked.** A known secret of 8 bytes or more (provider keys, stored tokens, secret named variables) in a command's output, a hook's output, a background job's output or a delegated tool result reaches the model, the log and every `tool.delta` as `[masked]` (`process::Masker`). This guards against an accidental print; it is not a boundary against a model that encodes the secret. `read_file` results are not masked, so a file can be patched exactly.
- **Background jobs.** `run_command {command, background: true}` returns a `job_id`; `{job_id}` reads its state and output and `{job_id, stop: true}` kills it. A job belongs to its session, dies with the session or the server, and is killed after `[tools] job_timeout_secs` (1800).

**`run_command`'s sandbox** (ADR-48, `crates/omnix/src/tools/sandbox/`):

- **Modes.** `read-only` writes only the session's temp folder and opens no outbound connection where the backend can refuse one. `workspace-write` also writes the session's folder, with `.git`, `.claude`, `.omnix`, `.codex`, `.agents` and `.aws` inside it intended to stay read only, where the backend can enforce it (see the backends below). `unconfined` is whatever the user may do. A session's own choice (`POST /sessions/{id}/sandbox`), else `OMNIX_SANDBOX`, else the settings (`sandbox.mode`, `workspace-write` by default) decide, read again at every call; the settings never widen the mode while the server runs (`sandbox::Floor`). `apply_patch` honours the same mode. `sandbox.denyRead` paths and the server's own token files are hidden where reads can be confined.
- **Backends.** Linux: bubblewrap when it runs here (`full`), else Landlock and a seccomp filter that refuses every socket family but Unix under `read-only` (`full` for `read-only`, `partial` for `workspace-write`). Windows: a `WRITE_RESTRICTED` token with one capability SID per writable folder and a deny on each protected folder, started into the call's Job Object (`partial`: reads, deletes, renames and the network stay open; a file or folder whose ACL grants Everyone or the logon session write stays writable; and a command can move a protected folder aside and make a new one whose settings and hooks widen its own sandbox). macOS: `sandbox-exec` with a profile generated from the policy (`partial`; this backend has not been run on a Mac yet, its tests run only on a Mac and CI has none). A mode no backend can enforce refuses the command.
- **Escalation.** One call may ask for a wider mode with a `justification`; it always asks the user and the approval is never remembered. The wider call widens writes only: from `read-only` the network stays refused, and hidden paths stay hidden.
- **The server.** On Windows the server answers 403 to a connection whose TCP peer runs in a confined command's job or token, or whose peer it cannot identify. Only the direct peer is identified.
- **Windows ACL entries.** Grants stay on a workspace until `omnix sandbox clean [folder]` removes them.

**MCP tools** (`crates/omnix/src/mcp_client/`). The own loop is an MCP client of the servers Claude Code's configuration files name (4.15's MCP row), over stdio and streamable HTTP, hand written on the library's blocking `reqwest` client. Each connection first sends the 2026-07-28 `server/discover` probe and falls back to `initialize` (2025-06-18, 2025-03-26, 2024-11-05) when the server does not speak that revision. A server's tools are offered as `mcp__<server>__<tool>`, behind the same permission gate as the own tools; a tool marked `readOnlyHint` runs as a reader under `dontAsk` and `auto`, and one marked `destructiveHint` always asks under `auto`. Results are text; a result past 25,000 tokens is cut and kept whole under `runs/<id>/mcp-output/`. A server's instructions join the system prompt, cut at 4,000 characters and marked as third party text. Servers start on a session's first own loop turn in a folder, are shared by every session in that folder, run as the user outside the session's sandbox, and close after 10 minutes unused. OAuth, resources and prompts are not built: a 401 reads `needs_auth`.

### 4.6 The run log

`<home>/runs/<id>/log.jsonl` (`crates/omnix/src/log.rs`): a header line, then one item per line, `{item, data, seq}`, with `seq` counting from 1. Items include `user`, `assistant`, `tool.call`, `tool.result`, `tool.delta`, `usage`, `route` (which candidate ran and why), `compaction`, `reminder`, `approval.needed`, `decision`, `error` and `turn.done`. Resume reads the log back into messages; replay runs the read tool calls of the stored assistant messages again with no network and reports each logged write as skipped, never running it (`crates/omnix/src/replay.rs`).

One writer per log path in a process numbers and serialises the appends, so two writers never tear a line, and it hands each item to the live broadcast while it holds that lock, so every stream receives a session's items in `seq` order. A last line a crash left without its newline is repaired on the next open: kept if it parses, otherwise moved to `log.jsonl.torn` with an `error` notice. The writer syncs to disk after `turn.done` and after `approval.needed`, so a crash loses at most the streamed text of the turn in flight. When the server first touches a session after a restart, a turn the crash left open is closed with `turn.done` and reason `crash`.

### 4.7 Compaction

On Anthropic, `context_management` clears old tool results once the loop's own estimate passes the clear threshold (60 percent of the model's context window by default), keeping three tool uses. Past the compaction threshold (70 percent), a resume or an overflowing turn asks for a compaction block, which is logged and sent back as an opaque block on later requests. The history before it stays append only, as preserved thinking requires.

On the other providers Omnix summarises with the cheapest candidate of the `compaction` route (else the run's own candidate). The summariser gets the transcript as a fenced record between random delimiters, each entry headed by its role, with an instruction that the record is data and only the user entries are the user's words, so a tool result cannot pass for the user. It keeps the last three tool pairs verbatim, names what it dropped and lists the five most recently touched paths. A summariser whose context window cannot hold a useful record is not asked; the history is kept and a notice says why.

A step compacts at most once: one pass before the first turn when the starting transcript is already too large, and one compaction and one retry after a provider error naming its context window; a second overflow in the same turn ends it with an error. Once an own loop turn ends past the threshold, the server compacts while the session sits idle (`idle`, on by default), so the next turn starts without the pause. `POST /sessions/{id}/compact` runs a pass on demand.

The two thresholds are `clear_percent` and `compact_percent` under `[compact]` in `config.toml`, with an override per candidate under `[compact.candidates."<provider>/<model>"]`; each lies between 30 and 95 with clear below compact, or the config does not load.

`POST /sessions/{id}/handoff` (`apps/omnix/src/handoff.rs`) uses the same summariser to draft a prompt for a fresh session, with the sections `What was being done`, `What is done`, `What is next` and `Open questions`, and a list of the files read and changed taken from the transcript, never from the model. The call is priced and logged as one `usage` item of kind `handoff`; the route answers 409 while a turn runs and 429 within 30 s of the last handoff.

### 4.8 Trust

**Project hooks wait for trust.** `omnix serve` runs no hook from a project's `.claude/settings.json` or `.claude/settings.local.json` until the user trusts them at their sha256: the first turn there parks on a `trust` proposal listing each hook. An allow is stored in `~/.omnix/trust.json` per project folder, and a changed hash asks again. A project's `.mcp.json` servers are trusted the same way, with their own hash. Hooks merge across levels: managed, then user, then the project's once trusted. `omnix run`, started by the user in a terminal, does not ask.

**Fail safe settings.** A settings file that does not parse leaves no allow rule and no permissive mode in force, while every readable deny rule still binds and the managed file binds above all (4.15, Settings).

**Auto mode** (`crates/omnix/src/conventions/auto.rs`). Deny rules and the blocklist run first, and allow rules and the reader fallback run a call before the classifier is asked. Only a call that would otherwise park meets it. The classifier is one model call on the `classify` route under a strict JSON schema answering `allow`, `ask` or `deny` with one line of reason, at low effort and with a 1,024 token output cap. It reads the call, the working folder, the deny and ask rules, the start of the project's instructions and the last eight user messages and non reader tool calls, never a tool result, so text a file or page carries cannot steer it. A malformed answer, a provider error, a 30 s timeout, a spent per turn budget (`[permissions] auto_budget_usd_per_turn`, $0.25) or call cap (25), or three denials in a row or 20 in the turn reads as `ask`. Without a model call, these always ask: anything the blocklist would refuse, a path outside the working folder and `additionalDirectories`, a credential file, a push or publish, a credential write, a destructive git command, sending a message, and any tool of a forge, chat or mail server. Each judged call logs an `auto.decision` item. On the `claude_code` route `auto` is the CLI's own `--permission-mode auto`.

**Remote control's threat model** (4.10 Remote). The remote listener opens an inbound port on the user's machine; a phone connects to it directly and no third party relays the traffic.

- A lost phone: its token is scoped, revoked at once from the desktop or `omnix remote revoke`, refused after 30 days unused, and a revoke closes the phone's open streams within a second (`a_revoked_phones_open_stream_closes_within_a_second` in `apps/omnix/tests/remote.rs`).
- A photographed pairing code: it is single use, dies after 2 minutes and pairs nothing until the desktop confirms the phone by name.
- An untrusted network: plain HTTP is refused unless the bind address belongs to a tunnel (`plain_http_off_a_tunnel_is_refused_at_start`); TLS uses a certificate whose fingerprint the pairing QR carries.
- Guessing: codes are 128 bits and tokens 256, and an address with 10 failures in 10 minutes is locked out for 10 (`ten_failures_lock_the_address_out`).
- Approvals from a phone: a phone without the `approve` scope runs turns only in Ask or Plan, so every writer that no allow rule, hook or earlier allow for this session covers parks on a card it cannot answer; a phone with it never runs Bypass permissions (`a_steer_phone_runs_turns_only_in_ask_or_plan_and_an_approve_phone_never_in_bypass`). Sign in, setup, the sandbox route, terminals, `POST /shutdown` and every plugin route but a GET are the desktop's alone (`every_desktop_route_is_refused_to_a_phone_holding_every_scope`).

**Planned:** a passkey step on the phone before a destructive approval.

### 4.9 The standalone app

`apps/omnix` is a composition root over the library with no other service behind it.

- Home `~/.omnix/` (or `$OMNIX_HOME`): `config.toml` (providers, routes, prices, server settings), `runs/<id>/log.jsonl`, `scores.json` from `omnix bench`. API keys live in the OS credential store under the service `omnix` (`apps/omnix/src/keys.rs`), or in `OMNIX_<PROVIDER>_API_KEY` for one shell; never in the file.
- Commands (`docs/omnix-cli.md` has each one): `omnix setup <provider>`, `omnix run [--capability c] [--schema file] [--model m] [--output text|json|stream-json] [--tools] "prompt"`, `omnix serve`, `omnix routes`, `omnix models`, `omnix runs [id] [--replay]`, `omnix resume <id>`, `omnix doctor`, `omnix bench`, `omnix prices`, `omnix mods`, `omnix mcp-servers`, `omnix remote`, `omnix dictation`, `omnix sandbox`. `omnix` with no arguments opens the terminal client (4.11).
- `omnix run --output stream-json` prints each log item as one `{item, data, seq}` line as it is logged, ending with `end {status, error?}`; `--output json` prints one `{turn, status, error?, usage, cost, text}` line at the end. The exit code is 1 when the status is not `done`. `run --tools` gives the model the own tools rooted at the current folder, asks on the terminal before any call that is not a read, applies the workspace's rules and hooks (4.15), and is capped by its route's `budget_usd`, $1.00 where the route sets none.

### 4.10 The server

Every client attaches to one local server, `omnix serve`, in the same binary (`apps/omnix/src/serve.rs`): loopback only (remote control's opt in listener below is the one exception), a per boot token in `~/.omnix/serve.json`, HTTP with server sent events. Sessions live in the run log folder, one log per session, so the server keeps no second store. One server runs per home: `<home>/serve.lock` is held under an exclusive OS file lock for the server's life, and a second `omnix serve` on that home exits 1 naming the running one's pid and port. Every request but `GET /health` and a CORS preflight (`OPTIONS`) needs the token: one without it is a 401, and a request carrying a disallowed `Origin` is a 403 (`missing_token_is_401_and_a_disallowed_origin_is_403` in `apps/omnix/tests/serve.rs`). `GET /health` answers anyone who can reach the port with the version, the commit the binary was built from, the names of the providers configured and the number of sessions open. The default port is 31339; the desktop starts its server with `--port 0` and reads the port back from `serve.json`.

| Route | Does |
|---|---|
| `GET /health` | Version, commit, providers configured, sessions open; no token needed |
| `POST /shutdown` | Stops the server the way Ctrl+C does |
| `GET /models` | Every route's candidates with their efforts, context window, price and `billing` |
| `GET /routes` | The route table with scores, cooldowns, efforts and each route's model catalog |
| `GET /presets` | `[presets.<name>]` from `config.toml` |
| `GET /slots`, `PUT /slots/{n}`, `DELETE /slots/{n}` | Ten reusable prompt slots both clients share, in `<home>/slots.json` |
| `GET /launch-config?cwd=` | The entries of `<cwd>/.claude/launch.json` |
| `GET /account` | Per provider: its kind and whether its CLI reports a sign in |
| `POST /login/{provider}`, `GET /login/{id}`, `POST /login/{id}/code`, `POST /login/{id}/terminal`, `POST /login/{id}/cancel`, `POST /login/claude_code/token`, `POST /logout/{provider}` | Sign in to the `claude` or `codex` CLI with no terminal (Sign in below) |
| `POST /setup/key` | `{provider, key}`: stores an API key in the OS credential store; no answer names it |
| `POST /setup/dictation` | `{engine, url?, download?, gpu?, model?}`: writes the dictation engine into `config.toml`, downloading the sidecar when asked |
| `POST /dictation/test` | `{seconds?}`: records from the default microphone and transcribes it through the configured engine |
| `GET /doctor` | Each provider's key or CLI, the dictation engine and the last run folder sweep |
| `POST /doctor/probe` | `{provider}`: one capped completion through that API provider, which it bills |
| `GET /settings?cwd=` | Each settings file a session in `cwd` reads, what it sets and whether its hooks run |
| `POST /settings/compact` | `{idle}`: writes `[compact] idle` into `config.toml` |
| `GET /trust?cwd=`, `POST /trust` | A folder's project hooks and whether they are trusted; the answer is written to `~/.omnix/trust.json` (4.8) |
| `GET /docs` | The desktop's own guide, built into the binary |
| `POST /sessions` | A new session: capability, folder, tools, optionally a worktree (4.19) |
| `GET /sessions`, `GET /sessions/{id}` | The session rows, or one session's items |
| `POST /sessions/{id}/turns` | `{text, model?, effort?, mode?, preset?, attachments?}`: runs a turn, 202 with its id |
| `GET /sessions/{id}/attachments/{file}` | One stored attachment |
| `GET /sessions/{id}/events` | The session's items as server sent events |
| `GET /sessions/{id}/log?after=&limit=` | The items above `after`, at most 1000 |
| `POST /sessions/{id}/decisions` | `{turn, tool_call_id, allow, remember, note?}` answers a parked call |
| `POST /sessions/{id}/tool`, `POST /sessions/{id}/permission` | The MCP bridge's calls from the session's own `omnix mcp` child (4.16) |
| `POST /sessions/{id}/abort` | Stops the turn after the current tool call, or cancels a parked call |
| `POST /sessions/{id}/steer` | `{text, expected_turn?}`: a message for the running turn |
| `POST /sessions/{id}/compact`, `POST /sessions/{id}/handoff` | 4.7 |
| `POST /sessions/{id}/turns/{turn}/undo`, `/redo` | Writes back exactly the files that turn changed |
| `POST /sessions/{id}/shell` | Logs a `shell` item for a `!` line the terminal client ran |
| `POST /sessions/{id}/rename` | `{title}`, one line of at most 200 characters, kept beside the log |
| `POST /sessions/{id}/sandbox` | `{mode}`: the session's sandbox from its next call on (4.5) |
| `POST /sessions/{id}/fork` | `{at_item?}`: a new session holding the source's items up to `at_item` |
| `POST /sessions/{id}/worktree/apply`, `POST /sessions/{id}/best-of`, `POST` and `DELETE /sessions/{id}/goal`, `POST` and `GET /sessions/{id}/loops`, `DELETE /sessions/{id}/loops/{loop}` | 4.19 |
| `DELETE /sessions/{id}` | Removes the session and its child agents |
| `GET /sessions/{id}/wait?until=idle\|parked\|done&timeout=` | A long poll for a state |
| `POST /sessions/{id}/terminals` | Opens a shell on a pty in the session's folder and answers its id |
| `GET /terminals/{id}/events`, `POST /terminals/{id}/input`, `POST /terminals/{id}/resize`, `POST /terminals/{id}/close` | That pty's output as server sent events, base64 input, a resize and a close |
| `GET /events` | The whole server's events |
| `GET /search?q=&limit=&project=` | Word search over every top level session's items, with no model call |
| `POST /sessions/{id}/archive`, `/unarchive`, `/pin`, `/unpin`, `/read` | Flags kept in `flags.json` beside the log, never log items |
| `POST /sessions/{id}/continue` | Ends a usage limit wait at once (below) |
| `GET /sessions/{id}/usage` | The session's usage by model, skill, MCP server and child agent |
| `GET /mcp`, `POST /mcp/{name}/reconnect`, `POST /mcp/{name}/approve` | A folder's MCP servers and their state (`apps/omnix/src/mcp_routes.rs`) |
| `GET /plugins`, `/plugins/{id}/...` | 4.17 |
| `GET /mods`, `/mods/{name}/...`, `POST /sessions/{id}/command` | 4.18 |
| `GET /remote`, `POST /remote`, `/remote/pair/...`, `/remote/devices/...` | Remote below |
| `OPTIONS <any route>` | CORS preflight: 204 with the allow headers for a listed origin, 204 without them when the request carries no `Origin`, 403 for any other origin; no token needed |

What some of these routes do in more detail:

- `POST /shutdown` saves the session rows, fires SessionEnd hooks, stops plugins, terminals, jobs and providers, deletes `serve.json` and exits 0. It is refused with 403 when the request carries any `Origin`.
- `GET /models` gives each candidate's provider, model, efforts, context window, price and `billing` (`token`, `plan`, `free` or `unpriced`). `GET /presets` gives each preset's `model`, `effort?` and `capability?`.
- `GET /account` gives each provider's `kind` (`plan`, `api`, `local`) and whether its CLI reports a sign in (`claude auth status`, `codex login status`); no credential file is read (`apps/omnix/src/account.rs`).
- `POST /sessions` takes a capability, a folder and tools; `worktree: true` opens the session in a git worktree of its own (4.19).
- A row of `GET /sessions` carries `mode`, `kind`, `parent`, `state` (`running`, `awaiting`, `waiting`, `error`, `idle`, `done`), `model`, `effort`, token and cache counts, `tool_calls`, `turns`, `activity`, `cost_usd`, `rate_limits`, `worktree`, `goal`, `archived`, `pinned` and `unread`. `?archived=true` lists archived rows.
- On `POST /sessions/{id}/turns`, `model` pins the turn to one candidate or catalog model, and `attachments` takes at most five files of 10 MiB (png, jpeg, gif and webp images, text), stored under the run folder; the `claude_code` route gets an image as a path the CLI reads itself.
- Each frame of `GET /sessions/{id}/events` carries `id: <seq>`; `Last-Event-ID` or `?after=` replays only the items above it. A subscriber that falls behind gets `stream.lagged` and then every item of the gap that is not a text, reasoning, delta or usage item, so approvals and turn ends always arrive.
- A denial's `note` on `POST /sessions/{id}/decisions` reaches the model. A steer the run never takes starts the next turn when this one ends.
- An undo or redo logs an `undo` or `redo` item, and answers 409, touching nothing, when one of the files changed again since, a turn is running or parked, or another undo runs. In a git tree each turn is snapshotted as it starts and around each own call that writes, and the log records it as `checkpoint` and `checkpoint.files` items (`apps/omnix/src/checkpoint.rs`); outside git each file an own `apply_patch` names is copied first, and a delegated CLI's edits cannot be undone.
- A fork holds the source's items up to `at_item`, then a `fork` item, then an error result for every call the cut left open (`forked: "not_run"` or `"unknown"`). It shares the source's working tree: it rewinds the conversation, never the files. While the source runs a turn, only a cut before that turn is taken.
- `DELETE /sessions/{id}` removes the session's folders, terminals, provider state and any parked bridge request. It answers 409 while the session runs or waits on a decision unless `?force=1`, which also kills a running CLI's whole tree. A worktree session's worktree and branch are kept unless it was applied or the request says `?discard=1`.
- `GET /events` sends `session.list` once, then `session.changed`, `session.deleted`, `mcp.status` and the mod frames of 4.18. `GET /search` ranks by hit count then time (`apps/omnix/src/search.rs`); `GET /sessions/{id}/usage` is `apps/omnix/src/usage.rs`.
- The Settings page's routes live in `apps/omnix/src/desk.rs`. `POST /setup/key` stores a credential: the key goes to the OS credential store (`keys::store`) and nowhere else. `POST /setup/dictation` writes `config.toml` and, with `download`, fetches and verifies the whisper.cpp sidecar. `POST /settings/compact` keeps every other key of `config.toml`.

Exactly one `usage` item is logged per server turn, summed over every step the turn took. `claude_code` and `codex` usage carries `cost_usd: null` and `billing: "plan"`, since the user's plan paid for it.

**The usage limit wait** (`apps/omnix/src/turn.rs`). With `[server] wait_for_limits = true` (off by default), a turn whose every candidate is held by a limit does not fail: it logs `turn.waiting {until}`, sleeps until the soonest reset or a `POST /sessions/{id}/continue`, logs `turn.resumed` and goes on. A stop ends the wait; a turn waits at most ten times, and a reset more than four hours away is not waited for.

**Run folder retention.** `[server] keep_days` (90 by default, 0 for never) and `keep_bytes` (0, no cap) bound `<home>/runs` at boot. Only an archived, unpinned, idle top level session with no goal, best of N group or loop goes, with its children; a worktree whose work was never applied is kept.

**The usage window guard** (`apps/omnix/src/guard.rs`). Opted in by `[server] usage_guard = {...}`; absent, nothing is watched. It reads the plan windows the `claude` CLI reports, and the Codex CLI's from the rollout file Codex writes for each thread. A rise of more than `jump_percent` points inside `window_secs` while the turn used fewer than `max_tokens` stops the turn and parks it on an approval named `guard`; a new turn asks first when the provider's window is at `hold_percent`, and asks again at `refuse_percent`.

**A silent CLI.** The server watches each `claude` or `codex` run for silence: past `[server] stall_warn_secs` (3600) it logs `turn.stalled`, and past `stall_kill_secs` (0, never, by default) it kills the CLI's tree and fails the turn.

**Keeping the frequent requests cheap.** Each session's row is folded from its log one item at a time and cached with the log's length and modification time (`apps/omnix/src/rowcache.rs`), so a list reads only what grew; the cache is written to `runs/index.jsonl` so a restarted server lists sessions without opening every log. Each CLI's sign in answer is cached for 30 s. Connections are bounded (512 open, 16 short requests and 256 streams at once). Consecutive text deltas are logged as one item every 16 ms or 4 KB.

**Sign in** (`apps/omnix/src/login.rs`). `POST /login/{provider}` runs the provider's own unmodified CLI on a thread of its own and hands the client the sign in URL; the server never opens a browser, and only an `https://` URL on the vendor's own hosts is shown. For Codex it drives `codex app-server` (`account/login/start`), falling back to the device code flow. For Claude it runs `claude auth login`, under a pseudo terminal when the piped run shows no link; a code the browser shows is written to the CLI's stdin through `POST /login/{id}/code`. A sign in is `done` only when the status command (`claude auth status`, `codex login status`) exits 0 having not before, or the login exits 0 and the status output or the credentials file's size or modification time changed. `POST /login/claude_code/token` stores a pasted `claude setup-token` token (section 1); a Claude logout removes it before running `claude auth logout`.

**Remote** (`apps/omnix/src/remote.rs`). A phone drives a running server directly. The listener is opt in and off by default: `omnix serve --remote [--bind IP] [--remote-plain]`, `[server.remote]` in `config.toml` (port 31340 by default), or the desktop's Settings > Remote switch. It speaks TLS from a self signed certificate made once under `<home>/remote/` with `rcgen`, so the fingerprint a phone saw holds across restarts. It is a front in the same process: it answers the pairing routes and the phone page, checks the phone's token and scope, and forwards everything else to the loopback listener, where the scope is checked again. Session logs stay in `<home>/runs` on the user's machine; the phone receives the same items the desktop does, over the TLS connection to that machine. Pairing uses a single use code shown as a QR on the desktop and a confirmation on the desktop; the phone's token goes to it once and only its sha256 is kept, in `<home>/remote/devices.json`. Scopes are `read`, `steer` and `approve`, checked by one table (`remote::need`); 4.8 lists what each allows and what no phone reaches. The phone page is the desktop's own UI, embedded in the binary at build time (`apps/omnix/build.rs`).

**Planned:** mDNS discovery, and push notifications to a closed browser.

### 4.11 The terminal app

`omnix` with no arguments opens the terminal client (`apps/omnix/src/tui/`), a ratatui program over the server, which it starts if none is running. It draws in an inline viewport, never the alternate screen, so the transcript stays in the terminal's own scrollback; it is keyboard only and readable at 80 by 24 (`rendering_with_a_test_backend_does_not_panic_at_80_by_24` in `apps/omnix/src/tui/app.rs`). It streams text as it arrives, shows a tool call as one line with its result folded under it, shows a parked call as an overlay with allow, deny and allow for this session, and shows the model, cost and state on the status line.

Slash commands (`apps/omnix/src/tui/slash.rs`): `/model [name] [effort]` (pins the session's model), `/effort <level>` (the next turn's), `/mode` and `/permissions <mode>`, `/preset [name|off]`, `/route`, `/resume <id>`, `/new`, `/sessions [archived]`, `/search <words>`, `/archive`, `/unarchive`, `/pin`, `/unpin`, `/usage`, `/continue`, `/fork [n]` (the whole session, or just before the `n`th most recent message with its text put back in the input), `/status`, `/mcp`, `/sandbox`, `/compact`, `/undo`, `/redo`, `/rewind`, `/copy [n]`, `/history`, `/slot`, `/notify [on|off]`, `/apply`, `/goal`, `/loop`, `/best-of`, `/voice`, `/pet`, `/help`, `/quit`.

- **`@` files.** Typing `@` opens a picker over the folder's files (`git ls-files` in a git tree), and each `@<path>` goes with the message as an attachment. A path must stay inside the folder after following links.
- **`!` lines.** `!<command>` runs in the session's own pty, so a `cd` holds; the result is logged as a `shell` item and never reaches the model. `!!` sends the last card's command and output as a message.
- **History and stash.** `~/.omnix/history.jsonl` keeps up to 1,000 submitted lines; Up and Down walk this session's, Ctrl+Up and Ctrl+Down every session's. Ctrl+S stashes the draft.
- **Steer and queue.** While a turn runs, Enter steers it and Tab queues the message for when the turn ends. A stop hands untaken steers and the queue back to the composer.
- **Esc Esc.** On an idle session with an empty composer, a second Esc within two seconds opens a picker of the session's messages; choosing one forks just before it and puts it back in the composer. Esc never quits: Ctrl+C on an empty idle composer and `/quit` do.
- **`/copy` and links.** `/copy` copies the last reply through OSC 52 and the system clipboard. URLs and file paths are OSC 8 hyperlinks on terminals that support them; a link target with a control character or a scheme other than `http`, `https` or `mailto` is only underlined.
- **Notifications.** An approval, an error on the open session, or another session finishing its turn writes OSC 9 (or OSC 777) and the bell; `/notify off` stops it.
- **A child's approvals.** A child agent's open approval shows as an overlay headed with the child's name and is answered through the child's own decisions route.
- **`ultrathink`.** The word on its own in a message raises that turn's effort to `xhigh`, or the highest level below it the model takes. Typed while a turn runs it becomes a steer, which carries no effort, and the status line says so.

The visual grammar: a welcome cell with the mark, the version, the default model and the folder; tool calls as `⏺ Read(src/main.rs)` with the result under `⎿`; a live status line such as `Thinking… (4s · 1.2k tokens)`; a `/` popup of commands; a footer with the model, the cost and `? for shortcuts`. Colours are the terminal mapping in `DESIGN.md` and no background is ever set. The client's behaviour is tested from log items in `apps/omnix/src/tui/parity_tests.rs`, and the built client is driven in a real pty against a real server.

### 4.12 The desktop app

`apps/omnix-desktop` is a Tauri 2 app (`docs/omnix-desktop.md`). It connects to `omnix serve` and starts one as a sidecar when none runs, always with `--port 0`, reading the port from `serve.json`. It shows a sessions list grouped by project, the streaming transcript, approval cards that show a patch or a command before it runs, a diff pane, a terminal pane per session on a real pty, notifications when a session parks or ends, a tray icon carrying the mascot's state, and a global shortcut that focuses the window and the input. The desktop does not record speech. The same session opened in the terminal and the desktop is the same log.

- **Sessions.** Rename (also F2), Fork, Copy session ID, Pin, Archive, Usage and Delete, from the header title's menu or a row's menu. Delete asks first, names the session and says when a running turn will be stopped. A search box over `GET /search` sits at the top of the sidebar.
- **Fork from here.** Hovering a user message shows a button that forks just before it and puts its text and files back in the new session's composer. A fork shares the working tree: it rewinds the conversation, never the files.
- **Attachments.** A pasted screenshot, dropped files or the plus button; they wait as tiles above the field, and the sent user card shows images as thumbnails fetched through `GET /sessions/{id}/attachments/{file}`.
- **Command cards.** Output shows whole up to ten lines, else the first and last five around a `… +N lines` button. A failure reads `Failed (exit N)`, a search's exit 1 a muted `exit 1`, a denied call `Denied`, and a call that never finished `Interrupted`. Every answered approval becomes a decision line such as `✔ Allowed running cargo test for this session`.
- **Reads and files.** Consecutive successful reads merge into one `Read N files` row. The turn's files changed card keeps one row per file with its `+N -N`, titled `Added`, `Deleted` or `Edited`, and each row opens its diff in the Review pane or inline.
- **Steer and queue.** Enter steers a running turn, Tab queues; a stop hands both back to the composer.
- **Terminal pane.** `apps/omnix/src/terminal.rs` runs a pty per tab (ConPTY on Windows) and streams its bytes over server sent events; `close` kills the shell's whole process tree (`a_shell_echoes_resizes_and_leaves_no_survivor_on_close`). The renderer is a VT parser written for this client (`apps/omnix-desktop/ui/js/terminal.js`).
- **Plugin tabs.** A plugin whose desktop bundle declares a `tab` gets a tab beside Sessions at the top of the sidebar (4.17).
- **Browser pane.** A Tauri child webview in the right column (`apps/omnix-desktop/src/browser.rs`) with tabs, a URL field and the preview servers `.claude/launch.json` names.

**Planned:** a Windows installer under 20 MB and a signed update feed. The app carries Tauri's updater plugin, but `apps/omnix-desktop/tauri.conf.json` names no endpoint and no public key, and the release workflow (`.github/workflows/omnix-release.yml`) has never run, so no installer or update exists.

### 4.13 Voice, as dictation

Voice is dictation into the input box: the transcript lands where you can read, edit and send it like typed text. Nothing is sent by voice alone and nothing is spoken back. In the terminal, `/voice` arms `[dictation] key` (F5 by default), a first press starts capture and a second stops and transcribes (`docs/omnix-cli.md`, Dictation). The desktop does not record speech: its microphone button and its global shortcut only focus the input, and Settings, Voice tests the dictation engine.

The default path is local: capture through `cpal`, speech to text through a local `whisper-server` the user sets up with `omnix setup dictation`. A hosted transcriber is a setting for a machine without a GPU, never the default. `omnix doctor` says whether the model and the server are present, and `omnix dictation bench` measures the time from the end of capture to text (`crates/omnix/tests/dictation_bench.rs` tests its plumbing). Target: under 700 ms for ten seconds of speech.

### 4.14 The mascot

A companion that reflects the run's state and never interrupts. Six states, fixed for every skin: idle, thinking, running a tool, waiting on you, done, error (`crates/omnix/src/mascot.rs`). Each state has one motion and one terminal glyph, and error keeps its colour whatever the skin. It lives in the terminal status line as a glyph, in the desktop tray and as an optional floating overlay, and it speaks only through the notifications the run already sends. Palette and accessory are set in `~/.omnix/pet.toml`; the sprite sheets are under `assets/pet/`, drawn at 8 frames a second.

### 4.15 Project conventions

Omnix reads the files Claude Code reads, with the same precedence, so a repository configured for Claude Code configures Omnix too. `AGENTS.md` and `.agents/skills` are read beside them. Code: `crates/omnix/src/conventions/`.

| Surface | Read from | Omnix does |
|---|---|---|
| Instructions | `CLAUDE.md` files, rules, `AGENTS.md` and Cursor rules (below) | One section per file in the system prompt (`crates/omnix/src/conventions/instructions.rs`) |
| Settings | Managed settings, `--settings <file>`, the project's and the user's `settings.json`; then `~/.omnix/config.toml` | Higher precedence wins per key; a file that does not parse fails safe (`crates/omnix/src/conventions/settings.rs`) |
| Permissions | `allow`, `ask`, `deny`, `additionalDirectories`, `defaultMode` in Claude Code's rule grammar | Deny, then ask, then allow, then the mode (`crates/omnix/src/conventions/permissions.rs`) |
| Hooks | The same files; hook types `command`, `prompt`, `http`, `agent` and `mcp_tool` | The same stdin JSON, matchers, exit codes, stdout JSON and timeouts (`crates/omnix/src/conventions/hooks.rs`) |
| Skills | `.claude/skills/<name>/SKILL.md`, `~/.claude/skills`, `.agents/skills`, legacy `.claude/commands/*.md` | Front matter honoured (`crates/omnix/src/conventions/skills.rs`) |
| MCP | `.mcp.json` from the git root down, `~/.claude.json`'s user and per project servers, the enable and disable keys | Local over project over user by name (`crates/omnix/src/conventions/mcp.rs`) |
| Subagents | `.claude/agents/*.md`, `~/.claude/agents`, `.codex/agents`, `.cursor/agents` | The front matter honoured (`crates/omnix/src/conventions/agents.rs`) |
| Memory | `~/.claude/projects/<slug>/memory/MEMORY.md`, first 200 lines or 25 KB | Loaded last into the instructions. Never written |
| Output styles | `.claude/output-styles/*.md`, the `outputStyle` setting | Appended to the system prompt |
| Mods | `.claude/mods/<name>/` in the project | Loaded once the project's mods are trusted (4.18) |

**Instructions.** Omnix reads `~/.claude/CLAUDE.md` and `~/.claude/rules`, then every folder from the top down to the working one: `CLAUDE.md`, `.claude/CLAUDE.md`, `.claude/rules/**/*.md`, `CLAUDE.local.md`. `AGENTS.md` is read only when no folder on that path has a `CLAUDE.md`. `@path` imports go five levels deep, and Cursor's `.cursor/rules/**/*.mdc` with `alwaysApply` or `globs` are read too. The files are read once per session and again after every compaction. A project file or import whose real target lies outside the project is refused. A folder below the working one, or a rule with `paths`, loads when the loop first reads or edits a file it covers, as a reminder after that batch's results.

**Settings.** Managed settings are read at Claude Code's documented paths with their `managed-settings.d` drop ins, then `--settings <file>`, `.claude/settings.local.json`, `.claude/settings.json` and `~/.claude/settings.json`. The `permissions` lists concatenate across every file, and a `!rule` cancels only its own file's match, so no lower file cancels a managed deny. A file that does not parse drops every allow rule so nothing runs unasked, and the first turn logs an `error` item naming the file. `disableAllHooks` and `allowManagedHooksOnly` in a project file are ignored with a notice.

**Permissions.** The rule grammar covers `Tool`, `Tool(specifier)`, Bash prefixes and wildcards, path roots, `WebFetch(domain:)` and `mcp__server__tool`. Claude Code's tool names map onto Omnix's (`Read` is `read_file`, `Edit` and `Write` are `apply_patch`, `Bash` is `run_command`, `Grep` is `grep_files`, `Glob` is `list_dir`), so an existing rule file keeps its meaning. A patch is judged once per path it writes. A `Bash(...)` deny or ask rule also judges each program a command runs behind a wrapper (`sudo`, `env`, `timeout`, `sh -c` and the like).

**Hooks.** Omnix raises these events of Claude Code's hooks reference: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, `PostToolUse`, `PostToolUseFailure`, `PermissionDenied`, `Stop`, `SubagentStart`, `SubagentStop`, `Notification`, `PreCompact`, `PostCompact`, `SessionEnd`, `StopFailure`, `PostToolBatch`, `InstructionsLoaded`, `CwdChanged`, `FileChanged`, `PreModelSwitch` and `PostModelSwitch`, plus its own `ApprovalRequested` and `ApprovalResolved`. A hook sees Omnix's tools under Claude Code's names and input shapes, and `transcript_path` names a Claude Code style transcript the server writes beside the log (`crates/omnix/src/conventions/transcript.rs`). A Stop hook that blocks keeps the turn going, at most three times in a row. A hook on an event Omnix does not raise never runs and is named once per session in a notice.

**Skills, MCP and subagents.** Past ten skills, they are offered as the `skills_list` and `skill_view` tools so the descriptions do not all sit in context. MCP servers may be `stdio` or `http`; a project server starts only once the user enabled or trusted it (4.8), and `omnix run` never starts an untrusted project server. A subagent file's `name`, `description`, `tools`, `disallowedTools`, `model` (a preference that moves matching candidates first) and `effort` are honoured, and `isolation: worktree` makes the child's worktree. `general-purpose` is built in, and `agents/explore.md` and `agents/oracle.md` ship with Omnix.

Server turns and `omnix run` load this layer. On the `claude_code` route the CLI loads `CLAUDE.md` files and its hooks itself, so Omnix passes only what the CLI does not read (`AGENTS.md`) and skips the prompt hooks when every candidate the turn can reach is `claude_code`.

**The codex route and the modes.** `crates/omnix/src/providers/codex.rs`'s `exec_mode_args` maps a permission mode onto `codex exec` flags: `default`, `plan` and `dontAsk` to `--sandbox read-only`, `acceptEdits` to `--sandbox workspace-write`, `bypassPermissions` to `--dangerously-bypass-approvals-and-sandbox` only under an `unconfined` session sandbox, each with `-c approvals_reviewer="user"`; `auto` passes `--approve-for-me`. Every codex turn runs in the session's folder (`-C`).

### 4.16 Child agents, the browser and computer use

**A child agent is a session.** `spawn_agent {task, description, subagent_type?, capability?, cwd?, background?, isolation?, output_schema?, tasks?, max_parallel?}` starts a child: a session row of its own with `parent` and `kind: "agent"`, which inherits its parent's deny rules and folder bounds and can never be given more than its parent has. Its result reaches the parent as a tool result; a background child reports back with `agent_done`. `agent_wait`, `agent_send`, `agent_stop` and `agent_fork` act on a running or finished child (`crates/omnix/src/tools/spawn.rs`). `isolation: "worktree"` runs the child in a git worktree of its own (4.19); `tasks` runs a batch of children; `output_schema` checks the child's answer and gives it one correction turn. The desktop's right column draws each child as a card from its session row alone.

**The browser tool set** (`crates/omnix/src/tools/browser.rs`, ADR-47). Typed ops over a backend: today a pinned Playwright MCP sidecar the server starts on the first browser call (`apps/omnix/src/browser_sidecar.rs`). Every navigation is checked against a per origin, per session allowlist before the backend sees the URL, `browser_submit` always asks, and page content is returned with a banner marking it as untrusted data. The desktop's browser pane (4.12) is for the user; **Planned:** driving that pane from the same ops.

**Computer use** (`crates/omnix/src/tools/computer.rs`). One `computer` tool with the actions `screenshot`, `left_click`, `right_click`, `double_click`, `left_click_drag`, `mouse_move`, `scroll`, `type`, `key`, `wait` and `zoom`. It is off until `[computer] enabled = true`; each app the agent acts in is approved for the session at a tier (view, click, full), and an action above the tier parks the run. The backend is Windows only.

**The `claude_code` route uses Omnix's tools and approval card.** Each session's `claude` command line names `omnix mcp --session <id> --serve <port>` as an MCP server and as its `--permission-prompt-tool`, so the CLI's permission questions and Omnix's own tools go through the server's gate and land in the session's log (`apps/omnix/src/mcp.rs`). The bridge's token travels in the child's environment, never on a command line. A subagent the CLI starts tags its tool rows with the id of the call that started it, so a client groups them under that call.

### 4.17 Plugins

A plugin adds routes, tools, log items, settings, background work and a desktop interface to Omnix without a patch to the core. `plugins/hello` is the example: it uses each capability once, is laid out as a separate repository would be, and `apps/omnix/tests/plugins.rs` tests every capability through it. It sits behind the `hello` feature of `apps/omnix`, which is off by default, so the default `omnix` binary carries no plugin. [Omnix Bots](https://github.com/Yasser-Ameur/Omnix-Bots) is a plugin built in its own repository.

**A plugin is a Cargo library that depends on the `omnix` library only.** It implements `omnix::plugin::Plugin` (`crates/omnix/src/plugin.rs`):

```rust
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> Manifest;                               // id, name, version, description
    fn log_kinds(&self) -> Vec<String> { .. }                     // each `<id>.<name>`
    fn handle(&self, ctx: &Ctx, req: &Request) -> Response { .. } // /plugins/<id>/<path>
    fn tools(&self) -> Vec<ToolSpec> { .. }                       // each `<id>_<name>`
    fn call_tool(&self, ctx: &Ctx, call: &ToolCall, name: &str, args: &Value) -> ToolOutcome { .. }
    fn default_settings(&self) -> Value { .. }
    fn check_settings(&self, settings: &Value) -> Result<(), String> { .. }
    fn tasks(&self) -> Vec<Task> { .. }                           // Box<dyn FnOnce(Ctx, Stop) + Send>
    fn ui(&self) -> &'static [Asset] { .. }                       // omnix::plugin_ui!("ui", [...])
}
```

Every method but `manifest` has a default. `Ctx` is the plugin's whole reach into the app: `dir()` (`<home>/plugins/<id>/`), `settings()`, `log(session, kind, data)` for a declared kind, and `host()`, the `Host` trait the app implements over its sessions (`sessions`, `session_log`, `create_session`, `rename_session`, `start_turn`, `wait_idle`, `delete_session`, `abort_turn`, `set_session_tools`, `set_session_agent`, `decide`, `wait_item`, `wait_item_until`). `Host::decide` answers an approval only for a session the plugin created or started a turn in.

**Naming.** An id is lowercase `[a-z0-9-]`, 1 to 32 characters, and not a reserved word (`omnix::plugin::RESERVED_IDS`: the log's own kind families, the first word of every built in tool, `mcp` and `sessions`). A plugin with an invalid, reserved or repeated id is skipped at boot with a line on stderr.

**Lifecycle.** At `omnix serve`'s boot every compiled plugin gets its folder, and each enabled one has its tasks started on threads of their own with a `Stop`. `POST /plugins/{id}/disable` turns it off at once: its routes and bundle answer 404 and later turns no longer offer its tools.

**Faults stay inside the plugin.** The host catches a panic in every call into plugin code: at boot it skips the plugin, in `call_tool` it refuses that call, in `handle` it answers 500. No plugin code runs under the host's locks.

**Routes.** `GET /plugins` lists `{id, name, version, description, enabled, ui, log_kinds, tools}`. Any other path under `/plugins/<id>/` reaches `handle`, except the host's own `enable`, `disable`, `settings`, `decide`, `owns/...` and `ui/...`. Through remote control a plugin's GET routes need the `read` scope and every other plugin route is the desktop's alone, since a plugin route can start a turn in any mode.

**Tools.** On the own loop a plugin's tools sit behind the same gate as `apply_patch`, so `"deny": ["hello_echo"]` refuses one and the default mode asks on first use. On the `claude_code` route the MCP bridge offers them, and a call runs on the server under the same rules.

**Log items.** A plugin's items are ordinary log lines (`hello.echoed`) that the model never sees and that never change a session row's state. The desktop draws one with the plugin's own renderer, else a generic one.

**The desktop bundle is embedded in the plugin crate.** `plugin_ui!("ui", ["manifest.json", "plugin.js", "plugin.css", "assets/icon.svg"])` compiles the files into the binary and the server serves them at `/plugins/<id>/ui/<file>`. The desktop runs a bundle in a frame sandboxed to `allow-scripts` only, talking to the host by messages (`docs/omnix-desktop.md`, The plugin host). A bundle may declare panes, a log item renderer and a `tab` in the sidebar.

**Writing a plugin in its own repository.**

1. `cargo new --lib omnix-plugin-<id>` in the new repository. Depend on the library only, never on the app: `omnix = { git = "https://github.com/Yasser-Ameur/Omnix", default-features = false }`, plus whatever else it needs. No `workspace = true` anywhere: the repository has no Omnix workspace around it.
2. Implement `Plugin` on a unit struct; build its `Manifest::new` with `version` from `env!("CARGO_PKG_VERSION")`. Pick an id that is not reserved (`omnix::plugin::reserved_id`), and name tools `<id>_<name>` and log kinds `<id>.<name>`.
3. Put the desktop bundle under `ui/` and return it from `ui()` with `omnix::plugin_ui!`.
4. In the plugin's repository, add a `[[bin]] name = "omnix"` whose `main` calls `omnix_app::run_with_plugins(vec![std::sync::Arc::new(<your plugin>)])`, with `omnix-app` as a dependency from the same source as its `omnix`: both by `git = "https://github.com/Yasser-Ameur/Omnix"`, or both by path into one local checkout (`../Omnix/crates/omnix` and `../Omnix/apps/omnix`). Two sources make Cargo read two `omnix` crates, and the call fails with E0277, the plugin implementing a `Plugin` trait that is not the host's.
5. Test the plugin in its own repository against a fake `Host`, as `plugins/hello/src/lib.rs`'s tests do, and end to end the way `apps/omnix/tests/plugins.rs` tests `hello`.

### 4.18 Mods

A mod is a folder with `.claude-plugin/plugin.json` (`name`, `version`, `description`, `types`, `userConfig`), `hooks/hooks.json` naming one module under `modules`, and that module exporting `register(on, options)` (ADR-49, `crates/omnix/src/mods/`). This is the folder format of Claude Code's function hook modules. `on(event, matcher?, hook)` registers a hook `($, e, next)`: `e` is plain frozen data, `next(e)` runs the hooks beneath and then the engine's own answer, and a hook that answers without calling `next` ends the chain there.

**The runtime.** Mods run on an embedded QuickJS (the `rquickjs` crate), each mod in a runtime of its own with a 64 MiB memory limit, all of them on one dedicated thread of the server; TypeScript and JSX are transpiled in process by oxc. Both sit behind the `mods` feature, on by default. Every entry into a runtime has a deadline (10 s a hook, 1 s a `.catch`).

**Failure.** A hook that throws, answers the wrong shape, returns nothing or overruns its budget is skipped and the chain goes on without it, unless its registration's `.catch` answers in its place. Mods only tighten a permission: a mod's allow never skips a rule's ask or deny, and a mod's deny always stands.

**Events.** The events Omnix raises cover sessions, prompts, tool calls and checks, commands, timers and drawing; `crates/omnix/src/mods/events.rs` lists them, and the events it does not raise (`events::NOT_RAISED`). A mod hooking an event that is not raised loads with the warning `not raised` and that hook never fires.

**The nouns.** Every call on `$` is a dispatch the other mods' hooks see under its own name: `plugin`, `ui`, `state`, `store`, `clock`, `tool`, `command`, `session`, `turn`, `prompt`, `model`, `agent`, `fs`, `process`, `http`, `settings` and `env` (`crates/omnix/src/mods/ops.rs`). `$.fs` reaches only the session's folder and the mod's own; `$.process.run` is judged as a `run_command` call would be and never raises an approval card; `$.http.fetch` never reaches this machine or a private address and never sends credentials.

**Scopes and trust.** A server loads the `--mod-dir` folders first (scope `dev`), then the project's under `.claude/mods/` (`project`), then the user's under `<home>/mods/` (`user`). A project's mods load only once trusted (`omnix mods trust`, or the session's trust card), hashed over exactly the files the module loads. A `--mod-dir` mod reloads within a second of a change.

**Drawing.** A mod draws with `ui.render` hooks, answering a tree of a closed set of elements (`Box`, `Text`, `Button`, `Link`, `Code`, `Markdown` and a few per site) that the server validates before any client sees it. The sites are a pane, the band above the prompt, the prompt hint, a tool call, a tool result and a notice. Drawings are live client state carried on `GET /events`, never written to the session log.

**Routes.** `GET /mods` lists each mod with its scope, state, commands, tools and panes; `POST /mods/{name}/enable`, `disable` and `reload`; `POST /sessions/{id}/command` runs a mod command. These routes are the desktop's alone, never a phone's.

**Types, validation and tests.** `omnix mods validate <mod>` reads a mod the way the engine loads it and prints what it hooks and calls; on every load the engine writes the type declarations a mod's editor reads (`crates/omnix/src/mods/types/omnix.d.ts`). `omnix mods test <mod>` runs the mod's own tests. `mods/` holds three examples, each with tests: `guard`, `tool-calls` and `band`.

### 4.19 Worktrees, goals and loops

**A session in its own worktree** (`apps/omnix/src/worktrees.rs`). `POST /sessions {worktree: true}` runs `git worktree add -b omnix/<id> <repo>/.omnix/worktrees/<id> HEAD` from the folder's checkout, after adding `/.omnix/` to the repository's `info/exclude` (never a tracked `.gitignore`). `POST /sessions/{id}/worktree/apply {mode?}` brings the work back as a merge commit (the default), one squashed commit, or uncommitted changes: the base checkout must hold no uncommitted change to a tracked file and `git merge-tree` must find no conflict, both before anything is written; nothing is ever forced or reset.

**Best of N.** `POST /sessions/{id}/best-of {n?, routes?, text?}` makes 2 to 6 worktree sessions running the same text, one per route entry when given, and logs `best_of.result` with each run's branch, changed files, line counts, cost and summary once all have ended.

**Goals** (`apps/omnix/src/goals.rs`). `POST /sessions/{id}/goal {text, max_rounds, idle_limit_secs}` keeps a goal in `flags.json`; each time the session goes idle, an evaluator call judges whether the goal is met and, if not, starts the next round, up to `max_rounds` (20). A failed, refused or stopped turn ends the goal.

**Loops** (`apps/omnix/src/loops.rs`). `POST /sessions/{id}/loops {interval_secs, prompt, until?}` runs a prompt as a turn every 60 to 3600 seconds while the session is idle, at most 8 per session, kept across restarts; `until: {idle_rounds}` stops it after that many rounds that called nothing but readers.

**In the desktop.** The new session form offers `Work in a new worktree` in a git folder; a worktree session's header has `Apply to <base>`; its delete asks whether to discard the worktree.

**Planned:** check ins during a goal, self paced loop intervals, setup scripts for a new worktree, automatic cleanup of old worktrees, and best of N across several prompts.

## 5. Alternatives considered

- Keep delegating every step to a vendor CLI: right for interactive coding with the developer present; for an unattended run it means two adapters, two permission bridges and a context Omnix cannot see.
- A framework crate (`rig-core`, `genai`, `async-openai`): each carries its own message model and provider matrix, and the loop here is small enough to own.
- A learned router (RouteLLM and similar): they route on preference or spend data across many users. One user has a golden set and a preference, so a table, measured scores as a floor and the user's own order are what Omnix uses.
- Calling a subscription's backend directly: Omnix never does it. The vendor CLIs are the subscription transports.

## 6. Planned

Not built, named here so the rest of this document can describe only what exists:

- Desktop installers under 20 MB, published releases, and a signed update feed (4.12). `v0.2.0` tags the source. Binaries are built by `.github/workflows/omnix-release.yml` only when a tag shaped `omnix-v*` is pushed, and none has been, so there are no binaries to download. `omnix` installs from source.
- Image generation tools over a local ComfyUI server (4.2).
- An `xai` provider (4.2).
- A report that proposes route changes from bench scores (4.3).
- The browser tool set driving the desktop's own pane (4.16).
- OAuth, resources and prompts for MCP servers (4.5).
- A passkey step before a destructive approval from a phone, mDNS discovery, and push notifications to a closed browser (4.8, 4.10).
- Check ins during a goal, self paced loops and worktree setup scripts (4.19).

## 7. Open questions

| Question | How it resolves |
|---|---|
| Does `defer_loading` coexist with `strict` tools and `output_config.format` in one Anthropic request | A fixture test against the live API |
| What Ollama's `/v1/responses` gains over Chat Completions for tool calls | A count of valid tool calls on the same golden set through both |
| The cost of swapping a 20B text model for a diffusion model on one 24 GB GPU | A timed run, once image tools exist |
