//! `omnix`: the command line over the `omnix` library (`docs/omnix.md`
//! 4.9), for anyone running their own keys and local models.

mod account;
mod bench;
mod browser_sidecar;
mod checkpoint;
mod commands;
mod config;
mod desk;
mod goals;
mod guard;
mod handoff;
mod home;
mod ids;
mod keys;
mod loops;
mod mcp;
mod mcp_routes;
mod models;
mod mods_routes;
mod plugins;
mod probe;
mod registry;
mod remote;
mod retention;
mod rowcache;
mod scores;
mod search;
mod serve;
mod session;
mod terminal;
mod tui;
mod tui_routes;
mod turn;
mod usage;
mod worktrees;

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "omnix",
    bin_name = "omnix",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("OMNIX_GIT_SHA"), ")"),
    about = "A coding agent you run on your own machine, with your own API keys or local models",
    after_help = "Run `omnix` with no command to open the terminal client."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Store a provider's key or base URL and check that its endpoint answers
    ///
    /// With no provider, list which providers are usable. `dictation`,
    /// `computer` and `browser` set up those features instead.
    Setup {
        /// The provider or feature to set up.
        provider: Option<ProviderName>,
        /// The API key to store (asked for on the terminal when left out).
        #[arg(long)]
        key: Option<String>,
        /// The provider's base URL, for a local server or a proxy.
        #[arg(long = "base-url")]
        base_url: Option<String>,
        /// `dictation` only: the engine, `whisper_server`, `openai` or `none`.
        #[arg(long)]
        engine: Option<String>,
        /// `dictation` only: the whisper server's URL.
        #[arg(long)]
        url: Option<String>,
        /// `dictation` only: download the pinned whisper.cpp server and model
        /// under `~/.omnix/dictation/whisper/`.
        #[arg(long)]
        download: bool,
        /// `dictation --download` only: download the CUDA build instead of
        /// the CPU build.
        #[arg(long)]
        gpu: bool,
        /// `dictation --download` only: which model to fetch
        /// (`tiny.en`, `base.en`, `small.en`); defaults to `tiny.en`.
        #[arg(long)]
        model: Option<String>,
        /// `computer` only: turn computer use on.
        #[arg(long)]
        enable: bool,
        /// `computer` only: `<window title substring>=<view|click|full>`,
        /// repeatable.
        #[arg(long = "app")]
        app: Vec<String>,
        /// `browser` only: the `node` binary to install the Playwright MCP
        /// server with; defaults to `node` on PATH, then fnm's default alias.
        #[arg(long)]
        node: Option<String>,
        /// `claude_code` or `codex` only: the CLI to run, in place of the one
        /// found on PATH.
        #[arg(long, alias = "command")]
        binary: Option<String>,
    },
    /// Run one request through the router and print the answer.
    Run {
        /// The route to use; `default` when left out or unknown.
        #[arg(long)]
        capability: Option<String>,
        /// A JSON Schema file the answer must match.
        #[arg(long)]
        schema: Option<PathBuf>,
        /// Use this model on the route's first candidate.
        #[arg(long)]
        model: Option<String>,
        /// A system prompt.
        #[arg(long)]
        system: Option<String>,
        /// Print the answer, usage, cost and route as one JSON object.
        #[arg(long)]
        json: bool,
        /// Print each text delta as it arrives instead of waiting for the
        /// whole answer.
        #[arg(long)]
        stream: bool,
        /// Give the model the file tools (read, list, search, patch) in the
        /// current folder, asking on the terminal before any call that is not
        /// a read: `y` allows once, `a` allows for the rest of this run,
        /// anything else denies.
        #[arg(long)]
        tools: bool,
        /// `text` prints the answer; `stream-json` prints each run log item
        /// as one JSON line as it is logged, `{item, data, seq}`; `json`
        /// prints one line when the run ends, `{turn, status, error?, usage,
        /// cost, text}`.
        /// Wins over `--json`.
        #[arg(long, value_enum, default_value = "text")]
        output: Output,
        /// One more settings file, as Claude Code's `--settings`: above the
        /// project and local files, below managed.
        #[arg(long)]
        settings: Option<PathBuf>,
        /// A mod folder (or a folder of them) to load for this run, before
        /// the project's and the user's; repeatable.
        #[arg(long = "mod-dir")]
        mod_dir: Vec<PathBuf>,
        /// What to ask.
        prompt: String,
    },
    /// Print the route table: each capability's candidates and their price
    /// per million tokens.
    Routes,
    /// List every provider and model the routes name, with the effort
    /// levels, context window and price each takes: config only, no
    /// network and no key.
    Models {
        /// Print one JSON array.
        #[arg(long)]
        json: bool,
        /// Only this provider's rows.
        #[arg(long)]
        provider: Option<String>,
    },
    /// List every run, or print one run's log.
    Runs {
        /// The run to print.
        id: Option<String>,
        /// Run the logged tool calls again with no network and print whether
        /// each result still matches the log.
        #[arg(long)]
        replay: bool,
    },
    /// One row per configured provider: key present, endpoint reachable.
    /// Sends each API provider with a key a one token completion on its
    /// cheapest model, which that provider bills.
    Doctor,
    /// Start the loopback session server the terminal client and the desktop
    /// app use.
    Serve {
        /// The port to listen on; 31339 by default, 0 for any free one.
        #[arg(long)]
        port: Option<u16>,
        /// Also listen for paired phones, over TLS on this machine's LAN
        /// address unless `--bind` names another (`[server.remote]` in
        /// config.toml).
        #[arg(long)]
        remote: bool,
        /// The address the remote listener binds.
        #[arg(long, requires = "remote")]
        bind: Option<String>,
        /// Serve the remote listener as plain HTTP, refused unless the bind
        /// address is a tunnel's: loopback behind `ssh -L`, a Tailscale
        /// address or a WireGuard one in `[server.remote] tunnels`.
        #[arg(long = "remote-plain", requires = "remote")]
        remote_plain: bool,
        /// One more settings file for every session, as Claude Code's
        /// `--settings`: above the project and local files, below managed.
        #[arg(long)]
        settings: Option<PathBuf>,
        /// A mod folder (or a folder of them) to load and hot reload, before
        /// the project's and the user's; repeatable.
        #[arg(long = "mod-dir")]
        mod_dir: Vec<PathBuf>,
    },
    /// Phones paired for remote control: `status`, `revoke <id>`,
    /// `revoke-all`.
    Remote {
        #[command(subcommand)]
        sub: RemoteCommand,
    },
    /// Validate, test and trust mods: hook modules the server and `omnix
    /// run` load.
    #[cfg(feature = "mods")]
    Mods {
        #[command(subcommand)]
        sub: ModsCommand,
    },
    // A stdio MCP server for one running session, spawned by the `claude`
    // CLI through `--mcp-config`; never run by hand. The boot token travels
    // in `OMNIX_MCP_TOKEN`, never on the command line.
    #[command(hide = true)]
    Mcp {
        #[arg(long)]
        session: String,
        #[arg(long)]
        serve: u16,
    },
    /// The MCP servers the agent reaches from the current folder: `list`,
    /// `reconnect <name>`, `approve <name>`.
    #[command(name = "mcp-servers")]
    McpServers {
        #[command(subcommand)]
        sub: McpServersCommand,
    },
    /// Print the price table, or with `--check`, compare it with the
    /// vendors' pricing pages.
    Prices {
        /// Fetch both vendor pricing pages and compare every model's price.
        #[arg(long)]
        check: bool,
    },
    /// Open the terminal client on an existing session.
    Resume {
        /// The session's id.
        id: String,
    },
    /// Run a capability's golden set through every candidate, score and
    /// price each, and write `~/.omnix/scores.json`.
    Bench {
        /// The route to score.
        capability: String,
        /// A JSONL file, one prompt and its checks per line.
        golden: PathBuf,
        /// `all`, or a comma separated list of `provider/model`.
        #[arg(long, default_value = "all")]
        candidates: String,
        /// Stop once the bench has spent this many dollars.
        #[arg(long = "budget-usd", default_value_t = 1.0)]
        budget_usd: f64,
        /// Offer each row only `run_command` and `apply_patch`, in a tool
        /// loop rooted in a fresh temp folder, to measure the model without
        /// the harness's other tools.
        #[arg(long)]
        minimal: bool,
    },
    /// Dictation: time the configured engine, or start the local
    /// whisper.cpp server.
    Dictation {
        #[command(subcommand)]
        sub: DictationCommand,
    },
    /// Clean up after the OS sandbox `run_command` runs in.
    Sandbox {
        #[command(subcommand)]
        sub: SandboxCommand,
    },
}

