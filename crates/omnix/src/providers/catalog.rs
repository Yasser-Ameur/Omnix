//! The models each provider offers, declared once: the
//! server's `GET /routes` lists them beside a route's candidates, a turn may
//! pin any of them, `omnix doctor` prints them and setup writes the first
//! as a candidate. Windows and prices come from `prices.rs`, so a
//! model listed here without a price row reads as unpriced, never free.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::prices::Price;

/// The Claude models Claude Code accepts, from its model page
/// (https://code.claude.com/docs/en/model-config, read 2026-10-02) and
/// `claude --help`'s `--model` line (CLI 2.1.288): current models first in
/// the order setup writes them, each with the alias that names it and
/// the effort levels the page lists for it (Haiku 4.5 and Sonnet 4.5 none).
/// Fable 5.2, Mythos 5.2 and Haiku 5.5 come from Anthropic's models
/// overview (as of 2026-11-12), with no alias: the
/// aliases are Claude Code's own and its page was not reread.
const CLAUDE: &[(&str, Option<&str>, &[&str])] = &[
    ("claude-sonnet-5-5", Some("sonnet"), FIVE_LEVELS),
    ("claude-opus-5-5", Some("opus"), FIVE_LEVELS),
    ("claude-fable-5-1", Some("fable"), FIVE_LEVELS),
    ("claude-haiku-4-5", Some("haiku"), &[]),
    ("claude-fable-5-2", None, FIVE_LEVELS),
    ("claude-mythos-5-2", None, FIVE_LEVELS),
    ("claude-haiku-5-5", None, FIVE_LEVELS),
    ("claude-sonnet-5", None, FIVE_LEVELS),
    ("claude-fable-5", None, FIVE_LEVELS),
    ("claude-opus-5", None, FIVE_LEVELS),
    ("claude-opus-4-8", None, FIVE_LEVELS),
    ("claude-opus-4-7", None, FIVE_LEVELS),
    ("claude-opus-4-6", None, &["low", "medium", "high", "max"]),
    ("claude-sonnet-4-6", None, &["low", "medium", "high", "max"]),
    ("claude-sonnet-4-5", None, &[]),
];

const FIVE_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// The models Codex's models page names (https://learn.chatgpt.com/docs/models,
/// where developers.openai.com/codex/models redirects, read 2026-10-03), in
/// its order: Astra and Sol 6.1 take every level its config reference lists
/// for `model_reasoning_effort` (`low` through `ultra`), Luna stops at
/// `max`, and GPT-5.5 (retiring 2026-10-14) has no level the page names.
const CODEX: &[(&str, &[&str])] = &[
    ("gpt-6-astra", SIX_LEVELS),
    ("gpt-6.1-sol", SIX_LEVELS),
    ("gpt-6-luna", FIVE_LEVELS),
    ("gpt-5.5", &[]),
];

const SIX_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// DeepSeek's models (`prices.rs`' rows, read 2026-10-02): V4 Pro, Flash,
/// and the legacy `deepseek-v4-flash` id Flash still serves.
const DEEPSEEK: &[&str] = &["deepseek-v4-pro", "deepseek-flash", "deepseek-v4-flash"];

/// The levels OpenAI's own effort takes (`serve.rs`'s `efforts_for`). An
/// `anthropic` entry keeps its model's own list, the one `CLAUDE` holds:
/// Anthropic lists all five levels on the current Claude models and
/// none on Haiku 4.5, where `effort` errors.
const API_LEVELS: &[&str] = &["low", "medium", "high"];

