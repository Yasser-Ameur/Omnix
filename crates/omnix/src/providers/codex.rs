//! Codex as an Omnix `Provider`, the ChatGPT-plan counterpart to
//! `claude_code.rs`: spawns the unmodified `codex` binary per turn so a
//! ChatGPT subscription (not an API key) pays for it, and maps its own
//! `exec --json` NDJSON event stream onto Omnix `StreamEvent`s the same way
//! `claude_code.rs` maps `stream-json` (`docs/omnix.md` 4.3; ADR-46). A step
//! Codex takes on its own (a command, a file change) is never executed
//! here: it is only reported, as `StreamEvent::Delegated`.
//!
//! **The tests run a fake `codex`.** Every test below runs against a fake
//! script standing in for `codex`, the same pattern `claude_code.rs`'s own
//! tests use; one live run of codex-cli 0.160.0 confirmed the `thread.started`, `item.completed` and
//! `turn.completed` lines and the rollout file's `token_count` plan
//! readings, nothing more. The rollout file's shape (a line per event with
//! a top level `timestamp`, `type` and `payload`) is no release's promise:
//! it was read from codex-cli 0.160.0, and a rollout written by a
//! 0.166.0-alpha desktop build has the same three keys. The event names this file reads
//! (`thread.started`, `item.completed`, `turn.completed`, `turn.failed`,
//! `error`) were read live against `codex exec --json` (codex-cli 0.153.4).
//! `item.completed` items whose type is not `agent_message`/`reasoning` (a
//! command execution, a file change, a web search, an MCP tool call) map
//! onto a `Delegated` call/result pair, unverified live (`codex exec`
//! runs its own sandbox with no approval channel to observe from outside,
//! so what such an item's JSON shape actually looks like is this file's
//! best-effort guess from Codex's public event schema, not a live capture).
//! The `codex exec resume <thread-id>` subcommand this file's
//! `build_command` sends on a later turn is likewise unverified live.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::model::Request;
use crate::model::{Block, Message, Response, Role, Stop, StreamEvent, Usage};
use crate::tools::run_command::line_answers_with_one;

use super::Provider;
use super::claude_code::SharedEnv;
use crate::process::{LiveRuns, Refused, Stall};

pub struct CodexProvider {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    /// The CLI's own thread id per Omnix session (`Request::cache_key`),
    /// learned from a turn's `thread.started` event, so a later turn on the
    /// same `cache_key` resumes it with `exec resume <id>` and only the
    /// newest user text instead of the whole flattened transcript.
    sessions: Mutex<HashMap<String, String>>,
    /// The `codex exec` a session's turn is running right now, and the
    /// sessions forgotten for good (`forget_session`), as in `claude_code.rs`.
    live: LiveRuns,
    /// Each session's turn mode, sandbox mode and folder
    /// (`configure_session`), keyed like `sessions`; a session never
    /// configured passes no mode flag, so `~/.codex/config.toml` decides,
    /// and runs in `cwd`.
    modes: Mutex<HashMap<String, SessionMode>>,
    /// A fixed Codex home (`with_home`), for a test; none otherwise, and
    /// each run reads it from its own environment (`run_home`).
    home: Option<PathBuf>,
    /// Variables every `codex exec` gets on top of the inherited environment
    /// (`with_env`), read at each spawn.
    env: SharedEnv,
    /// Each thread's rollout file and how far it has been read, so a
    /// resumed thread's earlier plan readings are never sent again.
    rollouts: Mutex<HashMap<String, (PathBuf, u64)>>,
}

/// One session's `configure_session`.
#[derive(Debug, Clone)]
struct SessionMode {
    mode: String,
    sandbox: String,
    cwd: PathBuf,
}

/// Omnix's permission mode (`docs/omnix.md` 4.15, "The codex route and the modes") as `codex exec` flags, read
/// against codex-cli 0.160.0 (`codex exec --help`) and openai/codex
/// b741e48's `exec/src/lib.rs`: `exec` never asks (its approval policy is
/// fixed at never unless `--approve-for-me`), and with no flag its sandbox
/// is the config's `sandbox_mode`, else `read-only`, which still reads.
/// `--full-auto` and `-a` are gone from `exec`, so `acceptEdits` takes the
/// sandbox `--full-auto` meant. `sandbox` is the session's own sandbox
/// mode; Codex's `danger-full-access` reads as `unconfined`.
pub fn exec_mode_args(mode: &str, sandbox: &str) -> Result<Vec<&'static str>, String> {
    // Every mode but auto routes approvals to the user, whom `exec` never
    // asks (its policy is never), so a config's `approvals_reviewer =
    // "auto_review"`, which keeps `on-request` (`build_exec_config`), cannot
    // approve a way out of the sandbox; the value also overrides a resume's
    // reviewer.
    const USER: [&str; 2] = ["-c", "approvals_reviewer=\"user\""];
    let mut args = match mode {
        "auto" => return Ok(vec!["--approve-for-me"]),
        "acceptEdits" => vec!["--sandbox", "workspace-write"],
        "bypassPermissions" if matches!(sandbox, "unconfined" | "danger-full-access") => {
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        }
        "bypassPermissions" => {
            return Err(format!(
                "bypassPermissions runs codex with no sandbox, so this session's sandbox must be unconfined; it is {sandbox}"
            ));
        }
        _ => vec!["--sandbox", "read-only"],
    };
    args.extend(USER);
    Ok(args)
}

impl CodexProvider {
    pub fn new(command: impl Into<String>, cwd: PathBuf) -> Self {
        CodexProvider {
            id: "codex".into(),
            command: command.into(),
            cwd,
            sessions: Mutex::new(HashMap::new()),
            live: LiveRuns::default(),
            modes: Mutex::new(HashMap::new()),
            home: None,
            env: SharedEnv::default(),
            rollouts: Mutex::new(HashMap::new()),
        }
    }

    /// Sets `env` on every `codex exec` this provider starts, as it reads
    /// then.
    pub fn with_env(mut self, env: SharedEnv) -> Self {
        self.env = env;
        self
    }

