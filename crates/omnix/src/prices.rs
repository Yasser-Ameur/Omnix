//! Prices per million tokens, read 2026-09-26 (`docs/omnix.md` section 3).
//! `[prices]` in `config.toml` overrides this table because it moves; the table
//! itself is the honest default. An unknown model prices as `None`, never
//! zero, so a silent gap in the table never reads as a free run.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::model::Usage;
use crate::truncate::Policy;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// This model's tool output cap (`docs/omnix.md` 1b), read by `run.rs` when `Limits::output_policy` is
    /// `None`. `None` here (an unknown model, never one this table lists)
    /// falls back to the flat byte cap `Limits::output_cap_bytes` carries,
    /// so a gap in this table falls back to that cap rather than
    /// panicking or guessing a number.
    #[serde(default)]
    pub output_policy: Option<Policy>,
    /// This model's context window in tokens (`docs/omnix.md` 1b), read by `Router::run` onto `Request::context_window`
    /// before dispatch. `#[serde(default)]` to `DEFAULT_CONTEXT_WINDOW` so a
    /// hand written `[prices]` entry in `config.toml` from before this field
    /// existed still parses, at the same "unknown, not zero" fallback this
    /// crate already uses for cost.
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    /// A second rate card for a prompt longer than its `above_tokens`
    /// (Claude Haiku 5.5: $0.10 / $0.50 up to 100K prompt tokens, $0.50 /
    /// $2.50 beyond). `None` on every model with one rate at any length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_prompt: Option<LongPrompt>,
}

/// The rates `cost` uses once a request's prompt (input, cache reads and
/// cache writes together) is longer than `above_tokens`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LongPrompt {
    pub above_tokens: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// The context window a model with no entry in this table, or an entry
/// written before this field existed, is assumed to have: small enough that
/// a provider still turns on context editing rather than silently assuming
/// an oversized window it does not have.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

fn default_context_window() -> u64 {
    DEFAULT_CONTEXT_WINDOW
}

/// A model's per-million rates from its input price and the cache-read
/// fraction the vendor gives it; a one-hour cache write is twice input on
/// both vendors. Every model in `default_table` gets the same starting tool
/// output budget (`Policy::Tokens(4096)`, `docs/omnix.md` 1b): a context
/// sized number rather than a flat 16 KiB, overridable per model by
/// `[prices]` in `config.toml` the same way the dollar rates are.
fn price(input: f64, output: f64, cache_read_fraction: f64, context_window: u64) -> Price {
    Price {
        input,
        output,
        cache_read: input * cache_read_fraction,
        cache_write: input * 2.0,
        output_policy: Some(Policy::Tokens(4096)),
        context_window,
        long_prompt: None,
    }
}

/// Every Claude 5 model's context window: 1M. Anthropic's models overview
/// (https://platform.claude.com/docs/en/about-claude/models/overview, read
/// 2026-10-02) lists 1M for Fable 5.1, Opus 5.5 and Sonnet 5.5 and links
/// Sonnet 5 as a legacy model, whose own page
/// (https://platform.claude.com/docs/en/models/sonnet-5/overview) lists 1M
/// too.
const CLAUDE_5_CONTEXT_WINDOW: u64 = 1_000_000;

/// The longest prompt Claude Haiku 5.5 bills at its lower rate card.
const HAIKU_5_5_SHORT_PROMPT: u64 = 100_000;

/// Claude Haiku 4.5's window, 200K on the same page.
const HAIKU_4_5_CONTEXT_WINDOW: u64 = 200_000;

/// GPT-6's context window, 1.05M in and 128K out (`docs/omnix.md` 3;
/// OpenAI's models page, https://developers.openai.com/api/docs/models,
/// read 2026-10-02, lists 1.05M for gpt-6-astra, gpt-6.1-sol and
/// gpt-6-luna): the window this table prices against is the input side,
/// since that is what a prompt has to fit inside.
const GPT_6_CONTEXT_WINDOW: u64 = 1_050_000;

