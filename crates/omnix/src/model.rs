//! Omnix's own message model: one shape every provider translates to and
//! from, so the router, the log and the app never see a vendor's wire
//! format. `Block::Reasoning` is opaque provider data (a thinking block's
//! signature, an OpenAI reasoning item's encrypted content): Omnix never
//! reads inside it, only stores it and sends it back verbatim on the next
//! turn, because only the provider that produced it can make sense of it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Request {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    /// JSON Schema the reply must satisfy; run through `schema::for_anthropic`
    /// or `schema::for_openai` by the provider that sends it.
    pub output_schema: Option<Value>,
    pub effort: Option<String>,
    pub max_output_tokens: Option<u32>,
    /// Tools declared for this turn; empty when the caller wants plain text.
    pub tools: Vec<ToolSpec>,
    /// How long a provider may spend on one non-streaming call, including
    /// its own retries. Zero means the provider's default (300s).
    pub timeout_secs: u64,
    /// The OpenAI `prompt_cache_key`, set per run so a resumed run keeps its
    /// prefix cache; other providers ignore it.
    pub cache_key: Option<String>,
    /// The dollar cap this run may not exceed before its first turn even
    /// starts (`docs/omnix.md` 4.3, `Router::run`'s `Budget`). Zero means no
    /// cap here: the caller already decided one, or none applies. Set by
    /// the app from its per-route `budget_usd`, or by a host program that
    /// embeds the library from its own budget.
    pub max_budget_usd: f64,
    /// The picked candidate's context window in tokens, resolved by
    /// `Router::run` from its price row before dispatch (`docs/omnix.md`
    /// 1b, 4.7). Zero (the default) means unresolved: a provider sees no
    /// budget to compare its own estimate against, so context editing and
    /// compaction both stay off.
    #[serde(default)]
    pub context_window: u64,
    /// The `input_tokens` a provider last actually reported for this run,
    /// carried forward by `run.rs` so the loop's own byte based estimate of
    /// the next request never reads lower than a real count already on
    /// record (Hermes's floor, `context_compressor.py`'s
    /// `_pressure_with_real_floor`). Zero for a run's first turn, when no
    /// real count exists yet.
    #[serde(default)]
    pub last_input_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        content: Value,
        is_error: bool,
    },
    /// Provider-opaque: the full wire block a provider returned (a thinking
    /// block with its signature, a reasoning item with its encrypted
    /// content), stored as-is and replayed as-is.
    Reasoning {
        raw: Value,
    },
    /// An image a user attached to a turn: base64 `data` of `media_type`
    /// (`image/png`, `image/jpeg`, `image/gif` or `image/webp`), each
    /// provider serialising it its own way. `path` is the stored file it was
    /// read from, for a transport that hands its CLI a path rather than the
    /// bytes (`claude_code`); never set on anything a model returns.
    Image {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub strict: bool,
    pub parallel_safe: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub message: Message,
    pub stop: Stop,
    pub usage: Usage,
    /// The provider's raw envelope, kept for the run log and for debugging a
    /// mapping this crate got wrong.
    pub raw: Value,
    /// The rate limit headers a provider's HTTP response carried
    /// (`anthropic-ratelimit-*` on Anthropic, `x-ratelimit-*` on OpenAI and
    /// any OpenAI-compatible local server), one entry per header actually
    /// present, or `None` when the provider has no such headers (a CLI
    /// transport, a mocked response with none set). The raw headers are
    /// kept here; the router reads them into a typed `rate_limit` item with
    /// `providers::limits::from_headers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Stop {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other(String),
}

/// Why a reply stopped on a refusal, when the provider said
/// (Anthropic's `stop_details`): the policy `category` (`cyber`, `bio`,
/// `frontier_llm`, `reasoning_extraction`, `general_harms`, or one this
/// crate does not know yet) and an optional `explanation`. Informational:
/// a refusal is a refusal with or without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopDetails {
    pub category: Option<String>,
    pub explanation: Option<String>,
}