    /// Reads rollout files under `home` instead of Codex's own home.
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = Some(home);
        self
    }

    /// The turn's mode, the session's sandbox mode (`exec_mode_args`) and
    /// the session's folder, the `-C` and working directory of
    /// `cache_key`'s next `codex exec`, so Codex's sandbox and reviewer
    /// scope to it rather than to the server's own folder.
    pub fn configure_session(&self, cache_key: &str, mode: &str, sandbox: &str, cwd: PathBuf) {
        self.modes.lock().unwrap_or_else(|p| p.into_inner()).insert(
            cache_key.to_string(),
            SessionMode {
                mode: mode.to_string(),
                sandbox: sandbox.to_string(),
                cwd,
            },
        );
    }

    /// Watches every `codex exec` this provider starts for silence, as
    /// `ClaudeCodeProvider::with_stall` does.
    pub fn with_stall(mut self, stall: Stall) -> Self {
        self.live = LiveRuns::with_stall(stall);
        self
    }

    /// Where this run's `codex` writes its rollout files: a fixed home
    /// (`with_home`), else the `CODEX_HOME` the child is given (the run's
    /// own env, then Omnix's), else `.codex` in the platform home
    /// (`USERPROFILE` on Windows, where Codex never reads `HOME`, else
    /// `HOME`). Read per run, so a value set after the provider was built
    /// is seen.
    fn run_home(&self, cmd: &Command) -> Option<PathBuf> {
        if let Some(home) = &self.home {
            return Some(home.clone());
        }
        // The child's own env first (a name matches case blind on Windows,
        // as `process.rs` reads env names); a run env that removes the
        // variable leaves the child on the platform home, as Codex does.
        let set = cmd.get_envs().find(|(name, _)| {
            let name = name.to_string_lossy();
            if cfg!(windows) {
                name.eq_ignore_ascii_case("CODEX_HOME")
            } else {
                name == "CODEX_HOME"
            }
        });
        let inherited = match set {
            Some((_, value)) => value.map(PathBuf::from),
            None => std::env::var_os("CODEX_HOME").map(PathBuf::from),
        };
        inherited.or_else(|| {
            let (first, second) = if cfg!(windows) {
                ("USERPROFILE", "HOME")
            } else {
                ("HOME", "USERPROFILE")
            };
            std::env::var_os(first)
                .or_else(|| std::env::var_os(second))
                .map(|h| PathBuf::from(h).join(".codex"))
        })
    }

    fn resume_id(&self, req: &Request) -> Option<String> {
        let key = req.cache_key.as_ref()?;
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    fn remember_session(&self, req: &Request, thread_id: &str) {
        if let Some(key) = &req.cache_key {
            self.sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), thread_id.to_string());
        }
    }

    fn build_command(&self, req: &Request, resume: Option<&str>) -> Result<(Command, String)> {
        let mut cmd = crate::process::command(&self.command);
        cmd.arg("exec");
        cmd.envs(self.env.read().unwrap_or_else(|p| p.into_inner()).clone());
        // Every flag before `resume`: `-C`, `--color`, `--sandbox` and
        // `--approve-for-me` are not global (openai/codex b741e48
        // `exec/src/cli.rs`), so `exec resume` refuses them after it, while
        // `-c`, `-m`, `--json` and the dangerous flag are global and go
        // before it too, for one order; after it only the thread id and the
        // stdin `-`.
        let configured = req.cache_key.as_ref().and_then(|k| {
            self.modes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(k)
                .cloned()
        });
        if let Some(c) = &configured {
            cmd.args(exec_mode_args(&c.mode, &c.sandbox).map_err(anyhow::Error::msg)?);
        }
        let cwd = configured.map_or_else(|| self.cwd.clone(), |c| c.cwd);
        cmd.arg("--json")
            .arg("--color")
            .arg("never")
            .arg("--skip-git-repo-check")
            .arg("-C")
            .arg(&cwd);
        if !req.model.is_empty() {
            cmd.arg("-m").arg(&req.model);
        }
        if let Some(effort) = &req.effort {
            cmd.arg("-c")
                .arg(format!("model_reasoning_effort=\"{effort}\""));
        }
        let prompt = match resume {
            Some(id) => {
                cmd.arg("resume").arg(id);
                super::resume_prompt(&req.messages, render_content)
            }
            None => flatten(&req.messages),
        };
        // The whole prompt on stdin, never in argv.
        cmd.arg("-");
        cmd.current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok((cmd, prompt))
    }

    fn run(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        let key = req.cache_key.as_deref();
        if key.is_some_and(|k| self.live.is_forgotten(k)) {
            bail!("{}", Refused::Forgotten);
        }
        let resume = self.resume_id(req);
        let (mut cmd, prompt) = self.build_command(req, resume.as_deref())?;
        let home = self.run_home(&cmd);
        // A resumed thread reads on from where its last run stopped; when
        // that run never found the file, from the file's end as it is now,
        // before the CLI starts, so a reading older than this run is never
        // sent (an old low one and a fresh high one would read as a jump).
        let start = resume.as_ref().and_then(|t| {
            let kept = self
                .rollouts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(t)
                .cloned();
            // An offset kept for a file outside this run's `sessions` folder
            // is another home's (a parent of the old home included):
            // dropped, so the file is read from its end as it is now.
            let kept = kept.filter(|(path, _)| {
                home.as_deref()
                    .is_some_and(|h| path.starts_with(h.join("sessions")))
            });
            kept.or_else(|| {
                let path = rollout_file(home.as_deref()?, t)?;
                let end = std::fs::metadata(&path).map_or(0, |m| m.len());
                Some((path, end))
            })
        });
        let (mut child, tree) = crate::process::Tree::spawn_cli(&mut cmd)
            .with_context(|| format!("spawn `{}`", self.command))?;
        let mut stdin = child.stdin.take().context("no stdin on codex child")?;
        // Written from its own thread and closed, as `claude_code.rs` does:
        // a CLI that exits before reading it reports through stdout and
        // stderr rather than as a broken pipe here, and a large seed (a
        // fork's whole history) never waits on a stdout nobody reads yet.
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(prompt.as_bytes());
        });
        let stdout = child.stdout.take().context("no stdout on codex child")?;
        // Drained from its own thread from the start: a codex writing more
        // than one pipe buffer to stderr (under RUST_LOG, say) would block
        // on the write and never exit while only stdout is read. Only the
        // tail is kept, since only a failure reads it and its last words
        // say why.
        let stderr = child.stderr.take();
        let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = stderr_tx.send(stderr.map(stderr_tail).unwrap_or_default());
        });
        // Tracked keyed or not, so a shutdown ends a bench or summariser
        // run too. Refused when omnix is shutting down or the session was
        // forgotten since the check above, each with its own reason.
        // The turn's Stop flag, so a Stop or the usage guard's trip cuts
        // the CLI mid run, as `claude_code.rs` does.
        let run = match self.live.start(key, tree, super::cancel_flag()) {
            Ok(run) => run,
            Err(refused) => {
                let _ = child.wait();
                bail!("{refused}");
            }
        };

        let mut blocks: Vec<Block> = Vec::new();
        let mut usage = Usage::default();
        let stop = Stop::EndTurn;
        let mut final_raw = Value::Null;
        let mut thread_id: Option<String> = None;
        let mut final_text = String::new();
        let mut turn_failed_error: Option<String> = None;
        // Delegated items whose call went out on `item.started`, so their
        // `item.completed` sends only the result, in call order.
        let mut started: Vec<String> = Vec::new();
        // Stdout is read on its own thread so the rollout file is looked at
        // while the CLI is silent too (a long command), not only per line.
        let (lines_tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let failed = line.is_err();
                if lines_tx.send(line).is_err() || failed {
                    break;
                }
            }
        });
        let mut tail = RolloutTail {
            file: start,
            misses: 0,
            since: now_secs(),
        };

        let read = (|| -> Result<()> {
            loop {
                let thread = thread_id.as_deref().or(resume.as_deref());
                tail.poll(home.as_deref(), thread, sink);
                let line = match lines.recv_timeout(ROLLOUT_POLL) {
                    Ok(line) => line.context("read codex stdout")?,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                run.touch();
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let data: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match data.get("type").and_then(Value::as_str) {
                    Some("thread.started") => {
                        if let Some(id) = data.get("thread_id").and_then(Value::as_str) {
                            thread_id = Some(id.to_string());
                        }
                    }
                    Some("item.started") => {
                        if let Some(item) = data.get("item").filter(|item| is_delegated(item)) {
                            let id = item_id(item);
                            if !id.is_empty() && !started.iter().any(|s| s == id) {
                                started.push(id.to_string());
                                sink(delegated_call(item));
                            }
                        }
                    }
                    Some("item.completed") => {
                        handle_item_completed(
                            &data,
                            sink,
                            &mut blocks,
                            &mut final_text,
                            &mut started,
                        );
                    }
                    Some("turn.completed") => {
                        // An `error` event the CLI retried past (a stream
                        // reconnect) is no failure once the turn completes.
                        turn_failed_error = None;
                        final_raw = data.clone();
                        if let Some(u) = data.get("usage") {
                            usage = Usage {
                                input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                                output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                                cache_read: u
                                    .get("cached_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                cache_write: 0,
                                reasoning: 0,
                            };
                        }
                    }
                    Some("turn.failed") => {
                        final_raw = data.clone();
                        turn_failed_error = Some(
                            data.get("error")
                                .and_then(|e| {
                                    e.get("message").and_then(Value::as_str).or(e.as_str())
                                })
                                .unwrap_or("turn failed")
                                .to_string(),
                        );
                    }
                    Some("error") => {
                        turn_failed_error = Some(
                            data.get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("error")
                                .to_string(),
                        );
                    }
                    _ => {}
                }
            }
            // The reading the CLI wrote as it finished.
            let thread = thread_id.as_deref().or(resume.as_deref());
            tail.poll(home.as_deref(), thread, sink);
            Ok(())
        })();
        if let (Some(thread), Some(file)) = (thread_id.as_ref().or(resume.as_ref()), tail.file) {
            self.rollouts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(thread.clone(), file);
        }

        let status = self.live.reap(&run, &mut child);
        let _ = writer.join();
        // As in `claude_code.rs`: the thread id is kept under the live lock,
        // so a forget either drops it afterwards or refuses it.
        let killed = run.killed();
        let stalled = run.stalled();
        let kept = self.live.finish(run, || {
            if let Some(id) = &thread_id {
                self.remember_session(req, id);
            }
        });
        // A call that went out on `item.started` closes on every exit path,
        // crash, EOF, a read error, a failed wait and a deleted session
        // included, or the card it opened ticks forever: an error result
        // under its id, with no exit_code field, since the item itself never
        // reported one, before anything else this turn sends. A CLI Omnix
        // killed (a forget, a shutdown, the terminal app's stop flag) closes it
        // as `aborted`, the contract's word for an abort's open calls, so
        // this is the one close path and never reads as a crash. `closed`
        // names which exit it was, so a client tells this close from a tool
        // whose own error reads the same words.
        let (closed, why) = super::close_reason(&status, killed, "Codex", "this item completed");
        for id in started.drain(..) {
            sink(StreamEvent::Delegated {
                item: "result".into(),
                data: json!({"id": id, "is_error": true, "content": why, "closed": closed}),
            });
        }
        if let Some(secs) = stalled {
            bail!("the CLI went silent for {secs}s and was stopped");
        }
        read?;
        let status = status.context("wait on codex child")?;
        if !kept {
            bail!("{}", Refused::Forgotten);
        }
        // A failed turn is the CLI's own failure, never the model's reply,
        // and its own words beat the bare exit.
        if let Some(err) = turn_failed_error {
            sink(StreamEvent::Usage(usage));
            return Err(super::cli_error("codex", &err, &err)
                .spent(usage, blocks)
                .into());
        }
        if final_raw.is_null() && !status.success() {
            // The reader gets its own short grace once codex has exited: a
            // child codex left behind can hold stderr open past the exit.
            let stderr_text = stderr_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap_or_default();
            // A person reads this under the settled card: say what happened
            // in words, the exit and codex's own stderr after it.
            let stderr_text = stderr_text.trim();
            let detail = if stderr_text.is_empty() {
                String::new()
            } else {
                format!(": {stderr_text}")
            };
            let text = format!(
                "Codex stopped before the turn finished ({}){detail}",
                super::exit_words(&status)
            );
            return Err(super::cli_error("codex", &text, &text)
                .spent(usage, blocks)
                .into());
        }

        if !final_text.is_empty() && blocks.iter().all(|b| !matches!(b, Block::Text { .. })) {
            // `item.completed` for the final `agent_message` already pushed
            // its own `Block::Text` in `handle_item_completed`; this branch
            // only guards against a stream that somehow reported text but no
            // block (defensive, not expected to trigger).
            blocks.push(Block::Text {
                text: final_text.clone(),
            });
        }

        sink(StreamEvent::Usage(usage));
        sink(StreamEvent::Stop(stop.clone()));

        Ok(Response {
            message: Message {
                role: Role::Assistant,
                content: blocks,
            },
            stop,
            usage,
            raw: final_raw,
            rate_limits: None,
        })
    }
}