/// The default price table: every model this crate's providers know about.
/// Prices per million tokens from Anthropic's pricing page
/// (`ANTHROPIC_PRICING_URL`) and OpenAI's (`OPENAI_PRICING_URL`), read
/// 2026-10-02.
pub fn default_table() -> BTreeMap<String, Price> {
    let mut t = BTreeMap::new();
    // Claude (Anthropic's models overview and model migration guide, as of
    // 2026-11-12): cache hits 0.025 of input on
    // Fable 5.2, Mythos 5.2 ($0.20) and Fable 5.1 ($0.25), 0.05 on Opus 5.5
    // ($0.20) and Sonnet 5.5 ($0.10), 0.1 elsewhere (Sonnet 5, $0.20).
    for model in ["claude-fable-5-2", "claude-mythos-5-2"] {
        t.insert(
            model.into(),
            price(8.0, 40.0, 0.025, CLAUDE_5_CONTEXT_WINDOW),
        );
    }
    t.insert(
        "claude-fable-5-1".into(),
        price(10.0, 50.0, 0.025, CLAUDE_5_CONTEXT_WINDOW),
    );
    t.insert(
        "claude-opus-5-5".into(),
        price(4.0, 20.0, 0.05, CLAUDE_5_CONTEXT_WINDOW),
    );
    t.insert(
        "claude-sonnet-5-5".into(),
        price(2.0, 10.0, 0.05, CLAUDE_5_CONTEXT_WINDOW),
    );
    t.insert(
        "claude-sonnet-5".into(),
        price(2.0, 10.0, 0.1, CLAUDE_5_CONTEXT_WINDOW),
    );
    // Haiku 5.5 has two rate cards by prompt length: $0.10 / $0.50 for a
    // prompt of 100K tokens or fewer, $0.50 / $2.50 beyond, cache reads 0.1
    // and one-hour cache writes 2x of whichever input rate applies.
    let mut haiku = price(0.10, 0.50, 0.1, CLAUDE_5_CONTEXT_WINDOW);
    let long = price(0.50, 2.50, 0.1, CLAUDE_5_CONTEXT_WINDOW);
    haiku.long_prompt = Some(LongPrompt {
        above_tokens: HAIKU_5_5_SHORT_PROMPT,
        input: long.input,
        output: long.output,
        cache_read: long.cache_read,
        cache_write: long.cache_write,
    });
    t.insert("claude-haiku-5-5".into(), haiku);
    t.insert(
        "claude-haiku-4-5".into(),
        price(1.0, 5.0, 0.1, HAIKU_4_5_CONTEXT_WINDOW),
    );
    // The older ids Claude Code's model page still names
    // (`providers::catalog`), from the same pricing page, every one caching
    // at 0.1 of input. Fable 5, Opus 5, 4.8 and 4.7 have 1M windows; Opus
    // 4.6 and Sonnet 4.6 200K without the `[1m]` variant (Anthropic's
    // models table lists 1M, but this table also sizes the compaction and
    // clearing triggers of `claude_code`, where these ids run at 200K
    // unless `[1m]` is asked), and Sonnet 4.5,
    // which the page gives no window, the 200K the same family has.
    for (model, input, output, window) in [
        ("claude-fable-5", 10.0, 50.0, CLAUDE_5_CONTEXT_WINDOW),
        ("claude-opus-5", 5.0, 25.0, CLAUDE_5_CONTEXT_WINDOW),
        ("claude-opus-4-8", 5.0, 25.0, CLAUDE_5_CONTEXT_WINDOW),
        ("claude-opus-4-7", 5.0, 25.0, CLAUDE_5_CONTEXT_WINDOW),
        ("claude-opus-4-6", 5.0, 25.0, HAIKU_4_5_CONTEXT_WINDOW),
        ("claude-sonnet-4-6", 3.0, 15.0, HAIKU_4_5_CONTEXT_WINDOW),
        ("claude-sonnet-4-5", 3.0, 15.0, HAIKU_4_5_CONTEXT_WINDOW),
    ] {
        t.insert(model.into(), price(input, output, 0.1, window));
    }
    // OpenAI: cached input 0.1 of input but on gpt-6.1-sol. The GPT-6 models
    // take `GPT_6_CONTEXT_WINDOW`; the two 5.6 models and the codex model
    // have no window on the models page that constant cites, so they take
    // `DEFAULT_CONTEXT_WINDOW` rather than a guessed number.
    t.insert(
        "gpt-6-astra".into(),
        price(10.0, 50.0, 0.1, GPT_6_CONTEXT_WINDOW),
    );
    // gpt-6.1-sol caches at $0.10, half gpt-6-sol's $0.20.
    t.insert(
        "gpt-6.1-sol".into(),
        price(2.0, 10.0, 0.05, GPT_6_CONTEXT_WINDOW),
    );
    t.insert(
        "gpt-6-sol".into(),
        price(2.0, 10.0, 0.1, GPT_6_CONTEXT_WINDOW),
    );
    t.insert(
        "gpt-6-luna".into(),
        price(0.10, 0.50, 0.1, GPT_6_CONTEXT_WINDOW),
    );
    t.insert(
        "gpt-5.6-sol".into(),
        price(4.0, 20.0, 0.1, DEFAULT_CONTEXT_WINDOW),
    );
    t.insert(
        "gpt-5.6-luna".into(),
        price(0.20, 1.20, 0.1, DEFAULT_CONTEXT_WINDOW),
    );
    t.insert(
        "gpt-5.3-codex".into(),
        price(1.75, 14.0, 0.1, DEFAULT_CONTEXT_WINDOW),
    );
    // DeepSeek (`DEEPSEEK_PRICING_URL`, read 2026-10-02): cache hit, cache
    // miss and output, off-peak here and peak under `<model>@peak`; the
    // legacy `deepseek-v4-flash` id is served by Flash at Flash's price.
    for (model, hit, miss, output) in [
        ("deepseek-v4-pro", 0.022, 0.66, 1.98),
        ("deepseek-flash", 0.003, 0.15, 0.60),
        ("deepseek-v4-flash", 0.003, 0.15, 0.60),
    ] {
        t.insert(model.into(), deepseek_price(hit, miss, output));
        t.insert(
            format!("{model}{PEAK_SUFFIX}"),
            deepseek_price(hit * 2.0, miss * 2.0, output * 2.0),
        );
    }
    t
}

