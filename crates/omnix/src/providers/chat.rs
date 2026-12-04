//! The Chat Completions wire, shared by `local` (an OpenAI compatible
//! server) and `deepseek`: one body writer, one sender, one parser for a
//! whole reply and one for a stream. `Dialect` names the one place the two
//! differ: DeepSeek's thinking mode returns `reasoning_content` beside the
//! reply and, once tools are offered, needs every earlier turn's
//! `reasoning_content` sent back (api-docs.deepseek.com/guides/thinking_mode,
//! read 2026-10-02), and it reports its prompt cache hits. A plain server
//! keeps exactly the shape it had before this module existed.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::model::{Block, Message, Request, Response, Role, Stop, StreamEvent, Usage};

use super::sse::{SseEvent, read_events};
use super::{retry_send, timeout_for};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// Ollama, llama.cpp, LM Studio, vLLM: no reasoning slot, no cache.
    Plain,
    /// DeepSeek: `reasoning_content` read and round tripped, cache hits read.
    DeepSeek,
}

/// The `type` a DeepSeek reasoning block's opaque `raw` carries, so the
/// round trip sends back only its own and never another vendor's.
pub(crate) const DEEPSEEK_REASONING: &str = "deepseek_reasoning";

/// One Chat Completions endpoint: where to post, who is asking, which
/// dialect it speaks. `vendor` names it in an error.
pub(crate) struct Chat<'a> {
    pub vendor: &'a str,
    pub url: String,
    pub bearer: Option<&'a str>,
    pub dialect: Dialect,
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

/// Chat Completions has no room for a multi-block tool exchange; a message
/// becomes one chat message with its text concatenated, its tool uses
/// collected as `tool_calls`, and a lone tool result becomes its own `tool`
/// message. A `Reasoning` block is dropped on `Plain`; on `DeepSeek` its
/// text is the assistant message's `reasoning_content`.
pub(crate) fn build_messages(messages: &[Message], dialect: Dialect) -> Vec<Value> {
    let mut out = Vec::new();
    for m in messages {
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        let mut parts = Vec::new();
        let mut has_image = false;
        for block in &m.content {
            match block {
                Block::Text { text: t } => {
                    // A user turn's attached text files are blocks of their
                    // own; they read apart, never run into the prompt.
                    if m.role == Role::User && !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(t);
                    parts.push(json!({"type": "text", "text": t}));
                }
                Block::ToolUse { id, name, input } => tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": input.to_string()},
                })),
                Block::ToolResult { id, content, .. } => out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": content,
                })),
                Block::Reasoning { raw } => {
                    if dialect == Dialect::DeepSeek
                        && raw["type"] == DEEPSEEK_REASONING
                        && let Some(r) = raw["reasoning_content"].as_str()
                    {
                        reasoning.push_str(r);
                    }
                }
                Block::Image {
                    media_type, data, ..
                } => {
                    has_image = true;
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{media_type};base64,{data}")},
                    }));
                }
            }
        }
        if has_image {
            // Chat Completions' own multi part content, in block order: the
            // shape vision capable servers read.
            out.push(json!({"role": role_str(m.role), "content": parts}));
        } else if !text.is_empty() || !tool_calls.is_empty() || !reasoning.is_empty() {
            let mut msg = json!({"role": role_str(m.role), "content": text});
            if !reasoning.is_empty() {
                msg["reasoning_content"] = json!(reasoning);
            }
            if !tool_calls.is_empty() {
                msg["tool_calls"] = json!(tool_calls);
            }
            out.push(msg);
        }
    }
    out
}

