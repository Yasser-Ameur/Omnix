//! Claude Messages API, non-streaming. System is sent as a cached content
//! block (`cache_control: {type: "ephemeral", ttl: "1h"}`) since it is the
//! part of the prompt least likely to change turn to turn; a thinking block
//! is stored and replayed verbatim, because only Anthropic's own model can
//! use its signature.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::compact::{self, CompactionResult};
use crate::model::{Block, Message, Request, Response, Role, Stop, StreamEvent, ToolSpec, Usage};
use crate::schema;

use super::sse::{SseEvent, read_events};
use super::{Provider, retry_send, timeout_for};

/// The beta that turns on `clear_tool_uses_20250919` (the Messages API's
/// context editing).
const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";

/// The beta that turns on `compaction: {type: "summarize"}` (same file,
/// "Compaction on demand").
const COMPACTION_BETA: &str = "compact-2026-09-04";

/// The `anthropic-beta` values `body` needs, comma separated, `None` when
/// it needs none.
fn betas(body: &Value) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    let has_block = body["messages"].as_array().into_iter().flatten().any(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["type"] == "compaction")
    });
    if has_block || body.get("compaction").is_some() {
        out.push(COMPACTION_BETA);
    }
    if body.get("context_management").is_some() {
        out.push(CONTEXT_MANAGEMENT_BETA);
    }
    if body.get("fallbacks").is_some() {
        out.push(FALLBACK_BETA);
    }
    (!out.is_empty()).then(|| out.join(","))
}

/// The beta that turns on the `fallbacks` parameter's `"default"` form
/// (Anthropic's model migration guide, "Migrating to Claude Opus 5", New API
/// features).
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// Whether a provider built from now on sends `fallbacks: "default"`
/// (`[providers.anthropic] server_fallbacks`, off unless set): `omnix
/// serve` sets it from its config before it builds its providers.
static SERVER_FALLBACKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets whether providers built from now on ask for server side fallbacks.
pub fn set_server_fallbacks(on: bool) {
    SERVER_FALLBACKS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `blocks` in the shape they are sent back after a server side fallback
/// (Anthropic's model migration guide, refusal section): every `thinking`,
/// `redacted_thinking` and `tool_use` block before the last `fallback`
/// block left out (the fallback model never saw them, and a call it never
/// made must not run), the `fallback` blocks kept exactly where they came,
/// text and everything after the last one as they are. A reply with no
/// `fallback` block is unchanged.
fn echo_shape(blocks: Vec<Block>) -> Vec<Block> {
    let is_fallback =
        |b: &Block| matches!(b, Block::Reasoning { raw } if raw["type"] == "fallback");
    let Some(last) = blocks.iter().rposition(is_fallback) else {
        return blocks;
    };
    blocks
        .into_iter()
        .enumerate()
        .filter(|(i, b)| {
            *i >= last
                || match b {
                    Block::ToolUse { .. } => false,
                    Block::Reasoning { raw } => raw["type"] == "fallback",
                    _ => true,
                }
        })
        .map(|(_, b)| b)
        .collect()
}

/// The model a server side fallback served this reply with: the reply's
/// `model` when its `usage.iterations` holds a `fallback_message` entry and
/// it did not stop on a refusal, `None` otherwise.
pub fn served_by_fallback(raw: &Value) -> Option<String> {
    let fell_back = raw["usage"]["iterations"]
        .as_array()
        .is_some_and(|its| its.iter().any(|i| i["type"] == "fallback_message"));
    (fell_back && raw["stop_reason"] != "refusal")
        .then(|| raw["model"].as_str().map(str::to_string))
        .flatten()
}

/// Tool names `clear_tool_uses_20250919` must never clear
/// (`docs/omnix.md` 1b): every offered tool whose name starts with the
/// connector read prefix, plus the three fixed names, so a cleared batch
/// never costs the model its ability to re-read what it already found.
const CONTEXT_MANAGEMENT_FIXED_EXCLUDES: [&str; 3] = ["skills_list", "skill_view", "recall"];
const CONNECTOR_READ_PREFIX: &str = "connector_read";

fn context_management_exclude_tools(tools: &[ToolSpec]) -> Vec<String> {
    let mut names: Vec<String> = tools
        .iter()
        .map(|t| t.name.clone())
        .filter(|n| n.starts_with(CONNECTOR_READ_PREFIX))
        .collect();
    names.extend(
        CONTEXT_MANAGEMENT_FIXED_EXCLUDES
            .iter()
            .map(|s| s.to_string()),
    );
    names
}

/// Whether `req`'s own estimate (`compact::estimate_prompt_tokens`) has
/// crossed its `compact::thresholds` clear percent (60 unless set) of the
/// window the router resolved onto `req.context_window`; `None` when it has not, or the
/// window is unresolved, so `build_body` attaches nothing.
fn context_management_trigger(req: &Request) -> Option<u64> {
    if req.context_window == 0 {
        return None;
    }
    let estimate = compact::estimate_prompt_tokens(req);
    let percent = compact::thresholds("anthropic", &req.model).clear_percent;
    if compact::past_percent(estimate, req.context_window, percent) {
        Some(req.context_window * percent / 100)
    } else {
        None
    }
}

pub struct AnthropicProvider {
    pub id: String,
    pub base_url: String,
    pub api_key: String,
    /// Sends `fallbacks: "default"` under its beta to the models that take
    /// it (`catalog::server_fallbacks`); from `set_server_fallbacks` at
    /// construction, off by default.
    pub fallbacks: bool,
}

impl AnthropicProvider {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        AnthropicProvider {
            id: "anthropic".into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            fallbacks: SERVER_FALLBACKS.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// This provider with server side fallbacks on or off.
    pub fn with_fallbacks(mut self, on: bool) -> Self {
        self.fallbacks = on;
        self
    }

    /// `build_body`'s turn request, with `fallbacks: "default"` when this
    /// provider asks for them and the model takes them.
    fn turn_body(&self, req: &Request, streaming: bool) -> Result<Value> {
        let mut body = build_body(req, streaming)?;
        if self.fallbacks && super::catalog::server_fallbacks(&req.model) {
            body["fallbacks"] = json!("default");
        }
        Ok(body)
    }
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn block_to_wire(block: &Block) -> Value {
    match block {
        Block::Text { text } => json!({"type": "text", "text": text}),
        Block::ToolUse { id, name, input } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        Block::ToolResult {
            id,
            content,
            is_error,
        } => json!({
            "type": "tool_result",
            "tool_use_id": id,
            "content": content,
            "is_error": is_error,
        }),
        // Sent back exactly as the model produced it (the thinking block
        // with its signature): this crate never edits it.
        Block::Reasoning { raw } => raw.clone(),
        Block::Image {
            media_type, data, ..
        } => json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data},
        }),
    }
}