/// DeepSeek's pricing page.
pub const DEEPSEEK_PRICING_URL: &str = "https://api-docs.deepseek.com/quick_start/pricing/";

/// Every DeepSeek model's context window, 1M (its max output is
/// `providers::deepseek::MAX_OUTPUT_TOKENS`, 384K).
const DEEPSEEK_CONTEXT_WINDOW: u64 = 1_000_000;

/// A DeepSeek row: a cache miss is `input`, a cache hit `cache_read`; the
/// API bills no cache write, so `cache_write` (never counted) is `input`.
fn deepseek_price(hit: f64, miss: f64, output: f64) -> Price {
    Price {
        input: miss,
        output,
        cache_read: hit,
        cache_write: miss,
        output_policy: Some(Policy::Tokens(4096)),
        context_window: DEEPSEEK_CONTEXT_WINDOW,
        long_prompt: None,
    }
}

/// The suffix naming a model's peak hours row (`deepseek-v4-pro@peak`),
/// which `rate_at` reads in the peak windows and the base row outside them.
/// A `[prices]` override may set either.
pub const PEAK_SUFFIX: &str = "@peak";

/// Whether `unix_secs` falls in DeepSeek's peak hours, read in UTC: 01:00
/// to 04:00 and 06:00 to 10:00, Monday to Friday. DeepSeek also bills
/// Chinese public holidays off-peak; that calendar is not modelled, so a
/// holiday's weekday hours price at peak, never below the bill.
pub fn is_peak(unix_secs: i64) -> bool {
    let hour = unix_secs.rem_euclid(86_400) / 3_600;
    // 1970-01-01 was a Thursday, so this is 0 on a Monday.
    let weekday = (unix_secs.div_euclid(86_400) + 3).rem_euclid(7);
    weekday < 5 && ((1..4).contains(&hour) || (6..10).contains(&hour))
}

/// The context window a run of `model` budgets against: its own price
/// row, else (for a Claude alias such as `sonnet`) the row of the id the
/// alias names, else `DEFAULT_CONTEXT_WINDOW`. The router, the run loop and
/// `omnix models` all read it here, so the list never advertises a window
/// the loop does not use.
pub fn context_window(prices: &BTreeMap<String, Price>, model: &str) -> u64 {
    prices
        .get(model)
        .or_else(|| crate::providers::catalog::id_for_alias(model).and_then(|id| prices.get(id)))
        .map_or(DEFAULT_CONTEXT_WINDOW, |p| p.context_window)
}

/// `model`'s row at `unix_secs`, the time its request started: the peak
/// row inside the peak windows when the table has one, else its own row.
pub fn rate_at<'a>(
    prices: &'a BTreeMap<String, Price>,
    model: &str,
    unix_secs: i64,
) -> Option<&'a Price> {
    if is_peak(unix_secs)
        && let Some(p) = prices.get(&format!("{model}{PEAK_SUFFIX}"))
    {
        return Some(p);
    }
    prices.get(model)
}

/// `budget_price` at the rate in force at `unix_secs` (`rate_at`).
pub fn budget_price_at<'a>(
    prices: &'a BTreeMap<String, Price>,
    provider: &str,
    model: &str,
    unix_secs: i64,
) -> Option<(&'a Price, Option<&'a str>)> {
    match rate_at(prices, model, unix_secs) {
        Some(p) => Some((p, None)),
        None => budget_price(prices, provider, model),
    }
}

/// A subscription transport (`docs/omnix.md` 4.3, ADR-46): the unmodified
/// `claude` or `codex` binary spends the user's plan, never a dollar this
/// table would name. `run.rs` reads this before pricing a turn's usage, so a
/// route through either transport never consults the table at all, and the
/// server logs `cost_usd: null` with `billing: "plan"` instead of a number
/// the vendor never charged. Every other provider (`anthropic`, `openai`,
/// `local`) is priced by the table as always.
pub fn is_subscription_provider(provider: &str) -> bool {
    matches!(provider, "claude_code" | "codex")
}

