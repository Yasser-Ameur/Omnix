//! DeepSeek's API on its OpenAI format: Chat Completions at
//! `https://api.deepseek.com/chat/completions` with `Authorization: Bearer`
//! (api-docs.deepseek.com, read 2026-10-02), through the wire `local` uses
//! (`chat.rs`). Thinking is on, as it is by default on the API, and said
//! so explicitly; a route's effort becomes `reasoning_effort` (`low`,
//! `high`, `max`), and `none` turns thinking off. The reasoning comes back
//! as `reasoning_content`, kept as an opaque `Reasoning` block, and every
//! earlier turn's goes back on its assistant message, which the API
//! requires once tools are offered (a 400 without it). A schema asks for
//! `json_object`, the JSON output DeepSeek documents, with the schema and
//! the word json in the system prompt as its guide says. A 429 (the
//! account's concurrency limit) is the router's, read by `retry_send` with
//! any `retry-after` or `x-ratelimit-*` header it carries; DeepSeek's page
//! documents none. The Anthropic format endpoint
//! (`https://api.deepseek.com/anthropic`) is not used.

use anyhow::Result;
use serde_json::{Value, json};

use crate::model::{Request, Response, StreamEvent};

use super::Provider;
use super::chat::{Chat, Dialect, build_body};

/// The largest `max_tokens` DeepSeek takes, 384K, on every model.
pub const MAX_OUTPUT_TOKENS: u32 = 393_216;

/// The efforts a route may name for this provider, as `reasoning_effort`
/// takes them.
pub const EFFORTS: &[&str] = &["low", "high", "max"];

pub struct DeepSeekProvider {
    pub id: String,
    pub base_url: String,
    pub key: String,
}

impl DeepSeekProvider {
    pub fn new(base_url: impl Into<String>, key: impl Into<String>) -> Self {
        DeepSeekProvider {
            id: "deepseek".into(),
            base_url: base_url.into(),
            key: key.into(),
        }
    }

    fn chat(&self) -> Chat<'_> {
        Chat {
            vendor: "deepseek",
            url: format!("{}/chat/completions", self.base_url.trim_end_matches('/')),
            bearer: Some(&self.key),
            dialect: Dialect::DeepSeek,
        }
    }
}

/// A route's effort as DeepSeek reads it: `None` for thinking off, else the
/// `reasoning_effort` to send (`Some(None)` leaves DeepSeek's default,
/// `high`), on the vendor's own map (its thinking mode page, read
/// 2026-10-02): `minimal` and `low` to `low`; `medium`, `high` and `xhigh`
/// to `high`; `ultra` and `max` to `max`.
fn thinking(effort: Option<&str>) -> Option<Option<&'static str>> {
    match effort {
        None => Some(None),
        Some("none" | "off" | "disabled") => None,
        Some("low" | "minimal") => Some(Some("low")),
        Some("ultra" | "max") => Some(Some("max")),
        Some(_) => Some(Some("high")),
    }
}