fn wire_to_block(block: &Value) -> Option<Block> {
    match block.get("type").and_then(Value::as_str)? {
        "text" => Some(Block::Text {
            text: block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "tool_use" => Some(Block::ToolUse {
            id: block.get("id")?.as_str()?.to_string(),
            name: block.get("name")?.as_str()?.to_string(),
            input: block.get("input").cloned().unwrap_or(Value::Null),
        }),
        // A compaction block (`compact-2026-09-04`) is opaque the same way
        // a thinking block is: only `compact::lead_with_compaction` reads
        // it, to replay it verbatim on the next request. A `fallback` block
        // marks where a server side fallback took over, and goes back
        // exactly where it came.
        "thinking" | "redacted_thinking" | "compaction" | "fallback" => {
            Some(Block::Reasoning { raw: block.clone() })
        }
        _ => None,
    }
}

/// The `max_tokens` a request that sets none asks for: thinking counts
/// against it and is always on for the current Claude models, so a small
/// cap ends turns at `max_tokens` before any text. Anthropic's
/// starting point for long agentic turns is 64K, and a request asking for
/// more than about 16K should stream, so a non streaming call (`complete`,
/// `compact`) asks for 16K. Never above the model's own cap
/// (`catalog::max_output`). Only for a model that thinks when `thinking` is
/// left out (`catalog::thinks_by_default`) or a request at effort `xhigh`
/// or `max`: any other request keeps the 4096 default, or its own value.
const STREAM_MAX_TOKENS: u32 = 64_000;
const PLAIN_MAX_TOKENS: u32 = 16_000;

fn max_tokens(req: &Request, streaming: bool) -> u32 {
    let thinks = super::catalog::thinks_by_default(&req.model)
        || matches!(req.effort.as_deref(), Some("xhigh" | "max"));
    if !thinks {
        return req.max_output_tokens.unwrap_or(4096);
    }
    let wanted = req.max_output_tokens.unwrap_or(if streaming {
        STREAM_MAX_TOKENS
    } else {
        PLAIN_MAX_TOKENS
    });
    super::catalog::max_output(&req.model).map_or(wanted, |cap| wanted.min(cap))
}

/// An effort `model` does not take (`catalog::efforts`: Haiku 4.5 takes
/// none, the current models five) refused here, before any request, with
/// the levels it does take; a model the catalog does not list is sent as
/// asked, since nothing here knows better than the API.
fn refuse_unsupported_effort(model: &str, effort: &str) -> Result<()> {
    let id = super::catalog::id_for_alias(model).unwrap_or(model);
    let Some(levels) = super::catalog::efforts("anthropic", id, &[]) else {
        return Ok(());
    };
    if levels.iter().any(|l| l == effort) {
        return Ok(());
    }
    if levels.is_empty() {
        anyhow::bail!("{model} takes no effort setting, so effort `{effort}` was not sent");
    }
    anyhow::bail!(
        "effort `{effort}` is not one {model} takes ({}), so it was not sent",
        levels.join(", ")
    )
}

/// The reasoning blocks this provider wrote (`super::own_reasoning`).
const OWN_REASONING: &[&str] = &["thinking", "redacted_thinking", "compaction", "fallback"];

fn build_body(req: &Request, streaming: bool) -> Result<Value> {
    let messages = super::own_reasoning(&req.messages, OWN_REASONING);
    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens(req, streaming),
        "system": [{
            "type": "text",
            "text": req.system,
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
        }],
        "messages": messages.iter().map(|m| json!({
            "role": role_str(m.role),
            "content": m.content.iter().map(block_to_wire).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    let obj = body.as_object_mut().expect("object");
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.schema,
                    "strict": true,
                })
            })
            .collect();
        // The cache breakpoint on the last tool definition: tools rarely
        // change turn to turn, so caching up to and including the last one
        // covers the system block, the tool list and (below) the last user
        // turn with the vendor's maximum of four breakpoints spent on three.
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
        }
        obj.insert("tools".into(), json!(tools));
        if super::tool_calls_withheld() {
            obj.insert("tool_choice".into(), json!({"type": "none"}));
        }
    }
    // The cache breakpoint on the last content block of the last user
    // message: everything before it (the transcript so far) is the part of
    // the prompt most likely to be replayed unchanged on the next turn.
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut)
        && let Some(last_user) = messages
            .iter_mut()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        && let Some(content) = last_user.get_mut("content").and_then(Value::as_array_mut)
        && let Some(last_block) = content.last_mut()
    {
        last_block["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
    }
    // Reasoning shown in the transcript (`docs/omnix.md`, the Anthropic
    // provider): adaptive thinking, the only `thinking` these models take,
    // with its summary returned instead of an empty block. Nothing else ever
    // goes in `thinking`: `disabled` and `budget_tokens` are a 400 here.
    if super::catalog::summarizes_thinking(&req.model) {
        obj.insert(
            "thinking".into(),
            json!({"type": "adaptive", "display": "summarized"}),
        );
    }
    let mut output_config = serde_json::Map::new();
    if let Some(effort) = &req.effort {
        refuse_unsupported_effort(&req.model, effort)?;
        output_config.insert("effort".into(), json!(effort));
    }
    if let Some(schema) = &req.output_schema {
        let normalised = schema::for_anthropic(schema)?;
        output_config.insert(
            "format".into(),
            json!({"type": "json_schema", "json_schema": normalised}),
        );
    }
    if !output_config.is_empty() {
        obj.insert("output_config".into(), Value::Object(output_config));
    }
    // Server side context editing (`docs/omnix.md` 4.7): attached only once
    // the loop's own estimate has actually crossed the threshold, so a
    // request nowhere near its window carries no `context_management` at
    // all, matching the vendor's own opt in shape.
    if let Some(trigger) = context_management_trigger(req) {
        obj.insert(
            "context_management".into(),
            json!({
                "edits": [{
                    "type": "clear_tool_uses_20250919",
                    "trigger": {"type": "input_tokens", "value": trigger},
                    "keep": {"type": "tool_uses", "value": 3},
                    "exclude_tools": context_management_exclude_tools(&req.tools),
                }]
            }),
        );
    }
    Ok(body)
}

