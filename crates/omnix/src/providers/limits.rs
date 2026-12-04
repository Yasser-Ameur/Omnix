//! Rate-limit signals read into one shape, the `rate_limit` log
//! item's data minus its `provider`, which the router adds since only it
//! knows which candidate answered: `{window?, resets_at?, remaining?,
//! utilization?, status}`. `status` is `allowed`, `warning` (near the limit)
//! or `rejected` (hit), `resets_at` unix seconds, `window` the provider's own
//! name for the limit. A field the signal did not carry is left out, never
//! guessed.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// Under this share of a window left, a header window reads `warning`.
const WARN_BELOW: f64 = 0.1;

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The claude CLI's `rate_limit_event` line's `rate_limit_info`: `status`
/// `allowed`, `allowed_warning` or `rejected`, `resetsAt`, `rateLimitType`
/// and `utilization`, which the CLI (2.1.274) leaves out and carries only in
/// `unifiedWindows[rateLimitType].utilization`, read there when the top level
/// has none. Every `unifiedWindows` entry's share goes to `windows`, so a
/// five-hour line still carries the weekly one. `None` without a status.
pub fn from_claude_info(info: &Value) -> Option<Value> {
    let status = match info["status"].as_str()? {
        "allowed_warning" => "warning",
        "rejected" => "rejected",
        _ => "allowed",
    };
    let mut out = Map::new();
    if let Some(w) = info["rateLimitType"].as_str() {
        out.insert("window".into(), json!(w));
    }
    if let Some(at) = info["resetsAt"].as_i64() {
        out.insert("resets_at".into(), json!(at));
    }
    let window = info["rateLimitType"].as_str().unwrap_or_default();
    let utilization = info["utilization"]
        .as_f64()
        .or_else(|| info["unifiedWindows"][window]["utilization"].as_f64());
    if let Some(u) = utilization {
        out.insert("utilization".into(), json!(u));
    }
    let windows: Map<String, Value> = info["unifiedWindows"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, w)| Some((name.clone(), json!(w["utilization"].as_f64()?))))
        .collect();
    if !windows.is_empty() {
        out.insert("windows".into(), Value::Object(windows));
    }
    out.insert("status".into(), json!(status));
    Some(Value::Object(out))
}

/// A Codex rollout file's `token_count` `rate_limits` (codex-cli 0.160.0):
/// `{limit_id, primary: {used_percent, window_minutes, resets_at |
/// resets_in_seconds}, secondary: {...}, rate_limit_reached_type}`, read as
/// the plan windows `guard::plan_shares` watches. A window of 300 minutes is
/// `five_hour` and one of 10080 `seven_day`; a slot with no
/// `window_minutes` takes its slot's name (primary `five_hour`, secondary
/// `seven_day`) and any other duration is left out. `window` is the fuller
/// one (primary on a tie), `resets_at` its reset. `rejected` when the
/// server names a reached limit or a window is full, `warning` under
/// [`WARN_BELOW`] left. `None` for `null`, no window, or another meter's
/// `limit_id`.
pub fn from_codex_rate_limits(limits: &Value) -> Option<Value> {
    if !matches!(limits["limit_id"].as_str(), None | Some("codex")) {
        return None;
    }
    let now = now_secs();
    let mut windows = Map::new();
    let mut fullest: Option<(&str, f64, Option<i64>)> = None;
    for (slot, by_slot) in [("primary", "five_hour"), ("secondary", "seven_day")] {
        let w = &limits[slot];
        let Some(used) = w["used_percent"].as_f64() else {
            continue;
        };
        let name = match w["window_minutes"].as_i64() {
            None => by_slot,
            Some(300) => "five_hour",
            Some(10080) => "seven_day",
            Some(_) => continue,
        };
        let resets = w["resets_at"].as_i64().or_else(|| {
            w["resets_in_seconds"]
                .as_i64()
                .map(|s| now.saturating_add(s))
        });
        let u = used / 100.0;
        windows.insert(name.into(), json!(u));
        if fullest.is_none_or(|(_, f, _)| u > f) {
            fullest = Some((name, u, resets));
        }
    }
    let (window, u, resets) = fullest?;
    let full = windows
        .values()
        .any(|w| w.as_f64().is_some_and(|w| w >= 1.0));
    let status = if full || !limits["rate_limit_reached_type"].is_null() {
        "rejected"
    } else if 1.0 - u < WARN_BELOW {
        "warning"
    } else {
        "allowed"
    };
    let mut out = Map::new();
    out.insert("window".into(), json!(window));
    if let Some(at) = resets {
        out.insert("resets_at".into(), json!(at));
    }
    out.insert("utilization".into(), json!(u));
    out.insert("windows".into(), Value::Object(windows));
    out.insert("status".into(), json!(status));
    Some(Value::Object(out))
}

