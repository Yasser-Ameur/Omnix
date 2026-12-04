//! The flat model list: every candidate of every `[routes.*]`
//! table as one row, for `omnix models`, `GET /models` and a script. Gemini
//! CLI's `--list-models` is the bar. It reads the config and the cached
//! local model list only: no network and no key.

use std::collections::BTreeMap;

use omnix::prices::Price;
use serde_json::{Value, json};

use crate::config::Config;

/// One candidate: the provider, the model, the effort levels the provider
/// accepts for it, its window and its price row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub provider: String,
    pub model: String,
    pub efforts: Vec<String>,
    /// `prices::context_window`: the price row's window, a Claude alias
    /// resolving to its id's row, else `DEFAULT_CONTEXT_WINDOW`.
    pub context_window: u64,
    /// Never set for a plan or a free candidate, whatever a row of the same
    /// model name says.
    pub price: Option<Price>,
    /// How the candidate is paid for: `token` (a price row), `plan` (a
    /// subscription transport), `free` (local) or `unpriced`.
    pub billing: &'static str,
    /// The catalog's short name for the model (`sonnet`, `fable`), when it
    /// has one.
    pub alias: Option<String>,
    /// The vendor says a plan run of this model may bill usage credits
    /// (Fable on `claude_code`), though `billing` is `plan`.
    pub credits: bool,
}

impl Row {
    /// `GET /models`' and `omnix models --json`' shape. `price` is the row
    /// `GET /routes` gives a candidate, `null` with none.
    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "model": self.model,
            "efforts": self.efforts,
            "context_window": self.context_window,
            "price": self.price,
            "billing": self.billing,
            "alias": self.alias,
            "credits": self.credits,
        })
    }

    /// `provider/model  efforts  context_window  price`.
    pub fn line(&self, prices: &BTreeMap<String, Price>) -> String {
        let efforts = if self.efforts.is_empty() {
            "-".to_string()
        } else {
            self.efforts.join(",")
        };
        let window = self.context_window;
        let mut line = format!(
            "{}/{}  {efforts}  {window}  {}",
            self.provider,
            self.model,
            price_label(&self.provider, &self.model, prices)
        );
        if let Some(alias) = &self.alias {
            line.push_str(&format!("  alias {alias}"));
        }
        if self.credits {
            line.push_str("  may bill usage credits");
        }
        line
    }
}

/// How `omnix routes` and `omnix models` say what a candidate costs: a
/// local model is free, a subscription transport is paid by the plan (a
/// per million figure would misstate it), the rest read their price row.
pub fn price_label(provider: &str, model: &str, prices: &BTreeMap<String, Price>) -> String {
    if provider == "local" {
        "free".to_string()
    } else if provider == "claude_code" || provider == "codex" {
        "plan".to_string()
    } else {
        prices
            .get(model)
            .map(|p| format!("${:.2} in / ${:.2} out per million", p.input, p.output))
            .unwrap_or_else(|| "unpriced".into())
    }
}

/// How `provider`'s `model` is paid for (`Row::billing`).
pub fn billing(provider: &str, model: &str, prices: &BTreeMap<String, Price>) -> &'static str {
    match provider {
        "local" => "free",
        "claude_code" | "codex" => "plan",
        _ if prices.contains_key(model) => "token",
        _ => "unpriced",
    }
}

/// The candidates of every route in config order, a provider and model pair
/// two routes share listed once, filtered to `provider` when given.
pub fn rows(
    cfg: &Config,
    prices: &BTreeMap<String, Price>,
    local: &[String],
    provider: Option<&str>,
) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    for route in cfg.routes.values() {
        for c in &route.candidates {
            if provider.is_some_and(|p| p != c.provider)
                || out
                    .iter()
                    .any(|r| r.provider == c.provider && r.model == c.model)
            {
                continue;
            }
            let billing = billing(&c.provider, &c.model, prices);
            // The catalog entry the candidate names, by id or by alias: it
            // carries the alias and the credits flag. The window is the
            // one rule the router and the run loop use.
            let entry = omnix::providers::catalog::models(&c.provider, prices, local)
                .into_iter()
                .find(|e| e.model == c.model || e.alias.as_deref() == Some(c.model.as_str()));
            let window = omnix::prices::context_window(prices, &c.model);
            out.push(Row {
                provider: c.provider.clone(),
                model: c.model.clone(),
                efforts: crate::serve::candidate_efforts(&c.provider, &c.model, local),
                context_window: window,
                price: if billing == "token" {
                    prices.get(&c.model).copied()
                } else {
                    None
                },
                billing,
                alias: entry.as_ref().and_then(|e| e.alias.clone()),
                credits: entry.as_ref().is_some_and(|e| e.credits),
            });
        }
    }
    out
}