#[cfg(feature = "mods")]
#[derive(Subcommand)]
enum ModsCommand {
    /// Reads a mod the way the engine loads it: the manifest, the module and
    /// every import, then what it hooks, calls on `$`, reads and writes in
    /// `$.state` and names in `$.env`, and every refusal. Exits 1 on one.
    Validate {
        dir: PathBuf,
        /// The same report as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Runs every `*.test.ts` in a mod folder, with the test harness
    /// `omnix/test` (alias `claude-code/test`). Exits 1 on a failure.
    Test { dir: PathBuf },
    /// Trusts the project mods of a folder (`.claude/mods/<name>/`, the
    /// current folder by default) at their present files, so `omnix run`
    /// and the server load them; any change to them asks again.
    Trust { folder: Option<PathBuf> },
}

#[derive(Subcommand)]
enum RemoteCommand {
    /// Whether the listener is on, its address, the certificate's sha256
    /// and every paired phone with its scope and when it was last seen.
    Status,
    /// Unpairs one phone by id, closing its open streams.
    Revoke { id: String },
    /// Unpairs every phone.
    RevokeAll,
}

#[derive(Subcommand)]
enum McpServersCommand {
    /// Each server: name, scope, transport, state, tool count and reason.
    List,
    /// Connects a server again.
    Reconnect { name: String },
    /// Trusts the folder's project servers at their hash and starts them.
    Approve { name: String },
}

#[derive(Subcommand)]
enum SandboxCommand {
    /// Takes back the folder ACL entries the Windows sandbox granted on a
    /// workspace (its grant, the denies on its protected folders, and every
    /// copy inherited under them); the current directory by default. A
    /// session's temp folder goes with the session when it is deleted.
    Clean { folder: Option<PathBuf> },
}

#[derive(Subcommand)]
enum DictationCommand {
    /// Times the configured engine end to end against a 700 ms target;
    /// with no `--wav`, synthesises the clip through Windows
    /// `System.Speech` so no microphone is needed.
    Bench {
        #[arg(long)]
        wav: Option<PathBuf>,
    },
    /// Starts the local whisper.cpp sidecar and blocks until it exits.
    Serve {
        /// Which installed model to load (`tiny.en`, `base.en`,
        /// `small.en`); defaults to the first one found present, `tiny.en`
        /// preferred.
        #[arg(long)]
        model: Option<String>,
    },
}

/// How `omnix run` prints its outcome (`--output`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Output {
    Text,
    Json,
    #[value(name = "stream-json")]
    StreamJson,
}