/// The price a turn counts against the budget at (`docs/omnix.md` 4.3):
/// the model's own row, or, for a model with no row, the dearest row of
/// its provider's vendor (`claude` rows for `anthropic`, `deepseek` rows
/// for `deepseek`, the others for `openai`, every row for any other API
/// provider), named as the second
/// value so the caller can say which price it used; a vendor with no row
/// in the table takes the dearest row of the whole table. Never a free
/// pass: an unpriced model is never skipped by the budget. `None` only for
/// `local`, which bills nothing, a subscription transport, and an empty
/// table.
pub fn budget_price<'a>(
    prices: &'a BTreeMap<String, Price>,
    provider: &str,
    model: &str,
) -> Option<(&'a Price, Option<&'a str>)> {
    if let Some(p) = prices.get(model) {
        return Some((p, None));
    }
    if provider == "local" || is_subscription_provider(provider) {
        return None;
    }
    let dearest = |vendor: &dyn Fn(&str) -> bool| {
        prices
            .iter()
            .filter(|(m, _)| vendor(m))
            .max_by(|a, b| {
                (a.1.input + a.1.output)
                    .partial_cmp(&(b.1.input + b.1.output))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(m, p)| (p, Some(m.as_str())))
    };
    let own = match provider {
        "anthropic" => dearest(&|m| m.starts_with("claude")),
        "openai" => dearest(&|m| !m.starts_with("claude") && !m.starts_with("deepseek")),
        "deepseek" => dearest(&|m| m.starts_with("deepseek")),
        _ => None,
    };
    own.or_else(|| dearest(&|_| true))
}

/// How every command prints a cost: `free` for a `local` model, which costs
/// nothing whether or not a row prices it, a dollar figure, or `unpriced`
/// for any other model with no price row.
pub fn cost_label(provider: &str, cost: Option<f64>) -> String {
    match cost {
        _ if provider == "local" => "free".to_string(),
        Some(c) => format!("${c:.4}"),
        None => "unpriced".to_string(),
    }
}

/// Cost in dollars for one turn's usage against a model's price, or `None`
/// when the model has no entry: an unpriced run is a gap to report, never a
/// free one.
pub fn cost(usage: &Usage, price: Option<&Price>) -> Option<f64> {
    let p = price?;
    let million = 1_000_000.0;
    let prompt = usage.input + usage.cache_read + usage.cache_write;
    let (input, output, cache_read, cache_write) = match p.long_prompt {
        Some(l) if prompt > l.above_tokens => (l.input, l.output, l.cache_read, l.cache_write),
        _ => (p.input, p.output, p.cache_read, p.cache_write),
    };
    Some(
        (usage.input as f64 * input
            + usage.output as f64 * output
            + usage.cache_read as f64 * cache_read
            + usage.cache_write as f64 * cache_write)
            / million,
    )
}

/// The two vendor pricing pages `omnix prices --check` reads (`docs/omnix.md`
/// section 3 names both, read 2026-09-26). Kept as constants rather than
/// literals at the one call site so a test can name them in an assertion
/// without repeating the URL.
pub const ANTHROPIC_PRICING_URL: &str =
    "https://platform.claude.com/docs/en/about-claude/pricing.md";
pub const OPENAI_PRICING_URL: &str = "https://developers.openai.com/api/docs/pricing";

/// What `check_table` found for one model: the table's own numbers always,
/// the page's numbers when a tolerant regex found them, and the verdict of
/// comparing the two.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckRow {
    pub model: String,
    pub table_input: f64,
    pub table_output: f64,
    pub page_input: Option<f64>,
    pub page_output: Option<f64>,
    pub status: CheckStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Differs,
    NotFound,
    /// A row neither page prices: DeepSeek's (`UNCHECKED_REASON`).
    Unchecked,
}

/// Why a DeepSeek row is not checked: its page (`DEEPSEEK_PRICING_URL`)
/// gives three rates per model, at two times of day, which this check's
/// two number reader cannot tell apart, and neither page it reads names
/// DeepSeek.
pub const UNCHECKED_REASON: &str = "unchecked: DeepSeek's page gives cache hit, cache miss and output rates off-peak and peak; compare by hand";