impl Response {
    /// The `stop_details` a refusal carried on `raw`, `None` for every other
    /// stop reason (whatever `raw` holds) and for a refusal that came with
    /// none, a state the vendor documents as valid.
    pub fn stop_details(&self) -> Option<StopDetails> {
        if self.stop != Stop::Other("refusal".into()) {
            return None;
        }
        let details = self.raw.get("stop_details").filter(|d| d.is_object())?;
        let field = |k: &str| details.get(k).and_then(Value::as_str).map(str::to_string);
        Some(StopDetails {
            category: field("category"),
            explanation: field("explanation"),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

/// One event out of `Provider::stream`. A text delta arrives piece by piece;
/// everything else arrives whole, once the provider has finished producing
/// it, the way Codex's own client waits for a complete function call item
/// rather than assembling argument deltas itself (`docs/omnix.md` 4.2, 4.10).
#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    /// A whole reasoning block (a thinking block's signature, a reasoning
    /// item's encrypted content), opaque the same way `Block::Reasoning` is.
    Reasoning(Value),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    Usage(Usage),
    Stop(Stop),
    /// A step the vendor binary took itself (a subscription CLI's own Read,
    /// Edit or Bash use) rather than an Omnix tool call: `item` is `"call"`
    /// or `"result"`, `data` the vendor's own JSON for that step; or
    /// `"steer"`, `data` the `user` item it is logged as (`Steer::item`),
    /// the moment the CLI took a steered message (`Steers`) into its run.
    /// The loop never executes this, only logs it (`docs/omnix.md` 4.10), and a response carrying only these and
    /// no Omnix `ToolUse` block still ends the turn as `Stop::EndTurn`.
    Delegated {
        item: String,
        data: Value,
    },
    /// A rate-limit signal (`providers::limits`): the data of a
    /// `rate_limit` log item. A provider sends it without `provider`; the
    /// router adds the answering candidate's before passing it on, and
    /// sends one itself for a response's headers and for a 429.
    RateLimit(Value),
    /// The router's, never a provider's: a stream failed after some of its
    /// text was sent and the step is retried on the next candidate, so a
    /// client discards the partial text (`reset`, `docs/omnix.md` 4.10).
    Reset,
}

impl Usage {
    /// Adds another turn's usage onto this one, so `run.rs` can keep a
    /// running total across turns without a per-field sum at every call
    /// site.
    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
    }
}

/// What a tool call resolved to, decided entirely by the `ToolHandler`
/// (`docs/omnix.md` 4.4): the loop in `run.rs` never judges a tool call on
/// its own, it only turns the outcome into a tool result. A denied tool is
/// simply not the loop's business why; the handler already named the reason.
#[derive(Debug, Clone)]
pub enum ToolOutcome {
    /// The call succeeded; the value becomes the tool result content, cut at
    /// the run's `output_cap_bytes` if it is long.
    Ok(Value),
    /// The call was refused (a path escape, a hardline command, a ceiling
    /// the automation has not been granted); becomes a tool result with
    /// `is_error: true` carrying the reason.
    Denied(String),
    /// The call needs a decision above what the handler can make on its
    /// own; carries the approval id the caller resumes with. The run parks.
    Proposed(String),
    /// The call failed in a way the loop cannot carry on past mid batch (a
    /// transport dropped, a subprocess died): the run ends immediately as
    /// `RunStatus::Error`, with no tool result logged for this call and
    /// none appended for any call still queued behind it in the same
    /// batch. A `tool.result` a batch already logged for an earlier call
    /// stays on the log, so a resumed run on the same log directory never
    /// repeats it (`run.rs`'s crash test).
    Crashed(String),
}

/// Where the user messages steered into a running turn wait
/// (`apps/omnix`'s `POST /sessions/{id}/steer`) until a model step boundary
/// takes them: `run.rs`'s loop through `RunLog::with_steers`, or the
/// `claude_code` provider writing them into its CLI's stream-json input.
pub trait Steers: Send + Sync {
    /// Every steer waiting, oldest first, each handed out once.
    fn take(&self) -> Vec<Steer>;
    /// Steers taken but never delivered (the CLI ended before it read
    /// them), returned ahead of any newer ones.
    fn put_back(&self, steers: Vec<Steer>);
}

/// One message steered into a running turn and who sent it:
/// the person (`POST /sessions/{id}/steer`) or the session's parent agent
/// (`agent_send`), whose message the `user` item marks `from: "parent"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steer {
    pub text: String,
    pub from_parent: bool,
}

impl Steer {
    /// A message the person sent.
    pub fn user(text: impl Into<String>) -> Steer {
        Steer {
            text: text.into(),
            from_parent: false,
        }
    }

