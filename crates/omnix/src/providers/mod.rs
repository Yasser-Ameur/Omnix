//! One provider, one `complete`. Retry lives here once, shared by all three
//! wire formats: honour `retry-after` when the server gives one, else back
//! off 1, 2, 4, 8, 16 seconds with jitter, four attempts total, on a 5xx or a
//! connection error. A 429 is never retried inside the provider: the router
//! decides whether to cool the provider down and try the next candidate, so
//! a rate limit is not paid for twice.

pub mod anthropic;
pub mod catalog;
mod chat;
pub mod claude_code;
pub mod codex;
pub mod deepseek;
pub mod limits;
pub mod local;
pub mod openai;
pub mod sse;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::model::{Block, Message, Request, Response, StreamEvent};

/// Lets a caller holding a `&dyn Provider` (the router's shared provider
/// map, `registry::build`'s return type) recover the concrete type
/// underneath: `apps/omnix/src/turn.rs` needs this to reach
/// `ClaudeCodeProvider::configure_session` before a turn runs, since the
/// provider map is built once at server start and shared across every
/// session, but the `claude` CLI must run in each session's own directory
/// under that session's own permission mode. Blanket-implemented for every
/// `'static` type, so `AnthropicProvider`, `OpenAiProvider` and
/// `LocalProvider` satisfy `Provider`'s supertrait with no change of their
/// own.
pub trait AsAny: 'static {
    fn as_any(&self) -> &dyn std::any::Any;
}

impl<T: 'static> AsAny for T {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub trait Provider: Send + Sync + AsAny {
    fn id(&self) -> &str;
    fn complete(&self, req: &Request) -> Result<Response>;

    /// Streams `req`, calling `sink` with each event as it arrives, and
    /// returns the same `Response` a call to `complete` would have built (so
    /// the log and the router never see a different shape depending on
    /// whether a sink was given). The default has nothing to stream: it
    /// calls `complete` and replays the finished message as one `Text`
    /// and/or `ToolUse` sequence followed by `Usage` and `Stop`, so a caller
    /// that always wires a sink still gets a coherent event sequence from a
    /// provider that has not implemented real streaming.
    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        let resp = self.complete(req)?;
        for block in &resp.message.content {
            match block {
                Block::Text { text } => sink(StreamEvent::TextDelta(text.clone())),
                Block::ToolUse { id, name, input } => sink(StreamEvent::ToolUse {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                }),
                Block::Reasoning { raw } => sink(StreamEvent::Reasoning(raw.clone())),
                Block::ToolResult { .. } | Block::Image { .. } => {}
            }
        }
        sink(StreamEvent::Usage(resp.usage));
        sink(StreamEvent::Stop(resp.stop.clone()));
        Ok(resp)
    }

    /// Asks the vendor to compact `req`'s messages server side
    /// (`docs/omnix.md` 4.7, Anthropic's `compact-2026-09-04` beta): `Ok(None)`
    /// is the default for every provider with no such call of its own
    /// (OpenAI, local), so `run.rs` falls back to Omnix's own summariser
    /// (`crate::compact::own_summarize`) without either of those two
    /// providers needing a change for this row to exist.
    fn compact(&self, _req: &Request) -> Result<Option<crate::compact::CompactionResult>> {
        Ok(None)
    }

    /// Drops what this provider keeps for a deleted session (`DELETE
    /// /sessions/{id}`), keyed by `Request::cache_key`, and ends its run if
    /// one is in flight. Only a subscription transport keeps anything (a
    /// resume id, a running CLI whose whole run is one loop step); a wire
    /// provider holds nothing per session.
    fn forget_session(&self, _cache_key: &str) {}

    /// Kills every run this provider has in flight, for good: the process
    /// is exiting. A subscription transport's CLI sits in its own process
    /// group (`process::own_group`), out of reach of the terminal's Ctrl+C,
    /// so without this it would run on, detached, on the user's plan.
    fn shutdown(&self) {}
}