/// Whether two limits read the same to a client: same `status` and
/// `window`, `resets_at` within a minute, and `utilization` and each
/// `windows` share in the same whole percent. An own-loop turn's responses
/// each carry a lower `remaining` and a duration reset re-based on their own
/// arrival, so equality would log one item per request.
pub fn same_shown(a: &Value, b: &Value) -> bool {
    let percent = |v: &Value| v.as_f64().map(|u| (u * 100.0).floor() as i64);
    let near = match (a["resets_at"].as_i64(), b["resets_at"].as_i64()) {
        (Some(x), Some(y)) => x.abs_diff(y) <= 60,
        (x, y) => x == y,
    };
    let windows = |v: &Value| -> BTreeMap<String, Option<i64>> {
        v["windows"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, u)| (k.clone(), percent(u)))
            .collect()
    };
    a["status"] == b["status"]
        && a["window"] == b["window"]
        && near
        && percent(&a["utilization"]) == percent(&b["utilization"])
        && windows(a) == windows(b)
}

/// The prefixes the claude CLI 2.1.288 reads as a hard limit message,
/// copied from its own lists in `claude.exe` (read 2026-10-10): `XJr`
/// (byte line 1427121), every limit and usage credit notice, and `JJr`,
/// the org's disabled service; its `Hbn` (byte line 1434996) joins them
/// with `QJr` and `ZJr` (`You've used`, `Now using usage credits` and the
/// like), which are warnings, not a refusal, and so are left out here. The
/// CLI matches each by `startsWith` (`LIr`, beside `Hbn`), as this does.
const CLAUDE_LIMIT_PREFIXES: &[&str] = &[
    "You've hit your",
    "You've reached your",
    "You're out of usage credits",
    "Your org is out of usage \u{b7} add funds to continue",
    "Your org is out of usage \u{b7} contact your admin",
    "Your seat type doesn't include usage credits",
    "Your seat type doesn't include usage",
    "Your usage allocation has been disabled by your admin",
    "Your group's usage limit is set to $0",
    "Fable 5 requires usage credits",
    "You're out of extra usage",
    "Your seat type doesn't include extra usage",
    "This service is disabled for your org",
];

/// The CLI's one pattern beside the prefixes (`n7o`): `Fable`, an optional
/// name of at most 40 characters with no middle dot or line break, then
/// ` requires usage credits.`
static CLAUDE_LIMIT_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new("^Fable(?: [^\u{b7}\n]{1,40})? requires usage credits\\.")
        .expect("a valid pattern")
});

/// Whether `text`, the first line of a claude CLI's error result, is one
/// of its plan limit texts: `Some` with the reset when the
/// text names one as unix seconds, `None` for any other text. The
/// spellings are the CLI's own ([`CLAUDE_LIMIT_PREFIXES`],
/// [`CLAUDE_LIMIT_PATTERN`]), plus an older CLI's `Claude AI usage limit
/// reached|<unix seconds>`; a newer text's reset is a local time (` ·
/// resets 3pm`) and is not read. A curly apostrophe reads as a straight
/// one.
pub fn claude_limit_text(text: &str) -> Option<Option<i64>> {
    let line = text
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .replace('\u{2019}', "'");
    if let Some(rest) = line.strip_prefix("Claude AI usage limit reached") {
        return Some(
            rest.strip_prefix('|')
                .and_then(|s| s.trim().parse::<i64>().ok()),
        );
    }
    let hit = CLAUDE_LIMIT_PREFIXES.iter().any(|p| line.starts_with(p))
        || CLAUDE_LIMIT_PATTERN.is_match(&line);
    hit.then_some(None)
}