/// The effort the API runs `model` at when a request names none
/// (Anthropic's model migration guide): `high` on Fable 5.2, Mythos 5.2, Fable 5.1,
/// Sonnet 5.5, Sonnet 5 and Opus 5, `high` on Sonnet 4.6 (Sonnet 4.6
/// "defaults to `high`") and on Opus 4.8, 4.7 and 4.6 ("Claude Opus 5 and
/// earlier Opus models default to `high`"), `medium` on Opus 5.5 and Haiku
/// 5.5; `None` where Anthropic names no default. Omnix sends no effort on
/// its own, so this is what such a request runs at.
pub fn default_effort(model: &str) -> Option<&'static str> {
    match id_for_alias(model).unwrap_or(model) {
        "claude-fable-5-2" | "claude-mythos-5-2" | "claude-fable-5-1" | "claude-sonnet-5-5"
        | "claude-sonnet-5" | "claude-opus-5" | "claude-sonnet-4-6" | "claude-opus-4-8"
        | "claude-opus-4-7" | "claude-opus-4-6" => Some("high"),
        "claude-opus-5-5" | "claude-haiku-5-5" => Some("medium"),
        _ => None,
    }
}

/// The Claude plan models in the order a route lists them: Sonnet 5.5
/// first, then Opus 5.5, Fable 5.1 and Haiku 4.5.
pub const PLAN_MODELS: &[&str] = &[
    "claude-sonnet-5-5",
    "claude-opus-5-5",
    "claude-fable-5-1",
    "claude-haiku-4-5",
];

/// One model a provider offers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub provider: String,
    pub model: String,
    pub alias: Option<String>,
    /// The price row's window; `None` for a model with no row (a local one).
    pub context_window: Option<u64>,
    pub efforts: Vec<String>,
    /// The level the API runs the model at when none is sent
    /// (`default_effort`), `None` where Anthropic names none.
    pub default_effort: Option<String>,
    pub price: Option<Price>,
    /// The vendor says a plan run of this model may bill usage credits
    /// (Fable on `claude_code`), which both clients mark.
    pub credits: bool,
    /// The peak hours rate (`prices::PEAK_SUFFIX`) where the model has one
    /// (DeepSeek); `price` is then the off-peak row.
    pub peak: Option<Price>,
}

/// The most output tokens one request to `model` may ask for
/// (the Max Output column of Anthropic's models overview): 128K on every Claude model this
/// catalog lists but Haiku 4.5's 64K and Sonnet 4.5, which the table no
/// longer names. A Claude alias takes its id's; `None` for anything else.
pub fn max_output(model: &str) -> Option<u32> {
    let model = id_for_alias(model).unwrap_or(model);
    match model {
        "claude-haiku-4-5" => Some(64_000),
        "claude-sonnet-4-5" => None,
        _ if CLAUDE.iter().any(|(id, _, _)| *id == model) => Some(128_000),
        _ => None,
    }
}

/// Whether `model` thinks when a request leaves `thinking` out (the
/// Anthropic's models table and migration guide): the Fable and Mythos
/// lines, Opus 5.5 and 5, Sonnet 5.5 and 5, Haiku 5.5. Their thinking
/// counts against `max_tokens`, so a request to one gets room for it;
/// every other model keeps the provider's default.
pub fn thinks_by_default(model: &str) -> bool {
    matches!(
        id_for_alias(model).unwrap_or(model),
        "claude-fable-5-2"
            | "claude-mythos-5-2"
            | "claude-fable-5-1"
            | "claude-mythos-5-1"
            | "claude-fable-5"
            | "claude-mythos-5"
            | "claude-opus-5-5"
            | "claude-opus-5"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5"
            | "claude-haiku-5-5"
    )
}

/// The Claude id a short alias (`sonnet`, `opus`, `fable`, `haiku`) names,
/// `None` for anything else, an id included.
pub fn id_for_alias(alias: &str) -> Option<&'static str> {
    CLAUDE
        .iter()
        .find(|(_, a, _)| *a == Some(alias))
        .map(|(id, _, _)| *id)
}

/// Whether a plan run of `model` on `provider` may bill usage credits:
/// Claude Code's model page bills Fable past the plan's own allowance.
pub fn bills_credits(provider: &str, model: &str) -> bool {
    provider == "claude_code" && model.starts_with("claude-fable")
}