/// `messages` with every `Reasoning` block another vendor wrote dropped,
/// and a message left with no block dropped too: a block is this
/// provider's when its opaque `raw` carries one of the `own` types
/// (`anthropic`'s `thinking`, `redacted_thinking` and `compaction`,
/// `openai`'s `reasoning`, `deepseek`'s `deepseek_reasoning`). A route that
/// fell over mid session would otherwise send one vendor's reasoning to
/// another, which refuses the request.
pub(crate) fn own_reasoning(messages: &[Message], own: &[&str]) -> Vec<Message> {
    messages
        .iter()
        .map(|m| Message {
            role: m.role,
            content: m
                .content
                .iter()
                .filter(|b| match b {
                    Block::Reasoning { raw } => {
                        raw["type"].as_str().is_some_and(|t| own.contains(&t))
                    }
                    _ => true,
                })
                .cloned()
                .collect(),
        })
        .filter(|m| !m.content.is_empty())
        .collect()
}

/// What a provider found that the router or the loop acts on by kind,
/// never by reading an error's text: a 429 (the router's to cool down and
/// switch on), a 5xx that outlasted every retry, a spent plan or quota, a
/// request too long for the model's window (the loop's to compact and
/// retry, `docs/omnix.md` 4.7), or a Stop that cut a wait short. A 429
/// keeps the rate-limit headers it carried (`capture_rate_limits`), which
/// the router logs as a `rate_limit` item (`limits::from_headers`).
#[derive(Debug)]
pub enum ProviderError {
    RateLimited {
        retry_after: Option<Duration>,
        headers: Option<Value>,
    },
    ServerError {
        status: u16,
        body: String,
    },
    /// The account's quota or credit is spent (OpenAI's `insufficient_quota`,
    /// Anthropic's credit balance or usage limit): a ceiling until
    /// `resets_at` (unix seconds) when the vendor named one.
    UsageLimit {
        resets_at: Option<i64>,
        message: String,
    },
    /// The request does not fit the model's context window (Anthropic's
    /// `prompt is too long`, OpenAI's `context_length_exceeded`).
    ContextOverflow {
        message: String,
    },
    /// A 400 naming a content block the vendor does not read (Anthropic's
    /// `does not match any of the expected tags`, an unknown or unsupported
    /// content type): the request was shaped for another vendor, so the
    /// router tries the next candidate rather than ending the turn.
    UnreadBlock {
        message: String,
    },
    /// The run's Stop flag was set while this provider waited
    /// (`with_cancel`).
    Cancelled,
    /// A subscription CLI (`claude`, `codex`) reported its own failure:
    /// an error result, a failed turn, or an exit other than 0 with no
    /// result. Never the model's reply, and never a
    /// reason to fail over: the turn ends on it. `kind` is `auth`,
    /// `rate_limit` or `cli` (`cli_error`); an `auth` message carries the
    /// fix on a second line. `usage` is what the failed run spent and
    /// `reply` the blocks it produced before failing, which the loop still
    /// counts and logs.
    Cli {
        kind: &'static str,
        message: String,
        usage: crate::model::Usage,
        reply: Vec<Block>,
        /// `Some` when the failure is the CLI's plan
        /// limit after its run already took a tool step, with
        /// the reset it named when any: the router parks the provider for
        /// it, as for a `UsageLimit`, but still ends the turn on this
        /// error, since trying the next candidate would run that work
        /// again. A limit hit before any tool step is a `UsageLimit`.
        plan_limit: Option<Option<i64>>,
    },
}

/// The typed error for a CLI's own failure `text`, its kind read from
/// `said` (the first line of the CLI's own message and its subtype, never
/// a listed error's file path): `auth` when it names authentication, a
/// login or OAuth (the message then gains the fix line, `run <cli> login
/// in a terminal, then send again`), `rate_limit` when it names a limit,
/// else `cli`. A word holding a path separator or a file extension
/// (`login.ts`) is not read.
pub fn cli_error(cli: &str, text: &str, said: &str) -> ProviderError {
    let text = text.trim();
    let first = said.lines().next().unwrap_or("");
    let lower = first
        .split_whitespace()
        .filter(|w| !is_path_word(w))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let kind = if ["authenticat", "login", "log in", "logged in", "oauth"]
        .iter()
        .any(|w| lower.contains(w))
    {
        "auth"
    } else if lower.contains("limit") {
        "rate_limit"
    } else {
        "cli"
    };
    let message = if kind == "auth" {
        format!("{text}\nrun {cli} login in a terminal, then send again")
    } else {
        text.to_string()
    };
    ProviderError::Cli {
        kind,
        message,
        usage: crate::model::Usage::default(),
        reply: Vec::new(),
        plan_limit: None,
    }
}

