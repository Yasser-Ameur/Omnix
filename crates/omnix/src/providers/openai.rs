//! OpenAI Responses API, non-streaming, `store: false` so nothing sits on
//! OpenAI's servers between turns. A reasoning item is opaque
//! (`encrypted_content`, requested via `include`) and is echoed back
//! unmodified with every `function_call_output`, the shape the API expects
//! when a tool call followed a reasoning turn.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::model::{Block, Message, Request, Response, Role, Stop, StreamEvent, Usage};
use crate::schema;

use super::sse::{SseEvent, read_events};
use super::{Provider, retry_send, timeout_for};

pub struct OpenAiProvider {
    pub id: String,
    pub base_url: String,
    pub api_key: String,
}

impl OpenAiProvider {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        OpenAiProvider {
            id: "openai".into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn text_part_type(role: Role) -> &'static str {
    match role {
        Role::User => "input_text",
        Role::Assistant => "output_text",
    }
}

fn value_to_output_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Flattens Omnix messages into Responses API `input` items: a message item
/// per text block, a `function_call` per tool use, a `function_call_output`
/// per tool result, and a reasoning item echoed verbatim.
fn build_input(messages: &[Message]) -> Vec<Value> {
    let mut items = Vec::new();
    for m in messages {
        for block in &m.content {
            match block {
                Block::Text { text } => items.push(json!({
                    "type": "message",
                    "role": role_str(m.role),
                    "content": [{"type": text_part_type(m.role), "text": text}],
                })),
                Block::ToolUse { id, name, input } => items.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                })),
                Block::ToolResult { id, content, .. } => items.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": value_to_output_string(content),
                })),
                // Echoed exactly as the model produced it.
                Block::Reasoning { raw } => items.push(raw.clone()),
                Block::Image {
                    media_type, data, ..
                } => items.push(json!({
                    "type": "message",
                    "role": role_str(m.role),
                    "content": [{
                        "type": "input_image",
                        "image_url": format!("data:{media_type};base64,{data}"),
                    }],
                })),
            }
        }
    }
    items
}