pub(crate) fn body(req: &Request) -> Value {
    let mut body = build_body(req, Dialect::DeepSeek);
    match thinking(req.effort.as_deref()) {
        Some(effort) => {
            body["thinking"] = json!({"type": "enabled"});
            if let Some(effort) = effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
        None => body["thinking"] = json!({"type": "disabled"}),
    }
    if let Some(schema) = &req.output_schema {
        body["response_format"] = json!({"type": "json_object"});
        let guide = format!(
            "Reply with one json object and nothing else, matching this JSON Schema:\n{schema}"
        );
        let system = &mut body["messages"][0]["content"];
        *system = json!(match system.as_str() {
            Some(s) if !s.is_empty() => format!("{s}\n\n{guide}"),
            _ => guide,
        });
    }
    if let Some(max) = req.max_output_tokens {
        body["max_tokens"] = json!(max.min(MAX_OUTPUT_TOKENS));
    }
    body
}

impl Provider for DeepSeekProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        self.chat().complete(&body(req), req)
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        self.chat().stream(&body(req), req, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Block, Message, Role, Stop, ToolSpec};
    use crate::providers::ProviderError;
    use crate::providers::chat::DEEPSEEK_REASONING;
    use httpmock::MockServer;

    fn req(model: &str) -> Request {
        Request {
            model: model.into(),
            system: "be terse".into(),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text {
                    text: "list the files".into(),
                }],
            }],
            tools: vec![ToolSpec {
                name: "run_command".into(),
                description: "d".into(),
                schema: json!({"type": "object"}),
                strict: false,
                parallel_safe: false,
            }],
            ..Default::default()
        }
    }

    fn body_of(r: &httpmock::HttpMockRequest) -> Value {
        serde_json::from_slice(r.body().as_ref()).unwrap()
    }

    #[test]
    fn a_request_posts_chat_completions_with_the_bearer_key_and_thinking_on() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .header("authorization", "Bearer sk-test")
                .is_true(|r| {
                    let b = body_of(r);
                    b["thinking"]["type"] == "enabled"
                        && b.get("reasoning_effort").is_none()
                        && b["model"] == "deepseek-v4-pro"
                        && b["tools"][0]["function"]["name"] == "run_command"
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2}
            }));
        });
        let p = DeepSeekProvider::new(server.base_url(), "sk-test");
        let resp = p.complete(&req("deepseek-v4-pro")).unwrap();
        mock.assert();
        assert_eq!(resp.stop, Stop::EndTurn);
    }

    #[test]
    fn a_routes_effort_maps_to_reasoning_effort_and_none_turns_thinking_off() {
        for (effort, sent) in [
            ("low", Some("low")),
            ("medium", Some("high")),
            ("high", Some("high")),
            ("xhigh", Some("high")),
            ("ultra", Some("max")),
            ("max", Some("max")),
        ] {
            let mut r = req("deepseek-flash");
            r.effort = Some(effort.into());
            let b = body(&r);
            assert_eq!(b["thinking"]["type"], "enabled", "{effort}");
            assert_eq!(b["reasoning_effort"].as_str(), sent, "{effort}");
        }
        let mut r = req("deepseek-flash");
        r.effort = Some("none".into());
        let b = body(&r);
        assert_eq!(b["thinking"]["type"], "disabled");
        assert!(b.get("reasoning_effort").is_none());
    }

    #[test]
    fn a_schema_asks_for_a_json_object_and_names_the_schema_in_the_system_prompt() {
        let mut r = req("deepseek-flash");
        r.output_schema = Some(json!({"type": "object", "required": ["n"]}));
        r.max_output_tokens = Some(1_000_000);
        let b = body(&r);
        assert_eq!(b["response_format"], json!({"type": "json_object"}));
        let system = b["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with("be terse"));
        assert!(system.contains("json object") && system.contains("\"required\""));
        assert_eq!(b["max_tokens"], MAX_OUTPUT_TOKENS);
    }

    /// The round trip the API requires with tools: the first reply's
    /// reasoning comes back as an opaque block, and the next request sends
    /// it as that assistant message's `reasoning_content`, beside its tool
    /// call, before the tool result.
    #[test]
    fn every_earlier_turns_reasoning_goes_back_with_its_tool_calls() {
        let server = MockServer::start();
        let first = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .is_true(|r| body_of(r)["messages"].as_array().unwrap().len() == 2);
            then.status(200).json_body(json!({
                "choices": [{"message": {
                    "role": "assistant", "content": "",
                    "reasoning_content": "I should list the folder.",
                    "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "run_command", "arguments": "{\"command\":[\"ls\"]}"}}]
                }, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 9, "completion_tokens_details": {"reasoning_tokens": 6}}
            }));
        });
        let p = DeepSeekProvider::new(server.base_url(), "k");
        let mut r = req("deepseek-v4-pro");
        let reply = p.complete(&r).unwrap();
        first.assert();
        assert_eq!(reply.stop, Stop::ToolUse);
        assert_eq!(reply.usage.reasoning, 6);
        match &reply.message.content[0] {
            Block::Reasoning { raw } => {
                assert_eq!(raw["type"], DEEPSEEK_REASONING);
                assert_eq!(raw["reasoning_content"], "I should list the folder.");
            }
            other => panic!("expected the reasoning first, got {other:?}"),
        }

        r.messages.push(reply.message);
        r.messages.push(Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                id: "c1".into(),
                content: json!("a.txt"),
                is_error: false,
            }],
        });
        let second = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .is_true(|r| {
                    let b = body_of(r);
                    let m = b["messages"].as_array().unwrap();
                    m.len() == 4
                        && m[2]["role"] == "assistant"
                        && m[2]["reasoning_content"] == "I should list the folder."
                        && m[2]["tool_calls"][0]["id"] == "c1"
                        && m[3]["role"] == "tool"
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"role": "assistant", "content": "a.txt", "reasoning_content": "done"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 3}
            }));
        });
        let last = p.complete(&r).unwrap();
        second.assert();
        assert_eq!(last.stop, Stop::EndTurn);
    }

    #[test]
    fn another_vendors_reasoning_is_never_sent_as_reasoning_content() {
        let mut r = req("deepseek-flash");
        r.messages.push(Message {
            role: Role::Assistant,
            content: vec![
                Block::Reasoning {
                    raw: json!({"type": "thinking", "thinking": "x", "signature": "s"}),
                },
                Block::Text { text: "hi".into() },
            ],
        });
        let b = body(&r);
        assert!(b["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn a_stream_reads_reasoning_text_tool_calls_and_cache_hits() {
        let server = MockServer::start();
        let sse = concat!(
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"more\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":80,\"prompt_cache_miss_tokens\":20,\"completion_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .is_true(|r| body_of(r)["stream"] == true);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = DeepSeekProvider::new(server.base_url(), "k");
        let mut reasoning = Vec::new();
        let mut deltas = Vec::new();
        let resp = p
            .stream(&req("deepseek-v4-pro"), &mut |ev| match ev {
                StreamEvent::Reasoning(raw) => reasoning.push(raw),
                StreamEvent::TextDelta(t) => deltas.push(t),
                _ => {}
            })
            .unwrap();
        assert_eq!(reasoning.len(), 1);
        assert_eq!(reasoning[0]["reasoning_content"], "think more");
        assert_eq!(deltas, vec!["hi".to_string()]);
        assert_eq!(resp.stop, Stop::ToolUse);
        assert_eq!(resp.usage.input, 20, "input is the cache misses");
        assert_eq!(resp.usage.cache_read, 80, "cache_read is the cache hits");
        assert_eq!(resp.usage.reasoning, 3);
        assert!(matches!(resp.message.content[0], Block::Reasoning { .. }));
        assert!(matches!(resp.message.content[2], Block::ToolUse { .. }));
    }

    #[test]
    fn a_429_is_a_rate_limit_with_its_retry_after_never_retried_here() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions");
            then.status(429)
                .header("retry-after", "7")
                .header("x-ratelimit-reset-requests", "7s")
                .json_body(json!({"error": {"message": "Rate limit reached"}}));
        });
        let p = DeepSeekProvider::new(server.base_url(), "k");
        let e = p.complete(&req("deepseek-v4-pro")).unwrap_err();
        mock.assert_calls(1);
        match e.downcast_ref::<ProviderError>() {
            Some(ProviderError::RateLimited {
                retry_after,
                headers,
            }) => {
                assert_eq!(*retry_after, Some(std::time::Duration::from_secs(7)));
                assert_eq!(
                    headers.as_ref().unwrap()["x-ratelimit-reset-requests"],
                    "7s"
                );
            }
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }
}