#[derive(Default)]
struct Window {
    limit: Option<f64>,
    remaining: Option<f64>,
    resets_at: Option<i64>,
}

/// The headers `capture_rate_limits` kept (`x-ratelimit-{limit,remaining,
/// reset}-<window>`, the reset a Go duration from now; or
/// `anthropic-ratelimit-<window>-{limit,remaining,reset}`, the reset an RFC
/// 3339 time), read as the window with the smallest share left. `hit` is a
/// 429: always `rejected`, its reset `retry_after` from now when the window
/// names none. `None` for no window and no 429.
pub fn from_headers(
    raw: Option<&Value>,
    retry_after: Option<Duration>,
    hit: bool,
) -> Option<Value> {
    let mut windows: BTreeMap<String, Window> = BTreeMap::new();
    let now = now_secs();
    for (name, value) in raw.and_then(Value::as_object).into_iter().flatten() {
        let Some(value) = value.as_str() else {
            continue;
        };
        let (window, field) = if let Some(rest) = name.strip_prefix("x-ratelimit-") {
            match rest.split_once('-') {
                Some((field, window)) => (window, field),
                None => continue,
            }
        } else if let Some(rest) = name.strip_prefix("anthropic-ratelimit-") {
            match rest.rsplit_once('-') {
                Some((window, field)) => (window, field),
                None => continue,
            }
        } else {
            continue;
        };
        let w = windows.entry(window.to_string()).or_default();
        match field {
            "limit" => w.limit = value.trim().parse().ok(),
            "remaining" => w.remaining = value.trim().parse().ok(),
            "reset" => {
                w.resets_at = parse_rfc3339(value).or_else(|| {
                    parse_go_duration(value)
                        .map(|d| now.saturating_add(d.as_secs_f64().ceil() as i64))
                })
            }
            _ => {}
        }
    }
    let share = |w: &Window| match (w.limit, w.remaining) {
        (Some(l), Some(r)) if l > 0.0 => r / l,
        (_, Some(r)) if r <= 0.0 => 0.0,
        _ => f64::INFINITY,
    };
    let tightest = windows
        .iter()
        .filter(|(_, w)| w.remaining.is_some())
        .min_by(|a, b| share(a.1).total_cmp(&share(b.1)));
    if tightest.is_none() && !hit {
        return None;
    }
    let mut out = Map::new();
    let mut resets_at = None;
    let mut left = f64::INFINITY;
    if let Some((name, w)) = tightest {
        left = share(w);
        out.insert("window".into(), json!(name));
        resets_at = w.resets_at;
        if let Some(r) = w.remaining {
            out.insert("remaining".into(), json!(r as u64));
        }
        if left.is_finite() {
            out.insert("utilization".into(), json!(1.0 - left));
        }
    }
    if let Some(at) = resets_at.or_else(|| {
        retry_after.map(|d| now.saturating_add(i64::try_from(d.as_secs()).unwrap_or(i64::MAX)))
    }) {
        out.insert("resets_at".into(), json!(at));
    }
    let status = if hit || left <= 0.0 {
        "rejected"
    } else if left < WARN_BELOW {
        "warning"
    } else {
        "allowed"
    };
    out.insert("status".into(), json!(status));
    Some(Value::Object(out))
}

/// A Go duration as OpenAI sends its resets (`6m0s`, `100ms`, `1h2m3.5s`).
fn parse_go_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let mut total = 0.0f64;
    let mut rest = s;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let num: f64 = rest[..num_end].parse().ok()?;
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let scale = match &rest[..unit_end] {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" | "µs" => 1e-6,
            "ns" => 1e-9,
            _ => return None,
        };
        rest = &rest[unit_end..];
        total += num * scale;
    }
    Duration::try_from_secs_f64(total).ok()
}