/// A tolerant regex over one vendor page's plain text: the model id with its
/// `-` and `.` separators loosened to any run of spaces, dots or hyphens (a
/// page spells `claude-sonnet-5` as "Claude Sonnet 5"), followed within two
/// hundred characters by two dollar amounts, read as input then output price
/// per million tokens. The page text is untrusted data fetched off the open
/// web: this function only ever extracts two numbers from it, never anything
/// that could be read as an instruction, and a page that mentions the model
/// nowhere near a price simply yields `None`.
fn find_prices(page: &str, model: &str) -> Option<(f64, f64)> {
    let pattern = model
        .split(['-', '.'])
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"[\s.-]*");
    // An id ending in a version number never matches a longer version
    // ("Claude Opus 5" is not the start of "Claude Opus 5.5").
    let end = if model.ends_with(|c: char| c.is_ascii_digit()) {
        r"(?:[^0-9.]|\.[^0-9])"
    } else {
        ""
    };
    let re = regex::Regex::new(&format!(
        r"(?is){pattern}{end}.{{0,200}}?\$\s*([0-9]+(?:\.[0-9]+)?).{{0,200}}?\$\s*([0-9]+(?:\.[0-9]+)?)"
    ))
    .ok()?;
    let caps = re.captures(page)?;
    let input: f64 = caps.get(1)?.as_str().parse().ok()?;
    let output: f64 = caps.get(2)?.as_str().parse().ok()?;
    Some((input, output))
}

/// Dollar amounts differ by rounding, not by content, below half a cent.
fn is_close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.005
}

/// Checks every model in `table` against whichever page names its vendor: a
/// `claude` id against `anthropic_page`, everything else against
/// `openai_page`, the only two vendors this table holds (`docs/omnix.md`
/// 4.2). Pure and offline so it is the whole thing a test exercises; fetching
/// the pages is a separate, thin step (`check_against_pages`).
pub fn check_table(
    table: &BTreeMap<String, Price>,
    anthropic_page: &str,
    openai_page: &str,
) -> Vec<CheckRow> {
    table
        .iter()
        .map(|(model, price)| {
            if model.starts_with("deepseek") {
                return CheckRow {
                    model: model.clone(),
                    table_input: price.input,
                    table_output: price.output,
                    page_input: None,
                    page_output: None,
                    status: CheckStatus::Unchecked,
                };
            }
            let page = if model.starts_with("claude") {
                anthropic_page
            } else {
                openai_page
            };
            match find_prices(page, model) {
                Some((page_input, page_output)) => {
                    let status = if is_close(page_input, price.input)
                        && is_close(page_output, price.output)
                    {
                        CheckStatus::Ok
                    } else {
                        CheckStatus::Differs
                    };
                    CheckRow {
                        model: model.clone(),
                        table_input: price.input,
                        table_output: price.output,
                        page_input: Some(page_input),
                        page_output: Some(page_output),
                        status,
                    }
                }
                None => CheckRow {
                    model: model.clone(),
                    table_input: price.input,
                    table_output: price.output,
                    page_input: None,
                    page_output: None,
                    status: CheckStatus::NotFound,
                },
            }
        })
        .collect()
}

/// Fetches one vendor page as plain text. A non success status is a hard
/// error: a price check that silently treated a 404 as "empty page, nothing
/// found" would read every model as `NotFound` instead of naming the fetch
/// that failed. Builds its own short lived client rather than taking one:
/// `reqwest` is already a dependency of this crate for every provider, and a
/// caller outside it (`apps/omnix`, which deliberately carries no `reqwest`
/// of its own, `probe.rs`) should never need to name the type to run a price
/// check.
fn fetch_page(url: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .context("build the http client for the price check")?;
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("fetch {url}"))?
        .error_for_status()
        .with_context(|| format!("{url} responded with an error status"))?;
    resp.text().with_context(|| format!("read body of {url}"))
}

/// Fetches both vendor pages and checks `table` against them. `anthropic_url`
/// and `openai_url` are parameters, not the constants above, so a test can
/// point this at two httpmock servers instead of the real vendor pages.
pub fn check_against_pages(
    table: &BTreeMap<String, Price>,
    anthropic_url: &str,
    openai_url: &str,
) -> anyhow::Result<Vec<CheckRow>> {
    let anthropic_page = fetch_page(anthropic_url)?;
    let openai_page = fetch_page(openai_url)?;
    Ok(check_table(table, &anthropic_page, &openai_page))
}

/// What `omnix prices --check` leaves behind so `doctor` (both the app's and
/// a host program's) can say when prices were last checked without running
/// the check itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRecord {
    pub checked_at: String,
}

pub const CHECK_RECORD_FILE: &str = "prices-check.json";

impl CheckRecord {
    pub fn save(home: &Path, checked_at: &str) -> std::io::Result<()> {
        std::fs::write(
            home.join(CHECK_RECORD_FILE),
            serde_json::to_string(&CheckRecord {
                checked_at: checked_at.to_string(),
            })
            .unwrap_or_default(),
        )
    }