    /// A message the session's parent agent sent.
    pub fn parent(text: impl Into<String>) -> Steer {
        Steer {
            text: text.into(),
            from_parent: true,
        }
    }

    /// The `user` item it is logged as: `{text, steer: true}` and its
    /// [`Steer::marks`].
    pub fn item(&self) -> Value {
        let mut item = serde_json::json!({"text": self.text, "steer": true});
        if let Value::Object(marks) = self.marks() {
            item.as_object_mut().expect("an object").extend(marks);
        }
        item
    }

    /// Who sent it, as the fields its `user` item carries beyond its text:
    /// `{from: "parent"}` for a parent's, null for the person's. The one
    /// home of that rule: a steer chained as the next turn carries these
    /// as its marks (`apps/omnix`'s `run_turns`).
    pub fn marks(&self) -> Value {
        if self.from_parent {
            serde_json::json!({"from": "parent"})
        } else {
            Value::Null
        }
    }
}

/// A source of tools for one run: which tools exist this turn (a denied
/// tool is absent, not merely refused when called) and what happens when
/// the model calls one. Implemented once per surface (`LocalTools` here,
/// a host program's connector registry elsewhere); `run.rs` only ever talks to
/// this trait, never to a concrete tool.
pub trait ToolHandler: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;
    fn call(&self, name: &str, args: &Value) -> ToolOutcome;

    /// Context the calls since the last drain brought into view (a nested
    /// CLAUDE.md, a `PostToolUse` hook's `additionalContext`), taken once:
    /// `run.rs` sends each as a `<system-reminder>` block after the batch's
    /// tool results and logs it as a `reminder` item.
    fn reminders(&self) -> Vec<String> {
        Vec::new()
    }

    /// Context to add once the loop has compacted the conversation (Claude
    /// Code's SessionStart with source `compact`): `run.rs` sends each as a
    /// `<system-reminder>` block after the summary and logs it as a
    /// `reminder` item.
    fn compacted(&self) -> Vec<String> {
        Vec::new()
    }

    /// The hooks this stack runs (`conventions::Governed`'s), so `run.rs`
    /// can raise the loop's own events on them (Stop or SubagentStop when
    /// the model ends its reply, PreCompact before a compaction) and read
    /// back what the user is shown and a `continue: false`.
    fn hooks(&self) -> Option<&crate::conventions::hooks::Runner> {
        None
    }
}

/// The tool call `run.rs` is running on this thread: its position in the
/// batch and its id. `ToolHandler::call` carries neither, and every wrapper
/// would have to forward a new argument; a thread local reaches the one
/// layer that needs it (`Governed`'s hooks get `tool_use_id`; `Governed` and
/// `Nested` order their reminders by batch position, so the transcript never
/// depends on which thread finished first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite {
    pub index: usize,
    pub id: String,
}

thread_local! {
    static CALL_SITE: std::cell::RefCell<Option<CallSite>> = const { std::cell::RefCell::new(None) };
}

/// The call running on this thread, when `run.rs` started it.
pub fn call_site() -> Option<CallSite> {
    CALL_SITE.with(|c| c.borrow().clone())
}