/// The effort levels `provider` takes for `model`, or `None` when the
/// catalog does not list `model` for `provider`.
pub fn efforts(provider: &str, model: &str, local: &[String]) -> Option<Vec<String>> {
    match provider {
        "claude_code" | "anthropic" => CLAUDE
            .iter()
            .find(|(id, _, _)| *id == model)
            .map(|(_, _, levels)| levels.iter().map(|l| l.to_string()).collect()),
        "openai" => openai_ids()
            .iter()
            .any(|id| id == model)
            .then(|| API_LEVELS.iter().map(|l| l.to_string()).collect()),
        "deepseek" => DEEPSEEK.contains(&model).then(|| {
            crate::providers::deepseek::EFFORTS
                .iter()
                .map(|l| l.to_string())
                .collect()
        }),
        "codex" => CODEX
            .iter()
            .find(|(id, _)| *id == model)
            .map(|(_, levels)| levels.iter().map(|l| l.to_string()).collect()),
        "local" => local.iter().any(|id| id == model).then(Vec::new),
        _ => None,
    }
}

/// Whether a request to `model` asks for summarized thinking: the
/// Anthropic's models whose `thinking.display` defaults to `omitted` (every
/// thinking block comes back empty) and that accept `summarized` with
/// adaptive thinking: Fable 5.2, Mythos 5.2, Fable 5.1, Opus 5.5, Sonnet
/// 5.5 and Haiku 5.5.
pub fn summarizes_thinking(model: &str) -> bool {
    matches!(
        id_for_alias(model).unwrap_or(model),
        "claude-fable-5-2"
            | "claude-mythos-5-2"
            | "claude-fable-5-1"
            | "claude-opus-5-5"
            | "claude-sonnet-5-5"
            | "claude-haiku-5-5"
    )
}

/// Whether `model` takes the server side `fallbacks` parameter in its
/// `"default"` form (Anthropic's model migration guide): Fable 5.2, Mythos 5.2,
/// Fable 5.1, Opus 5.5 and Sonnet 5.5. Haiku 5.5 has no server side
/// fallback (a list of models there is a 400), so it is not one.
pub fn server_fallbacks(model: &str) -> bool {
    matches!(
        id_for_alias(model).unwrap_or(model),
        "claude-fable-5-2"
            | "claude-mythos-5-2"
            | "claude-fable-5-1"
            | "claude-opus-5-5"
            | "claude-sonnet-5-5"
    )
}

/// Whether `provider` takes `level` for `model` (a Claude alias read as its
/// id): false for a model the catalog does not list or one with no levels.
pub fn takes_effort(provider: &str, model: &str, level: &str) -> bool {
    let model = match provider {
        "claude_code" | "anthropic" => id_for_alias(model).unwrap_or(model),
        _ => model,
    };
    efforts(provider, model, &[]).is_some_and(|levels| levels.iter().any(|l| l == level))
}

/// Every model `provider` offers, in the catalog's order. `local` is the
/// list `GET <base_url>/v1/models` answered at setup, empty before.
pub fn models(provider: &str, prices: &BTreeMap<String, Price>, local: &[String]) -> Vec<Entry> {
    let ids: Vec<(String, Option<&str>)> = match provider {
        "claude_code" | "anthropic" => CLAUDE
            .iter()
            .map(|(id, alias, _)| (id.to_string(), *alias))
            .collect(),
        "openai" => openai_ids().into_iter().map(|id| (id, None)).collect(),
        "deepseek" => DEEPSEEK.iter().map(|id| (id.to_string(), None)).collect(),
        "codex" => CODEX.iter().map(|(id, _)| (id.to_string(), None)).collect(),
        "local" => local.iter().map(|id| (id.clone(), None)).collect(),
        _ => Vec::new(),
    };
    ids.into_iter()
        .map(|(model, alias)| {
            let price = prices.get(&model).copied();
            Entry {
                provider: provider.to_string(),
                efforts: efforts(provider, &model, local).unwrap_or_default(),
                default_effort: matches!(provider, "claude_code" | "anthropic")
                    .then(|| default_effort(&model))
                    .flatten()
                    .map(str::to_string),
                alias: alias.map(str::to_string),
                context_window: price.map(|p| p.context_window),
                price,
                credits: bills_credits(provider, &model),
                peak: prices
                    .get(&format!("{model}{}", crate::prices::PEAK_SUFFIX))
                    .copied(),
                model,
            }
        })
        .collect()
}

