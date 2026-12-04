//! An OpenAI-compatible Chat Completions server: Ollama, llama.cpp, LM
//! Studio, vLLM. No cost: `prices::cost` has no entry for a local model,
//! which is free to run. The wire is
//! `chat.rs`'s, shared with `deepseek`.

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::model::{Request, Response, StreamEvent};

use super::Provider;
use super::chat::{Chat, Dialect, build_body};

pub struct LocalProvider {
    pub id: String,
    pub base_url: String,
    pub bearer: Option<String>,
    /// Passed through as `keep_alive` on every request when set; Ollama
    /// reads it to decide how long to hold the model in memory (`"0"` frees
    /// it immediately, for a run that hands the GPU to ComfyUI next).
    pub keep_alive: Option<String>,
}

impl LocalProvider {
    pub fn new(base_url: impl Into<String>) -> Self {
        LocalProvider {
            id: "local".into(),
            base_url: base_url.into(),
            bearer: None,
            keep_alive: None,
        }
    }

    fn chat(&self) -> Chat<'_> {
        Chat {
            vendor: "local server",
            url: format!("{}/v1/chat/completions", self.base_url),
            bearer: self.bearer.as_deref(),
            dialect: Dialect::Plain,
        }
    }

    fn body(&self, req: &Request) -> serde_json::Value {
        let mut body = build_body(req, Dialect::Plain);
        if let Some(keep_alive) = &self.keep_alive {
            body["keep_alive"] = json!(keep_alive);
        }
        body
    }
}

impl Provider for LocalProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn complete(&self, req: &Request) -> Result<Response> {
        self.chat().complete(&self.body(req), req)
    }

    fn stream(&self, req: &Request, sink: &mut dyn FnMut(StreamEvent)) -> Result<Response> {
        self.chat().stream(&self.body(req), req, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Block, Message, Role, Stop};
    use httpmock::MockServer;
    use serde_json::{Value, json};

    fn build_messages(messages: &[Message]) -> Vec<Value> {
        super::super::chat::build_messages(messages, Dialect::Plain)
    }

    fn build_body(req: &Request) -> Value {
        super::super::chat::build_body(req, Dialect::Plain)
    }

    #[test]
    fn an_image_block_makes_the_content_a_text_then_image_url_list() {
        let out = build_messages(&[Message {
            role: Role::User,
            content: vec![
                Block::Text {
                    text: "colour?".into(),
                },
                Block::Image {
                    media_type: "image/png".into(),
                    data: "iVBO".into(),
                    path: None,
                },
            ],
        }]);
        assert_eq!(
            out[0]["content"],
            json!([
                {"type": "text", "text": "colour?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBO"}},
            ])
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
    fn a_text_reply_reports_prompt_and_completion_tokens() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/chat/completions");
            then.status(200).json_body(json!({
                "choices": [{"message": {"role": "assistant", "content": "hi there"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 3}
            }));
        });
        let p = LocalProvider::new(server.base_url());
        let resp = p.complete(&req("gpt-oss:20b")).unwrap();
        mock.assert();
        assert_eq!(resp.stop, Stop::EndTurn);
        assert_eq!(resp.usage.input, 8);
        assert_eq!(resp.usage.output, 3);
    }

    #[test]
    fn keep_alive_is_sent_through_when_configured() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["keep_alive"] == "5m"
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let mut p = LocalProvider::new(server.base_url());
        p.keep_alive = Some("5m".into());
        p.complete(&req("gpt-oss:20b")).unwrap();
        mock.assert();
    }

    #[test]
    fn a_structured_output_request_carries_response_format() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["response_format"]["type"] == "json_schema"
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "{}"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let mut r = req("gpt-oss:20b");
        r.output_schema = Some(json!({"type": "object"}));
        let p = LocalProvider::new(server.base_url());
        p.complete(&r).unwrap();
        mock.assert();
    }

    #[test]
    fn a_tool_call_reply_parses_into_block_tool_use() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/chat/completions");
            then.status(200).json_body(json!({
                "choices": [{
                    "message": {"content": "", "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "grep", "arguments": "{\"q\":\"x\"}"}}]},
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 2, "completion_tokens": 2}
            }));
        });
        let p = LocalProvider::new(server.base_url());
        let resp = p.complete(&req("gpt-oss:20b")).unwrap();
        assert_eq!(resp.stop, Stop::ToolUse);
        match &resp.message.content[0] {
            Block::ToolUse { name, .. } => assert_eq!(name, "grep"),
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn streaming_text_deltas_arrive_in_order_and_usage_is_read() {
        let server = MockServer::start();
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = LocalProvider::new(server.base_url());
        let mut deltas = Vec::new();
        let mut usage = None;
        let resp = p
            .stream(&req("gpt-oss:20b"), &mut |ev| match ev {
                StreamEvent::TextDelta(t) => deltas.push(t),
                StreamEvent::Usage(u) => usage = Some(u),
                _ => {}
            })
            .unwrap();
        assert_eq!(deltas, vec!["hel".to_string(), "lo".to_string()]);
        let usage = usage.expect("usage event seen");
        assert_eq!(usage.input, 8);
        assert_eq!(usage.output, 2);
        assert_eq!(resp.stop, Stop::EndTurn);
        match &resp.message.content[0] {
            Block::Text { text } => assert_eq!(text, "hello"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_streaming_tool_call_is_accumulated_by_index_and_arrives_whole() {
        let server = MockServer::start();
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"grep\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse);
        });
        let p = LocalProvider::new(server.base_url());
        let mut tool_calls = Vec::new();
        let resp = p
            .stream(&req("gpt-oss:20b"), &mut |ev| {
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
    fn openai_compatible_ratelimit_headers_are_captured_on_the_response() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/chat/completions");
            then.status(200)
                .header("x-ratelimit-limit-requests", "600")
                .header("x-ratelimit-remaining-requests", "599")
                .header("content-type", "application/json")
                .json_body(json!({
                    "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }));
        });
        let p = LocalProvider::new(server.base_url());
        let resp = p.complete(&req("gpt-oss:20b")).unwrap();
        let captured = resp.rate_limits.expect("rate limit headers captured");
        assert_eq!(captured["x-ratelimit-limit-requests"], "600");
        assert_eq!(captured["x-ratelimit-remaining-requests"], "599");
        assert!(captured.get("content-type").is_none());
    }

    #[test]
    fn a_mid_stream_disconnect_surfaces_as_an_error() {
        let base_url = crate::providers::sse::spawn_truncated_sse_server(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hel",
        );
        let p = LocalProvider::new(base_url);
        let err = p.stream(&req("gpt-oss:20b"), &mut |_| {}).unwrap_err();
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
        let plain = build_body(&r);
        assert!(plain.get("tool_choice").is_none());
        let body = crate::providers::without_tool_calls(|| build_body(&r));
        assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["tool_choice"], json!("none"));
    }
}

/// Frees a model Ollama is holding in VRAM, for a run that hands the GPU to
/// ComfyUI next. Ollama documents `keep_alive: 0` on `/api/generate` as an
/// immediate unload, rather than waiting out the model's normal idle timer.
#[allow(clippy::items_after_test_module)]
pub fn ollama_unload(base_url: &str, model: &str) -> Result<()> {
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("{base_url}/api/generate"))
        .json(&json!({"model": model, "keep_alive": 0}))
        .send()
        .context("send ollama unload request")?;
    if !resp.status().is_success() {
        bail!("ollama unload responded {}", resp.status());
    }
    Ok(())
}