/// The body both dialects start from: the system prompt as the first
/// message, the tools, `max_tokens`, and a schema as `response_format`
/// json_schema (DeepSeek replaces that with its own json_object).
pub(crate) fn build_body(req: &Request, dialect: Dialect) -> Value {
    let own: &[&str] = match dialect {
        Dialect::Plain => &[],
        Dialect::DeepSeek => &[DEEPSEEK_REASONING],
    };
    let mut messages = vec![json!({"role": "system", "content": req.system})];
    messages.extend(build_messages(
        &super::own_reasoning(&req.messages, own),
        dialect,
    ));
    let mut body = json!({"model": req.model, "messages": messages});
    let obj = body.as_object_mut().expect("object");
    if let Some(schema) = &req.output_schema {
        obj.insert(
            "response_format".into(),
            json!({"type": "json_schema", "json_schema": {"name": "output", "schema": schema, "strict": true}}),
        );
    }
    if !req.tools.is_empty() {
        obj.insert(
            "tools".into(),
            json!(
                req.tools
                    .iter()
                    .map(|t| json!({
                        "type": "function",
                        "function": {"name": t.name, "description": t.description, "parameters": t.schema},
                    }))
                    .collect::<Vec<_>>()
            ),
        );
        if super::tool_calls_withheld() {
            obj.insert("tool_choice".into(), json!("none"));
        }
    }
    if let Some(max) = req.max_output_tokens {
        obj.insert("max_tokens".into(), json!(max));
    }
    body
}

impl Chat<'_> {
    fn send(&self, body: &Value, req: &Request) -> Result<reqwest::blocking::Response> {
        let client = reqwest::blocking::Client::new();
        retry_send(
            || {
                let mut b = client.post(&self.url).json(body);
                if let Some(token) = self.bearer {
                    b = b.bearer_auth(token);
                }
                b
            },
            timeout_for(req),
        )
    }

    pub(crate) fn complete(&self, body: &Value, req: &Request) -> Result<Response> {
        let resp = self.send(body, req)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let rate_limits = super::capture_rate_limits(resp.headers(), "x-ratelimit-");
        let raw: Value = resp
            .json()
            .with_context(|| format!("parse {} response body", self.vendor))?;
        if !status.is_success() {
            return Err(super::status_error(self.vendor, status, &raw, &headers));
        }
        parse_response(raw, rate_limits, self.dialect)
    }

    pub(crate) fn stream(
        &self,
        body: &Value,
        req: &Request,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<Response> {
        let mut body = body.clone();
        body["stream"] = json!(true);
        body["stream_options"] = json!({"include_usage": true});
        let resp = self.send(&body, req)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() {
            let raw: Value = resp.json().unwrap_or(Value::Null);
            return Err(super::status_error(self.vendor, status, &raw, &headers));
        }
        let rate_limits = super::capture_rate_limits(resp.headers(), "x-ratelimit-");
        let mut out = parse_stream(resp, sink, self.vendor, self.dialect)?;
        out.rate_limits = rate_limits;
        Ok(out)
    }
}

/// The reply's usage. On `DeepSeek` the prompt splits into cache hits
/// (`cache_read`) and misses (`input`), priced apart, and the reasoning
/// tokens are read; on `Plain` the prompt is all `input`.
fn read_usage(u: &Value, dialect: Dialect) -> Usage {
    let num = |v: &Value| v.as_u64();
    let prompt = num(&u["prompt_tokens"]).unwrap_or(0);
    let output = num(&u["completion_tokens"]).unwrap_or(0);
    if dialect == Dialect::Plain {
        return Usage {
            input: prompt,
            output,
            ..Default::default()
        };
    }
    let hits = num(&u["prompt_cache_hit_tokens"])
        .or_else(|| num(&u["prompt_tokens_details"]["prompt_cache_hit_tokens"]))
        .or_else(|| num(&u["prompt_tokens_details"]["cached_tokens"]))
        .unwrap_or(0);
    let misses = num(&u["prompt_cache_miss_tokens"])
        .or_else(|| num(&u["prompt_tokens_details"]["prompt_cache_miss_tokens"]))
        .unwrap_or(prompt.saturating_sub(hits));
    Usage {
        input: misses,
        output,
        cache_read: hits,
        cache_write: 0,
        reasoning: num(&u["completion_tokens_details"]["reasoning_tokens"]).unwrap_or(0),
    }
}

