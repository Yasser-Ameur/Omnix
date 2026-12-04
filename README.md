# <img src="assets/readme/rail-animated.svg" width="40" height="40" alt="The Omnix mark: one line that splits into three, one of the three solid"> Omnix

Omnix is a coding agent you run on your own machine, with your own API keys or local models, from a terminal client or a desktop app.

[![CI](https://github.com/Yasser-Ameur/Omnix/actions/workflows/ci.yml/badge.svg)](https://github.com/Yasser-Ameur/Omnix/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/github/license/Yasser-Ameur/Omnix)](LICENSE)
[![Rust version](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2FYasser-Ameur%2FOmnix%2Fmain%2FCargo.toml&query=%24.workspace.package%5B'rust-version'%5D&label=rust)](rust-toolchain.toml)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.png, assets/readme/hero-dark@2x.png 2x">
  <source media="(prefers-color-scheme: light)" srcset="assets/readme/hero-light.png, assets/readme/hero-light@2x.png 2x">
  <img alt="The Omnix desktop app: a session list on the left, and a finished turn on the right showing the prompt, the two approvals given, and the diffs to search.py and cli.py" src="assets/readme/hero-dark.png" srcset="assets/readme/hero-dark.png, assets/readme/hero-dark@2x.png 2x" width="960">
</picture>

The desktop app shown builds from source; [docs/omnix-desktop.md](docs/omnix-desktop.md) says how.

## Try it

Omnix installs from source; there are no binaries to download yet. You need Rust 1.98 or later ([rustup](https://rustup.rs)); on Debian or Ubuntu, also `sudo apt-get install libasound2-dev pkg-config` for the microphone crate the default build includes.

```sh
cargo install --locked --git https://github.com/Yasser-Ameur/Omnix omnix-app
```

The package is `omnix-app`; it installs one binary, `omnix`. `omnix --version` prints `omnix 0.2.0` and the commit it was built from.

With a local model server such as Ollama on its default port, `omnix setup local` finds it and caches the models it lists:

```text
$ omnix setup local
omnix has no provider set up yet.
run `omnix setup anthropic` (or openai, deepseek, or local) to add one.
run `omnix doctor` any time to see what is missing.
omnix setup local: 1 model listed; endpoint reachable
```

That first run writes `~/.omnix/config.toml` (or `$OMNIX_HOME/config.toml`), whose default route names Anthropic. A route is the ordered list of candidates, each a provider and a model, that answers one capability, a named kind of request; a request names `default` unless it names another. Point the default route's candidate at a model your server lists:

```toml
[[routes.default.candidates]]
provider = "local"
model = "qwen3:8b"
```

Then ask for something. `--tools` gives the model the file tools (read, list, search and patch) in the current folder and asks you before any call that is not a read:

```text
$ omnix run --tools "What does notes.txt say?"
tool: read_file path: notes.txt
Hello from the scripted model.
usage: input=240 output=16 cache_read=0 cache_write=0 reasoning=0
cost: free
run: 6b1274da006c4dc8
```

That output is from `scripts/standin_model.py`, a scripted stand-in on Ollama's port that lists `qwen3:8b`, answers 404 for any model it does not list, as Ollama does, and replies with one `read_file` call and then a fixed line, so the answer line is the script's; your model writes its own. Two ways to try it:

1. With no model at all: from a checkout, run `python scripts/standin_model.py` (it needs only Python's standard library), then `omnix setup local`, point the route at `qwen3:8b` as above, and ask about a `notes.txt` in the current folder.
2. With an API key: `omnix setup anthropic --key <key>` stores the key, and the default route, which names Anthropic, needs no edit; `openai` and `deepseek` take a key the same way.

`omnix` with no arguments opens the terminal client.

## What it looks like

<img src="assets/readme/demo.gif" width="960" alt="Twenty second walkthrough of one task in the desktop app: a prompt, three file reads, a patch to three files held for approval, a test run held for approval, then the answer with the changed files">

1. A new session in the `atlas` project, its earlier sessions in the sidebar, and a prompt asking to rank search hits by score and add a `--limit` flag.
2. The agent reads `src/atlas/search.py`, `src/atlas/cli.py` and `tests/test_search.py`.
3. Its patch to three files waits on an approval card that shows the diff before anything is written.
4. The edit is allowed and applied, and the test run, `python -m pytest -q`, asks for its own approval.
5. Allowed again, the turn ends; its tool rows open on the applied diff.
6. The answer, a card listing each changed file with its added and removed lines, and how long the turn took and how many tokens it used.

The window, the server, the tools, the files, the diff and the test run in the picture and the GIF are real, and pytest really passed. The model's replies are not: a script on loopback (`apps/omnix-desktop/dev/readme_seed.py`) plays them. `assets/readme/README.md` says how each image is made.

## What it is

Omnix is one agent loop in a Rust library (`crates/omnix`), a binary over it (`apps/omnix`) and a desktop app (`apps/omnix-desktop`). `omnix serve` runs sessions on 127.0.0.1. It refuses every request but `GET /health` and CORS preflights unless it carries the per boot token, a secret the server makes each time it starts and writes to `~/.omnix/serve.json`. The remote listener for a phone is opt in and off by default (`omnix serve --remote`): it binds this machine's LAN address, or the one `--bind` names, on port 31340 by default, serves the pairing routes and the phone page without the loopback token, and checks a paired phone's own token and scope on every other request; `docs/omnix.md` describes it in 4.10 and its threat model in 4.8. The terminal client and the desktop app are clients of that server.

A session on that server offers the model these tools of its own: `read_file`, `list_dir`, `grep_files` and `apply_patch`; `spawn_agent` with `agent_send`, `agent_wait`, `agent_stop` and `agent_fork` for child agents; and `session_search` over past sessions. A session created with `run_command` in its tools also gets `run_command` and `monitor`. `omnix run --tools` offers the first four and the folder's MCP tools. A result too long for the model reaches it cut to at most 16 KiB, with a line naming the file in the run's folder that holds the whole output. Tools from MCP servers join them over stdio or streamable HTTP, and a project's servers wait for your approval before they start.

It reads a project the way Claude Code does: `CLAUDE.md` files from every folder above the working one, and `.claude/settings.json` with its user, local and managed layers for permission rules and hooks.

## Providers, keys and subscriptions

| Provider | Wire | Auth |
|---|---|---|
| `anthropic` | Messages API | API key |
| `openai` | Responses API | API key |
| `deepseek` | Chat Completions at `api.deepseek.com` | API key |
| `local` | Chat Completions on any base URL | none, or a bearer token |
| `claude_code` | the `claude` CLI, run unmodified | your Claude sign in, held by that CLI |
| `codex` | the `codex` CLI, run unmodified | your ChatGPT sign in or key, held by that CLI |

API keys live in the OS credential store under the service `omnix`; `OMNIX_<PROVIDER>_API_KEY`, for example `OMNIX_ANTHROPIC_API_KEY`, overrides the stored value for one shell. The `anthropic`, `openai` and `deepseek` providers each send that one key in the API's key header (`x-api-key` for Anthropic, `Authorization: Bearer` for the other two), and `local` sends it as a bearer token only when one is set. A Claude or ChatGPT subscription is used only by running that vendor's own CLI as a child process. Omnix does not read the CLI's stored credentials: to tell that a sign in finished, it looks at the credentials file's size and modification time. A token you paste from `claude setup-token` is written to `config.toml` and passed to `claude` in its environment.

## The router

Routes live in `config.toml`; a capability with no route of its own uses `default`. A 429 from one candidate cools that whole provider down and the next candidate answers, with the switch written to the run log. A candidate over the route's budget is skipped with the reason. `omnix bench` runs a golden set you write through each candidate and saves `scores.json`; a route's `floor` then drops a candidate scored below it and keeps an unscored one. Scores never reorder a route; the order is yours. `omnix routes` prints the table; cooldowns live in a running server, so `GET /routes` shows them and this one shot command does not:

```text
$ omnix routes
default:
  local / qwen3:8b price=free
```

## The run log, resume and replay

Every run is a folder under `~/.omnix/runs/<id>/` holding `log.jsonl`, one item per line: the prompt, each reply and tool call, the route that answered and the run's token usage. `omnix runs` lists them and `omnix runs <id>` prints one. A tool call logged before a crash runs once, not twice, when the session resumes, and `omnix resume <id>` opens the terminal client on an existing session.

`omnix runs <id> --replay` runs a log's read tool calls again with no network and says whether each result still matches. A replay never writes: a logged write, such as `apply_patch` or `run_command`, prints `skipped (a write)` and does not run.

```text
$ omnix runs 6b1274da006c4dc8 --replay
read_file: matched
turn 1: free
```

Each turn is priced from a table of per million token rates, cache reads and writes and reasoning tokens included; `omnix prices --check` compares that table with the vendors' pricing pages.

## Permissions and the sandbox

Each tool call is checked against deny, ask and allow rules. Under the default mode a read runs without asking and anything else asks. The other modes: `plan` refuses a call no rule allows, `acceptEdits` allows file edits and still asks before a command, `dontAsk` refuses what would have asked, `auto` never allows a denied or risky unmatched call, and `bypassPermissions` allows every call no rule matches. A hook can answer the prompt in your place.

`run_command` runs inside an OS sandbox in one of three modes: `read-only` writes only the session's temp folder, `workspace-write` also writes the session's folder, and `unconfined` runs the command as you. The intent of `workspace-write` is that `.git`, `.claude` and the other protected folders inside the session's folder stay read only. Each session reports how much of its mode the platform enforces: `full` means the backend refuses everything the mode forbids except Unix sockets, which stay reachable under `read-only` on every backend; `partial` means it leaves something open and the report names what, and `unavailable` means no backend runs here, so a command is refused unless you approve running it `unconfined`. An `unconfined` session reports `none`.

| Platform | Backend | Reports | What `partial` leaves open | Where its tests run |
|---|---|---|---|---|
| Linux | bubblewrap | `full` | nothing beyond Unix sockets | CI's Ubuntu job: the bubblewrap argument tests on any runner, and the command tests when the runner has a bubblewrap that runs; each command test names the backend it ran on |
| Linux, no bubblewrap | Landlock and seccomp | `partial` for `workspace-write`; `full` for `read-only` on Landlock ABI 3 or later on x86_64 or aarch64 | the protected folders inside the session's folder stay writable, so a `.claude` settings or hooks file or a `.git` hook a command writes there can widen later runs; before Landlock ABI 3, truncation is not confined; on other architectures, outbound connections are not refused | CI's Ubuntu job, when its runner has no bubblewrap; where neither backend runs, the tests print `skipping:` and pass without running |
| Windows | a write restricted token and a job object | `partial`; `unavailable` when `sandbox.denyRead` is set, since it cannot hide a path from reads | only writes are confined: deletes, renames, reads and the network are not; a file or folder whose ACL grants Everyone or the logon session write stays writable; a command can move a protected folder aside and make a new one whose settings and hooks widen its own sandbox | on Windows; no CI job runs them |
| macOS | `sandbox-exec` with a generated profile | `partial` | a command can ask a system service such as launchd to act outside the profile | not yet: this backend has not been run on a Mac, and CI has no macOS job |

The sandbox bounds Omnix's own `run_command` and `apply_patch`. Settings hooks, MCP servers, the desktop's terminal pane and the terminal client's `!` lines run as you, outside it. The `claude` and `codex` CLIs run their own tools under their own sandbox and approval settings, which Omnix sets from the session's permission mode (`--permission-mode` for `claude`, the `codex exec` sandbox and approval flags for `codex`). `docs/omnix.md` section 4.5 has each backend in detail.

`omnix sandbox clean` removes the Windows folder permissions the sandbox granted.

## Clients

**Terminal.** `omnix` with no arguments opens a ratatui client over `omnix serve`. Its slash commands include `/mode`, `/resume`, `/fork` and `/compact`.

**Desktop.** `apps/omnix-desktop` is a Tauri 2 app over the same server: the session list, approval cards that show a patch before it is written, the diffs a turn made, and a terminal pane per session on a real pty. It is its own Cargo workspace; `docs/omnix-desktop.md` covers building and packaging it.

## Plugins

A plugin is a Cargo library that implements `omnix::plugin::Plugin`. It can add HTTP routes under `/plugins/<id>/`, tools for the loop, log item kinds, settings, background tasks and a desktop bundle that runs in an `allow-scripts` sandboxed frame. `plugins/hello` uses each of these once and is the plugin host's test fixture; the default build leaves it out.

A plugin in its own repository builds its own `omnix` binary. Its `Cargo.toml` takes `omnix` (with `default-features = false`) and `omnix-app` from this repository, both from the same source so they share one `Plugin` trait, and declares `[[bin]] name = "omnix"` with a `main` like this:

```rust
fn main() {
    omnix_app::run_with_plugins(vec![std::sync::Arc::new(my_plugin::MyPlugin::new())]);
}
```

[Omnix Bots](https://github.com/Yasser-Ameur/Omnix-Bots) is built this way: a roster of named agent bots with their own chats, group rooms and routines, whose `src/main.rs` hands its `Bots` plugin to `run_with_plugins`. `docs/omnix.md`, section 4.17, has the steps.

## Mods

A mod is a folder with `.claude-plugin/plugin.json`, `hooks/hooks.json` and a JavaScript or TypeScript module exporting `register(on, options)`; each hook is `($, e, next)`. `omnix serve` runs mods on an embedded QuickJS. A project's own mods under `.claude/mods/` wait until you trust that folder.

`mods/` holds three examples, each with its tests: `guard` refuses `rm -rf` in its spellings, best effort (a command built at run time passes it), and refuses the call if its own check fails, `tool-calls` opens a pane counting the session's tool calls, and `band` shows the last turn's time and tool calls above the prompt.

```text
$ omnix mods validate mods/guard
guard 0.1.0: hooks/register.ts
hooks:
  tool.check { tool: 'Bash' } (.catch)
  classic.PreToolUse
calls: $.ui.log
gating hook with .catch: tool.check { tool: 'Bash' }
$ omnix mods test mods/guard
ok   tests/guard.test.ts: denies every spelling of a recursive forced removal
ok   tests/guard.test.ts: lets other commands through
ok   tests/guard.test.ts: fails closed when its own check throws
ok   tests/guard.test.ts: notes each PreToolUse and passes the answer on
4 passed, 0 failed
```

`omnix serve --mod-dir mods` loads all three.

## Commands

| Command | What it does |
|---|---|
| `omnix` | the terminal client |
| `omnix setup [provider]` | store a key or a base URL and probe the endpoint |
| `omnix run "<prompt>"` | one request through the router; `--tools` for the tool loop |
| `omnix serve` | the loopback session server the clients use |
| `omnix routes`, `omnix models` | the route table, and every model the routes name |
| `omnix runs [id] [--replay]` | list runs, print one, or replay its tool calls offline |
| `omnix resume <id>` | the terminal client on an existing session |
| `omnix doctor` | one row per provider: key present, endpoint reachable through a one token completion each API provider bills |
| `omnix bench`, `omnix prices` | score a route's candidates, check the price table |
| `omnix mods`, `omnix mcp-servers` | validate and test mods, list and approve MCP servers |
| `omnix remote`, `omnix dictation`, `omnix sandbox` | paired phones, the dictation sidecar, sandbox cleanup |

`omnix help <command>` prints each one's flags; `docs/omnix-cli.md` documents them.

## Build from source and run the gates

```sh
git clone https://github.com/Yasser-Ameur/Omnix
cd Omnix
cargo build -p omnix-app --locked
```

`rust-toolchain.toml` pins Rust 1.98.0 for every build inside the checkout. The gates CI runs on the workspace, on Ubuntu:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo clippy -p omnix-app --all-targets --features hello --locked -- -D warnings
cargo test -p omnix-app --features hello --locked --test plugins
cargo test -p omnix-app --features hello --locked --test mods
```

The desktop app's, on Windows for the Rust ones and on plain Node from `apps/omnix-desktop` for the page tests, and the audit of both lockfiles:

```sh
cargo fmt --manifest-path apps/omnix-desktop/Cargo.toml --check
cargo clippy --manifest-path apps/omnix-desktop/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path apps/omnix-desktop/Cargo.toml --locked
node dev/plugins_test.mjs && node dev/plugin_slots_test.mjs && node dev/diff_test.mjs
cargo audit && cargo audit --file apps/omnix-desktop/Cargo.lock
```

`CONTRIBUTING.md` says how to run each.

## Docs

- [docs/omnix.md](docs/omnix.md): the design, the server contract (4.10), plugins (4.17) and mods (4.18).
- [docs/omnix-cli.md](docs/omnix-cli.md): every command, the home folder and the terminal client.
- [docs/omnix-desktop.md](docs/omnix-desktop.md): the desktop app.
- [docs/omnix-gauntlet.md](docs/omnix-gauntlet.md): each area, the test that backs it and its known gap.
- [docs/decisions.md](docs/decisions.md): the decision records.
- [DESIGN.md](DESIGN.md): the visual identity.

## Contributing and security

[CONTRIBUTING.md](CONTRIBUTING.md) covers the build, the gates and the commit shape; [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) applies. Report a vulnerability privately as [SECURITY.md](SECURITY.md) describes.

## License

MIT, see [LICENSE](LICENSE).