/// The OpenAI ids the default price table knows (every row neither a
/// Claude nor a DeepSeek one, nor a peak hours row).
fn openai_ids() -> Vec<String> {
    crate::prices::default_table()
        .into_keys()
        .filter(|m| {
            !m.starts_with("claude")
                && !m.starts_with("deepseek")
                && !m.contains(crate::prices::PEAK_SUFFIX)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prices::default_table;

    #[test]
    fn claude_code_lists_every_plan_model_first_with_its_alias_window_and_price() {
        let entries = models("claude_code", &default_table(), &[]);
        let first: Vec<&str> = entries.iter().take(4).map(|e| e.model.as_str()).collect();
        assert_eq!(first, PLAN_MODELS);
        let aliases: Vec<Option<&str>> =
            entries.iter().take(4).map(|e| e.alias.as_deref()).collect();
        assert_eq!(
            aliases,
            [Some("sonnet"), Some("opus"), Some("fable"), Some("haiku")]
        );
        assert!(entries.iter().any(|e| e.model == "claude-sonnet-5"));
        for e in &entries {
            assert!(e.price.is_some(), "{} has a price row", e.model);
            assert!(e.context_window.is_some(), "{} has a window", e.model);
        }
        let haiku = entries
            .iter()
            .find(|e| e.model == "claude-haiku-4-5")
            .unwrap();
        assert_eq!(haiku.context_window, Some(200_000));
        assert!(haiku.efforts.is_empty(), "Haiku 4.5 takes no effort");
        let opus = entries
            .iter()
            .find(|e| e.model == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.context_window, Some(1_000_000));
        assert_eq!(opus.efforts, FIVE_LEVELS);
        assert!(!opus.credits);
        let fable = entries
            .iter()
            .find(|e| e.model == "claude-fable-5-1")
            .unwrap();
        assert!(fable.credits, "Fable on the plan may bill usage credits");
        for (id, window) in [
            ("claude-fable-5-2", 1_000_000),
            ("claude-mythos-5-2", 1_000_000),
            ("claude-haiku-5-5", 1_000_000),
        ] {
            let e = entries.iter().find(|e| e.model == id).expect(id);
            assert_eq!(e.context_window, Some(window), "{id}");
            assert_eq!(e.alias, None, "{id}");
        }
        let api = models("anthropic", &default_table(), &[]);
        assert!(
            api.iter().all(|e| !e.credits),
            "an API key bills dollars, never credits"
        );
    }

    #[test]
    fn every_listed_claude_model_has_its_max_output() {
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-haiku-5-5",
            "claude-opus-5-5",
        ] {
            assert_eq!(max_output(id), Some(128_000), "{id}");
        }
        assert_eq!(max_output("claude-haiku-4-5"), Some(64_000));
        assert_eq!(max_output("haiku"), Some(64_000), "an alias takes its id's");
        assert_eq!(max_output("gpt-6-luna"), None);
    }

    /// Anthropic gives Sonnet 4.6 and the Opus 4 line a `high` default.
    #[test]
    fn the_older_opus_and_sonnet_4_6_default_to_high() {
        for id in [
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ] {
            assert_eq!(default_effort(id), Some("high"), "{id}");
        }
    }

    #[test]
    fn anthropic_keeps_each_models_own_levels_and_default() {
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ] {
            assert_eq!(efforts("anthropic", id, &[]).unwrap(), FIVE_LEVELS, "{id}");
        }
        assert_eq!(
            efforts("anthropic", "claude-haiku-4-5", &[]),
            Some(Vec::new())
        );
        assert_eq!(efforts("anthropic", "gpt-6-luna", &[]), None);
        assert_eq!(default_effort("claude-opus-5-5"), Some("medium"));
        assert_eq!(default_effort("claude-haiku-5-5"), Some("medium"));
        assert_eq!(default_effort("claude-fable-5-2"), Some("high"));
        assert_eq!(default_effort("claude-sonnet-5-5"), Some("high"));
        assert_eq!(default_effort("claude-haiku-4-5"), None);
        let api = models("anthropic", &default_table(), &[]);
        let opus = api.iter().find(|e| e.model == "claude-opus-5-5").unwrap();
        assert_eq!(opus.default_effort.as_deref(), Some("medium"));
        assert!(
            models("openai", &default_table(), &[])
                .iter()
                .all(|e| e.default_effort.is_none())
        );
        assert!(takes_effort("anthropic", "claude-opus-5-5", "max"));
        assert!(!takes_effort("anthropic", "claude-haiku-4-5", "low"));
    }

    #[test]
    fn openai_lists_the_price_tables_openai_ids_and_every_one_is_priced() {
        let table = default_table();
        let entries = models("openai", &table, &[]);
        let mut listed: Vec<&str> = entries.iter().map(|e| e.model.as_str()).collect();
        listed.sort();
        let mut priced: Vec<&str> = table
            .keys()
            .map(String::as_str)
            .filter(|m| m.starts_with("gpt"))
            .collect();
        priced.sort();
        assert_eq!(listed, priced);
    }

    #[test]
    fn deepseek_lists_its_three_models_with_1m_windows_its_efforts_and_off_peak_and_peak_prices() {
        let entries = models("deepseek", &default_table(), &[]);
        let ids: Vec<&str> = entries.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(
            ids,
            ["deepseek-v4-pro", "deepseek-flash", "deepseek-v4-flash"]
        );
        for e in &entries {
            assert_eq!(e.context_window, Some(1_000_000), "{}", e.model);
            assert_eq!(e.efforts, ["low", "high", "max"], "{}", e.model);
            assert!(!e.credits);
        }
        let pro = &entries[0];
        assert_eq!(pro.price.map(|p| (p.input, p.output)), Some((0.66, 1.98)));
        assert_eq!(pro.peak.map(|p| (p.input, p.output)), Some((1.32, 3.96)));
        assert!(
            models("openai", &default_table(), &[])
                .iter()
                .all(|e| e.model.starts_with("gpt"))
        );
    }

    #[test]
    fn local_lists_what_setup_cached_with_no_window() {
        let local = vec!["qwen3:8b".to_string()];
        let entries = models("local", &default_table(), &local);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model, "qwen3:8b");
        assert_eq!(entries[0].context_window, None);
        assert_eq!(efforts("local", "qwen3:8b", &local), Some(Vec::new()));
        assert_eq!(efforts("local", "other", &local), None);
    }

    #[test]
    fn codex_lists_the_models_its_page_names_with_their_levels_and_windows() {
        let entries = models("codex", &default_table(), &[]);
        let ids: Vec<&str> = entries.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(ids, ["gpt-6-astra", "gpt-6.1-sol", "gpt-6-luna", "gpt-5.5"]);
        let six = ["low", "medium", "high", "xhigh", "max", "ultra"];
        assert_eq!(entries[0].efforts, six);
        assert_eq!(entries[1].efforts, six);
        assert_eq!(entries[2].efforts, FIVE_LEVELS, "Luna stops at max");
        assert!(
            entries[3].efforts.is_empty(),
            "the page names no level for 5.5"
        );
        for e in &entries[..3] {
            assert_eq!(e.context_window, Some(1_050_000), "{}", e.model);
        }
        assert_eq!(entries[3].context_window, None, "no row, no guessed window");
        assert!(entries.iter().all(|e| !e.credits && e.alias.is_none()));
        assert_eq!(
            efforts("codex", "gpt-6-luna", &[]),
            Some(FIVE_LEVELS.iter().map(|l| l.to_string()).collect())
        );
        assert_eq!(efforts("codex", "claude-sonnet-5-5", &[]), None);
    }
}