fn parse_response(raw: Value, rate_limits: Option<Value>) -> Result<Response> {
    let content = raw
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let blocks: Vec<Block> = echo_shape(content.iter().filter_map(wire_to_block).collect());
    let stop = match raw.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") | Some("stop_sequence") => Stop::EndTurn,
        Some("tool_use") => Stop::ToolUse,
        Some("max_tokens") => Stop::MaxTokens,
        Some(other) => Stop::Other(other.to_string()),
        None => Stop::Other("unknown".into()),
    };
    let usage_raw = raw.get("usage").cloned().unwrap_or(Value::Null);
    let usage = Usage {
        input: usage_raw
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: usage_raw
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read: usage_raw
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write: usage_raw
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        reasoning: 0,
    };
    Ok(Response {
        message: Message {
            role: Role::Assistant,
            content: blocks,
        },
        stop,
        usage,
        raw,
        rate_limits,
    })
}

impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        let body = self.turn_body(req, false)?;
        let betas = betas(&body);
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/v1/messages", self.base_url);
        let resp = retry_send(
            || {
                let mut rb = client
                    .post(&url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01");
                if let Some(betas) = &betas {
                    rb = rb.header("anthropic-beta", betas);
                }
                rb.json(&body)
            },
            timeout_for(req),
        )?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let rate_limits = super::capture_rate_limits(resp.headers(), "anthropic-ratelimit-");
        let raw: Value = resp.json().context("parse Anthropic response body")?;
        if !status.is_success() {
            return Err(super::status_error("anthropic", status, &raw, &headers));
        }
        parse_response(raw, rate_limits)
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        let mut body = self.turn_body(req, true)?;
        body["stream"] = json!(true);
        let betas = betas(&body);
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/v1/messages", self.base_url);
        let resp = retry_send(
            || {
                let mut rb = client
                    .post(&url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01");
                if let Some(betas) = &betas {
                    rb = rb.header("anthropic-beta", betas);
                }
                rb.json(&body)
            },
            timeout_for(req),
        )?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() {
            let raw: Value = resp.json().unwrap_or(Value::Null);
            return Err(super::status_error("anthropic", status, &raw, &headers));
        }
        let rate_limits = super::capture_rate_limits(resp.headers(), "anthropic-ratelimit-");
        let mut out = parse_stream(resp, sink)?;
        out.rate_limits = rate_limits;
        Ok(out)
    }

    /// Compaction on demand (`docs/omnix.md` 4.7, `compact-2026-09-04`): a
    /// dedicated non streaming call whose only difference from `complete`
    /// is the `compaction` field and the beta header, since a compaction
    /// request otherwise carries the same system, messages and tools an
    /// ordinary turn would. `Ok(None)` when the response carries no
    /// `compaction` content block (a model too old for the beta silently
    /// answering as an ordinary turn instead), so `run.rs` falls back to
    /// Omnix's own summariser exactly as it would for a provider with no
    /// override of this method at all.
    fn compact(&self, req: &Request) -> Result<Option<CompactionResult>> {
        let mut body = build_body(req, false)?;
        if let Some(obj) = body.as_object_mut() {
            // Anthropic's documentation: never `context_management` beside
            // `compaction`, and no `output_config.format` on the request.
            obj.remove("context_management");
            if let Some(config) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
                config.remove("format");
                if config.is_empty() {
                    obj.remove("output_config");
                }
            }
            obj.insert("compaction".into(), json!({"type": "summarize"}));
        }
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/v1/messages", self.base_url);
        let resp = retry_send(
            || {
                client
                    .post(&url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01")
                    .header("anthropic-beta", COMPACTION_BETA)
                    .json(&body)
            },
            timeout_for(req),
        )?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let raw: Value = resp.json().context("parse Anthropic compaction response")?;
        if !status.is_success() {
            return Err(super::status_error("anthropic", status, &raw, &headers));
        }
        let block = raw
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("compaction"));
        Ok(block.map(|b| CompactionResult {
            raw: b.clone(),
            content: b.get("content").cloned().unwrap_or(Value::Null),
            signature: b.get("signature").and_then(Value::as_str).map(String::from),
        }))
    }
}

/// One content block being assembled from `content_block_start` and its
/// `content_block_delta` events, finished at `content_block_stop`.
struct BlockAccum {
    kind: String,
    skeleton: Value,
    text: String,
    json_partial: String,
    signature: String,
}