fn build_body(req: &Request) -> Result<Value> {
    let mut body = json!({
        "model": req.model,
        "instructions": req.system,
        "input": build_input(&super::own_reasoning(&req.messages, &["reasoning"])),
        "store": false,
        "include": ["reasoning.encrypted_content"],
    });
    let obj = body.as_object_mut().expect("object");
    if let Some(max) = req.max_output_tokens {
        obj.insert("max_output_tokens".into(), json!(max));
    }
    if let Some(effort) = &req.effort {
        obj.insert("reasoning".into(), json!({"effort": effort}));
    }
    if let Some(schema) = &req.output_schema {
        let normalised = schema::for_openai(schema)?;
        obj.insert(
            "text".into(),
            json!({"format": {"type": "json_schema", "name": "output", "schema": normalised, "strict": true}}),
        );
    }
    if let Some(cache_key) = &req.cache_key {
        obj.insert("prompt_cache_key".into(), json!(cache_key));
    }
    if !req.tools.is_empty() {
        obj.insert(
            "tools".into(),
            json!(
                req.tools
                    .iter()
                    .map(|t| json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.schema,
                        "strict": true,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
        if super::tool_calls_withheld() {
            obj.insert("tool_choice".into(), json!("none"));
        }
    }
    Ok(body)
}

/// Turns one `output` item (a `message`, `function_call` or `reasoning`
/// item) into an Omnix block, shared by the non-streaming parse and by
/// `response.output_item.done` while streaming, since both see the same
/// item shape once an item is finished. The bool is whether this item was a
/// function call, for the caller's `Stop::ToolUse` decision.
fn output_item_to_block(item: &Value) -> (Option<Block>, bool) {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => {
            let text = item
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter(|p| p.get("type").and_then(Value::as_str) == Some("output_text"))
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            (Some(Block::Text { text }), false)
        }
        Some("function_call") => {
            let args_str = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(args_str).unwrap_or(Value::Null);
            (
                Some(Block::ToolUse {
                    id: item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    input,
                }),
                true,
            )
        }
        Some("reasoning") => (Some(Block::Reasoning { raw: item.clone() }), false),
        _ => (None, false),
    }
}

fn parse_response(raw: Value, rate_limits: Option<Value>) -> Result<Response> {
    let output = raw
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut blocks = Vec::new();
    let mut saw_function_call = false;
    for item in &output {
        let (block, was_call) = output_item_to_block(item);
        if was_call {
            saw_function_call = true;
        }
        if let Some(block) = block {
            blocks.push(block);
        }
    }
    let incomplete_reason = raw
        .get("incomplete_details")
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    let stop = if raw.get("status").and_then(Value::as_str) == Some("incomplete")
        && incomplete_reason == Some("max_output_tokens")
    {
        Stop::MaxTokens
    } else if saw_function_call {
        Stop::ToolUse
    } else if raw.get("status").and_then(Value::as_str) == Some("incomplete") {
        Stop::Other(incomplete_reason.unwrap_or("incomplete").to_string())
    } else {
        Stop::EndTurn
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
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write: 0,
        reasoning: usage_raw
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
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

impl Provider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        let body = build_body(req)?;
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/v1/responses", self.base_url);
        let resp = retry_send(
            || client.post(&url).bearer_auth(&self.api_key).json(&body),
            timeout_for(req),
        )?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let rate_limits = super::capture_rate_limits(resp.headers(), "x-ratelimit-");
        let raw: Value = resp.json().context("parse OpenAI response body")?;
        if !status.is_success() {
            return Err(super::status_error("openai", status, &raw, &headers));
        }
        parse_response(raw, rate_limits)
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        let mut body = build_body(req)?;
        body["stream"] = json!(true);
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/v1/responses", self.base_url);
        let resp = retry_send(
            || client.post(&url).bearer_auth(&self.api_key).json(&body),
            timeout_for(req),
        )?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() {
            let raw: Value = resp.json().unwrap_or(Value::Null);
            return Err(super::status_error("openai", status, &raw, &headers));
        }
        let rate_limits = super::capture_rate_limits(resp.headers(), "x-ratelimit-");
        let mut out = parse_stream(resp, sink)?;
        out.rate_limits = rate_limits;
        Ok(out)
    }
}

fn parse_stream(
    resp: reqwest::blocking::Response,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<Response> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut saw_function_call = false;
    let mut usage = Usage::default();
    let mut stop = Stop::EndTurn;
    // Text streamed for a message item not yet done: a stream a Stop ended
    // keeps it as the reply (the contract's abort row).
    let mut open_text = String::new();

    read_events(resp, |event: SseEvent| {
        let data: Value = match serde_json::from_str(&event.data) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        let event_type = event
            .event
            .as_deref()
            .or_else(|| data.get("type").and_then(Value::as_str))
            .unwrap_or("");
        match event_type {
            "response.output_text.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                open_text.push_str(delta);
                sink(StreamEvent::TextDelta(delta.to_string()));
            }
            "response.output_item.done" => {
                let Some(item) = data.get("item") else {
                    return Ok(());
                };
                if item.get("type").and_then(Value::as_str) == Some("message") {
                    open_text.clear();
                }
                let (block, was_call) = output_item_to_block(item);
                if was_call {
                    saw_function_call = true;
                }
                if let Some(block) = block {
                    match &block {
                        Block::ToolUse { id, name, input } => sink(StreamEvent::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        }),
                        Block::Reasoning { raw } => sink(StreamEvent::Reasoning(raw.clone())),
                        _ => {}
                    }
                    blocks.push(block);
                }
            }
            "response.completed" => {
                let response = data.get("response").unwrap_or(&Value::Null);
                usage = usage_from(response);
                stop = if saw_function_call {
                    Stop::ToolUse
                } else {
                    Stop::EndTurn
                };
            }
            "response.incomplete" => {
                let response = data.get("response").unwrap_or(&Value::Null);
                usage = usage_from(response);
                let reason = response
                    .get("incomplete_details")
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str);
                stop = if reason == Some("max_output_tokens") {
                    Stop::MaxTokens
                } else {
                    Stop::Other(reason.unwrap_or("incomplete").to_string())
                };
            }
            "error" => {
                let msg = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("openai stream error");
                anyhow::bail!("openai stream error: {msg}");
            }
            // Argument deltas and their `.done` companion are ignored the
            // way Codex's own client ignores them: the whole call arrives
            // on `response.output_item.done`.
            _ => {}
        }
        Ok(())
    })?;

    if !open_text.is_empty() {
        blocks.push(Block::Text { text: open_text });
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

fn usage_from(response: &Value) -> Usage {
    let usage_raw = response.get("usage").cloned().unwrap_or(Value::Null);
    Usage {
        input: usage_raw
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: usage_raw
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read: usage_raw
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write: 0,
        reasoning: usage_raw
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::MockServer;
    use serde_json::json;

    #[test]
    fn an_image_block_goes_out_as_an_input_image_data_url() {
        let items = build_input(&[Message {
            role: Role::User,
            content: vec![
                Block::Text {
                    text: "what is this".into(),
                },
                Block::Image {
                    media_type: "image/jpeg".into(),
                    data: "/9j/".into(),
                    path: None,
                },
            ],
        }]);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[1]["content"][0],
            json!({"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/"})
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
    fn a_text_reply_round_trips_usage_including_cache_and_reasoning() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/responses")
                .header("authorization", "Bearer k1");
            then.status(200).json_body(json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "hello"}]}],
                "usage": {
                    "input_tokens": 10, "output_tokens": 6,
                    "input_tokens_details": {"cached_tokens": 4},
                    "output_tokens_details": {"reasoning_tokens": 2}
                }
            }));
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("gpt-6-sol")).unwrap();
        mock.assert();
        assert_eq!(resp.stop, Stop::EndTurn);
        assert_eq!(resp.usage.cache_read, 4);
        assert_eq!(resp.usage.reasoning, 2);
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "hello"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_structured_output_request_is_strict_with_every_property_required() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/responses")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["text"]["format"]["schema"]["additionalProperties"] == false
                });
            then.status(200).json_body(json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "{}"}]}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("gpt-6-sol");
        r.output_schema =
            Some(json!({"type": "object", "properties": {"verdict": {"type": "string"}}}));
        let p = OpenAiProvider::new(server.base_url(), "k1");
        p.complete(&r).unwrap();
        mock.assert();
    }

    #[test]
    fn a_function_call_reply_parses_into_block_tool_use_and_stop_tool_use() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(200).json_body(json!({
                "status": "completed",
                "output": [{"type": "function_call", "call_id": "c1", "name": "grep", "arguments": "{\"q\":\"x\"}"}],
                "usage": {"input_tokens": 3, "output_tokens": 1}
            }));
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("gpt-6-sol")).unwrap();
        assert_eq!(resp.stop, Stop::ToolUse);
        match &resp.message.content[0] {
            Block::ToolUse { id, name, input } => {
                assert_eq!(id, "c1");
                assert_eq!(name, "grep");
                assert_eq!(input["q"], "x");
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn incomplete_max_output_tokens_maps_to_stop_max_tokens() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(200).json_body(json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "cut off"}]}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("gpt-6-sol")).unwrap();
        assert_eq!(resp.stop, Stop::MaxTokens);
    }

    #[test]
    fn a_429_is_not_retried_and_surfaces_immediately() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(429)
                .header("retry-after", "1")
                .body("slow down");
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let err = p.complete(&req("gpt-6-sol")).unwrap_err();
        assert_eq!(
            mock.calls(),
            1,
            "a 429 is returned to the router, never retried here"
        );
        assert!(err.to_string().contains("rate limited"));
    }

    #[test]
    fn a_cache_key_is_sent_as_prompt_cache_key() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/responses")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["prompt_cache_key"] == "run-123"
                });
            then.status(200).json_body(json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut r = req("gpt-6-sol");
        r.cache_key = Some("run-123".into());
        let p = OpenAiProvider::new(server.base_url(), "k1");
        p.complete(&r).unwrap();
        mock.assert();
    }

    #[test]
    fn streaming_text_deltas_arrive_in_order_and_usage_is_read() {
        let server = MockServer::start();
        let sse = concat!(
            "event: response.output_text.delta\ndata: {\"delta\":\"hel\"}\n\n",
            "event: response.output_text.delta\ndata: {\"delta\":\"lo\"}\n\n",
            "event: response.output_item.done\ndata: {\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}}\n\n",
            "event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let mut deltas = Vec::new();
        let mut usage = None;
        let resp = p
            .stream(&req("gpt-6-sol"), &mut |ev| match ev {
                StreamEvent::TextDelta(t) => deltas.push(t),
                StreamEvent::Usage(u) => usage = Some(u),
                _ => {}
            })
            .unwrap();
        assert_eq!(deltas, vec!["hel".to_string(), "lo".to_string()]);
        let usage = usage.expect("usage event seen");
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 4);
        assert_eq!(resp.stop, Stop::EndTurn);
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "hello"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_streaming_function_call_arrives_whole_from_output_item_done() {
        let server = MockServer::start();
        let sse = concat!(
            "event: response.output_item.done\ndata: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"grep\",\"arguments\":\"{\\\"q\\\":\\\"x\\\"}\"}}\n\n",
            "event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let mut tool_calls = Vec::new();
        let resp = p
            .stream(&req("gpt-6-sol"), &mut |ev| {
                if let StreamEvent::ToolUse { id, name, input } = ev {
                    tool_calls.push((id, name, input));
                }
            })
            .unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].0, "c1");
        assert_eq!(tool_calls[0].2["q"], "x");
        assert_eq!(resp.stop, Stop::ToolUse);
    }

    #[test]
    fn openai_ratelimit_headers_are_captured_on_the_response() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/responses");
            then.status(200)
                .header("x-ratelimit-limit-requests", "5000")
                .header("x-ratelimit-remaining-tokens", "199900")
                .header("content-type", "application/json")
                .json_body(json!({
                    "status": "completed",
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "hi"}]}],
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }));
        });
        let p = OpenAiProvider::new(server.base_url(), "k1");
        let resp = p.complete(&req("gpt-6-sol")).unwrap();
        let captured = resp.rate_limits.expect("rate limit headers captured");
        assert_eq!(captured["x-ratelimit-limit-requests"], "5000");
        assert_eq!(captured["x-ratelimit-remaining-tokens"], "199900");
        assert!(captured.get("content-type").is_none());
    }

    #[test]
    fn a_mid_stream_disconnect_surfaces_as_an_error() {
        let base_url = crate::providers::sse::spawn_truncated_sse_server(
            "event: response.output_text.delta\ndata: {\"delta\":\"hel",
        );
        let p = OpenAiProvider::new(base_url, "k1");
        let err = p.stream(&req("gpt-6-sol"), &mut |_| {}).unwrap_err();
        assert!(!err.to_string().is_empty());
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
        let plain = build_body(&r).unwrap();
        assert!(plain.get("tool_choice").is_none());
        let body = crate::providers::without_tool_calls(|| build_body(&r).unwrap());
        assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["tool_choice"], json!("none"));
    }
}