impl ProviderError {
    /// A `Cli` error carrying what its run spent and replied before it
    /// failed; any other error unchanged.
    pub fn spent(mut self, spent: crate::model::Usage, blocks: Vec<Block>) -> Self {
        if let ProviderError::Cli { usage, reply, .. } = &mut self {
            *usage = spent;
            *reply = blocks;
        }
        self
    }

    /// A `Cli` error marked as the CLI's plan limit, `resets_at` the reset
    /// it named (`plan_limit`); any other error unchanged.
    pub fn plan_limited(mut self, resets_at: Option<i64>) -> Self {
        if let ProviderError::Cli { plan_limit, .. } = &mut self {
            *plan_limit = Some(resets_at);
        }
        self
    }
}

/// A word naming a file: it holds a path separator, or a dot between two
/// letters or digits (`login.ts`, not a sentence's closing `expired.`).
fn is_path_word(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    word.contains('/')
        || word.contains('\\')
        || word
            .as_bytes()
            .windows(3)
            .any(|w| w[0].is_ascii_alphanumeric() && w[1] == b'.' && w[2].is_ascii_alphanumeric())
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::RateLimited { .. } => write!(f, "rate limited (429)"),
            ProviderError::ServerError { status, body } => {
                write!(f, "server error {status} after retries: {body}")
            }
            ProviderError::UsageLimit { message, .. } => {
                write!(f, "usage limit reached: {message}")
            }
            ProviderError::ContextOverflow { message } | ProviderError::UnreadBlock { message } => {
                write!(f, "{message}")
            }
            ProviderError::Cancelled => write!(f, "aborted"),
            ProviderError::Cli { message, .. } => write!(f, "{message}"),
        }
    }
}

/// The typed error for a vendor's non-success answer, read once here for
/// every HTTP provider so nothing downstream matches on text: an overflow
/// or a spent quota by the codes and words the two vendors document, any
/// other status as the plain `<vendor> responded <status>: <body>`.
pub fn status_error(
    vendor: &str,
    status: reqwest::StatusCode,
    raw: &Value,
    headers: &reqwest::header::HeaderMap,
) -> anyhow::Error {
    let body = raw.to_string();
    let lower = body.to_lowercase();
    let message = format!("{vendor} responded {status}: {body}");
    if lower.contains("prompt is too long") || lower.contains("context_length_exceeded") {
        return ProviderError::ContextOverflow { message }.into();
    }
    if status == reqwest::StatusCode::BAD_REQUEST && is_unread_block(&lower) {
        return ProviderError::UnreadBlock { message }.into();
    }
    if is_usage_limit(&lower) {
        return ProviderError::UsageLimit {
            resets_at: resets_at(headers),
            message,
        }
        .into();
    }
    anyhow::anyhow!(message)
}

/// When a spent limit lifts, unix seconds, read off the response the way
/// a 429's `rate_limit` item is (`limits::from_headers`): the window's own
/// reset (`anthropic-ratelimit-*-reset`, `x-ratelimit-reset-*`), else
/// `retry-after`. `None` when the vendor named neither.
fn resets_at(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let captured = capture_rate_limits(headers, "x-ratelimit-")
        .or_else(|| capture_rate_limits(headers, "anthropic-ratelimit-"));
    let retry = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs);
    if captured.is_none() && retry.is_none() {
        return None;
    }
    limits::from_headers(captured.as_ref(), retry, true)?["resets_at"].as_i64()
}

/// A 400 body naming a content block or input type the vendor does not
/// read.
fn is_unread_block(lower_body: &str) -> bool {
    lower_body.contains("does not match any of the expected tags")
        || lower_body.contains("unknown content block")
        || lower_body.contains("unsupported content type")
        || lower_body.contains("unknown variant")
        || (lower_body.contains("invalid_value") && lower_body.contains(".type"))
}

fn is_usage_limit(lower_body: &str) -> bool {
    lower_body.contains("insufficient_quota")
        || lower_body.contains("credit balance is too low")
        || lower_body.contains("api usage limits")
}

thread_local! {
    static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with `flag` as this thread's Stop flag: a provider's retry
/// sleep gives up with `ProviderError::Cancelled` within `CANCEL_POLL` of
/// it being set, and an open stream whose reply began (`sse::read_events`)
/// ends as a clean end within about 100 ms, the words that arrived kept as
/// the reply. A
/// thread local for `model::CallSite`'s reason: the flag lives on the run's
/// `Limits`, and every provider and router call between would have to
/// carry it.
pub fn with_cancel<R>(flag: Option<Arc<AtomicBool>>, f: impl FnOnce() -> R) -> R {
    // Restored on drop, so a panic inside `f` leaves no flag behind.
    struct Restore(Option<Option<Arc<AtomicBool>>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take().flatten();
            CANCEL.with(|c| *c.borrow_mut() = previous);
        }
    }
    let _restore = Restore(Some(CANCEL.with(|c| c.replace(flag))));
    f()
}