#[derive(Clone, ValueEnum)]
enum ProviderName {
    Anthropic,
    Openai,
    Deepseek,
    Local,
    Dictation,
    Computer,
    Browser,
    #[value(name = "claude_code")]
    ClaudeCode,
    Codex,
}

impl ProviderName {
    fn as_str(&self) -> &'static str {
        match self {
            ProviderName::Anthropic => "anthropic",
            ProviderName::Openai => "openai",
            ProviderName::Deepseek => "deepseek",
            ProviderName::Local => "local",
            ProviderName::Dictation => "dictation",
            ProviderName::Computer => "computer",
            ProviderName::Browser => "browser",
            ProviderName::ClaudeCode => "claude_code",
            ProviderName::Codex => "codex",
        }
    }
}

/// The whole `omnix` binary, with `plugins` compiled in: Omnix's own
/// `main` passes the plugins of its own features, and a plugin's own
/// repository builds an `omnix` binary carrying its plugin by calling this
/// with it (`docs/omnix.md` "Plugins"). Never returns: it exits the process
/// with the command's code.
pub fn run_with_plugins(plugins: Vec<std::sync::Arc<dyn omnix::plugin::Plugin>>) {
    plugins::install(plugins);
    // A panic goes to stderr with its backtrace
    // whatever RUST_BACKTRACE says, so a server the desktop spawned leaves
    // the whole report in `<home>/logs/serve.log`, which its stderr feeds.
    std::panic::set_hook(Box::new(|info| {
        eprintln!(
            "omnix panicked: {info}\nbacktrace:\n{}",
            std::backtrace::Backtrace::force_capture()
        );
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !asks_for_version_or_help(&args)
        && let Ok(home) = home::home_dir()
    {
        commands::print_first_run_hint_if_needed(&home);
    }
    if std::env::args().len() == 1 {
        let code = home::home_dir()
            .and_then(|home| tui::run(&home))
            .map_or_else(
                |e| {
                    eprintln!("error: {e:#}");
                    1
                },
                |()| 0,
            );
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let code = match dispatch(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn dispatch(cli: Cli) -> anyhow::Result<i32> {
    let home = home::home_dir()?;
    let Some(command) = cli.command else {
        return tui::run(&home).map(|()| 0);
    };
    match command {
        Command::Setup {
            provider,
            key,
            base_url,
            engine,
            url,
            download,
            gpu,
            model,
            enable,
            app,
            node,
            binary,
        } => {
            let Some(provider) = provider else {
                return commands::setup_bare(&home);
            };
            if matches!(provider, ProviderName::Dictation) {
                commands::setup_dictation(&home, engine, url, download, gpu, model)
            } else if matches!(provider, ProviderName::Computer) {
                commands::setup_computer(&home, enable, app)
            } else if matches!(provider, ProviderName::Browser) {
                commands::setup_browser(&home, node)
            } else if matches!(provider, ProviderName::ClaudeCode) {
                commands::setup_claude_code(&home, binary)
            } else if matches!(provider, ProviderName::Codex) {
                commands::setup_codex(&home, binary)
            } else {
                commands::setup(&home, provider.as_str(), key, base_url)
            }
        }
        Command::Run {
            capability,
            schema,
            model,
            system,
            json,
            stream,
            tools,
            output,
            settings,
            mod_dir,
            prompt,
        } => {
            settings_flag(settings)?;
            commands::run(
                &home,
                commands::RunArgs {
                    capability,
                    schema,
                    model,
                    system,
                    as_json: json,
                    stream,
                    tools,
                    output,
                    mod_dirs: mod_dir,
                },
                prompt,
            )
        }
        Command::Routes => {
            let cfg = config::Config::load(&home)?;
            commands::routes(&cfg)
        }
        Command::Models { json, provider } => {
            let cfg = config::Config::load(&home)?;
            commands::models(&home, &cfg, json, provider.as_deref())
        }
        Command::Runs { id, replay } => {
            let cfg = config::Config::load(&home)?;
            commands::runs(&home, id, replay, &cfg)
        }
        Command::Doctor => {
            let cfg = config::Config::load(&home)?;
            commands::doctor(&home, &cfg)
        }
        Command::Serve {
            port,
            remote,
            bind,
            remote_plain,
            settings,
            mod_dir,
        } => {
            settings_flag(settings)?;
            let mut cfg = config::Config::load(&home)?;
            cfg.server.remote.enabled |= remote;
            cfg.server.remote.plain |= remote_plain;
            if let Some(bind) = bind {
                cfg.server.remote.bind = bind;
            }
            serve::run(&home, cfg, port, mod_dir)
        }
        Command::Remote { sub } => match sub {
            RemoteCommand::Status => remote::cli(&home, "status", None),
            RemoteCommand::Revoke { id } => remote::cli(&home, "revoke", Some(&id)),
            RemoteCommand::RevokeAll => remote::cli(&home, "revoke-all", None),
        },
        #[cfg(feature = "mods")]
        Command::Mods {
            sub: ModsCommand::Validate { dir, json },
        } => commands::mods_validate(&dir, json),
        #[cfg(feature = "mods")]
        Command::Mods {
            sub: ModsCommand::Test { dir },
        } => commands::mods_test(&dir),
        #[cfg(feature = "mods")]
        Command::Mods {
            sub: ModsCommand::Trust { folder },
        } => commands::mods_trust(&home, folder),
        Command::Mcp { session, serve } => {
            let token = std::env::var("OMNIX_MCP_TOKEN")
                .context("OMNIX_MCP_TOKEN not set (the mcp config's own env map sets it)")?;
            mcp::run(mcp::McpArgs {
                session,
                port: serve,
                token,
            })
            .map(|()| 0)
        }
        Command::McpServers { sub } => match sub {
            McpServersCommand::List => mcp_routes::cli(&home, "list", None),
            McpServersCommand::Reconnect { name } => {
                mcp_routes::cli(&home, "reconnect", Some(&name))
            }
            McpServersCommand::Approve { name } => mcp_routes::cli(&home, "approve", Some(&name)),
        },
        Command::Prices { check } => {
            let cfg = config::Config::load(&home)?;
            commands::prices(&home, &cfg, check)
        }
        Command::Resume { id } => tui::run_resume(&home, &id).map(|()| 0),
        Command::Bench {
            capability,
            golden,
            candidates,
            budget_usd,
            minimal,
        } => bench::bench(&home, capability, golden, candidates, budget_usd, minimal),
        Command::Dictation { sub } => match sub {
            DictationCommand::Bench { wav } => {
                let cfg = config::Config::load(&home)?;
                commands::dictation_bench(&home, &cfg, wav)
            }
            DictationCommand::Serve { model } => commands::dictation_serve(&home, model),
        },
        Command::Sandbox {
            sub: SandboxCommand::Clean { folder },
        } => commands::sandbox_clean(folder),
    }
}

/// `--settings <file>`: the file, made absolute against the
/// directory the command was started in, joins every settings load of this
/// process (`settings::set_flag_file`); a path that names no file, or a
/// file that does not parse, is an error before
/// anything runs.
fn settings_flag(path: Option<PathBuf>) -> anyhow::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    // Claude Code's flag also takes inline JSON,
    // which this one does not; say so rather than look for that file.
    anyhow::ensure!(
        !path.to_string_lossy().trim_start().starts_with('{'),
        "--settings takes a file path, not inline JSON"
    );
    let path =
        std::path::absolute(&path).with_context(|| format!("--settings {}", path.display()))?;
    let shown = path.display().to_string();
    omnix::conventions::settings::set_flag_file(path)
        .map_err(|why| anyhow::anyhow!("--settings {shown}: {why}"))?;
    Ok(())
}

/// Whether a command line (without the program name) asks only for the
/// version or for help: `help`, or `--help`, `-h`, `--version` or `-V`
/// before any `--`. The first run notice stays off such a line, so its
/// output is the version or the help alone.
fn asks_for_version_or_help(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "help")
        || args
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V"))
}

#[cfg(test)]
mod first_run_notice_tests {
    fn line(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    /// Version and help lines never get the first run notice; a command
    /// that does work, or a prompt after `--`, does.
    #[test]
    fn version_and_help_lines_skip_the_first_run_notice() {
        for asks in [
            "--version",
            "-V",
            "--help",
            "-h",
            "help",
            "help run",
            "run --help",
        ] {
            assert!(super::asks_for_version_or_help(&line(asks)), "{asks}");
        }
        for works in ["", "routes", "run hello", "run -- -h"] {
            assert!(!super::asks_for_version_or_help(&line(works)), "{works}");
        }
    }
}

#[cfg(test)]
mod no_console_tests {
    /// Every spawn in the server, the CLI and the terminal client goes
    /// through `omnix::process::command`, so none shows a console window
    /// on Windows.
    #[test]
    fn every_spawn_goes_through_the_no_window_constructor() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert_eq!(omnix::process::raw_commands(&src), Vec::<String>::new());
    }
}