/// One `item.completed` event: `agent_message`/`reasoning` are Codex's own
/// answer (text, streamed whole since `codex exec --json` carries no partial
/// message deltas the way Claude Code's `stream_event` does); anything else
/// is a step Codex's own sandbox took on its own (a command execution, a
/// file change, a web search, an MCP tool call), reported as a `Delegated`
/// result. Its call went out on the item's own `item.started` when one came
/// (`started`), so the two items' `ts` bracket the real run and a card shows
/// its true duration; an item with no start sends its call here, right
/// before the result.
fn handle_item_completed(
    data: &Value,
    sink: &mut dyn FnMut(StreamEvent),
    blocks: &mut Vec<Block>,
    final_text: &mut String,
    started: &mut Vec<String>,
) {
    let Some(item) = data.get("item") else {
        return;
    };
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") => {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            *final_text = text.to_string();
            sink(StreamEvent::TextDelta(text.to_string()));
            blocks.push(Block::Text {
                text: text.to_string(),
            });
        }
        Some("reasoning") => {
            sink(StreamEvent::Reasoning(item.clone()));
        }
        Some(_) => {
            let id = item_id(item);
            match started.iter().position(|s| s == id) {
                Some(at) => {
                    started.remove(at);
                }
                None => sink(delegated_call(item)),
            }
            // A command item fails on a nonzero exit, except a search's or
            // compare's exit 1 (`run_command`'s own rule); an item with no
            // code fails on any status but `completed` (`failed`, a
            // `declined` command that never ran). It carries its
            // `exit_code` the way `run_command`'s does (`docs/omnix.md` 4.10), so
            // the log is the one verdict every client shows.
            let exit_code = item.get("exit_code").and_then(Value::as_i64);
            let command = item.get("command").and_then(Value::as_str).unwrap_or("");
            let is_error = match exit_code {
                Some(code) => code != 0 && !(code == 1 && line_answers_with_one(command)),
                None => item
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != "completed"),
            };
            let mut result = json!({"id": id, "is_error": is_error, "content": item.clone()});
            if let Some(code) = exit_code {
                result["exit_code"] = json!(code);
            }
            sink(StreamEvent::Delegated {
                item: "result".into(),
                data: result,
            });
        }
        None => {}
    }
}

/// Whether an item is a step Codex took on its own (not its answer).
fn is_delegated(item: &Value) -> bool {
    !matches!(
        item.get("type").and_then(Value::as_str),
        None | Some("agent_message" | "reasoning")
    )
}

fn item_id(item: &Value) -> &str {
    item.get("id").and_then(Value::as_str).unwrap_or("")
}

/// A delegated item's `tool.call`, named by its type, the item its input.
fn delegated_call(item: &Value) -> StreamEvent {
    let name = item.get("type").and_then(Value::as_str).unwrap_or("");
    StreamEvent::Delegated {
        item: "call".into(),
        data: json!({"id": item_id(item), "name": name, "input": item.clone()}),
    }
}

/// The whole conversation as one prompt, for a first turn with no thread to
/// resume yet (mirrors `claude_code.rs::flatten`).
fn flatten(messages: &[Message]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let last_user = messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(messages.len() - 1);
    let transcript: Vec<String> = messages[..last_user]
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            format!("{role}: {}", render_content(&m.content))
        })
        .collect();
    let prompt = render_content(&messages[last_user].content);
    if transcript.is_empty() {
        prompt
    } else {
        format!("{}\n\n{}", transcript.join("\n"), prompt)
    }
}

fn render_content(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } => text.clone(),
            Block::ToolUse { id, name, input } => format!("tool_use {name} ({id}): {input}"),
            Block::ToolResult {
                id,
                content,
                is_error,
            } => format!(
                "tool_result ({id}{}): {content}",
                if *is_error { ", error" } else { "" }
            ),
            Block::Reasoning { .. } => "[reasoning omitted]".into(),
            Block::Image { path, .. } => match path {
                Some(p) => format!("Attached image: {p}"),
                None => "[image omitted]".into(),
            },
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Provider for CodexProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        self.run(req, &mut |_| {})
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        self.run(req, sink)
    }

    /// Forgets a deleted session: kills the `codex exec` its turn is
    /// running, if any (a whole run is one loop step, so the abort flag
    /// would only be read once the plan had paid for all of it), and drops
    /// its thread id.
    fn forget_session(&self, cache_key: &str) {
        self.live.forget(cache_key);
        let thread = self
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(cache_key);
        if let Some(thread) = thread {
            self.rollouts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&thread);
        }
        self.modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(cache_key);
    }

    fn shutdown(&self) {
        self.live.kill_all();
    }
}

/// The clock as unix seconds, the unit of a rollout line's `timestamp`.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// How often a run looks at its rollout file for a new plan reading.
const ROLLOUT_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// A run's view of its thread's rollout file, which `codex exec --json`
/// writes beside its stdout and which alone carries the plan readings
/// (`token_count` events' `rate_limits`, codex-cli 0.160.0): the file once
/// found and how far it has been read.
struct RolloutTail {
    file: Option<(PathBuf, u64)>,
    /// Looks that found no file, for [`RolloutTail::due`].
    misses: u32,
    /// When this run began, as unix seconds: a reading stamped before it is
    /// an earlier run's and is never sent.
    since: i64,
}

impl RolloutTail {
    /// Sends each plan reading the file gained since the last look as a
    /// `RateLimit`. Before the file is known it is looked for under `home`
    /// by `thread`; nothing is sent while it is not found.
    fn poll(
        &mut self,
        home: Option<&Path>,
        thread: Option<&str>,
        sink: &mut dyn FnMut(StreamEvent),
    ) {
        if self.file.is_none()
            && let (Some(home), Some(thread)) = (home, thread)
            && self.due()
        {
            self.file = rollout_file(home, thread).map(|p| (p, 0));
        }
        let Some((path, offset)) = &mut self.file else {
            return;
        };
        for line in new_lines(path, offset) {
            let Ok(data) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if data["timestamp"]
                .as_str()
                .and_then(super::limits::parse_rfc3339)
                .is_some_and(|at| at < self.since)
            {
                continue;
            }
            if data["type"] == "event_msg"
                && data["payload"]["type"] == "token_count"
                && let Some(limit) =
                    super::limits::from_codex_rate_limits(&data["payload"]["rate_limits"])
            {
                sink(StreamEvent::RateLimit(limit));
            }
        }
    }

    /// Whether this poll looks for the missing file: each of the first 30
    /// polls (six seconds), then every tenth (two seconds), so a run whose
    /// file never appears does not list the sessions folders five times a
    /// second for as long as it lasts.
    fn due(&mut self) -> bool {
        let due = self.misses < 30 || (self.misses - 30).is_multiple_of(10);
        self.misses = self.misses.saturating_add(1);
        due
    }
}

/// `thread`'s rollout file, `sessions/YYYY/MM/DD/rollout-<time>-<thread>.jsonl`
/// under `home`, looked for in every day folder of the two newest months
/// (the folder names sort, so the walk is bounded to about sixty folders
/// however old `sessions` is; a thread resumed days later, or a run
/// crossing midnight, is covered).
fn rollout_file(home: &Path, thread: &str) -> Option<PathBuf> {
    fn newest_first(dir: &Path) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs.reverse();
        dirs
    }
    let suffix = format!("-{thread}.jsonl");
    // Years newest first, months newest first within them, the first two
    // months overall; `flat_map` is lazy, so no older year is read once two
    // months are found.
    let days = newest_first(&home.join("sessions"))
        .into_iter()
        .flat_map(|year| newest_first(&year))
        .take(2)
        .flat_map(|month| newest_first(&month));
    days.into_iter().find_map(|day| {
        std::fs::read_dir(day)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(&suffix))
            })
    })
}

/// The whole lines `path` gained past `offset`, which moves past them; a
/// line still being written waits for the next look.
fn new_lines(path: &Path, offset: &mut u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(*offset))?;
        f.read_to_end(&mut bytes)
    });
    if read.is_err() {
        return Vec::new();
    }
    let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    *offset += end as u64 + 1;
    String::from_utf8_lossy(&bytes[..end])
        .lines()
        .map(str::to_string)
        .collect()
}

/// How much of codex's stderr a failure keeps: its last 64 KiB.
const STDERR_TAIL: usize = 64 * 1024;