fn parse_stream(
    resp: reqwest::blocking::Response,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<Response> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut accum: BTreeMap<u64, BlockAccum> = BTreeMap::new();
    let mut usage = Usage::default();
    let mut stop = Stop::Other("unknown".into());
    let mut stop_details = Value::Null;
    let mut model = Value::Null;
    let mut iterations = Value::Null;

    read_events(resp, |event: SseEvent| {
        let data: Value = match serde_json::from_str(&event.data) {
            Ok(v) => v,
            Err(_) => return Ok(()), // a ping or an empty keep-alive line
        };
        let event_type = event
            .event
            .as_deref()
            .or_else(|| data.get("type").and_then(Value::as_str))
            .unwrap_or("");
        match event_type {
            "message_start" => {
                // After a server side fallback, the model that answered.
                model = data["message"]["model"].clone();
                if let Some(u) = data.get("message").and_then(|m| m.get("usage")) {
                    usage.input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    usage.cache_read = u
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    usage.cache_write = u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
                let skeleton = data.get("content_block").cloned().unwrap_or(Value::Null);
                let kind = skeleton
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                accum.insert(
                    index,
                    BlockAccum {
                        kind,
                        skeleton,
                        text: String::new(),
                        json_partial: String::new(),
                        signature: String::new(),
                    },
                );
            }
            "content_block_delta" => {
                let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(delta) = data.get("delta") else {
                    return Ok(());
                };
                let Some(a) = accum.get_mut(&index) else {
                    return Ok(());
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                        a.text.push_str(text);
                        sink(StreamEvent::TextDelta(text.to_string()));
                    }
                    Some("thinking_delta") => {
                        let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        a.text.push_str(text);
                    }
                    Some("signature_delta") => {
                        let sig = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                        a.signature.push_str(sig);
                    }
                    Some("input_json_delta") => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        a.json_partial.push_str(partial);
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(a) = accum.remove(&index) else {
                    return Ok(());
                };
                match a.kind.as_str() {
                    "text" => blocks.push(Block::Text { text: a.text }),
                    "tool_use" => {
                        let input: Value = if a.json_partial.trim().is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str(&a.json_partial).unwrap_or(Value::Null)
                        };
                        let id = a
                            .skeleton
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = a
                            .skeleton
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        sink(StreamEvent::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        });
                        blocks.push(Block::ToolUse { id, name, input });
                    }
                    "thinking" | "redacted_thinking" => {
                        let mut raw = a.skeleton.clone();
                        // A redacted block arrives whole in its start event;
                        // a field added to it would be an edit.
                        if a.kind == "thinking"
                            && let Some(obj) = raw.as_object_mut()
                        {
                            obj.insert("thinking".into(), json!(a.text));
                            if !a.signature.is_empty() {
                                obj.insert("signature".into(), json!(a.signature));
                            }
                        }
                        sink(StreamEvent::Reasoning(raw.clone()));
                        blocks.push(Block::Reasoning { raw });
                    }
                    "fallback" => blocks.push(Block::Reasoning { raw: a.skeleton }),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(d) = data.get("delta")
                    && let Some(reason) = d.get("stop_reason").and_then(Value::as_str)
                {
                    stop_details = d.get("stop_details").cloned().unwrap_or(Value::Null);
                    stop = match reason {
                        "end_turn" | "stop_sequence" => Stop::EndTurn,
                        "tool_use" => Stop::ToolUse,
                        "max_tokens" => Stop::MaxTokens,
                        other => Stop::Other(other.to_string()),
                    };
                }
                if let Some(u) = data.get("usage") {
                    usage.output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(its) = u.get("iterations") {
                        iterations = its.clone();
                    }
                }
            }
            "message_stop" => {}
            "error" => {
                let msg = data
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("anthropic stream error");
                anyhow::bail!("anthropic stream error: {msg}");
            }
            _ => {}
        }
        Ok(())
    })?;

    // A stream a Stop ended (`sse::read_events`' clean end) leaves its text
    // block open: its words are the reply's (the contract's abort row).
    for a in accum.into_values() {
        if a.kind == "text" && !a.text.is_empty() {
            blocks.push(Block::Text { text: a.text });
        }
    }

    let blocks = echo_shape(blocks);
    sink(StreamEvent::Usage(usage));
    sink(StreamEvent::Stop(stop.clone()));

    let raw = json!({
        "content": blocks.iter().map(block_to_wire).collect::<Vec<_>>(),
        "stop_reason": match &stop {
            Stop::EndTurn => "end_turn".to_string(),
            Stop::ToolUse => "tool_use".to_string(),
            Stop::MaxTokens => "max_tokens".to_string(),
            Stop::Other(o) => o.clone(),
        },
        "stop_details": stop_details,
        "model": model,
        "usage": {
            "input_tokens": usage.input,
            "output_tokens": usage.output,
            "cache_read_input_tokens": usage.cache_read,
            "cache_creation_input_tokens": usage.cache_write,
            "iterations": iterations,
        },
    });
    Ok(Response {
        message: Message {
            role: Role::Assistant,
            content: blocks,
        },
        stop,
        usage,
        raw,
        rate_limits: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolSpec;
    use httpmock::MockServer;
    use serde_json::json;

    #[test]
    fn an_image_block_goes_out_as_a_base64_image_source() {
        let wire = block_to_wire(&Block::Image {
            media_type: "image/png".into(),
            data: "iVBO".into(),
            path: Some("/tmp/a.png".into()),
        });
        assert_eq!(
            wire,
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBO"}})
        );
    }

    fn req(model: &str) -> Request {
        Request {
            model: model.into(),
            system: "be terse".into(),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_text_reply_round_trips_usage_and_cache_fields() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header("x-api-key", "k1")
                .header("anthropic-version", "2023-06-01");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "hello there"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 4,
                    "cache_read_input_tokens": 3,
                    "cache_creation_input_tokens": 2
                }
            }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("claude-sonnet-5")).unwrap();
        mock.assert();
        assert_eq!(resp.stop, Stop::EndTurn);
        assert_eq!(resp.usage.input, 12);
        assert_eq!(resp.usage.cache_read, 3);
        assert_eq!(resp.usage.cache_write, 2);
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "hello there"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_structured_output_request_sends_the_stripped_schema() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["output_config"]["format"]["type"] == "json_schema"
                        && body["output_config"]["format"]["json_schema"]["properties"]["n"]
                            .get("minimum")
                            .is_none()
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "{\"n\": 3}"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("claude-sonnet-5");
        r.output_schema =
            Some(json!({"type": "object", "properties": {"n": {"type": "integer", "minimum": 0}}}));
        let p = AnthropicProvider::new(server.base_url(), "k1");
        p.complete(&r).unwrap();
        mock.assert();
    }

    #[test]
    fn a_tool_use_reply_parses_into_block_tool_use() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "tool_use", "id": "t1", "name": "grep", "input": {"q": "x"}}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 5, "output_tokens": 2}
            }));
        });
        let mut r = req("claude-sonnet-5");
        r.tools = vec![ToolSpec {
            name: "grep".into(),
            description: "search".into(),
            schema: json!({"type": "object"}),
            strict: true,
            parallel_safe: true,
        }];
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let resp = p.complete(&r).unwrap();
        assert_eq!(resp.stop, Stop::ToolUse);
        match &resp.message.content[0] {
            Block::ToolUse { id, name, input } => {
                assert_eq!(id, "t1");
                assert_eq!(name, "grep");
                assert_eq!(input["q"], "x");
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn a_500_is_retried_then_succeeds() {
        let server = MockServer::start();
        let mut fail = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(500).body("upstream hiccup");
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let r = req("claude-sonnet-5");
        let resp = std::thread::scope(|scope| {
            scope.spawn(|| {
                // The first attempt fails immediately, then `retry_send`
                // sleeps at least 1s before its next try; swap the mock
                // well before that so the retry lands on success.
                std::thread::sleep(std::time::Duration::from_millis(400));
                fail.delete();
                server.mock(|when, then| {
                    when.method(httpmock::Method::POST).path("/v1/messages");
                    then.status(200).json_body(json!({
                        "content": [{"type": "text", "text": "ok now"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    }));
                });
            });
            p.complete(&r)
        })
        .unwrap();
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "ok now"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn streaming_text_deltas_arrive_in_order_and_usage_is_read() {
        let server = MockServer::start();
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":3}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let mut deltas = Vec::new();
        let mut usage = None;
        let resp = p
            .stream(&req("claude-sonnet-5"), &mut |ev| match ev {
                StreamEvent::TextDelta(t) => deltas.push(t),
                StreamEvent::Usage(u) => usage = Some(u),
                _ => {}
            })
            .unwrap();
        assert_eq!(deltas, vec!["hel".to_string(), "lo".to_string()]);
        let usage = usage.expect("usage event seen");
        assert_eq!(usage.input, 12);
        assert_eq!(usage.cache_read, 3);
        assert_eq!(usage.output, 4);
        assert_eq!(resp.stop, Stop::EndTurn);
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "hello"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_streaming_tool_call_arrives_whole() {
        let server = MockServer::start();
        let sse = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"grep\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"x\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let mut tool_calls = Vec::new();
        let resp = p
            .stream(&req("claude-sonnet-5"), &mut |ev| {
                if let StreamEvent::ToolUse { id, name, input } = ev {
                    tool_calls.push((id, name, input));
                }
            })
            .unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].0, "t1");
        assert_eq!(tool_calls[0].1, "grep");
        assert_eq!(tool_calls[0].2["q"], "x");
        assert_eq!(resp.stop, Stop::ToolUse);
    }

    #[test]
    fn cache_control_lands_on_the_system_block_the_last_tool_and_the_last_user_block_only() {
        let mut r = req("claude-sonnet-5");
        r.tools = vec![
            ToolSpec {
                name: "grep".into(),
                description: "search".into(),
                schema: json!({"type": "object"}),
                strict: true,
                parallel_safe: true,
            },
            ToolSpec {
                name: "read_file".into(),
                description: "read".into(),
                schema: json!({"type": "object"}),
                strict: true,
                parallel_safe: true,
            },
        ];
        r.messages.push(Message {
            role: Role::Assistant,
            content: vec![Block::Text {
                text: "sure".into(),
            }],
        });
        r.messages.push(Message {
            role: Role::User,
            content: vec![
                Block::Text {
                    text: "first block".into(),
                },
                Block::Text {
                    text: "last block".into(),
                },
            ],
        });
        let body = build_body(&r, false).unwrap();
        let breakpoint = json!({"type": "ephemeral", "ttl": "1h"});

        assert_eq!(body["system"][0]["cache_control"], breakpoint);

        let tools = body["tools"].as_array().unwrap();
        assert!(
            tools[0].get("cache_control").is_none(),
            "not the first tool"
        );
        assert_eq!(tools[1]["cache_control"], breakpoint, "the last tool");

        let messages = body["messages"].as_array().unwrap();
        // messages[0] is the first user turn from `req()`, messages[1] the
        // assistant reply just appended, messages[2] the last user turn.
        assert!(
            messages[0]["content"][0].get("cache_control").is_none(),
            "not the first user message"
        );
        assert!(
            messages[1]["content"][0].get("cache_control").is_none(),
            "never on an assistant block"
        );
        let last_user_content = messages[2]["content"].as_array().unwrap();
        assert!(
            last_user_content[0].get("cache_control").is_none(),
            "not the first block of the last user message"
        );
        assert_eq!(
            last_user_content[1]["cache_control"], breakpoint,
            "the last block of the last user message"
        );
    }

    #[test]
    fn anthropic_ratelimit_headers_are_captured_on_the_response() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("anthropic-ratelimit-requests-limit", "1000")
                .header("anthropic-ratelimit-tokens-remaining", "50000")
                .header("content-type", "application/json")
                .json_body(json!({
                    "content": [{"type": "text", "text": "hi"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("claude-sonnet-5")).unwrap();
        let captured = resp.rate_limits.expect("rate limit headers captured");
        assert_eq!(captured["anthropic-ratelimit-requests-limit"], "1000");
        assert_eq!(captured["anthropic-ratelimit-tokens-remaining"], "50000");
        assert!(captured.get("content-type").is_none());
    }

    #[test]
    fn a_mid_stream_disconnect_surfaces_as_an_error() {
        let base_url = crate::providers::sse::spawn_truncated_sse_server(
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\"",
        );
        let p = AnthropicProvider::new(base_url, "k1");
        let err = p.stream(&req("claude-sonnet-5"), &mut |_| {}).unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    /// A request under the window carries no `context_management` at all
    /// and no beta header, so a small turn looks exactly as it did before
    /// this row existed.
    #[test]
    fn a_request_under_the_clear_threshold_carries_no_context_management() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body.get("context_management").is_none()
                })
                .is_true(|r| !r.headers().contains_key("anthropic-beta"));
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("claude-sonnet-5");
        r.context_window = 1000;
        let p = AnthropicProvider::new(server.base_url(), "k1");
        p.complete(&r).unwrap();
        mock.assert();
    }

    /// Past 60 percent of the window, the request carries `context_management`
    /// with the clear edit shape (`docs/omnix.md` 1b) and the beta header,
    /// and the response's `applied_edits` survive on `Response::raw` for
    /// `run.rs` to log.
    #[test]
    fn a_request_past_the_clear_threshold_sends_context_management_under_its_beta() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header("anthropic-beta", CONTEXT_MANAGEMENT_BETA)
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    let edit = &body["context_management"]["edits"][0];
                    edit["type"] == "clear_tool_uses_20250919"
                        && edit["trigger"]["type"] == "input_tokens"
                        && edit["trigger"]["value"] == 60
                        && edit["keep"] == json!({"type": "tool_uses", "value": 3})
                        && edit["exclude_tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|t| t == "recall")
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1},
                "context_management": {"applied_edits": [{"type": "clear_tool_uses_20250919", "cleared_tool_uses": 4}]}
            }));
        });
        let mut r = req("claude-sonnet-5");
        r.context_window = 100;
        r.last_input_tokens = 61;
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let resp = p.complete(&r).unwrap();
        mock.assert();
        assert_eq!(
            resp.raw["context_management"]["applied_edits"][0]["cleared_tool_uses"],
            4
        );
    }

    /// `[compact]` moves the clearing trigger per candidate: the
    /// same 450 token request carries `context_management` under a 40 percent
    /// override and none under the default 60.
    #[test]
    fn a_clear_percent_override_moves_the_context_management_trigger() {
        let mut r = req("clear-knob-model");
        r.context_window = 1000;
        r.last_input_tokens = 450;
        assert!(
            build_body(&r, false)
                .unwrap()
                .get("context_management")
                .is_none()
        );
        compact::set_candidate(
            "anthropic",
            "clear-knob-model",
            compact::Thresholds {
                clear_percent: 40,
                compact_percent: 90,
            },
        );
        let body = build_body(&r, false).unwrap();
        assert_eq!(
            body["context_management"]["edits"][0]["trigger"]["value"],
            400
        );
    }

    /// `compact` sends the dedicated beta and reads the `compaction` block
    /// back off the response, distinct from an ordinary text or tool_use
    /// reply.
    #[test]
    fn compact_sends_the_compaction_beta_and_reads_the_block_back() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header("anthropic-beta", COMPACTION_BETA)
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["compaction"] == json!({"type": "summarize"})
                });
            then.status(200).json_body(json!({
                "content": [{"type": "compaction", "content": "a tidy summary", "signature": "sig123"}],
                "stop_reason": "compaction",
                "usage": {"input_tokens": 500, "output_tokens": 40}
            }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let result = p
            .compact(&req("claude-sonnet-5"))
            .unwrap()
            .expect("a compaction block");
        mock.assert();
        assert_eq!(result.content, json!("a tidy summary"));
        assert_eq!(result.signature, Some("sig123".to_string()));
        assert_eq!(result.raw["type"], "compaction");
    }

    /// A reply with no `compaction` block (a model too old for the beta)
    /// reads as `None`, the same shape a provider with no override of this
    /// method returns, so `run.rs`'s fallback to its own summariser needs
    /// no separate case for "Anthropic answered but not with a summary".
    #[test]
    fn compact_reads_none_when_the_reply_carries_no_compaction_block() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "not a summary"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let result = p.compact(&req("claude-sonnet-5")).unwrap();
        assert!(result.is_none());
    }

    /// Thinking counts against `max_tokens`: a request that sets none asks
    /// for 64K streaming and 16K otherwise, cut to the model's own cap, and
    /// an explicit value is kept under that cap.
    #[test]
    fn max_tokens_defaults_to_room_for_thinking_under_the_models_cap() {
        let server = MockServer::start();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = sent.clone();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(move |r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    seen.lock()
                        .unwrap()
                        .push(body["max_tokens"].as_u64().unwrap());
                    true
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        p.complete(&req("claude-fable-5-2")).unwrap();
        let _ = p.stream(&req("claude-fable-5-2"), &mut |_| {});
        let _ = p.stream(&req("claude-haiku-4-5"), &mut |_| {});
        let mut big = req("claude-haiku-5-5");
        big.max_output_tokens = Some(500_000);
        p.complete(&big).unwrap();
        let mut small = req("claude-haiku-5-5");
        small.max_output_tokens = Some(400);
        p.complete(&small).unwrap();
        assert_eq!(
            *sent.lock().unwrap(),
            vec![16_000, 64_000, 4096, 128_000, 400]
        );
    }

    /// Each family both ways: a model that thinks by default gets room for
    /// it, any other keeps 4096 unless its effort is `xhigh` or `max`.
    #[test]
    fn the_thinking_default_applies_per_family_and_at_xhigh_or_max() {
        for model in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
        ] {
            assert_eq!(
                build_body(&req(model), true).unwrap()["max_tokens"],
                64_000,
                "{model}"
            );
            assert_eq!(
                build_body(&req(model), false).unwrap()["max_tokens"],
                16_000,
                "{model}"
            );
        }
        for model in [
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
            "claude-next",
        ] {
            assert_eq!(
                build_body(&req(model), true).unwrap()["max_tokens"],
                4096,
                "{model}"
            );
            let mut r = req(model);
            r.max_output_tokens = Some(300_000);
            assert_eq!(
                build_body(&r, true).unwrap()["max_tokens"],
                300_000,
                "{model}"
            );
        }
        for (model, effort, want) in [
            ("claude-opus-4-8", "xhigh", 64_000),
            ("claude-opus-4-6", "max", 64_000),
            ("claude-opus-4-8", "high", 4096),
        ] {
            let mut r = req(model);
            r.effort = Some(effort.into());
            assert_eq!(
                build_body(&r, true).unwrap()["max_tokens"],
                want,
                "{model} {effort}"
            );
        }
    }

    /// The request body for a model the cache rules do not target is the
    /// body sent before these rules, field for field: Opus 4.8, Sonnet 4.6, Haiku 4.5 and
    /// an unknown id.
    #[test]
    fn an_older_or_unknown_model_gets_the_earlier_body_unchanged() {
        for model in [
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "claude-haiku-4-5",
            "claude-next",
        ] {
            let mut r = req(model);
            r.tools = vec![ToolSpec {
                name: "grep".into(),
                description: "search".into(),
                schema: json!({"type": "object"}),
                strict: true,
                parallel_safe: true,
            }];
            r.messages.push(Message {
                role: Role::Assistant,
                content: vec![
                    Block::Reasoning {
                        raw: json!({"type": "thinking", "thinking": "", "signature": "s"}),
                    },
                    Block::ToolUse {
                        id: "t1".into(),
                        name: "grep".into(),
                        input: json!({"q": "x"}),
                    },
                ],
            });
            r.messages.push(Message {
                role: Role::User,
                content: vec![Block::ToolResult {
                    id: "t1".into(),
                    content: json!("found"),
                    is_error: false,
                }],
            });
            let earlier = json!({
                "model": model,
                "max_tokens": 4096,
                "system": [{"type": "text", "text": "be terse", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "hi"}]},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "", "signature": "s"},
                        {"type": "tool_use", "id": "t1", "name": "grep", "input": {"q": "x"}}
                    ]},
                    {"role": "user", "content": [{
                        "type": "tool_result", "tool_use_id": "t1", "content": "found", "is_error": false,
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}
                    }]}
                ],
                "tools": [{
                    "name": "grep", "description": "search", "input_schema": {"type": "object"},
                    "strict": true, "cache_control": {"type": "ephemeral", "ttl": "1h"}
                }]
            });
            for streaming in [true, false] {
                assert_eq!(build_body(&r, streaming).unwrap(), earlier, "{model}");
            }
            assert_eq!(betas(&earlier), None, "{model}");
        }
    }

    /// Every level the model takes goes out as `output_config.effort`; one
    /// it does not take is refused before any request, naming the levels.
    #[test]
    fn an_effort_the_model_does_not_take_is_refused_locally() {
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let mut r = req("claude-fable-5-2");
            r.effort = Some(level.into());
            assert_eq!(
                build_body(&r, true).unwrap()["output_config"]["effort"],
                level
            );
        }
        let mut r = req("claude-haiku-4-5");
        r.effort = Some("low".into());
        let err = build_body(&r, true).unwrap_err().to_string();
        assert!(err.contains("takes no effort"), "{err}");
        let mut r = req("claude-opus-5-5");
        r.effort = Some("ultra".into());
        let err = build_body(&r, true).unwrap_err().to_string();
        assert!(err.contains("low, medium, high, xhigh, max"), "{err}");
        let mut r = req("claude-next");
        r.effort = Some("ultra".into());
        assert!(
            build_body(&r, true).is_ok(),
            "an unlisted model is sent as asked"
        );
    }

    /// A refusal's `stop_details` reaches the model's `Response` on both
    /// lanes; any other stop reason reads none, whatever the body carries.
    #[test]
    fn a_refusal_carries_its_stop_details_on_both_lanes() {
        let server = MockServer::start();
        let refused = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| String::from_utf8_lossy(r.body().as_ref()).contains("refuse me"));
            then.status(200).json_body(json!({
                "content": [],
                "stop_reason": "refusal",
                "stop_details": {"type": "refusal", "category": "cyber", "explanation": "exploit work"},
                "usage": {"input_tokens": 1, "output_tokens": 0}
            }));
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let mut r = req("claude-fable-5-2");
        r.messages[0].content = vec![Block::Text {
            text: "refuse me".into(),
        }];
        let resp = p.complete(&r).unwrap();
        refused.assert();
        let d = resp.stop_details().expect("details");
        assert_eq!(d.category.as_deref(), Some("cyber"));
        assert_eq!(d.explanation.as_deref(), Some("exploit work"));

        let ended = MockServer::start();
        ended.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "stop_details": {"category": "cyber"},
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let p = AnthropicProvider::new(ended.base_url(), "k1");
        assert_eq!(
            p.complete(&req("claude-fable-5-2")).unwrap().stop_details(),
            None
        );

        let streamed = MockServer::start();
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"bio\",\"explanation\":null}},\"usage\":{\"output_tokens\":0}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        streamed.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = AnthropicProvider::new(streamed.base_url(), "k1");
        let resp = p.stream(&req("claude-fable-5-2"), &mut |_| {}).unwrap();
        assert_eq!(resp.stop, Stop::Other("refusal".into()));
        let d = resp.stop_details().expect("details");
        assert_eq!(d.category.as_deref(), Some("bio"));
        assert_eq!(d.explanation, None);
    }

    /// One request per model family: the five current families ask for
    /// adaptive thinking with a summary and nothing else; every other
    /// Claude model sends no `thinking` at all. No body ever carries
    /// `disabled` or `budget_tokens`.
    #[test]
    fn thinking_is_adaptive_and_summarized_on_the_current_families_only() {
        let summarized = json!({"type": "adaptive", "display": "summarized"});
        for model in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ] {
            for streaming in [true, false] {
                let body = build_body(&req(model), streaming).unwrap();
                assert_eq!(body["thinking"], summarized, "{model}");
            }
        }
        for model in [
            "claude-haiku-4-5",
            "claude-sonnet-5",
            "claude-opus-5",
            "gpt-6-luna",
        ] {
            let body = build_body(&req(model), true).unwrap();
            assert!(body.get("thinking").is_none(), "{model}");
        }
        for model in ["claude-fable-5-2", "claude-haiku-5-5", "claude-haiku-4-5"] {
            let mut r = req(model);
            r.max_output_tokens = Some(1);
            let text = build_body(&r, true).unwrap().to_string();
            assert!(!text.contains("disabled"), "{model}");
            assert!(!text.contains("budget_tokens"), "{model}");
        }
    }

    /// A request carrying a compaction block sends the compaction beta,
    /// and past the clearing threshold `context_management` beside it, both
    /// beta names in one header; only the compaction request itself drops
    /// `context_management` and the output format.
    #[test]
    fn a_compaction_block_brings_its_beta_beside_clearing() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header(
                    "anthropic-beta",
                    format!("{COMPACTION_BETA},{CONTEXT_MANAGEMENT_BETA}"),
                )
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["context_management"]["edits"][0]["type"] == "clear_tool_uses_20250919"
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("claude-fable-5-2");
        r.messages.insert(
            0,
            Message {
                role: Role::Assistant,
                content: vec![Block::Reasoning {
                    raw: json!({"type": "compaction", "content": "gist", "signature": "s"}),
                }],
            },
        );
        r.context_window = 100;
        r.last_input_tokens = 99;
        let p = AnthropicProvider::new(server.base_url(), "k1");
        p.complete(&r).unwrap();
        let _ = p.stream(&r, &mut |_| {});
        mock.assert_calls(2);

        let compacting = MockServer::start();
        let mock = compacting.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header("anthropic-beta", COMPACTION_BETA)
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body.get("context_management").is_none()
                        && body.get("output_config").is_none()
                        && body["compaction"] == json!({"type": "summarize"})
                });
            then.status(200).json_body(json!({
                "content": [{"type": "compaction", "content": "gist", "signature": "s2"}],
                "stop_reason": "compaction",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("claude-sonnet-5-5");
        r.context_window = 100;
        r.last_input_tokens = 99;
        r.output_schema = Some(json!({"type": "object"}));
        let p = AnthropicProvider::new(compacting.base_url(), "k1");
        assert!(p.compact(&r).unwrap().is_some());
        mock.assert();
    }

    /// A streamed redacted thinking block is replayed exactly as its start
    /// event gave it.
    #[test]
    fn a_streamed_redacted_thinking_block_is_kept_as_sent() {
        let server = MockServer::start();
        let sse = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = AnthropicProvider::new(server.base_url(), "k1");
        let resp = p.stream(&req("claude-fable-5-2"), &mut |_| {}).unwrap();
        match &resp.message.content[0] {
            Block::Reasoning { raw } => {
                assert_eq!(raw, &json!({"type": "redacted_thinking", "data": "opaque"}))
            }
            other => panic!("expected the redacted block, got {other:?}"),
        }
    }

    /// Off by default; on, `fallbacks: "default"` and its beta go to the
    /// models that take them and never to Haiku 5.5.
    #[test]
    fn server_fallbacks_are_sent_only_when_on_and_only_where_taken() {
        let server = MockServer::start();
        let asked = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .header("anthropic-beta", FALLBACK_BETA)
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["fallbacks"] == "default"
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let plain = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body.get("fallbacks").is_none() && !r.headers().contains_key("anthropic-beta")
                });
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let off = AnthropicProvider::new(server.base_url(), "k1");
        assert!(!off.fallbacks, "off unless the config turns it on");
        off.complete(&req("claude-fable-5-2")).unwrap();
        let on = AnthropicProvider::new(server.base_url(), "k1").with_fallbacks(true);
        on.complete(&req("claude-haiku-5-5")).unwrap();
        on.complete(&req("claude-fable-5-2")).unwrap();
        on.complete(&req("claude-opus-5-5")).unwrap();
        asked.assert_calls(2);
        plain.assert_calls(2);
    }

    /// A reply a fallback model finished: what the declined model wrote
    /// before the last `fallback` block is sent back without its thinking
    /// and tool calls, the block stays where it came, and the serving model
    /// is read off `usage.iterations`.
    #[test]
    fn a_fallback_reply_keeps_its_block_and_drops_what_came_before() {
        let server = MockServer::start();
        let reply = json!({
            "model": "claude-opus-4-8",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "a"},
                {"type": "tool_use", "id": "t0", "name": "grep", "input": {}},
                {"type": "text", "text": "partial "},
                {"type": "fallback", "from": {"model": "claude-fable-5-2"}, "to": {"model": "claude-opus-4-8"}},
                {"type": "thinking", "thinking": "", "signature": "b"},
                {"type": "text", "text": "rest"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1, "iterations": [
                {"type": "message"}, {"type": "fallback_message"}
            ]}
        });
        let body = reply.clone();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(body);
        });
        let p = AnthropicProvider::new(server.base_url(), "k1").with_fallbacks(true);
        let resp = p.complete(&req("claude-fable-5-2")).unwrap();
        let wire: Vec<Value> = resp.message.content.iter().map(block_to_wire).collect();
        assert_eq!(
            wire,
            vec![
                json!({"type": "text", "text": "partial "}),
                reply["content"][3].clone(),
                reply["content"][4].clone(),
                json!({"type": "text", "text": "rest"}),
            ]
        );
        assert_eq!(
            served_by_fallback(&resp.raw).as_deref(),
            Some("claude-opus-4-8")
        );
        let mut refused = resp.raw.clone();
        refused["stop_reason"] = json!("refusal");
        assert_eq!(served_by_fallback(&refused), None);
        let mut r = req("claude-fable-5-2");
        r.messages.push(resp.message.clone());
        let sent = build_body(&r, true).unwrap();
        assert_eq!(sent["messages"][1]["content"][1]["type"], "fallback");
    }

    #[test]
    fn the_wrap_up_keeps_the_tools_and_asks_for_no_tool_call() {
        let mut r = req("m");
        r.tools = vec![crate::model::ToolSpec {
            name: "read_file".into(),
            description: "d".into(),
            schema: json!({"type": "object"}),
            strict: false,
            parallel_safe: true,
        }];
        let plain = build_body(&r, false).unwrap();
        assert!(plain.get("tool_choice").is_none());
        let body = crate::providers::without_tool_calls(|| build_body(&r, false).unwrap());
        assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["tool_choice"], json!({"type": "none"}));
    }
}