    /// `None` for a missing or unparsable file, the same "missing is the
    /// documented default" rule the rest of Omnix's own config follows,
    /// rather than a doctor row failing to build over a stray hand edit.
    pub fn load(home: &Path) -> Option<CheckRecord> {
        let text = std::fs::read_to_string(home.join(CHECK_RECORD_FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_read_and_write_rates_follow_the_stated_fractions() {
        let t = default_table();
        let fable = &t["claude-fable-5-1"];
        assert_eq!(fable.cache_read, 10.0 * 0.025);
        assert_eq!(fable.cache_write, 20.0);
        let opus = &t["claude-opus-5-5"];
        assert_eq!(opus.cache_read, 4.0 * 0.05);
        let sonnet = &t["claude-sonnet-5"];
        assert_eq!(sonnet.cache_read, 2.0 * 0.1);
    }

    #[test]
    fn the_current_models_carry_the_vendor_pages_prices_and_windows() {
        let t = default_table();
        for (model, input, output, cache_read, window) in [
            ("claude-fable-5-2", 8.0, 40.0, 0.2, 1_000_000),
            ("claude-mythos-5-2", 8.0, 40.0, 0.2, 1_000_000),
            ("claude-haiku-5-5", 0.10, 0.50, 0.01, 1_000_000),
            ("claude-sonnet-5-5", 2.0, 10.0, 0.1, 1_000_000),
            ("claude-opus-5-5", 4.0, 20.0, 0.2, 1_000_000),
            ("claude-fable-5-1", 10.0, 50.0, 0.25, 1_000_000),
            ("claude-sonnet-5", 2.0, 10.0, 0.2, 1_000_000),
            ("claude-haiku-4-5", 1.0, 5.0, 0.1, 200_000),
            ("claude-opus-5", 5.0, 25.0, 0.5, 1_000_000),
            ("claude-opus-4-6", 5.0, 25.0, 0.5, 200_000),
            ("claude-sonnet-4-6", 3.0, 15.0, 0.3, 200_000),
            ("gpt-6.1-sol", 2.0, 10.0, 0.1, 1_050_000),
            ("gpt-6-sol", 2.0, 10.0, 0.2, 1_050_000),
            ("gpt-6-luna", 0.10, 0.50, 0.01, 1_050_000),
        ] {
            let p = &t[model];
            assert_eq!((p.input, p.output), (input, output), "{model}");
            assert!((p.cache_read - cache_read).abs() < 1e-9, "{model}");
            assert_eq!(p.context_window, window, "{model}");
        }
    }

    #[test]
    fn a_cost_reads_free_for_local_a_dollar_figure_or_unpriced() {
        assert_eq!(cost_label("local", None), "free");
        assert_eq!(cost_label("local", Some(0.0)), "free");
        assert_eq!(cost_label("anthropic", Some(0.0042)), "$0.0042");
        assert_eq!(cost_label("openai", None), "unpriced");
    }

    #[test]
    fn an_unpriced_model_takes_its_vendors_dearest_row_and_local_none() {
        let t = default_table();
        let (_, row) = budget_price(&t, "anthropic", "claude-next").unwrap();
        assert_eq!(row, Some("claude-fable-5-1"));
        let (_, row) = budget_price(&t, "openai", "gpt-next").unwrap();
        assert_eq!(row, Some("gpt-6-astra"));
        let (_, row) = budget_price(&t, "anthropic", "claude-sonnet-5").unwrap();
        assert_eq!(row, None, "a priced model is its own row");
        assert!(budget_price(&t, "local", "gpt-oss:20b").is_none());
    }

    #[test]
    fn an_unpriced_model_whose_vendor_has_no_row_takes_the_dearest_of_the_table() {
        let mut t = default_table();
        t.retain(|m, _| !m.starts_with("claude"));
        let (price, row) = budget_price(&t, "anthropic", "claude-next").unwrap();
        assert_eq!(row, Some("gpt-6-astra"));
        assert_eq!(price.input, 10.0);
    }

    #[test]
    fn claude_code_and_codex_are_the_only_subscription_providers() {
        assert!(is_subscription_provider("claude_code"));
        assert!(is_subscription_provider("codex"));
        assert!(!is_subscription_provider("anthropic"));
        assert!(!is_subscription_provider("openai"));
        assert!(!is_subscription_provider("local"));
    }

    #[test]
    fn deepseek_rows_carry_off_peak_and_peak_rates_and_a_1m_window() {
        let t = default_table();
        for (model, hit, miss, output) in [
            ("deepseek-v4-pro", 0.022, 0.66, 1.98),
            ("deepseek-flash", 0.003, 0.15, 0.60),
            ("deepseek-v4-flash", 0.003, 0.15, 0.60),
        ] {
            let off = &t[model];
            let peak = &t[&format!("{model}@peak")];
            assert_eq!((off.cache_read, off.input, off.output), (hit, miss, output));
            assert!((peak.cache_read - hit * 2.0).abs() < 1e-12, "{model}");
            assert!((peak.input - miss * 2.0).abs() < 1e-12, "{model}");
            assert!((peak.output - output * 2.0).abs() < 1e-12, "{model}");
            assert_eq!(off.context_window, 1_000_000);
            assert_eq!(peak.context_window, 1_000_000);
        }
    }

    #[test]
    fn peak_hours_are_01_to_04_and_06_to_10_utc_on_weekdays() {
        // 2026-10-05 is a Monday; 1_791_158_400 is its 00:00 UTC.
        let monday = 1_791_158_400;
        let at = |day: i64, hour: i64, min: i64| monday + day * 86_400 + hour * 3_600 + min * 60;
        assert!(!is_peak(at(0, 0, 59)));
        assert!(is_peak(at(0, 1, 0)));
        assert!(is_peak(at(0, 3, 59)));
        assert!(!is_peak(at(0, 4, 0)));
        assert!(!is_peak(at(0, 5, 30)));
        assert!(is_peak(at(0, 6, 0)));
        assert!(is_peak(at(4, 9, 59)), "Friday morning");
        assert!(!is_peak(at(0, 10, 0)));
        assert!(!is_peak(at(5, 2, 0)), "Saturday");
        assert!(!is_peak(at(6, 7, 0)), "Sunday");
    }

    #[test]
    fn a_request_is_priced_at_the_rate_in_force_when_it_started() {
        let t = default_table();
        let monday = 1_791_158_400;
        let usage = Usage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            ..Default::default()
        };
        let peak = cost(&usage, rate_at(&t, "deepseek-v4-pro", monday + 2 * 3_600)).unwrap();
        let off = cost(&usage, rate_at(&t, "deepseek-v4-pro", monday + 12 * 3_600)).unwrap();
        assert!((off - (0.66 + 1.98 + 0.022)).abs() < 1e-9, "{off}");
        assert!((peak - 2.0 * off).abs() < 1e-9, "{peak}");
        // A model with no peak row keeps its one rate at any hour.
        assert_eq!(
            rate_at(&t, "claude-sonnet-5", monday + 2 * 3_600),
            t.get("claude-sonnet-5")
        );
        let (row, fallback) =
            budget_price_at(&t, "deepseek", "deepseek-flash", monday + 7 * 3_600).unwrap();
        assert_eq!((row.output, fallback), (1.20, None));
        let (_, fallback) = budget_price_at(&t, "deepseek", "deepseek-next", monday).unwrap();
        assert_eq!(fallback, Some("deepseek-v4-pro@peak"));
    }

    /// Haiku 5.5's prompt of 100,000 tokens is on the lower card, one of
    /// 100,001 (input, cache reads and cache writes together) on the higher.
    #[test]
    fn haiku_5_5_switches_rate_card_past_100k_prompt_tokens() {
        let t = default_table();
        let haiku = &t["claude-haiku-5-5"];
        let at = |input: u64, cache_read: u64| {
            cost(
                &Usage {
                    input,
                    cache_read,
                    output: 1_000_000,
                    ..Default::default()
                },
                Some(haiku),
            )
            .unwrap()
        };
        let short = at(60_000, 40_000);
        let want = (60_000.0 * 0.10 + 40_000.0 * 0.01 + 1_000_000.0 * 0.50) / 1e6;
        assert!((short - want).abs() < 1e-12, "{short}");
        let long = at(60_001, 40_000);
        let want = (60_001.0 * 0.50 + 40_000.0 * 0.05 + 1_000_000.0 * 2.50) / 1e6;
        assert!((long - want).abs() < 1e-12, "{long}");
        // A one-card model never switches.
        let sonnet = &t["claude-sonnet-5-5"];
        let usage = Usage {
            input: 500_000,
            output: 1_000_000,
            ..Default::default()
        };
        assert_eq!(cost(&usage, Some(sonnet)), Some(1.0 + 10.0));
    }

    #[test]
    fn cost_is_none_for_an_unknown_model_never_zero() {
        let usage = Usage {
            input: 1000,
            output: 1000,
            ..Default::default()
        };
        assert_eq!(cost(&usage, None), None);
    }

    #[test]
    fn every_priced_model_defaults_to_a_4096_token_output_policy() {
        let t = default_table();
        for (model, price) in &t {
            assert_eq!(
                price.output_policy,
                Some(Policy::Tokens(4096)),
                "{model} should default to a 4096 token output policy"
            );
        }
    }

    #[test]
    fn cost_sums_every_token_kind_at_its_own_rate() {
        let t = default_table();
        let sonnet = &t["claude-sonnet-5"];
        let usage = Usage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
            reasoning: 0,
        };
        let got = cost(&usage, Some(sonnet)).unwrap();
        assert_eq!(got, 2.0 + 10.0 + 0.2 + 4.0);
    }

    fn small_table() -> BTreeMap<String, Price> {
        let mut t = BTreeMap::new();
        t.insert(
            "claude-sonnet-5".to_string(),
            price(2.0, 10.0, 0.1, DEFAULT_CONTEXT_WINDOW),
        );
        t.insert(
            "gpt-6-sol".to_string(),
            price(2.0, 10.0, 0.1, DEFAULT_CONTEXT_WINDOW),
        );
        t
    }

    #[test]
    fn a_page_that_matches_the_table_checks_ok() {
        let anthropic_page = "Claude Sonnet 5 costs $2.00 / $10.00 per million tokens.";
        let openai_page = "GPT-6 Sol: $2.00 input, $10.00 output per 1M tokens.";
        let rows = check_table(&small_table(), anthropic_page, openai_page);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.status, CheckStatus::Ok, "{row:?}");
            assert_eq!(row.page_input, Some(2.0));
            assert_eq!(row.page_output, Some(10.0));
        }
    }

    #[test]
    fn a_page_with_different_numbers_checks_differs() {
        let anthropic_page = "Claude Sonnet 5 costs $3.00 / $15.00 per million tokens.";
        let openai_page = "GPT-6 Sol: $2.00 input, $10.00 output per 1M tokens.";
        let rows = check_table(&small_table(), anthropic_page, openai_page);
        let sonnet = rows.iter().find(|r| r.model == "claude-sonnet-5").unwrap();
        assert_eq!(sonnet.status, CheckStatus::Differs);
        assert_eq!(sonnet.page_input, Some(3.0));
        let sol = rows.iter().find(|r| r.model == "gpt-6-sol").unwrap();
        assert_eq!(sol.status, CheckStatus::Ok);
    }

    #[test]
    fn deepseek_rows_are_unchecked_never_read_against_the_openai_page() {
        let mut t = small_table();
        t.insert("deepseek-v4-pro".into(), default_table()["deepseek-v4-pro"]);
        let openai_page = "deepseek-v4-pro $0.66 $1.98, GPT-6 Sol: $2.00 input, $10.00 output";
        let rows = check_table(&t, "", openai_page);
        let ds = rows.iter().find(|r| r.model == "deepseek-v4-pro").unwrap();
        assert_eq!(ds.status, CheckStatus::Unchecked);
        assert_eq!(ds.page_input, None);
    }

    #[test]
    fn an_older_version_is_not_read_off_a_newer_ones_row() {
        let page =
            "Claude Opus 5.5 | $4 / MTok | $20 / MTok\nClaude Opus 5 | $5 / MTok | $25 / MTok";
        assert_eq!(find_prices(page, "claude-opus-5"), Some((5.0, 25.0)));
        assert_eq!(find_prices(page, "claude-opus-5-5"), Some((4.0, 20.0)));
    }

    #[test]
    fn a_model_absent_from_its_page_checks_not_found() {
        let rows = check_table(&small_table(), "nothing about pricing here", "nor here");
        assert!(rows.iter().all(|r| r.status == CheckStatus::NotFound));
        assert!(rows.iter().all(|r| r.page_input.is_none()));
    }

    #[test]
    fn check_against_pages_fetches_both_urls_and_reports_ok_and_differs() {
        let anthropic = httpmock::MockServer::start();
        anthropic.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/pricing.md");
            then.status(200)
                .body("Claude Sonnet 5 costs $2.00 / $10.00 per million tokens.");
        });
        let openai = httpmock::MockServer::start();
        openai.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/pricing");
            then.status(200)
                .body("GPT-6 Sol: $9.00 input, $99.00 output per 1M tokens.");
        });
        let rows = check_against_pages(
            &small_table(),
            &format!("{}/pricing.md", anthropic.base_url()),
            &format!("{}/pricing", openai.base_url()),
        )
        .unwrap();
        let sonnet = rows.iter().find(|r| r.model == "claude-sonnet-5").unwrap();
        assert_eq!(sonnet.status, CheckStatus::Ok);
        let sol = rows.iter().find(|r| r.model == "gpt-6-sol").unwrap();
        assert_eq!(sol.status, CheckStatus::Differs);
    }

    #[test]
    fn a_check_record_round_trips_through_save_and_load() {
        let dir =
            std::env::temp_dir().join(format!("omnix-prices-check-record-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(CheckRecord::load(&dir).is_none(), "never checked yet");
        CheckRecord::save(&dir, "2026-09-26T00:00:00Z").unwrap();
        let record = CheckRecord::load(&dir).expect("a record was written");
        assert_eq!(record.checked_at, "2026-09-26T00:00:00Z");
        std::fs::remove_dir_all(&dir).ok();
    }
}
