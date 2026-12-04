//! Endpoint probing for `setup` and `doctor`. The omnix library has no
//! lighter weight reachability check than a completion (no `/models` call,
//! no ping): its `Provider` trait is one method, `complete`. Rather than add
//! `reqwest` to this app to hit a vendor's models endpoint directly, the
//! probe spends the one cheap request it needs through the same
//! `Provider` every real turn uses, capped at one output token.

use omnix::model::{Block, Message, Request, Role};
use omnix::providers::Provider;

/// `true` when `provider` answers a one token completion for `model`.
pub fn probe(provider: &dyn Provider, model: &str) -> bool {
    let req = Request {
        model: model.to_string(),
        system: String::new(),
        messages: vec![Message {
            role: Role::User,
            content: vec![Block::Text {
                text: "ping".into(),
            }],
        }],
        output_schema: None,
        effort: None,
        max_output_tokens: Some(1),
        tools: Vec::new(),
        timeout_secs: 10,
        cache_key: None,
        max_budget_usd: 0.0,
        // Unresolved (the context budget, `docs/omnix.md` 1b): a probe never
        // runs `Router::run`, the one place that would resolve
        // `context_window` from a price row, so it stays at the default
        // that turns Anthropic's context editing off for this one token
        // call.
        context_window: 0,
        last_input_tokens: 0,
    };
    provider.complete(&req).is_ok()
}

/// The cheapest priced model per vendor, for a probe that should cost as
/// close to nothing as a real request can (`docs/omnix.md` section 3).
///
/// `local` has no fixed catalogue, and a server answers 404 for a model it
/// has not pulled, so its probe asks with a model the server listed
/// (`local_listed`): the one a configured route names when the server
/// lists it, else the first listed. With nothing listed it falls back to a
/// configured route's model, and with neither there is no model to ask
/// with: `None`.
pub fn cheapest_model(
    provider: &str,
    cfg: &crate::config::Config,
    local_listed: &[String],
) -> Option<String> {
    match provider {
        "anthropic" => Some("claude-haiku-4-5".into()),
        "openai" => Some("gpt-6-luna".into()),
        "deepseek" => Some("deepseek-flash".into()),
        _ => {
            let mut configured = cfg
                .routes
                .values()
                .flat_map(|r| &r.candidates)
                .filter(|c| c.provider == "local")
                .map(|c| &c.model);
            configured
                .clone()
                .find(|m| local_listed.contains(m))
                .or_else(|| local_listed.first())
                .or_else(|| configured.next())
                .cloned()
        }
    }
}

/// Where `omnix setup local` caches the ids its server answered, read by `GET
/// /routes`' `models` and `omnix doctor`.
const LOCAL_MODELS_FILE: &str = "local-models.json";

/// The ids `GET <base_url>/v1/models` answers (OpenAI's list shape, which
/// Ollama, llama.cpp and LM Studio all serve), or `None` when the server is
/// not reachable or answers something else.
pub fn fetch_local_models(base_url: &str) -> Option<Vec<String>> {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let body: serde_json::Value = client
        .get(url)
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .ok()?;
    Some(
        body["data"]
            .as_array()?
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect(),
    )
}

pub fn cache_local_models(home: &std::path::Path, ids: &[String]) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    std::fs::write(home.join(LOCAL_MODELS_FILE), serde_json::to_vec(ids)?)
}

/// The ids the last `omnix setup local` cached, empty before one ran.
pub fn cached_local_models(home: &std::path::Path) -> Vec<String> {
    std::fs::read(home.join(LOCAL_MODELS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_local_reads_the_v1_models_ids_and_caches_them_for_the_catalog() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/v1/models");
            then.status(200)
                .json_body(serde_json::json!({"object": "list", "data": [{"id": "qwen3:8b"}, {"id": "gpt-oss:20b"}]}));
        });
        let ids = fetch_local_models(&format!("{}/", server.base_url())).unwrap();
        assert_eq!(ids, ["qwen3:8b", "gpt-oss:20b"]);
        let home = tempfile::tempdir().unwrap();
        assert!(cached_local_models(home.path()).is_empty());
        cache_local_models(home.path(), &ids).unwrap();
        assert_eq!(cached_local_models(home.path()), ids);
    }

    #[test]
    fn an_unreachable_local_server_lists_nothing() {
        assert_eq!(fetch_local_models("http://127.0.0.1:9"), None);
    }
}