thread_local! {
    static NO_TOOL_CALLS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with every request asking for a reply that calls no tool
/// (`tool_choice` `none` on all three wire shapes), the tools still offered
/// so a history holding tool calls stays valid: the loop's wrap-up at the
/// step ceiling. A thread local for `with_cancel`'s reason, and so no
/// `Request` literal in a sibling crate changes.
pub fn without_tool_calls<R>(f: impl FnOnce() -> R) -> R {
    // Restored on drop, so a panic inside `f` leaves no flag behind.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            NO_TOOL_CALLS.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(NO_TOOL_CALLS.with(|c| c.replace(true)));
    f()
}

/// Whether this thread's requests ask for no tool call (`without_tool_calls`).
pub fn tool_calls_withheld() -> bool {
    NO_TOOL_CALLS.with(|c| c.get())
}

/// This thread's Stop flag itself (`with_cancel`), for a transport that
/// hands it to the watcher which kills its CLI (`process::LiveRuns::start`).
pub fn cancel_flag() -> Option<Arc<AtomicBool>> {
    CANCEL.with(|c| c.borrow().clone())
}

/// What a resumed CLI call is sent (`claude_code`'s `--resume`, `codex`'s
/// `exec resume`): the CLI already holds every earlier turn, so re-sending
/// the transcript above the last text would just double it. When the
/// person's text is the newest message it goes alone, through `render`.
/// When it is not (the log ends on a step, or on the results that closed
/// the calls a Stop or the usage guard cut), nothing new was said:
/// re-posting the text would be a second instruction, and a side effect the
/// CLI already did (a file write, a commit) could run twice, so the CLI is
/// told to carry on instead ([`GUARD_CONTINUE`]).
pub fn resume_prompt(messages: &[Message], render: fn(&[Block]) -> String) -> String {
    let Some(last) = messages.last() else {
        return String::new();
    };
    let said = last.role == crate::model::Role::User
        && last.content.iter().any(|b| {
            !matches!(b, Block::ToolResult { .. })
                && !matches!(b, Block::Text { text } if text.starts_with("<system-reminder>"))
        });
    if said {
        render(&last.content)
    } else {
        GUARD_CONTINUE.to_string()
    }
}

/// The server's own words for a run the usage guard paused and the person
/// let go on; never the person's text. `turn.rs` appends it as the newest
/// message of a guard resume whose log ends on the person's text.
pub const GUARD_CONTINUE: &str = "The usage guard paused this run and the person has let it continue. Everything you already did stands, including the results of any call it cut short. Do not repeat a step that finished. Carry on from where you stopped.";

/// Whether this thread's Stop flag (`with_cancel`) is set.
pub fn cancelled() -> bool {
    CANCEL.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    })
}

/// How often a wait checks the Stop flag.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(25);

/// Sleeps `wait`, cut short by the Stop flag.
fn sleep_or_cancel(wait: Duration) -> Result<()> {
    let until = std::time::Instant::now() + wait;
    loop {
        if cancelled() {
            return Err(ProviderError::Cancelled.into());
        }
        let now = std::time::Instant::now();
        if now >= until {
            return Ok(());
        }
        std::thread::sleep(CANCEL_POLL.min(until - now));
    }
}

impl std::error::Error for ProviderError {}

pub(crate) fn request_timeout(req: &Request) -> Duration {
    Duration::from_secs(if req.timeout_secs == 0 {
        300
    } else {
        req.timeout_secs
    })
}

/// A pseudo-random jitter in `[0, 1000)` ms, with no dependency on a `rand`
/// crate: the low bits of the clock are enough for a retry stagger.
fn jitter_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis() as u64 % 1000)
        .unwrap_or(0)
}