/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` as unix seconds.
pub(super) fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut tail = &s[19..];
    if let Some(frac) = tail.strip_prefix('.') {
        tail = frac.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match tail {
        "Z" | "z" => 0,
        _ => {
            let sign = match tail.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (oh, om) = tail[1..].split_once(':')?;
            let part = |p: &str, max: i64| {
                let digits = p.len() == 2 && p.bytes().all(|c| c.is_ascii_digit());
                let n = digits.then(|| p.parse::<i64>().ok())??;
                (0..=max).contains(&n).then_some(n)
            };
            sign * (part(oh, 23)? * 3600 + part(om, 59)? * 60)
        }
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + sec - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_info_maps_each_status_and_keeps_only_given_fields() {
        let v = from_claude_info(&json!({"status": "allowed_warning", "resetsAt": 5, "rateLimitType": "five_hour", "utilization": 0.98})).unwrap();
        assert_eq!(
            v,
            json!({"status": "warning", "resets_at": 5, "window": "five_hour", "utilization": 0.98})
        );
        assert_eq!(
            from_claude_info(&json!({"status": "rejected"})).unwrap(),
            json!({"status": "rejected"})
        );
        assert_eq!(
            from_claude_info(&json!({"status": "allowed"})).unwrap(),
            json!({"status": "allowed"})
        );
        assert!(from_claude_info(&json!({})).is_none());
    }

    #[test]
    fn claude_info_reads_utilization_from_the_named_unified_window() {
        // The line claude 2.1.274 sends on a hit session limit.
        let info = json!({"status": "rejected", "resetsAt": 1790592000, "rateLimitType": "five_hour",
            "overageStatus": "rejected", "overageDisabledReason": "org_level_disabled", "isUsingOverage": false,
            "unifiedWindows": {"five_hour": {"utilization": 1.05}, "seven_day": {"utilization": 0.28}}});
        assert_eq!(
            from_claude_info(&info).unwrap(),
            json!({"status": "rejected", "resets_at": 1790592000, "window": "five_hour", "utilization": 1.05,
                "windows": {"five_hour": 1.05, "seven_day": 0.28}})
        );
    }

    /// Every plan limit spelling of the claude CLI reads as
    /// a limit, the older one with its reset; any other text does not.
    #[test]
    fn the_claude_clis_limit_texts_are_a_hit_limit() {
        assert_eq!(
            claude_limit_text("Claude AI usage limit reached|1790592000"),
            Some(Some(1790592000))
        );
        assert_eq!(
            claude_limit_text("Claude AI usage limit reached"),
            Some(None)
        );
        // One line per spelling of the CLI's own lists.
        for text in [
            "You've hit your session limit \u{b7} resets 3pm (Europe/Zurich)",
            "You've hit your weekly limit \u{b7} resets Oct 14, 9am",
            "You've hit your Opus limit",
            "You've hit your team's shared budget. /model to switch models.",
            "You\u{2019}ve hit your session limit",
            "You've reached your Fable limit.",
            "You're out of usage credits",
            "Your org is out of usage \u{b7} add funds to continue",
            "Your org is out of usage \u{b7} contact your admin",
            "Your seat type doesn't include usage credits",
            "Your seat type doesn't include usage",
            "Your usage allocation has been disabled by your admin",
            "Your group's usage limit is set to $0",
            "Fable 5 requires usage credits",
            "You're out of extra usage",
            "Your seat type doesn't include extra usage",
            "This service is disabled for your org",
            "Fable requires usage credits.",
            "Fable 5 Max requires usage credits. Turn them on in /usage-credits",
            "  You've hit your weekly limit\nsecond line",
        ] {
            assert_eq!(claude_limit_text(text), Some(None), "{text}");
        }
        for text in [
            "hello",
            "API Error: 429 rate limited",
            "Not logged in",
            "You've used 90% of your weekly limit",
            "Now using usage credits",
            "the model said: You've hit your session limit",
            "Fable \u{b7} x requires usage credits.",
        ] {
            assert_eq!(claude_limit_text(text), None, "{text}");
        }
    }

    #[test]
    fn rfc3339_times_read_as_unix_seconds() {
        assert_eq!(parse_rfc3339("2030-01-01T14:30:00Z"), Some(1893508200));
        assert_eq!(
            parse_rfc3339("2030-01-01T16:30:00.123+02:00"),
            Some(1893508200)
        );
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-02-29T00:00:00Z"), Some(1709164800));
        assert_eq!(parse_rfc3339("not a time"), None);
        assert_eq!(parse_rfc3339("2030-13-01T00:00:00Z"), None);
    }

    #[test]
    fn go_durations_read_as_seconds() {
        assert_eq!(parse_go_duration("6m0s"), Some(Duration::from_secs(360)));
        assert_eq!(parse_go_duration("100ms"), Some(Duration::from_millis(100)));
        assert_eq!(
            parse_go_duration("1h2m3.5s"),
            Some(Duration::from_secs_f64(3723.5))
        );
        assert_eq!(parse_go_duration("1s"), Some(Duration::from_secs(1)));
        let huge = "9".repeat(400);
        for bad in ["", "5", "3x", "m", "1.2.3s", &format!("{huge}s")] {
            assert_eq!(parse_go_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn headers_pick_the_window_with_the_least_left() {
        let raw = json!({
            "anthropic-ratelimit-requests-limit": "1000",
            "anthropic-ratelimit-requests-remaining": "999",
            "anthropic-ratelimit-input-tokens-limit": "100",
            "anthropic-ratelimit-input-tokens-remaining": "5",
            "anthropic-ratelimit-input-tokens-reset": "2030-01-01T14:30:00Z",
        });
        let v = from_headers(Some(&raw), None, false).unwrap();
        assert_eq!(v["window"], "input-tokens");
        assert_eq!(v["remaining"], 5);
        assert_eq!(v["resets_at"], 1893508200);
        assert_eq!(v["status"], "warning");
    }

    #[test]
    fn no_headers_is_none_unless_a_429_hit() {
        assert!(from_headers(None, None, false).is_none());
        assert!(
            from_headers(
                Some(&json!({"x-ratelimit-limit-requests": "5"})),
                None,
                false
            )
            .is_none()
        );
        let v = from_headers(None, Some(Duration::from_secs(30)), true).unwrap();
        assert_eq!(v["status"], "rejected");
        assert!(v["resets_at"].as_i64().unwrap() >= now_secs() + 29);
        assert!(v.get("window").is_none());
    }

    #[test]
    fn adversarial_resets_never_panic() {
        for unit in ["h", "m", "s", "ms", "us", "ns"] {
            let raw = json!({"x-ratelimit-limit-tokens": "10", "x-ratelimit-remaining-tokens": "1",
                "x-ratelimit-reset-tokens": format!("99999999999999999999999{unit}")});
            let v = from_headers(Some(&raw), None, false).unwrap();
            assert_eq!(v["status"], "allowed", "{unit}");
        }
        let raw = json!({"x-ratelimit-limit-tokens": "10", "x-ratelimit-remaining-tokens": "1",
            "x-ratelimit-reset-tokens": format!("{}s", "9".repeat(400))});
        assert!(
            from_headers(Some(&raw), None, false)
                .unwrap()
                .get("resets_at")
                .is_none()
        );
        let v = from_headers(None, Some(Duration::from_secs(u64::MAX)), true).unwrap();
        assert_eq!(v["resets_at"], i64::MAX);
        for offset in [
            "+9999999999999999:00",
            "+24:00",
            "+02:60",
            "+2:00",
            "-02:0",
            "++1:00",
        ] {
            assert_eq!(
                parse_rfc3339(&format!("2030-01-01T00:00:00{offset}")),
                None,
                "{offset}"
            );
        }
        let raw = json!({"anthropic-ratelimit-tokens-limit": "10", "anthropic-ratelimit-tokens-remaining": "1",
            "anthropic-ratelimit-tokens-reset": "2030-01-01T00:00:00+9999999999999999:00"});
        let v = from_headers(Some(&raw), None, true).unwrap();
        assert!(v.get("resets_at").is_none());
        assert_eq!(
            parse_rfc3339("2030-01-01T00:00:00-23:59"),
            Some(1893456000 + 86340)
        );
    }

    #[test]
    fn claude_info_keeps_every_unified_windows_share() {
        // The allowed line claude 2.1.274 sent in the live probe.
        let info = json!({"status": "allowed", "resetsAt": 1790592000, "rateLimitType": "five_hour",
            "unifiedWindows": {"five_hour": {"utilization": 0.04}, "seven_day": {"utilization": 0.29}}});
        assert_eq!(
            from_claude_info(&info).unwrap(),
            json!({"status": "allowed", "resets_at": 1790592000, "window": "five_hour", "utilization": 0.04,
                "windows": {"five_hour": 0.04, "seven_day": 0.29}})
        );
    }

    #[test]
    fn a_limit_reads_the_same_until_what_a_client_shows_moves() {
        let base = json!({"provider": "openai", "window": "requests", "remaining": 900,
            "utilization": 0.1, "resets_at": 1000, "status": "allowed"});
        let mut next = base.clone();
        next["remaining"] = json!(899);
        next["utilization"] = json!(0.1009);
        next["resets_at"] = json!(1030);
        assert!(same_shown(&base, &next));
        for (field, value) in [
            ("utilization", json!(0.11)),
            ("resets_at", json!(1061)),
            ("status", json!("warning")),
            ("window", json!("tokens")),
            ("windows", json!({"seven_day": 0.3})),
        ] {
            let mut moved = base.clone();
            moved[field] = value;
            assert!(!same_shown(&base, &moved), "{field}");
        }
        let mut no_reset = base.clone();
        no_reset.as_object_mut().unwrap().remove("resets_at");
        assert!(!same_shown(&base, &no_reset));
    }

    /// The `rate_limits` a codex-cli 0.160.0 rollout
    /// file carried live on 2026-11-05 (used 3 and 41 percent here), read as
    /// the two plan windows the guard watches.
    #[test]
    fn codex_rate_limits_read_as_the_five_hour_and_seven_day_windows() {
        let live = json!({"limit_id": "codex", "limit_name": null,
            "primary": {"used_percent": 3.0, "window_minutes": 300, "resets_at": 1793931601},
            "secondary": {"used_percent": 41.0, "window_minutes": 10080, "resets_at": 1794518401},
            "credits": {"has_credits": false, "unlimited": false, "balance": "0"},
            "individual_limit": null, "spend_control_reached": null, "plan_type": "plus",
            "rate_limit_reached_type": null});
        assert_eq!(
            from_codex_rate_limits(&live).unwrap(),
            json!({"window": "seven_day", "resets_at": 1794518401, "utilization": 0.41,
                "windows": {"five_hour": 0.03, "seven_day": 0.41}, "status": "allowed"})
        );
        // No window_minutes: by slot; a reset in seconds is from now.
        let v = from_codex_rate_limits(
            &json!({"primary": {"used_percent": 95.0, "resets_in_seconds": 60}}),
        )
        .unwrap();
        assert_eq!(v["window"], "five_hour");
        assert_eq!(v["status"], "warning");
        assert!(v["resets_at"].as_i64().unwrap() >= now_secs() + 59);
        let hit = json!({"primary": {"used_percent": 20.0, "window_minutes": 300},
            "secondary": {"used_percent": 100.0, "window_minutes": 10080}});
        assert_eq!(from_codex_rate_limits(&hit).unwrap()["status"], "rejected");
        let named =
            json!({"primary": {"used_percent": 20.0}, "rate_limit_reached_type": "primary"});
        assert_eq!(
            from_codex_rate_limits(&named).unwrap()["status"],
            "rejected"
        );
        // A tie reads as the primary window.
        let tie = json!({"primary": {"used_percent": 5.0}, "secondary": {"used_percent": 5.0}});
        assert_eq!(from_codex_rate_limits(&tie).unwrap()["window"], "five_hour");
        assert!(from_codex_rate_limits(&Value::Null).is_none());
        assert!(
            from_codex_rate_limits(&json!({"limit_id": "other", "primary": {"used_percent": 1.0}}))
                .is_none()
        );
        let odd = json!({"primary": {"used_percent": 1.0, "window_minutes": 60}});
        assert!(
            from_codex_rate_limits(&odd).is_none(),
            "an unknown duration is no plan window"
        );
    }

    #[test]
    fn a_window_at_zero_reads_rejected_even_without_a_429() {
        let raw = json!({"x-ratelimit-limit-tokens": "10", "x-ratelimit-remaining-tokens": "0"});
        assert_eq!(
            from_headers(Some(&raw), None, false).unwrap()["status"],
            "rejected"
        );
    }
}