/// Reads `stderr` to its end holding at most its last [`STDERR_TAIL`]
/// bytes, cut at a line start when the stream was longer, so a trace-level
/// run never holds its whole log in memory.
fn stderr_tail(mut stderr: impl std::io::Read) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut cut = false;
    let mut buf = [0u8; 8192];
    while let Ok(n) = stderr.read(&mut buf) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 2 * STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
            cut = true;
        }
    }
    if tail.len() > STDERR_TAIL {
        tail.drain(..tail.len() - STDERR_TAIL);
        cut = true;
    }
    if cut && let Some(line) = tail.iter().position(|&b| b == b'\n') {
        tail.drain(..=line);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Request;

    /// A batch file (Windows) or shell script (elsewhere) standing in for
    /// `codex`: it prints a canned `exec --json` transcript and records the
    /// argv it was called with plus the stdin it was fed, so a test can
    /// assert on both the resume flag and the prompt actually sent.
    fn fake_codex(dir: &std::path::Path, transcript: &str) -> PathBuf {
        let out = dir.join("out.ndjson");
        std::fs::write(&out, transcript).unwrap();
        let argv_log = dir.join("argv.log");
        let stdin_log = dir.join("stdin.log");
        if cfg!(windows) {
            let script = dir.join("fake_codex.bat");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\necho %* >> \"{}\"\r\nfindstr \"^\" > \"{}\"\r\ntype \"{}\"\r\n",
                    argv_log.display(),
                    stdin_log.display(),
                    out.display()
                ),
            )
            .unwrap();
            script
        } else {
            let script = dir.join("fake_codex.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\necho \"$@\" >> \"{}\"\ncat > \"{}\"\ncat \"{}\"\n",
                    argv_log.display(),
                    stdin_log.display(),
                    out.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                settle(&script);
            }
            script
        }
    }

    /// Another test thread that forked while `script` was open for writing
    /// holds it until its child execs, and a spawn meanwhile fails with
    /// ETXTBSY (as `claude_code.rs`'s fake CLI does): run it once, bounded,
    /// before the provider does. Each Unix script exits at once under
    /// `OMNIX_SETTLE`, so this run logs nothing and never sleeps.
    #[cfg(unix)]
    fn settle(script: &std::path::Path) {
        for _ in 0..50 {
            match crate::process::command(script)
                .env("OMNIX_SETTLE", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
            {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                _ => break,
            }
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("omnix-codex-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn user_req(text: &str, cache_key: &str) -> Request {
        Request {
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: text.into() }],
            }],
            cache_key: Some(cache_key.into()),
            ..Default::default()
        }
    }

    #[test]
    fn text_a_delegated_command_row_usage_and_stop_are_all_mapped() {
        let dir = scratch("stream");
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-1\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"reasoning\",\"text\":\"thinking\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_1\",\"type\":\"command_execution\",\"command\":\"echo hi\",\"exit_code\":0,\"aggregated_output\":\"hi\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_3\",\"type\":\"command_execution\",\"command\":\"false\",\"exit_code\":2,\"status\":\"failed\",\"aggregated_output\":\"\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_4\",\"type\":\"command_execution\",\"command\":\"bash -lc 'rg -n \\\"a|b\\\" src'\",\"exit_code\":1,\"status\":\"failed\",\"aggregated_output\":\"\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_5\",\"type\":\"command_execution\",\"command\":\"rm -rf build\",\"status\":\"declined\",\"aggregated_output\":\"\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_2\",\"type\":\"agent_message\",\"text\":\"hello\"}}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"cached_input_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());

        let mut deltas = Vec::new();
        let mut delegated = Vec::new();
        let mut usage = None;
        let mut stop = None;
        let resp = p
            .stream(&user_req("say hello", "s1"), &mut |ev| match ev {
                StreamEvent::TextDelta(t) => deltas.push(t),
                StreamEvent::Delegated { item, data } => delegated.push((item, data)),
                StreamEvent::Usage(u) => usage = Some(u),
                StreamEvent::Stop(s) => stop = Some(s),
                _ => {}
            })
            .unwrap();

        assert_eq!(deltas, vec!["hello".to_string()]);
        assert_eq!(delegated.len(), 8, "{delegated:?}");
        assert_eq!(delegated[0].0, "call");
        assert_eq!(delegated[0].1["name"], "command_execution");
        assert_eq!(delegated[1].0, "result");
        assert_eq!(delegated[1].1["is_error"], false);
        assert_eq!(delegated[1].1["exit_code"], 0);
        assert_eq!(delegated[3].1["is_error"], true, "a failed command fails");
        assert_eq!(delegated[3].1["exit_code"], 2);
        assert_eq!(
            (&delegated[5].1["is_error"], &delegated[5].1["exit_code"]),
            (&json!(false), &json!(1)),
            "a search with no match is an answer"
        );
        assert_eq!(
            delegated[7].1["is_error"], true,
            "a declined command never ran"
        );
        assert!(delegated[7].1.get("exit_code").is_none());
        let usage = usage.expect("usage event seen");
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 2);
        assert_eq!(usage.cache_read, 1);
        assert_eq!(stop, Some(Stop::EndTurn));
        assert_eq!(resp.stop, Stop::EndTurn);
    }

    #[test]
    fn an_exit_1_under_a_deep_wrapper_chain_fails_the_item() {
        let command = format!("bash -lc 'exit 1 || {}rg x'", "pwsh -c ".repeat(5000));
        let data = json!({"item": {"id": "item_1", "type": "command_execution",
            "command": command, "exit_code": 1, "status": "failed", "aggregated_output": ""}});
        let mut results = Vec::new();
        handle_item_completed(
            &data,
            &mut |ev| {
                if let StreamEvent::Delegated { item, data } = ev
                    && item == "result"
                {
                    results.push(data);
                }
            },
            &mut Vec::new(),
            &mut String::new(),
            &mut Vec::new(),
        );
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(
            (&results[0]["is_error"], &results[0]["exit_code"]),
            (&json!(true), &json!(1))
        );
    }

    const STARTED: &str = "{\"type\":\"item.started\",\"item\":{\"id\":\"item_1\",\"type\":\"command_execution\",\"command\":\"cargo build\",\"status\":\"in_progress\"}}\n";
    const COMPLETED: &str = "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_1\",\"type\":\"command_execution\",\"command\":\"cargo build\",\"exit_code\":0,\"status\":\"completed\",\"aggregated_output\":\"ok\"}}\n{\"type\":\"turn.completed\",\"usage\":{}}\n";

    /// Every delegated event the provider sends, with the moment it sent it.
    fn delegated_events(bin: PathBuf, dir: PathBuf) -> Vec<(String, Value, std::time::Instant)> {
        let p = CodexProvider::new(bin.display().to_string(), dir);
        let mut seen = Vec::new();
        p.stream(&user_req("build", "s-started"), &mut |ev| {
            if let StreamEvent::Delegated { item, data } = ev {
                seen.push((item, data, std::time::Instant::now()));
            }
        })
        .unwrap();
        seen
    }

    #[test]
    fn a_started_item_sends_its_call_once_and_its_result_on_completion() {
        let dir = scratch("started");
        let bin = fake_codex(&dir, &format!("{STARTED}{COMPLETED}"));
        let seen = delegated_events(bin, dir);
        let kinds: Vec<(&str, &Value)> = seen
            .iter()
            .map(|(k, d, _)| (k.as_str(), &d["id"]))
            .collect();
        assert_eq!(
            kinds,
            vec![("call", &json!("item_1")), ("result", &json!("item_1"))]
        );
        assert_eq!(
            seen[0].1["input"]["status"], "in_progress",
            "the call is the started item"
        );
        assert_eq!(seen[1].1["exit_code"], 0);
    }

    /// The call goes out when Codex starts the command, not when it ends, so
    /// the log's two `ts` (stamped as each event is logged) bracket the run.
    #[cfg(unix)]
    #[test]
    fn a_started_command_is_logged_as_it_starts_so_its_duration_is_real() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("started-timed");
        std::fs::write(dir.join("started.ndjson"), STARTED).unwrap();
        std::fs::write(dir.join("completed.ndjson"), COMPLETED).unwrap();
        let script = dir.join("fake_codex_timed.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\ncat > /dev/null\ncat \"{0}/started.ndjson\"\nsleep 0.4\ncat \"{0}/completed.ndjson\"\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        settle(&script);
        let seen = delegated_events(script, dir);
        assert_eq!(seen.len(), 2, "{seen:?}");
        let gap = seen[1].2.duration_since(seen[0].2);
        assert!(
            gap >= std::time::Duration::from_millis(300),
            "call and result apart: {gap:?}"
        );
    }

    /// codex's stderr was read only after it exited, so one writing past a
    /// pipe buffer there blocked on the write and the turn never returned.
    #[cfg(unix)]
    #[test]
    fn a_codex_writing_past_a_pipe_buffer_to_stderr_still_returns() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("stderr-flood");
        let script = dir.join("fake_codex_noisy.sh");
        // About 400 KiB of log lines, then the failure's own last words.
        std::fs::write(
            &script,
            "#!/bin/sh\ncat > /dev/null\nyes 'TRACE codex_core: polling' | head -n 12000 >&2\necho 'last words' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        settle(&script);
        let p = CodexProvider::new(script.display().to_string(), dir.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(p.stream(&user_req("hi", "s1"), &mut |_| {}).map(|_| ()));
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the turn returned")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("exit code 3"),
            "{}",
            &err[..err.len().min(200)]
        );
        assert!(err.trim_end().ends_with("last words"), "the tail is kept");
        assert!(
            err.len() <= STDERR_TAIL + 200,
            "only the tail: {} bytes",
            err.len()
        );
    }

    #[test]
    fn stderr_tail_keeps_whole_lines_from_the_end() {
        assert_eq!(stderr_tail("short\nlast\n".as_bytes()), "short\nlast\n");
        let long = format!("{}\nlast words\n", "x".repeat(3 * STDERR_TAIL));
        assert_eq!(stderr_tail(long.as_bytes()), "last words\n");
        let lines = "line\n".repeat(STDERR_TAIL);
        let tail = stderr_tail(lines.as_bytes());
        assert!(
            tail.len() <= STDERR_TAIL && tail.starts_with("line\n"),
            "{}",
            tail.len()
        );
    }

    #[test]
    fn a_cli_that_exits_before_reading_a_large_seed_reports_its_own_error() {
        let dir = scratch("early-exit");
        let bin = if cfg!(windows) {
            let script = dir.join("fake_codex.bat");
            std::fs::write(&script, "@echo off\r\necho bad flag 1>&2\r\nexit /b 3\r\n").unwrap();
            script
        } else {
            let script = dir.join("fake_codex.sh");
            std::fs::write(
                &script,
                "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\necho bad flag >&2\nexit 3\n",
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                settle(&script);
            }
            script
        };
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        // Far past any pipe buffer, as a fork's flattened history can be.
        let seed = "x".repeat(4 << 20);
        let err = p
            .stream(&user_req(&seed, "s1"), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("bad flag"), "{err}");
        assert!(!err.contains("write prompt"), "{err}");
    }

    #[test]
    fn a_second_turn_on_the_same_cache_key_resumes_the_learned_thread_id() {
        let dir = scratch("resume");
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-9\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());

        p.stream(&user_req("first turn", "same-session"), &mut |_| {})
            .unwrap();
        p.stream(&user_req("second turn", "same-session"), &mut |_| {})
            .unwrap();

        let argv_log = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        let calls: Vec<&str> = argv_log.lines().collect();
        assert_eq!(calls.len(), 2, "{argv_log}");
        // Split on whitespace and match a whole argument, not a substring:
        // the scratch dir this test's `-C <dir>` names contains the literal
        // text "resume" in its own name, so a substring check on the whole
        // line would find a false positive there.
        fn words(line: &str) -> Vec<&str> {
            line.split_whitespace().collect()
        }
        assert!(
            !words(calls[0]).contains(&"resume"),
            "the first turn starts a fresh thread: {}",
            calls[0]
        );
        assert!(
            words(calls[1]).contains(&"resume") && words(calls[1]).contains(&"thread-9"),
            "the second turn resumes the thread id learned from the first: {}",
            calls[1]
        );

        let stdin_log = std::fs::read_to_string(dir.join("stdin.log")).unwrap();
        assert!(
            stdin_log.contains("second turn") && !stdin_log.contains("first turn"),
            "a resumed turn sends only the newest user text: {stdin_log}"
        );
    }

    /// A resumed thread is sent the person's text only
    /// while it is the newest message; after a cut run (a step or the
    /// closing results last) it is told to carry on (the four cases of
    /// `claude_code.rs`'s `a_resumed_prompt_never_repeats_the_text_a_cut_run_already_had`).
    #[test]
    fn a_resumed_thread_never_repeats_the_text_a_cut_run_already_had() {
        let p = CodexProvider::new("codex", scratch("resume-prompt"));
        let prompt = |messages: Vec<Message>| {
            let req = Request {
                messages,
                ..Default::default()
            };
            p.build_command(&req, Some("thread-1")).unwrap().1
        };
        let msg = |role, blocks: Vec<Block>| Message {
            role,
            content: blocks,
        };
        let text = |t: &str| Block::Text { text: t.into() };
        assert_eq!(
            prompt(vec![msg(Role::User, vec![text("list it")])]),
            "list it"
        );
        let cut = vec![
            msg(Role::User, vec![text("list it")]),
            msg(
                Role::Assistant,
                vec![Block::ToolUse {
                    id: "item_1".into(),
                    name: "command_execution".into(),
                    input: json!({}),
                }],
            ),
            msg(
                Role::User,
                vec![
                    Block::ToolResult {
                        id: "item_1".into(),
                        content: json!("aborted"),
                        is_error: true,
                    },
                    text("<system-reminder>x</system-reminder>"),
                ],
            ),
        ];
        assert_eq!(prompt(cut), crate::providers::GUARD_CONTINUE);
        let stepped = vec![
            msg(Role::User, vec![text("list it")]),
            msg(Role::Assistant, vec![text("step one")]),
        ];
        assert_eq!(prompt(stepped), crate::providers::GUARD_CONTINUE);
        assert_eq!(prompt(vec![]), "");
    }

    /// The thread's rollout file is where `codex exec`
    /// writes its plan readings; each `token_count` with `rate_limits` is
    /// one `RateLimit`, a `null` one is none, and a resumed thread sends
    /// only the readings written after the last run's.
    #[test]
    fn the_rollout_files_plan_readings_reach_the_sink_once_each() {
        let dir = scratch("rollout");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("rollout-2026-11-05T22-19-57-thread-r.jsonl");
        let reading = |used: f64| {
            format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":null,\"rate_limits\":{{\"limit_id\":\"codex\",\"primary\":{{\"used_percent\":{used},\"window_minutes\":300,\"resets_at\":1793931601}},\"secondary\":{{\"used_percent\":1.0,\"window_minutes\":10080,\"resets_at\":1794518401}},\"rate_limit_reached_type\":null}}}}}}\n"
            )
        };
        let mut lines =
            String::from("{\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-r\"}}\n");
        lines.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":null,\"rate_limits\":null}}\n");
        lines.push_str(&reading(10.0));
        std::fs::write(&file, &lines).unwrap();
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-r\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone()).with_home(home);
        let limits = |p: &CodexProvider, text: &str| {
            let mut seen = Vec::new();
            p.stream(&user_req(text, "rollout-s1"), &mut |ev| {
                if let StreamEvent::RateLimit(v) = ev {
                    seen.push(v);
                }
            })
            .unwrap();
            seen
        };
        let first = limits(&p, "first");
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            first[0],
            json!({"window": "five_hour", "resets_at": 1793931601, "utilization": 0.1,
                "windows": {"five_hour": 0.1, "seven_day": 0.01}, "status": "allowed"})
        );
        lines.push_str(&reading(60.0));
        std::fs::write(&file, &lines).unwrap();
        let second = limits(&p, "second");
        assert_eq!(second.len(), 1, "only the new reading: {second:?}");
        assert_eq!(second[0]["utilization"], 0.6);
    }

    /// The home is the one the CLI is given at
    /// the run, so a `CODEX_HOME` set only in the run's environment (and not
    /// in Omnix's own) is where the rollout file is looked for.
    #[test]
    fn a_codex_home_set_only_for_the_run_is_where_the_rollout_is_read() {
        let dir = scratch("run-home");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-11-05T22-19-57-thread-h.jsonl"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":25.0,\"window_minutes\":300}}}}\n",
        )
        .unwrap();
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-h\"}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let env: SharedEnv = Default::default();
        let p = CodexProvider::new(bin.display().to_string(), dir.clone()).with_env(env.clone());
        let mut seen = Vec::new();
        let mut run = |p: &CodexProvider| {
            p.stream(&user_req("go", "run-home-s"), &mut |ev| {
                if let StreamEvent::RateLimit(v) = ev {
                    seen.push(v);
                }
            })
            .unwrap();
        };
        // A value set after the provider was built is seen by the next run.
        env.write()
            .unwrap()
            .push(("CODEX_HOME".into(), home.display().to_string()));
        run(&p);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0]["utilization"], 0.25);
    }

    /// A script standing in for `codex`, `sh_body` run by `sh` (Unix) or
    /// `bat_body` by `cmd` (Windows), each with `@FILE@` replaced by `file`.
    /// Its stdin is read and dropped; a Unix script exits at once under
    /// `OMNIX_SETTLE` (see `settle`).
    fn fake_cli(
        dir: &std::path::Path,
        file: &std::path::Path,
        sh_body: &str,
        bat_body: &str,
    ) -> PathBuf {
        let file = file.display().to_string();
        if cfg!(windows) {
            let script = dir.join("fake_cli.bat");
            let body = format!("@echo off\r\nfindstr \"^\" >nul\r\n{bat_body}")
                .replace("@FILE@", &file)
                .replace('\n', "\r\n")
                .replace("\r\r\n", "\r\n");
            std::fs::write(&script, body).unwrap();
            script
        } else {
            let script = dir.join("fake_cli.sh");
            let body = format!(
                "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\ncat > /dev/null\n{sh_body}"
            )
            .replace("@FILE@", &file);
            std::fs::write(&script, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                settle(&script);
            }
            script
        }
    }

    /// One `token_count` rollout line carrying a five hour reading, with a
    /// `timestamp` when given.
    fn reading_line(used: u32, timestamp: Option<&str>) -> String {
        let stamp = timestamp.map_or(String::new(), |t| format!("\"timestamp\":\"{t}\","));
        format!(
            "{{{stamp}\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used}.0,\"window_minutes\":300}}}}}}}}"
        )
    }

    /// A resumed thread whose earlier run never found its
    /// rollout file sends only the readings written after this run began,
    /// never the old ones (an old low reading and a fresh high one would
    /// read as a jump). On both platforms (hardening: the fake CLI is a
    /// script of either kind).
    #[test]
    fn a_resume_with_no_stored_offset_sends_only_readings_written_after_it_began() {
        let dir = scratch("resume-offset");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("rollout-2026-11-05T22-19-57-thread-o.jsonl");
        let new = reading_line(50, None);
        let script = fake_cli(
            &dir,
            &file,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-o\"}}'\nif [ -f \"@FILE@\" ]; then echo '{new}' >> \"@FILE@\"; fi\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n"
            ),
            &format!(
                "echo {{\"type\":\"thread.started\",\"thread_id\":\"thread-o\"}}\r\nif exist \"@FILE@\" echo {new} >> \"@FILE@\"\r\necho {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n"
            ),
        );
        let p = CodexProvider::new(script.display().to_string(), dir.clone()).with_home(home);
        // The first run finds no file, so no offset is kept for the thread.
        p.stream(&user_req("first", "offset-s1"), &mut |_| {})
            .unwrap();
        std::fs::write(
            &file,
            [reading_line(5, None), reading_line(10, None), String::new()].join("\n"),
        )
        .unwrap();
        let mut seen = Vec::new();
        p.stream(&user_req("second", "offset-s1"), &mut |ev| {
            if let StreamEvent::RateLimit(v) = ev {
                seen.push(v);
            }
        })
        .unwrap();
        assert_eq!(seen.len(), 1, "only the new reading: {seen:?}");
        assert_eq!(seen[0]["utilization"], 0.5);
    }

    /// A rollout file first found after the CLI
    /// started (a day folder the lookup before the run did not see) is read
    /// from its start, but a reading stamped before the run began is not
    /// sent, so a stale low reading never reads as a jump.
    #[test]
    fn a_late_found_rollout_skips_readings_stamped_before_the_run_began() {
        let dir = scratch("late-file");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("rollout-2026-11-05T22-19-57-thread-l.jsonl");
        let old = reading_line(5, Some("2020-01-01T00:00:00.000Z"));
        let new = reading_line(50, Some("2999-01-01T00:00:00.000Z"));
        let script = fake_cli(
            &dir,
            &file,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-l\"}}'\necho '{old}' >> \"@FILE@\"\necho '{new}' >> \"@FILE@\"\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n"
            ),
            &format!(
                "echo {{\"type\":\"thread.started\",\"thread_id\":\"thread-l\"}}\r\necho {old} >> \"@FILE@\"\r\necho {new} >> \"@FILE@\"\r\necho {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n"
            ),
        );
        let p = CodexProvider::new(script.display().to_string(), dir.clone()).with_home(home);
        let mut seen = Vec::new();
        p.stream(&user_req("go", "late-s1"), &mut |ev| {
            if let StreamEvent::RateLimit(v) = ev {
                seen.push(v);
            }
        })
        .unwrap();
        assert_eq!(
            seen.len(),
            1,
            "only the reading after the run began: {seen:?}"
        );
        assert_eq!(seen[0]["utilization"], 0.5);
    }

    /// The cut path on both platforms. A
    /// reading that raises the Stop flag (what the usage guard's trip does)
    /// ends a `codex exec` that would otherwise run for twenty seconds more.
    #[test]
    fn a_reading_that_sets_the_stop_flag_cuts_the_codex_run() {
        let dir = scratch("cut");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("rollout-2026-11-05T22-19-57-thread-c.jsonl");
        let ran_on = dir.join("ran_on");
        let (low, high) = (reading_line(10, None), reading_line(60, None));
        let script = fake_cli(
            &dir,
            &file,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-c\"}}'\necho '{low}' >> \"@FILE@\"\nsleep 1\necho '{high}' >> \"@FILE@\"\nsleep 20\ntouch \"{}\"\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
                ran_on.display()
            ),
            &format!(
                "echo {{\"type\":\"thread.started\",\"thread_id\":\"thread-c\"}}\r\necho {low} >> \"@FILE@\"\r\nping -n 2 127.0.0.1 >nul\r\necho {high} >> \"@FILE@\"\r\nping -n 21 127.0.0.1 >nul\r\necho. > \"{}\"\r\necho {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n",
                ran_on.display()
            ),
        );
        let p = CodexProvider::new(script.display().to_string(), dir.clone()).with_home(home);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = std::time::Instant::now();
        let mut high_seen = false;
        let result = crate::providers::with_cancel(Some(stop.clone()), || {
            p.stream(&user_req("go", "cut-s1"), &mut |ev| {
                if let StreamEvent::RateLimit(v) = ev
                    && v["utilization"].as_f64().is_some_and(|u| u >= 0.5)
                {
                    high_seen = true;
                    stop.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
        });
        assert!(high_seen, "the 0.6 reading never reached the sink");
        // A killed CLI with no finished turn is the run's error, in the
        // words the Stop path gives it.
        let err = result.expect_err("a cut run is not a finished turn");
        assert!(
            err.to_string().contains("stopped before the turn finished"),
            "{err}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "the CLI was not cut"
        );
        assert!(!ran_on.exists(), "the CLI ran on");
    }

    /// A run env that removes `CODEX_HOME` leaves the child
    /// on the platform home, as Codex does, never on no lookup at all.
    #[test]
    fn a_run_env_that_removes_codex_home_falls_back_to_the_platform_home() {
        let p = CodexProvider::new("codex", PathBuf::from("."));
        let mut cmd = crate::process::command("codex");
        cmd.env_remove("CODEX_HOME");
        let home = p.run_home(&cmd).expect("a platform home");
        assert_eq!(home.file_name().and_then(|n| n.to_str()), Some(".codex"));
        let mut set = crate::process::command("codex");
        set.env("CODEX_HOME", "/elsewhere");
        assert_eq!(p.run_home(&set), Some(PathBuf::from("/elsewhere")));
    }

    /// An offset kept for a thread under one home is not
    /// carried to another home, whose file for the thread is read from its
    /// end as it is when the run starts.
    #[test]
    fn a_kept_offset_is_dropped_when_the_home_changes() {
        let dir = scratch("home-change");
        let rollout = |name: &str| {
            let day = dir.join(name).join("sessions/2026/11/05");
            std::fs::create_dir_all(&day).unwrap();
            day.join("rollout-2026-11-05T22-19-57-thread-m.jsonl")
        };
        let (one, two) = (rollout("one"), rollout("two"));
        std::fs::write(&one, format!("{}\n", reading_line(10, None))).unwrap();
        std::fs::write(&two, format!("{}\n", reading_line(20, None))).unwrap();
        let new = reading_line(50, None);
        let script = fake_cli(
            &dir,
            &two,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-m\"}}'\nif [ -f \"@FILE@\" ]; then echo '{new}' >> \"@FILE@\"; fi\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n"
            ),
            &format!(
                "echo {{\"type\":\"thread.started\",\"thread_id\":\"thread-m\"}}\r\nif exist \"@FILE@\" echo {new} >> \"@FILE@\"\r\necho {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n"
            ),
        );
        let env: SharedEnv = Default::default();
        let p = CodexProvider::new(script.display().to_string(), dir.clone()).with_env(env.clone());
        let run = |home: &str| {
            *env.write().unwrap() =
                vec![("CODEX_HOME".into(), dir.join(home).display().to_string())];
            let mut seen = Vec::new();
            p.stream(&user_req("go", "home-change-s"), &mut |ev| {
                if let StreamEvent::RateLimit(v) = ev {
                    seen.push(v["utilization"].clone());
                }
            })
            .unwrap();
            seen
        };
        assert_eq!(run("one"), vec![json!(0.1)]);
        // Home two's file already holds 20; only the 50 the run writes counts.
        assert_eq!(run("two"), vec![json!(0.5)]);
        // A home that is a parent of the old one holds no file for the
        // thread: the old offset must not follow (it starts with the new home).
        assert_eq!(run(""), Vec::<serde_json::Value>::new());
    }

    /// The lookup covers every day folder of
    /// the two newest months, not the two newest days, so a thread resumed
    /// days later is still found; an older month is not walked.
    #[test]
    fn a_rollout_is_found_in_any_day_of_the_two_newest_months_only() {
        let home = scratch("day-folders").join("home");
        let put = |ymd: (&str, &str, &str), thread: &str| {
            let day = home.join("sessions").join(ymd.0).join(ymd.1).join(ymd.2);
            std::fs::create_dir_all(&day).unwrap();
            std::fs::write(day.join(format!("rollout-x-{thread}.jsonl")), "").unwrap();
        };
        put(("2026", "11", "01"), "old-day");
        put(("2026", "11", "05"), "new-day");
        put(("2026", "11", "06"), "newer-day");
        put(("2026", "10", "31"), "last-month");
        put(("2026", "09", "15"), "two-months-back");
        let found = |t: &str| rollout_file(&home, t).is_some();
        assert!(found("old-day"));
        assert!(found("newer-day"));
        assert!(found("last-month"));
        assert!(!found("two-months-back"));
        assert!(!found("nobody"));
    }

    /// A thread whose only earlier rollout is a
    /// `.jsonl.zst` (Codex compresses finished sessions; the reader never
    /// opens one, since every reading in a finished file predates a later
    /// run) is resumed, Codex writes a new plain rollout under a later day
    /// folder, and that run's reading reaches the sink.
    #[test]
    fn a_resume_of_a_thread_with_only_a_compressed_rollout_reads_the_new_plain_file() {
        let dir = scratch("zst-resume-new-plain");
        let home = dir.join("home");
        let sessions = home.join("sessions").join("2026").join("11");
        let old_day = sessions.join("05");
        let new_day = sessions.join("06");
        std::fs::create_dir_all(&old_day).unwrap();
        std::fs::create_dir_all(&new_day).unwrap();
        let zst = old_day.join("rollout-2026-11-05T22-19-57-thread-n.jsonl.zst");
        let plain = new_day.join("rollout-2026-11-06T08-00-00-thread-n.jsonl");
        let new = reading_line(50, None);
        let script = fake_cli(
            &dir,
            &zst,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-n\"}}'\nif [ -f \"@FILE@\" ]; then echo '{new}' > \"{}\"; fi\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
                plain.display()
            ),
            &format!(
                "echo {{\"type\":\"thread.started\",\"thread_id\":\"thread-n\"}}\r\nif exist \"@FILE@\" echo {new} > \"{}\"\r\necho {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n",
                plain.display()
            ),
        );
        let p = CodexProvider::new(script.display().to_string(), dir.clone()).with_home(home);
        // The first run finds no rollout, so the thread is known with no file.
        p.stream(&user_req("first", "zst-new-plain-s"), &mut |_| {})
            .unwrap();
        // Time passes: the session is compressed (any bytes, never opened).
        std::fs::write(&zst, b"not a zstd frame").unwrap();
        let mut seen = Vec::new();
        p.stream(&user_req("second", "zst-new-plain-s"), &mut |ev| {
            if let StreamEvent::RateLimit(v) = ev {
                seen.push(v);
            }
        })
        .unwrap();
        assert_eq!(seen.len(), 1, "the resumed run's reading: {seen:?}");
        assert_eq!(seen[0]["utilization"], 0.5);
    }

    /// A `.jsonl.zst` is never opened by the reader: even one that cannot
    /// be read at all (a folder of that name) is no error and no reading.
    #[test]
    fn a_compressed_rollout_is_never_opened_by_the_reader() {
        let dir = scratch("zst-never-opened");
        let home = dir.join("home");
        let day = home.join("sessions").join("2026").join("11").join("05");
        let zst = day.join("rollout-2026-11-05T22-19-57-thread-u.jsonl.zst");
        std::fs::create_dir_all(&zst).unwrap();
        assert_eq!(rollout_file(&home, "thread-u"), None);
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-u\"}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone()).with_home(home);
        let mut seen = 0;
        p.stream(&user_req("go", "zst-never-s"), &mut |ev| {
            if matches!(ev, StreamEvent::RateLimit(_)) {
                seen += 1;
            }
        })
        .unwrap();
        assert_eq!(seen, 0);
    }

    /// A missing rollout file is looked for on each of the
    /// first 30 polls (six seconds), then on every tenth (two seconds).
    #[test]
    fn a_missing_rollout_file_is_looked_for_less_often_after_six_seconds() {
        let mut tail = RolloutTail {
            file: None,
            misses: 0,
            since: 0,
        };
        let looks: Vec<bool> = (0..60).map(|_| tail.due()).collect();
        assert!(looks[..30].iter().all(|&l| l), "{looks:?}");
        let later: Vec<usize> = (30..60).filter(|&i| looks[i]).collect();
        assert_eq!(later, vec![30, 40, 50], "{looks:?}");
    }

    #[test]
    fn a_different_cache_key_starts_a_fresh_thread_with_no_resume() {
        let dir = scratch("freshsession");
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-a\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        p.stream(&user_req("a", "session-a"), &mut |_| {}).unwrap();
        p.stream(&user_req("b", "session-b"), &mut |_| {}).unwrap();
        let argv_log = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        let calls: Vec<&str> = argv_log.lines().collect();
        assert!(
            !calls[1].contains("resume"),
            "an unrelated session must not be resumed: {}",
            calls[1]
        );
    }

    #[test]
    fn a_turn_failed_event_is_a_cli_error_never_a_reply() {
        let dir = scratch("failed");
        let transcript = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-e\"}\n",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"stream disconnected\"}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        assert_eq!(cli_error_of(&p), ("cli", "stream disconnected".to_string()));
    }

    /// The `(kind, message)` of the `ProviderError::Cli` a run failed with.
    fn cli_error_of(p: &CodexProvider) -> (&'static str, String) {
        let e = p.stream(&user_req("hi", "s"), &mut |_| {}).unwrap_err();
        match e.downcast_ref::<super::super::ProviderError>() {
            Some(super::super::ProviderError::Cli { kind, message, .. }) => (kind, message.clone()),
            other => panic!("expected a CLI error, got {other:?}: {e}"),
        }
    }

    #[test]
    fn an_error_event_naming_a_login_is_an_auth_error_with_the_codex_fix() {
        let dir = scratch("auth-error");
        let transcript =
            "{\"type\":\"error\",\"message\":\"Not logged in. Please log in with codex login.\"}\n";
        let bin = fake_codex_exiting(&dir, transcript, 1);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        assert_eq!(
            cli_error_of(&p),
            (
                "auth",
                "Not logged in. Please log in with codex login.\nrun codex login in a terminal, then send again".to_string()
            )
        );
    }

    #[test]
    fn an_error_event_a_completed_turn_followed_is_no_failure() {
        let dir = scratch("error-retried");
        let transcript = concat!(
            "{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"done\"}}\n",
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        );
        let bin = fake_codex(&dir, transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        let resp = p.stream(&user_req("hi", "s"), &mut |_| {}).unwrap();
        assert_eq!(resp.stop, Stop::EndTurn);
    }

    #[test]
    fn a_codex_exit_1_with_no_turn_is_a_cli_error() {
        let dir = scratch("exit-silent");
        let bin = fake_codex_exiting(&dir, "", 1);
        let p = CodexProvider::new(bin.display().to_string(), dir.clone());
        let (kind, message) = cli_error_of(&p);
        assert_eq!(kind, "cli");
        assert!(
            message.starts_with("Codex stopped before the turn finished"),
            "{message}"
        );
    }

    #[test]
    fn build_command_carries_model_and_effort_with_the_prompt_on_stdin() {
        let dir = scratch("build");
        let p = CodexProvider::new("codex", dir.clone());
        let req = Request {
            model: "gpt-6-astra".into(),
            effort: Some("high".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd, prompt) = p.build_command(&req, None).unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-m" && w[1] == "gpt-6-astra")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "model_reasoning_effort=\"high\"")
        );
        assert_eq!(args.last().map(String::as_str), Some("-"));
        assert_eq!(prompt, "hi");
        assert!(args.iter().any(|a| a == "--json"));
        assert!(!args.iter().any(|a| a == "resume"));
    }

    /// Each Omnix mode's `codex exec` flags, read
    /// against codex-cli 0.160.0's `exec --help`, and bypass only under an
    /// unconfined sandbox.
    #[test]
    fn exec_mode_args_maps_each_mode_onto_codex_exec_flags() {
        // Every mode but auto routes approvals to the user, whom `exec`
        // never asks, so a config's `approvals_reviewer = "auto_review"`
        // cannot approve a way out of the sandbox (openai/codex
        // `exec/src/lib.rs`'s `build_exec_config` keeps `on-request` for it).
        const USER: [&str; 2] = ["-c", "approvals_reviewer=\"user\""];
        let ro: Result<Vec<&str>, String> = Ok(vec!["--sandbox", "read-only", USER[0], USER[1]]);
        for mode in ["default", "ask", "plan", "dontAsk"] {
            assert_eq!(exec_mode_args(mode, "workspace-write"), ro, "{mode}");
        }
        assert_eq!(
            exec_mode_args("acceptEdits", "read-only"),
            Ok(vec!["--sandbox", "workspace-write", USER[0], USER[1]])
        );
        assert_eq!(
            exec_mode_args("auto", "read-only"),
            Ok(vec!["--approve-for-me"])
        );
        for sandbox in ["unconfined", "danger-full-access"] {
            assert_eq!(
                exec_mode_args("bypassPermissions", sandbox),
                Ok(vec![
                    "--dangerously-bypass-approvals-and-sandbox",
                    USER[0],
                    USER[1]
                ])
            );
        }
        assert_eq!(
            exec_mode_args("bypassPermissions", "workspace-write"),
            Err("bypassPermissions runs codex with no sandbox, so this session's sandbox must be unconfined; it is workspace-write".to_string())
        );
    }

    /// `codex exec resume` refuses `exec`'s flags that are not global
    /// (openai/codex b741e48 `exec/src/cli.rs`: `-C` and `--color`; `-c` is
    /// global), so on a resume every flag goes before the subcommand, and
    /// after it only the thread id and the stdin `-`.
    #[test]
    fn a_resume_puts_every_flag_before_the_subcommand() {
        let dir = scratch("resumeflags");
        let p = CodexProvider::new("codex", dir.clone());
        let req = Request {
            model: "gpt-6-astra".into(),
            effort: Some("high".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let (cmd, _) = p.build_command(&req, Some("thread-9")).unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "resume").unwrap();
        assert_eq!(&args[at..], ["resume", "thread-9", "-"], "{args:?}");
        for flag in [
            "--json",
            "--color",
            "--skip-git-repo-check",
            "-C",
            "-m",
            "-c",
        ] {
            let i = args.iter().position(|a| a == flag).unwrap_or(usize::MAX);
            assert!(i < at, "{flag} before resume: {args:?}");
        }
        assert_eq!(args[0], "exec");
    }

    /// A configured session's flags go right after `exec`, before
    /// `resume`, whose own parser takes none of them; an unconfigured one
    /// passes none; a refused mode fails before any CLI starts.
    #[test]
    fn a_configured_mode_puts_its_flags_before_resume_and_a_refused_one_never_spawns() {
        let dir = scratch("modes");
        let p = CodexProvider::new(dir.join("no-such-codex").display().to_string(), dir.clone());
        let req = Request {
            cache_key: Some("s1".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        };
        let args = |p: &CodexProvider, resume: Option<&str>| -> Vec<String> {
            let (cmd, _) = p.build_command(&req, resume).unwrap();
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let bare = args(&p, None);
        let names = |a: &[String], dir: &std::path::Path| {
            a.windows(2)
                .any(|w| w[0] == "-C" && w[1] == dir.display().to_string())
        };
        assert!(
            names(&bare, &dir),
            "unconfigured runs in the provider's cwd: {bare:?}"
        );
        assert!(!bare.iter().any(|a| a == "--sandbox"
            || a.starts_with("--approve")
            || a.starts_with("--dangerously")));
        p.configure_session("s1", "auto", "workspace-write", dir.clone());
        let resumed = args(&p, Some("t-1"));
        assert_eq!(&resumed[..2], ["exec", "--approve-for-me"]);
        assert_eq!(&resumed[resumed.len() - 3..], ["resume", "t-1", "-"]);
        let work = dir.join("work");
        p.configure_session("s1", "plan", "workspace-write", work.clone());
        assert!(
            names(&args(&p, None), &work),
            "a configured session runs in its own folder"
        );
        assert_eq!(&args(&p, None)[..3], ["exec", "--sandbox", "read-only"]);
        p.configure_session("s1", "bypassPermissions", "read-only", dir.clone());
        let err = p.run(&req, &mut |_| {}).unwrap_err().to_string();
        assert!(
            err.contains("sandbox must be unconfined; it is read-only"),
            "{err}"
        );
        p.forget_session("s1");
        assert!(p.modes.lock().unwrap().get("s1").is_none());
    }

    /// A fake `codex` that prints `transcript` and then exits with `code`,
    /// the shape of a CLI that died mid command.
    fn fake_codex_exiting(dir: &std::path::Path, transcript: &str, code: i32) -> PathBuf {
        let out = dir.join("out.ndjson");
        std::fs::write(&out, transcript).unwrap();
        if cfg!(windows) {
            let script = dir.join("fake_codex_exit.bat");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\nfindstr \"^\" > nul\r\ntype \"{}\"\r\nexit {code}\r\n",
                    out.display()
                ),
            )
            .unwrap();
            script
        } else {
            let script = dir.join("fake_codex_exit.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\ncat > /dev/null\ncat \"{}\"\nexit {code}\n",
                    out.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                settle(&script);
            }
            script
        }
    }

    /// The one result a call opened on `item.started` may take when its
    /// `item.completed` never comes: an error, under the same id, with no
    /// exit code (no process finished), so the card it opened closes.
    fn assert_closed_once_as_error(seen: &[(String, Value)]) {
        assert_eq!(seen.len(), 2, "one call, one closing result: {seen:?}");
        assert_eq!(
            (seen[0].0.as_str(), &seen[0].1["id"]),
            ("call", &json!("item_1"))
        );
        let (kind, result) = &seen[1];
        assert_eq!((kind.as_str(), &result["id"]), ("result", &json!("item_1")));
        assert_eq!(result["is_error"], true, "{result}");
        assert!(
            result.get("exit_code").is_none(),
            "no process ended: {result}"
        );
        let content = result["content"].to_string();
        assert!(
            !content.is_empty() && content != "null",
            "says why: {result}"
        );
    }

    /// The call went out on `item.started`, and
    /// when codex died before `item.completed` nothing ever closed it, so
    /// the card ticked forever. The crash path (codex stopped with no turn
    /// event) still closes every started id before it returns, and both the
    /// card's reason and the turn's error name the exit code in words, never
    /// `ExitStatus`'s doubled `exited exit status: 3`.
    #[test]
    fn a_started_item_is_closed_as_failed_when_codex_dies_before_it_completes() {
        let dir = scratch("dead-mid-command");
        let bin = fake_codex_exiting(&dir, STARTED, 3);
        let p = CodexProvider::new(bin.display().to_string(), dir);
        let mut seen = Vec::new();
        let err = p
            .stream(&user_req("build", "s-dead"), &mut |ev| {
                if let StreamEvent::Delegated { item, data } = ev {
                    seen.push((item, data));
                }
            })
            .expect_err("a dead codex is still an error for the turn");
        assert_closed_once_as_error(&seen);
        assert_eq!(
            seen[1].1["content"],
            "Codex stopped before this item completed (exit code 3)"
        );
        assert_eq!(seen[1].1["closed"], "exited", "{seen:?}");
        assert!(
            err.to_string()
                .starts_with("Codex stopped before the turn finished (exit code 3)"),
            "{err}"
        );
    }

    /// The same on the path that returns `Ok`: a `turn.completed` (or a
    /// clean EOF) that arrives while an item is still started closes it
    /// too, before the usage and stop go out.
    #[test]
    fn a_started_item_is_closed_as_failed_when_the_turn_ends_without_it() {
        let dir = scratch("ended-mid-command");
        let transcript = format!("{STARTED}{{\"type\":\"turn.completed\",\"usage\":{{}}}}\n");
        let bin = fake_codex(&dir, &transcript);
        let p = CodexProvider::new(bin.display().to_string(), dir);
        let mut seen = Vec::new();
        let mut order = Vec::new();
        p.stream(&user_req("build", "s-ended"), &mut |ev| match ev {
            StreamEvent::Delegated { item, data } => {
                order.push(item.clone());
                seen.push((item, data));
            }
            StreamEvent::Usage(_) => order.push("usage".into()),
            StreamEvent::Stop(_) => order.push("stop".into()),
            _ => {}
        })
        .unwrap();
        assert_closed_once_as_error(&seen);
        assert_eq!(order, vec!["call", "result", "usage", "stop"]);
    }

    /// A deleted session (`forget_session`) resumes no thread afterwards.
    #[test]
    fn forget_session_drops_the_thread_id() {
        let dir = scratch("forget");
        let bin = fake_codex(
            &dir,
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-9\"}\n{\"type\":\"turn.completed\"}\n",
        );
        let p = CodexProvider::new(bin.display().to_string(), dir);
        let req = user_req("hi", "codex-forget-s1");
        p.stream(&req, &mut |_| {}).unwrap();
        assert_eq!(p.resume_id(&req).as_deref(), Some("thread-9"));
        p.forget_session("codex-forget-s1");
        assert_eq!(p.resume_id(&req), None);
        assert!(
            p.stream(&req, &mut |_| {}).is_err(),
            "a deleted session runs no more turns"
        );
    }

    /// A session deleted while `codex exec` runs is killed at once rather
    /// than left to spend the plan on a turn nobody will read, and its
    /// thread id is not kept.
    #[test]
    fn forget_session_kills_a_running_codex_and_keeps_no_thread_id() {
        let (p, req, _) = kill_mid_run("forget-live", Some("codex-live-s1"), |p| {
            p.forget_session("codex-live-s1")
        });
        assert_eq!(p.resume_id(&req), None);
    }

    /// A kill is one more exit path. The
    /// command codex had started when its session was deleted, or the
    /// server shut down, closes as failed under its id rather than
    /// ticking on a card nobody can settle.
    #[test]
    fn a_started_item_is_closed_as_failed_when_codex_is_killed_mid_command() {
        let (_, _, seen) = kill_mid_run("killed-mid-command", Some("codex-killed-s1"), |p| {
            p.forget_session("codex-killed-s1")
        });
        assert_closed_once_as_error(&seen);
        assert_eq!(seen[1].1["content"], "aborted", "{seen:?}");
        assert_eq!(seen[1].1["closed"], "aborted", "{seen:?}");
        let (_, _, seen) = kill_mid_run("shutdown-mid-command", None, |p| p.shutdown());
        assert_closed_once_as_error(&seen);
        assert_eq!(seen[1].1["content"], "aborted", "{seen:?}");
        assert_eq!(seen[1].1["closed"], "aborted", "{seen:?}");
    }

    /// `Provider::shutdown` on a `codex exec` started by a `Request` with
    /// no `cache_key` (`omnix bench`, `compact::own_summarize`): the CLI is
    /// in its own process group, so only a tracked pid can end it. Every
    /// spawned CLI is tracked, keyed or not.
    #[test]
    fn shutdown_kills_a_running_codex_started_with_no_cache_key() {
        let (p, _, _) = kill_mid_run("shutdown-keyless", None, |p| p.shutdown());
        let mut req = user_req("again", "unused");
        req.cache_key = None;
        // Refused as a shutdown, never as a deleted session.
        let err = p.stream(&req, &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "omnix is shutting down");
    }

    /// Starts a fake `codex exec` that starts a command and hangs, runs
    /// `kill` once it is up, and asserts the run ends early. `key` is the
    /// request's `cache_key`; the delegated events the run sent come back.
    fn kill_mid_run(
        tag: &str,
        key: Option<&str>,
        kill: impl FnOnce(&CodexProvider),
    ) -> (std::sync::Arc<CodexProvider>, Request, Vec<(String, Value)>) {
        let (p, req, seen, _) = slow_run(tag, key, None, kill);
        (p, req, seen)
    }

    /// [`kill_mid_run`] on a provider watched by `stall`, also returning
    /// the run's error.
    fn slow_run(
        tag: &str,
        key: Option<&str>,
        stall: Option<Stall>,
        kill: impl FnOnce(&CodexProvider),
    ) -> (
        std::sync::Arc<CodexProvider>,
        Request,
        Vec<(String, Value)>,
        anyhow::Error,
    ) {
        let dir = scratch(tag);
        let started = dir.join("started");
        let line = "{\"type\":\"thread.started\",\"thread_id\":\"late\"}";
        let item = STARTED.trim();
        let bin = if cfg!(windows) {
            let script = dir.join("slow_codex.bat");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\necho {line}\r\necho {item}\r\necho x> \"{}\"\r\nping -n 30 127.0.0.1 >nul\r\n",
                    started.display()
                ),
            )
            .unwrap();
            script
        } else {
            let script = dir.join("slow_codex.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -n \"$OMNIX_SETTLE\" ] && exit 0\ncat > /dev/null\necho '{line}'\necho '{item}'\necho x > '{}'\nexec sleep 30\n",
                    started.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                settle(&script);
            }
            script
        };
        let mut p = CodexProvider::new(bin.display().to_string(), dir);
        if let Some(stall) = stall {
            p = p.with_stall(stall);
        }
        let p = std::sync::Arc::new(p);
        let mut req = user_req("hang", "unused");
        req.cache_key = key.map(str::to_string);
        // Killed only once the item is open: under load the reader can lag
        // the script's `started` file, and a kill before it read
        // item.started leaves no call to close.
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = {
            let (p, req, opened) = (p.clone(), req.clone(), opened.clone());
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let out = p.stream(&req, &mut |ev| {
                    if let StreamEvent::Delegated { item, data } = ev {
                        if item == "call" {
                            opened.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        seen.push((item, data));
                    }
                });
                (out, seen)
            })
        };
        let start = std::time::Instant::now();
        while !started.exists() || !opened.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(start.elapsed().as_secs() < 10, "codex never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        kill(&p);
        let (out, seen) = runner.join().unwrap();
        let Err(error) = out else {
            panic!("a killed run is not a finished turn");
        };
        assert!(
            start.elapsed().as_secs() < 20,
            "codex ran on after the kill"
        );
        (p, req, seen, error)
    }

    /// A `codex exec` silent past the watchdog's
    /// `kill` is killed, its started item closes as aborted, and the turn
    /// fails saying why, after one warning.
    #[test]
    fn a_codex_silent_past_the_stall_kill_is_stopped_and_says_so() {
        let warned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = warned.clone();
        let stall = Stall {
            warn: std::time::Duration::from_secs(1),
            kill: Some(std::time::Duration::from_secs(2)),
            on_stall: std::sync::Arc::new(move |_, _| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            paused: None,
        };
        let (_, _, seen, error) =
            slow_run("stall-kill", Some("codex-stall-s1"), Some(stall), |_| {});
        assert_eq!(
            error.to_string(),
            "the CLI went silent for 2s and was stopped"
        );
        assert_eq!(warned.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_closed_once_as_error(&seen);
        assert_eq!(seen[1].1["closed"], "aborted", "{seen:?}");
    }
}