fn read_stop(reason: Option<&str>) -> Stop {
    match reason {
        Some("stop") => Stop::EndTurn,
        Some("tool_calls") => Stop::ToolUse,
        Some("length") => Stop::MaxTokens,
        Some(other) => Stop::Other(other.to_string()),
        None => Stop::Other("unknown".into()),
    }
}

fn reasoning_block(text: String) -> Block {
    Block::Reasoning {
        raw: json!({"type": DEEPSEEK_REASONING, "reasoning_content": text}),
    }
}

/// One tool call being assembled by index across `delta.tool_calls` chunks:
/// the id and function name usually arrive once, in the first chunk for
/// that index, and the arguments arrive as string fragments after.
#[derive(Default)]
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

fn parse_stream(
    resp: reqwest::blocking::Response,
    sink: &mut dyn FnMut(StreamEvent),
    vendor: &str,
    dialect: Dialect,
) -> Result<Response> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls: BTreeMap<u64, ToolCallAccum> = BTreeMap::new();
    let mut usage = Usage::default();
    let mut stop = Stop::EndTurn;

    read_events(resp, |event: SseEvent| {
        let data: Value = match serde_json::from_str(&event.data) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        if let Some(err) = data.get("error") {
            let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
            anyhow::bail!("{vendor} stream error: {msg}");
        }
        if let Some(u) = data.get("usage")
            && !u.is_null()
        {
            usage = read_usage(u, dialect);
        }
        let Some(choice) = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(());
        };
        if let Some(delta) = choice.get("delta") {
            if dialect == Dialect::DeepSeek
                && let Some(r) = delta.get("reasoning_content").and_then(Value::as_str)
            {
                reasoning.push_str(r);
            }
            if let Some(t) = delta.get("content").and_then(Value::as_str)
                && !t.is_empty()
            {
                text.push_str(t);
                sink(StreamEvent::TextDelta(t.to_string()));
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tool_calls {
                    let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let entry = calls.entry(index).or_default();
                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                        entry.id = id.to_string();
                    }
                    if let Some(function) = tc.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            entry.name.push_str(name);
                        }
                        if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                            entry.arguments.push_str(args);
                        }
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            stop = read_stop(Some(reason));
        }
        Ok(())
    })?;

    let mut blocks = Vec::new();
    if !reasoning.is_empty() {
        let block = reasoning_block(reasoning);
        if let Block::Reasoning { raw } = &block {
            sink(StreamEvent::Reasoning(raw.clone()));
        }
        blocks.push(block);
    }
    if !text.is_empty() {
        blocks.push(Block::Text { text });
    }
    for (_, call) in calls {
        let input: Value = if call.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&call.arguments).unwrap_or(Value::Null)
        };
        sink(StreamEvent::ToolUse {
            id: call.id.clone(),
            name: call.name.clone(),
            input: input.clone(),
        });
        blocks.push(Block::ToolUse {
            id: call.id,
            name: call.name,
            input,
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
        raw: json!({"streamed": true}),
        rate_limits: None,
    })
}

fn parse_response(raw: Value, rate_limits: Option<Value>, dialect: Dialect) -> Result<Response> {
    let choice = raw
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or(Value::Null);
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let mut blocks = Vec::new();
    if dialect == Dialect::DeepSeek
        && let Some(r) = message.get("reasoning_content").and_then(Value::as_str)
        && !r.is_empty()
    {
        blocks.push(reasoning_block(r.to_string()));
    }
    if let Some(text) = message.get("content").and_then(Value::as_str)
        && !text.is_empty()
    {
        blocks.push(Block::Text {
            text: text.to_string(),
        });
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let args_str = call
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(args_str).unwrap_or(Value::Null);
            blocks.push(Block::ToolUse {
                id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                input,
            });
        }
    }
    let stop = read_stop(choice.get("finish_reason").and_then(Value::as_str));
    let usage = read_usage(raw.get("usage").unwrap_or(&Value::Null), dialect);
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
