<div align="center">

<img src="assets/readme/mark.svg" width="112" alt="The Omnix mark: one line that splits into three, one of the three carried on in gold">

<h1 align="center">Omnix</h1>

**A coding agent you run with your own keys or models.**<br>
You order the models, your permission rules decide what runs, and every turn is logged and priced.

[![CI](https://img.shields.io/github/actions/workflow/status/Yasser-Ameur/Omnix/ci.yml?branch=main&label=CI&style=flat-square)](https://github.com/Yasser-Ameur/Omnix/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/Yasser-Ameur/Omnix?style=flat-square&color=555555)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.98-e0a63a?style=flat-square)](rust-toolchain.toml)

[Features](#features) · [One task](#one-task-start-to-finish) · [Try it](#try-it) · [How it works](#how-it-works) · [Status](#status) · [Contributing](#contributing)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.webp 1x, assets/readme/hero-dark@2x.webp 2x">
  <source media="(prefers-color-scheme: light)" srcset="assets/readme/hero-light.webp 1x, assets/readme/hero-light@2x.webp 2x">
  <img alt="The Omnix desktop app showing a finished turn with its approvals and diffs, and a terminal over it where omnix run reads a file and omnix runs replays the call" src="assets/readme/hero-dark.webp" width="960">
</picture>

<sub>A capture of the desktop app, and terminal output from a real run. In both, a script stands in for the model.</sub>

</div>

## Features

| You get | What it does |
|---|---|
| **Your keys, your models** | Anthropic, OpenAI and DeepSeek by API key, a local server such as Ollama, or your Claude or ChatGPT subscription through the vendor's own CLI. |
| **A router you order** | Each route lists candidates. A rate limit before a run's first step finishes moves it to the next one, and a candidate over the route's budget is skipped with the reason. |
| **Approval before changes** | Under the default mode a read runs, and anything your allow rules do not cover asks first. The desktop shows the patch before it is written. |
| **A sandbox** | `run_command` runs inside an OS sandbox and `apply_patch` obeys the same mode. Each session reports [how much the platform enforces](#permissions-and-sandbox). |
| **A log of every run** | Resume a session, see what each turn cost, and replay its reads offline. A replay never writes. |
| **Terminal, desktop, phone** | Both clients talk to one local server. A paired phone can too, once you turn remote access on. |
| **Your project's rules** | Reads `CLAUDE.md` files and the permission rules and hooks in `.claude/settings.json`. Adds MCP servers, mods, plugins and child agents. |
| **A mascot** | It follows the run: thinking, running a tool, waiting on you, done or error. |

## One task, start to finish

<div align="center">
<img src="assets/readme/demo.gif" width="760" alt="Six scenes of one task in the desktop app: a prompt, three file reads, a patch to three files held for approval, a test run held for approval, the applied diff, then the answer with the changed files">
<br><sub>Ask, read the diff, allow the edit, allow the tests. <a href="assets/readme/demo-caption.md">Scene by scene</a></sub>
</div>

The files, the diff and the pytest run are real. Only the model's replies are scripted ([how it is made](assets/readme/README.md)).

## Try it

There are no binaries to download yet, so this builds from source. You need Rust 1.98 or later ([rustup](https://rustup.rs)). On Debian or Ubuntu, first run `sudo apt-get install libasound2-dev pkg-config`.

**1. Install the `omnix` binary**

```sh
cargo install --locked --git https://github.com/Yasser-Ameur/Omnix omnix-app
```

**2. Give it a key, then open the terminal client**

```sh
omnix setup anthropic --key <key>
omnix
```

`openai` and `deepseek` work the same way. The key goes into your OS credential store. Where there is none, such as a headless Linux server, set `OMNIX_<PROVIDER>_API_KEY`.

**3. Or ask one question from the shell**

```sh
omnix run --tools "What does notes.txt say?"
```

`--tools` lets the model read, list, search and patch files in the current folder. It asks before any call that is not a read or covered by an allow rule. `omnix run` also runs the hooks in a project's `.claude` settings without a trust prompt, so read them first in a repository you did not write.

<details>
<summary><b>Use a local model, or try it with no model at all</b></summary>

<br>

With Ollama or another OpenAI compatible server on the default port, run `omnix setup local`, then point the default route at a model your server lists, in `~/.omnix/config.toml`:

```toml
[[routes.default.candidates]]
provider = "local"
model = "qwen3:8b"
```

With no model, run `python scripts/standin_model.py` from a checkout, then take the same two steps. It stands in for Ollama, lists `qwen3:8b`, and answers with one `read_file` call and a fixed line. That is what the terminal in the picture above ran against.

</details>

<details>
<summary><b>The desktop app</b></summary>

<br>

It is a Tauri app in [`apps/omnix-desktop`](apps/omnix-desktop), built apart from the command line. [`docs/omnix-desktop.md`](docs/omnix-desktop.md) covers building and packaging it.

</details>

<details>
<summary><b>Commands</b></summary>

<br>

| Command | What it does |
|---|---|
| `omnix` | the terminal client |
| `omnix setup [provider]` | store a key or a base URL and probe the endpoint; with no provider, list what is ready |
| `omnix run "<prompt>"` | one request through the router; `--tools` for the tool loop |
| `omnix serve` | the local session server the clients use |
| `omnix routes`, `omnix models` | the route table, and every model the routes name |
| `omnix runs [id] [--replay]` | list runs, print one, or replay its reads offline |
| `omnix resume <id>` | the terminal client on an existing session |
| `omnix doctor` | one row per provider; it makes a one token call that API providers bill |
| `omnix bench`, `omnix prices` | score a route's candidates, check the price table |
| `omnix mods`, `omnix mcp-servers` | check and test mods, list and approve MCP servers |
| `omnix remote`, `omnix dictation`, `omnix sandbox` | paired phones, local dictation, sandbox cleanup |

`omnix help <command>` prints each one's flags, and [`docs/omnix-cli.md`](docs/omnix-cli.md) documents them.

</details>

## How it works

One Rust library holds the agent loop. `omnix serve` runs sessions on `127.0.0.1` and refuses any request but a health check and CORS preflights unless it carries a token made fresh at each start.

```mermaid
flowchart TB
    clients["Terminal client, desktop app,<br/>paired phone"] --> serve["omnix serve<br/>sessions and approvals"]
    serve --> loop["Agent loop<br/>Rust library"]
    loop --> router["Router<br/>your ordered candidates"]
    router --> providers["API key, local server<br/>or vendor CLI"]
    loop --> tools["Tools and MCP servers"]
    loop --> log[("Run log<br/>one JSONL file per run")]
```

The remote listener for a phone is off by default (`omnix serve --remote`). It binds your LAN address and checks each paired phone's own token. Never forward that port on a router. The design and its threat model are in [`docs/omnix.md`](docs/omnix.md), sections 4.8 and 4.10.

### Permissions and sandbox

Every tool call is checked against deny, ask and allow rules. The sandbox has three modes: `read-only`, `workspace-write` and `unconfined`. It does not cover settings hooks, MCP servers, the desktop's terminal pane, `!` lines in the terminal client, or the tools the `claude` and `codex` CLIs run themselves on a subscription route.

<details>
<summary><b>What each platform enforces</b></summary>

<br>

| Platform | Backend | Reports | What stays open |
|---|---|---|---|
| Linux | bubblewrap | `full` | Unix sockets stay reachable under `read-only` |
| Linux without bubblewrap | Landlock and seccomp | `partial` for `workspace-write` | protected folders such as `.git` and `.claude` stay writable |
| Windows | restricted token and job object | `partial` | only writes are confined: deletes, renames, reads and the network are not. A command can also move a protected folder such as `.claude` aside and widen its own sandbox |
| macOS | `sandbox-exec` | `partial` | a command can ask a system service to act for it |

[`docs/omnix.md`](docs/omnix.md) section 4.5 has every case, including the other permission modes.

</details>

<details>
<summary><b>Plugins and mods</b></summary>

<br>

A plugin is a Rust library that adds routes, tools, settings or a desktop page. A plugin in its own repository builds its own `omnix` binary ([`docs/omnix.md`](docs/omnix.md) 4.17). [Omnix Bots](https://github.com/Yasser-Ameur/Omnix-Bots) is built this way.

A mod is a JavaScript or TypeScript hook module that `omnix serve` runs on an embedded QuickJS. [`mods/`](mods) holds three examples with their tests, and `omnix serve --mod-dir mods` loads them.

</details>

## Status

| Tested | Not tested, or not there yet |
|---|---|
| 2,562 Rust tests on Ubuntu, clippy and rustfmt | The sandbox on macOS: that backend has never run on a Mac |
| 129 desktop app tests on Windows, and its page tests on Node | The Windows sandbox tests run on no CI job |
| `cargo audit` on both lockfiles | No prebuilt binaries and no installer download |
| The task in the GIF, through the real server and tools | Dictation speed has not been measured |

The counts come from [this CI run](https://github.com/Yasser-Ameur/Omnix/actions/runs/47312083725). [`docs/omnix-gauntlet.md`](docs/omnix-gauntlet.md) lists each area with the test behind it and its known gap.

## Contributing

[`CONTRIBUTING.md`](CONTRIBUTING.md) has the build, the checks and the commit shape. Please report a vulnerability privately, as [`SECURITY.md`](SECURITY.md) says, and see the [code of conduct](CODE_OF_CONDUCT.md).

To build from a checkout, run `cargo build -p omnix-app --locked`. The toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml).

The docs: [design and server contract](docs/omnix.md), [command line](docs/omnix-cli.md), [desktop](docs/omnix-desktop.md), [decisions](docs/decisions.md), [visual identity](DESIGN.md) and the [changelog](CHANGELOG.md).

## License

[MIT](LICENSE).