fn retry_after(resp: &reqwest::blocking::Response) -> Option<Duration> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Sends one request built fresh on each attempt (a body can only be read
/// once), retrying a 5xx or a connection error up to four attempts with the
/// documented backoff. A 429 returns immediately as `ProviderError::RateLimited`
/// so the router sees it on the first try.
pub fn retry_send(
    build: impl Fn() -> reqwest::blocking::RequestBuilder,
    timeout: Duration,
) -> Result<reqwest::blocking::Response> {
    let backoff_secs = [1u64, 2, 4, 8];
    let mut last_err: Option<anyhow::Error> = None;
    for (attempt, delay) in backoff_secs.iter().enumerate() {
        match build().timeout(timeout).send() {
            Ok(resp) => {
                let status = resp.status();
                if status.as_u16() == 429 {
                    let headers = capture_rate_limits(resp.headers(), "x-ratelimit-")
                        .or_else(|| capture_rate_limits(resp.headers(), "anthropic-ratelimit-"));
                    let retry_after = retry_after(&resp);
                    let resets_at = resets_at(resp.headers());
                    let body = resp.text().unwrap_or_default();
                    if is_usage_limit(&body.to_lowercase()) {
                        return Err(ProviderError::UsageLimit {
                            resets_at,
                            message: format!("{status}: {body}"),
                        }
                        .into());
                    }
                    return Err(ProviderError::RateLimited {
                        retry_after,
                        headers,
                    }
                    .into());
                }
                if status.is_server_error() {
                    let wait = retry_after(&resp).unwrap_or_else(|| {
                        Duration::from_secs(*delay) + Duration::from_millis(jitter_ms())
                    });
                    let body = resp.text().unwrap_or_default();
                    if attempt + 1 == backoff_secs.len() {
                        return Err(ProviderError::ServerError {
                            status: status.as_u16(),
                            body,
                        }
                        .into());
                    }
                    last_err = Some(
                        ProviderError::ServerError {
                            status: status.as_u16(),
                            body,
                        }
                        .into(),
                    );
                    sleep_or_cancel(wait)?;
                    continue;
                }
                return Ok(resp);
            }
            Err(e) => {
                if attempt + 1 == backoff_secs.len() {
                    return Err(anyhow::anyhow!("connection error after retries: {e}"));
                }
                last_err = Some(e.into());
                sleep_or_cancel(Duration::from_secs(*delay) + Duration::from_millis(jitter_ms()))?;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("retry loop exited with no attempt made")))
}

pub(crate) use request_timeout as timeout_for;

/// Every response header whose name starts with `prefix` (case-sensitive:
/// vendors send theirs lower case, and a header name comparison this crate
/// gets wrong is better surfaced as "not captured" than as a silent
/// case-insensitive guess), as a JSON object of header name to value. `None`
/// when nothing matched, so a provider with no rate-limit headers this run
/// (a mock, a vendor that omitted them) never reports an empty-but-present
/// snapshot. Shared by all three API providers: only the prefix differs
/// (`anthropic-ratelimit-` on Anthropic, `x-ratelimit-` on OpenAI and any
/// OpenAI-compatible local server), so one function is the whole feature
/// rather than three copies of a header loop.
pub fn capture_rate_limits(headers: &reqwest::header::HeaderMap, prefix: &str) -> Option<Value> {
    let mut map = serde_json::Map::new();
    for (name, value) in headers.iter() {
        if let Ok(v) = value.to_str()
            && name.as_str().starts_with(prefix)
        {
            map.insert(name.as_str().to_string(), json!(v));
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// How a delegated CLI's process ended, in words a card can show:
/// `ExitStatus`'s own Display reads `exit status: 3` on unix and `exit code:
/// 3` on Windows.
fn exit_words(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "killed by a signal".to_string(),
    }
}

/// The `(closed, reason)` pair a delegated CLI's open call closes with
/// once the CLI ends (`docs/omnix.md` 4.10, `tool.result`): `aborted` when Omnix
/// killed it, `exited` when it exited first, `lost` when it could no
/// longer be waited on. `cli` names the CLI and `pending` what never
/// happened (`this item completed`).
fn close_reason(
    status: &std::io::Result<std::process::ExitStatus>,
    killed: bool,
    cli: &str,
    pending: &str,
) -> (&'static str, String) {
    match status {
        _ if killed => ("aborted", "aborted".to_string()),
        Ok(status) if status.success() => {
            ("exited", format!("{cli} ended the turn before {pending}"))
        }
        Ok(status) => (
            "exited",
            format!("{cli} stopped before {pending} ({})", exit_words(status)),
        ),
        Err(e) => ("lost", format!("{cli} was lost before {pending}: {e}")),
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::capture_rate_limits;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn only_headers_with_the_prefix_are_captured() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-requests-limit",
            HeaderValue::from_static("1000"),
        );
        headers.insert(
            "anthropic-ratelimit-tokens-remaining",
            HeaderValue::from_static("500"),
        );
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let captured = capture_rate_limits(&headers, "anthropic-ratelimit-").unwrap();
        assert_eq!(captured["anthropic-ratelimit-requests-limit"], "1000");
        assert_eq!(captured["anthropic-ratelimit-tokens-remaining"], "500");
        assert!(captured.get("content-type").is_none());
    }

    #[test]
    fn no_matching_header_is_none_not_an_empty_object() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        assert!(capture_rate_limits(&headers, "x-ratelimit-").is_none());
    }
}

#[cfg(test)]
mod typed_error_tests {
    use super::*;
    use httpmock::MockServer;

    #[test]
    fn a_cli_error_reads_auth_limit_or_cli_from_its_text() {
        for (text, kind) in [
            ("Failed to authenticate: OAuth session expired", "auth"),
            ("Invalid API key · Please run /login", "auth"),
            ("Not logged in", "auth"),
            ("You've hit your session limit", "rate_limit"),
            ("tool crashed", "cli"),
            ("tool crashed\nthen the login expired", "cli"),
            ("src/login.ts: unexpected token", "cli"),
            ("login.ts failed to parse", "cli"),
        ] {
            match cli_error("claude", text, text) {
                ProviderError::Cli {
                    kind: got, message, ..
                } => {
                    assert_eq!(got, kind, "{text}");
                    assert_eq!(
                        message.ends_with("run claude login in a terminal, then send again"),
                        kind == "auth",
                        "{message}"
                    );
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn each_provider_keeps_its_own_reasoning_and_drops_another_vendors() {
        let msgs = vec![
            Message {
                role: crate::model::Role::Assistant,
                content: vec![
                    Block::Reasoning {
                        raw: json!({"type": "thinking", "signature": "s"}),
                    },
                    Block::Reasoning {
                        raw: json!({"type": "deepseek_reasoning", "reasoning_content": "r"}),
                    },
                    Block::Reasoning {
                        raw: json!({"type": "reasoning", "encrypted_content": "e"}),
                    },
                    Block::Text { text: "t".into() },
                ],
            },
            Message {
                role: crate::model::Role::Assistant,
                content: vec![Block::Reasoning {
                    raw: json!({"type": "reasoning"}),
                }],
            },
        ];
        let kinds = |own: &[&str]| -> Vec<Vec<String>> {
            own_reasoning(&msgs, own)
                .iter()
                .map(|m| {
                    m.content
                        .iter()
                        .map(|b| match b {
                            Block::Reasoning { raw } => raw["type"].as_str().unwrap().to_string(),
                            _ => "text".into(),
                        })
                        .collect()
                })
                .collect()
        };
        assert_eq!(
            kinds(&["thinking", "redacted_thinking", "compaction"]),
            [vec!["thinking", "text"]]
        );
        assert_eq!(
            kinds(&["deepseek_reasoning"]),
            [vec!["deepseek_reasoning", "text"]]
        );
        assert_eq!(
            kinds(&["reasoning"]),
            [vec!["reasoning", "text"], vec!["reasoning"]],
            "openai keeps its own, a message of reasoning alone included"
        );
        assert_eq!(
            kinds(&[]),
            [vec!["text"]],
            "local keeps none and drops the emptied message"
        );
    }

    #[test]
    fn an_overflow_is_a_typed_context_overflow_in_either_vendor_shape() {
        let anthropic = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 220000 tokens > 200000 maximum"}});
        let openai = json!({"error": {"code": "context_length_exceeded", "message": "too long"}});
        for (vendor, body) in [("anthropic", anthropic), ("openai", openai)] {
            let e = status_error(
                vendor,
                reqwest::StatusCode::BAD_REQUEST,
                &body,
                &reqwest::header::HeaderMap::new(),
            );
            assert!(
                matches!(
                    e.downcast_ref::<ProviderError>(),
                    Some(ProviderError::ContextOverflow { .. })
                ),
                "{e}"
            );
        }
        let plain = status_error(
            "anthropic",
            reqwest::StatusCode::BAD_REQUEST,
            &json!({"error": {"message": "bad tool schema"}}),
            &reqwest::header::HeaderMap::new(),
        );
        assert!(plain.downcast_ref::<ProviderError>().is_none());
        assert!(plain.to_string().starts_with("anthropic responded 400"));
    }

    #[test]
    fn a_spent_quota_is_a_usage_limit_not_a_rate_limit() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/x");
            then.status(429)
                .json_body(json!({"error": {"code": "insufficient_quota", "message": "You exceeded your current quota"}}));
        });
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/x", server.base_url());
        let e = retry_send(|| client.post(&url), Duration::from_secs(5)).unwrap_err();
        assert!(
            matches!(
                e.downcast_ref::<ProviderError>(),
                Some(ProviderError::UsageLimit { .. })
            ),
            "{e}"
        );
        let credit = status_error(
            "anthropic",
            reqwest::StatusCode::BAD_REQUEST,
            &json!({"error": {"message": "Your credit balance is too low to access the Anthropic API."}}),
            &reqwest::header::HeaderMap::new(),
        );
        assert!(matches!(
            credit.downcast_ref::<ProviderError>(),
            Some(ProviderError::UsageLimit { .. })
        ));
    }

    fn resets_in(e: &anyhow::Error) -> i64 {
        match e.downcast_ref::<ProviderError>() {
            Some(ProviderError::UsageLimit {
                resets_at: Some(at),
                ..
            }) => at - limits::now_secs(),
            other => panic!("expected a usage limit with a reset, got {other:?}"),
        }
    }

    #[test]
    fn a_usage_limit_reads_its_reset_from_the_vendors_headers() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/x");
            then.status(429)
                .header("x-ratelimit-limit-requests", "100")
                .header("x-ratelimit-remaining-requests", "0")
                .header("x-ratelimit-reset-requests", "30s")
                .json_body(json!({"error": {"code": "insufficient_quota"}}));
        });
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/x", server.base_url());
        let e = retry_send(|| client.post(&url), Duration::from_secs(5)).unwrap_err();
        assert!((29..=31).contains(&resets_in(&e)), "{e:?}");

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "120".parse().unwrap());
        let credit = status_error(
            "anthropic",
            reqwest::StatusCode::BAD_REQUEST,
            &json!({"error": {"message": "You have reached your specified API usage limits."}}),
            &headers,
        );
        assert!((119..=121).contains(&resets_in(&credit)));
    }

    #[test]
    fn a_stop_during_a_ten_second_backoff_returns_within_200_ms() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/x");
            then.status(503).header("retry-after", "10").body("busy");
        });
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/x", server.base_url());
        let flag = Arc::new(AtomicBool::new(false));
        let stopped_at = Arc::new(std::sync::Mutex::new(None));
        let (f, at) = (flag.clone(), stopped_at.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            *at.lock().unwrap() = Some(std::time::Instant::now());
            f.store(true, Ordering::Relaxed);
        });
        let e = with_cancel(Some(flag), || {
            retry_send(|| client.post(&url), Duration::from_secs(5))
        })
        .unwrap_err();
        let returned = std::time::Instant::now();
        assert!(
            matches!(
                e.downcast_ref::<ProviderError>(),
                Some(ProviderError::Cancelled)
            ),
            "{e}"
        );
        let stopped = stopped_at.lock().unwrap().expect("the stop was set");
        assert!(
            returned.duration_since(stopped) < Duration::from_millis(200),
            "returned {:?} after the stop",
            returned.duration_since(stopped)
        );
    }

    #[test]
    fn a_stop_ends_an_open_stream_within_200_ms() {
        use std::io::{Read, Write};
        // A server that sends one event, then holds the stream open.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {}\n\n",
                );
                std::thread::sleep(Duration::from_secs(10));
            }
        });
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let stopped_at = Arc::new(std::sync::Mutex::new(None));
        let (f, at) = (flag.clone(), stopped_at.clone());
        let mut events = 0;
        // A stopped stream ends as a clean end, what arrived kept.
        with_cancel(Some(flag), || {
            sse::read_events(resp, |_| {
                events += 1;
                let (f, at) = (f.clone(), at.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    *at.lock().unwrap() = Some(std::time::Instant::now());
                    f.store(true, Ordering::Relaxed);
                });
                Ok(())
            })
        })
        .unwrap();
        let returned = std::time::Instant::now();
        assert_eq!(events, 1);
        let stopped = stopped_at.lock().unwrap().expect("the stop was set");
        assert!(returned.duration_since(stopped) < Duration::from_millis(200));
    }
}