/// Runs `f` as the call `site` (`run.rs`, and `resume` paths that call a
/// handler themselves).
pub fn with_call_site<R>(site: CallSite, f: impl FnOnce() -> R) -> R {
    let previous = CALL_SITE.with(|c| c.replace(Some(site)));
    // A call starts with no extras; `run.rs` sets its own inside this
    // (`with_call_extras`), so a resume path's call never reads a stale one.
    let extras = CALL_EXTRAS.with(|c| c.take());
    let out = f();
    CALL_SITE.with(|c| *c.borrow_mut() = previous);
    CALL_EXTRAS.with(|c| *c.borrow_mut() = extras);
    out
}

/// What the loop knows about the call running on this thread beyond its
/// site: whether the repeat guard marked it repeated
/// (its third identical call or later, `run.rs`'s `RepeatGuard`), which a
/// gate (`conventions::Governed`) turns into an ask, and the run folder a
/// cut result spills into (`spill.rs`), which `run_command` writes its
/// whole output to while it runs. A thread local for `CallSite`'s reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallExtras {
    pub repeated: bool,
    pub spill_dir: Option<std::path::PathBuf>,
}

thread_local! {
    static CALL_EXTRAS: std::cell::RefCell<CallExtras> = std::cell::RefCell::new(CallExtras::default());
}

/// The extras of the call running on this thread, the default when the
/// loop set none (a resume path, the MCP bridge).
pub fn call_extras() -> CallExtras {
    CALL_EXTRAS.with(|c| c.borrow().clone())
}

/// Runs `f` with `extras` for the call on this thread, inside its
/// `with_call_site`.
pub fn with_call_extras<R>(extras: CallExtras, f: impl FnOnce() -> R) -> R {
    let previous = CALL_EXTRAS.with(|c| c.replace(extras));
    let out = f();
    CALL_EXTRAS.with(|c| *c.borrow_mut() = previous);
    out
}

/// What a gate (`conventions::Governed`) parked the call on this thread
/// with, beside the `ToolOutcome::Proposed` id: the input the call runs on
/// once allowed (a PreToolUse hook's `updatedInput` applied, as Claude Code
/// asks about and runs the updated call), and whether a hook's `ask` or an
/// explicit ask rule demanded the prompt, which no earlier "allow for this
/// run" skips. A thread local for `CallSite`'s reason: every wrapper
/// between the gate and its caller would otherwise forward it. `reason`
/// is set only by the loop's own guards (`repeated
/// call`, `credential upload`), and `run.rs` logs it on the
/// `approval.needed` item.
#[derive(Debug, Clone, PartialEq)]
pub struct Parked {
    pub input: Value,
    pub forced: bool,
    pub reason: Option<String>,
    /// The mod's reason when a `tool.check` hook asked with `decider:
    /// "person"` (Claude Code 2.1.304): only a person's decision allows the
    /// call (`approval.needed` carries `decider: "person"`), and a run with
    /// nobody to ask refuses it with this reason.
    pub person: Option<String>,
}

thread_local! {
    static PARKED: std::cell::RefCell<Option<Parked>> = const { std::cell::RefCell::new(None) };
}

/// Records the park of the call running on this thread (the gate's side).
pub fn park(parked: Parked) {
    PARKED.with(|p| *p.borrow_mut() = Some(parked));
}

/// Takes what the last call on this thread parked with, clearing it (the
/// caller's side, right after `ToolHandler::call` returns).
pub fn take_parked() -> Option<Parked> {
    PARKED.with(|p| p.borrow_mut().take())
}

/// A borrowed handler is a handler, so a wrapper (`Governed`, `Nested`) can
/// sit around a stack its caller still owns.
impl<T: ToolHandler + ?Sized> ToolHandler for &T {
    fn specs(&self) -> Vec<ToolSpec> {
        (**self).specs()
    }

    fn call(&self, name: &str, args: &Value) -> ToolOutcome {
        (**self).call(name, args)
    }

    fn reminders(&self) -> Vec<String> {
        (**self).reminders()
    }

    fn compacted(&self) -> Vec<String> {
        (**self).compacted()
    }

    fn hooks(&self) -> Option<&crate::conventions::hooks::Runner> {
        (**self).hooks()
    }
}
