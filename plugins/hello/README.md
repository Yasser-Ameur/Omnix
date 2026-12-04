# hello

The example Omnix plugin. It uses each thing the plugin host offers once: a route, tools, the host's sessions, a log kind, a setting, a background task and a desktop bundle. Omnix leaves it out of the product build; its `hello` feature is off by default. It is laid out the way a plugin in its own repository is, so copy this folder to start one.

| Piece | What it does |
|---|---|
| `GET /plugins/hello/greet?name=Ada` | answers `{"greeting": "Hello, Ada"}`, using the `greeting` setting |
| `POST /plugins/hello/start {text, cwd?, session?}` | makes a session (or takes `session`, one the user made, say) and starts a turn in it without waiting, answering `{session}` |
| `POST /plugins/hello/answer {session, tool_call_id, allow, note?}` | answers a call parked on an approval in a session hello drives, through the host's `decide`: 204, or a 403 with the host's reason |
| `hello_echo {text}` | returns `{"echo": text}` and writes one `hello.echoed {text, id}` item into the session's log, `id` unique to that echo |
| `hello_delete {session}`, `hello_abort {session}` | the `Host`'s `delete_session` and `abort_turn`: `{}`, or the host's refusal |
| `hello_set_tools {session, tools, tool_scope?}` | the `Host`'s `set_session_tools`, no `tool_scope` keeping the cap and `null` clearing it: `{}`, or the host's refusal |
| `hello_set_agent {session, agent?}` | the `Host`'s `set_session_agent`, no `agent` or `null` for none: `{}`, or the host's refusal |
| `hello_wait {session, after?, kinds?, timeout_ms?}` | the `Host`'s `wait_item`: `{wait: "found", index, item}`, or `{wait}` reading `gone`, `timed_out` or `stopped` |
| `hello_ask {text, session?, title?, tools?, cwd?, agent?, tool_scope?, model?, mode?}` | the `Host`: makes a session with `tools`, `cwd`, `agent` and `tool_scope` (or takes `session`), renames it to `title`, starts a turn with `text` (on `model` and `mode` when given), waits until it is idle and returns `{session, idle, items}` |
| task | writes `heartbeat` into its folder every second, and `stopped` once the host stops it |
| `ui/` | the desktop bundle, embedded with `omnix::plugin_ui!` |

## Build and test

```
cargo test -p omnix-plugin-hello
```

The tests in `src/lib.rs` drive the plugin through a fake `Host` and an `Appender` that records what it logs. No server runs. A plugin in its own repository tests itself the same way.

## In its own repository

The plugin's own code depends on the library only, never on the app:

```toml
omnix = { git = "https://github.com/Yasser-Ameur/Omnix", default-features = false }
```

The repository then builds its own `omnix` binary: it adds `omnix-app` from the same source as `omnix`, and a `[[bin]] name = "omnix"` whose `main` calls `omnix_app::run_with_plugins(vec![std::sync::Arc::new(<your plugin>)])`. Both from one source, or Cargo reads two `omnix` crates and the plugin implements a `Plugin` trait that is not the host's. The steps are in `docs/omnix.md`, section "Plugins".
