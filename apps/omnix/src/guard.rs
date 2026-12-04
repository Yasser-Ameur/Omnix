//! The usage window guard (`[server] usage_guard`).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::config::UsageGuardConfig;

/// Whether `name` is a plan window: the subscription CLIs' `five_hour` and
/// `seven_day*`. The per minute request and token windows an API reply
/// carries climb 25 points in a minute on a healthy run and are not plans.
pub fn is_plan_window(name: &str) -> bool {
    name == "five_hour" || name.starts_with("seven_day")
}

/// Each plan window's share used in percent that a `rate_limit` item
/// carries: its own `utilization` under its `window` name, and every entry
/// of `windows`.
pub fn plan_shares(data: &Value) -> BTreeMap<String, f64> {
    let mut shares = BTreeMap::new();
    if let (Some(name), Some(u)) = (data["window"].as_str(), data["utilization"].as_f64())
        && is_plan_window(name)
    {
        shares.insert(name.to_string(), u * 100.0);
    }
    for (name, u) in data["windows"].as_object().into_iter().flatten() {
        if let Some(u) = u.as_f64()
            && is_plan_window(name)
        {
            shares.insert(name.clone(), u * 100.0);
        }
    }
    shares
}

/// What a trip says: `from` and `to` are percent of the window used,
/// `tokens_in_window` the weighted tokens counted between the two readings,
/// `None` when no `usage` event arrived in between (a CLI transport sends
/// its usage once, at the end).
#[derive(Debug, Clone, PartialEq)]
pub struct Trip {
    pub provider: String,
    pub window: Option<String>,
    pub from: f64,
    pub to: f64,
    pub tokens_in_window: Option<u64>,
}

impl Trip {
    /// The `turn.guard` item's data.
    pub fn data(&self) -> Value {
        let mut data = serde_json::json!({
            "provider": self.provider,
            "from": self.from,
            "to": self.to,
            "tokens_in_window": self.tokens_in_window,
        });
        if let Some(w) = &self.window {
            data["window"] = serde_json::json!(w);
        }
        data
    }

    /// The approval's question.
    pub fn reason(&self) -> String {
        let points = (self.to - self.from).round();
        match self.tokens_in_window {
            Some(n) => {
                format!("quota moved {points} points while this run used {n} tokens; continue?")
            }
            None => format!(
                "quota moved {points} points while this run's tokens not known yet; continue?"
            ),
        }
    }
}

/// One provider's reading: when it came, the turn's token total and count
/// of `usage` events by then, and each plan window's share.
struct Seen {
    at: i64,
    tokens: u64,
    usages: u64,
    shares: BTreeMap<String, f64>,
}

/// Watches the `rate_limit` readings of one turn. A rise of more than
/// `jump_percent` points in one plan window, against any earlier reading of
/// the same provider and window no more than `window_secs` old, trips it
/// while the weighted tokens between them are under `max_tokens` or
/// unknown. Tokens are the turn's own `usage` events as a running total.
pub struct Guard {
    cfg: UsageGuardConfig,
    total: u64,
    usages: u64,
    seen: BTreeMap<String, Vec<Seen>>,
}

impl Guard {
    pub fn new(cfg: UsageGuardConfig) -> Guard {
        Guard {
            cfg,
            total: 0,
            usages: 0,
            seen: BTreeMap::new(),
        }
    }

    /// A `usage` event's weighted tokens: input, output and both cache
    /// kinds, which the plan meters as it meters the rest.
    pub fn tokens(&mut self, n: u64) {
        self.total += n;
        self.usages += 1;
    }

    /// A `rate_limit` item's data read at `now` (unix seconds).
    pub fn reading(&mut self, now: i64, data: &Value) -> Option<Trip> {
        let shares = plan_shares(data);
        if shares.is_empty() {
            return None;
        }
        let provider = data["provider"].as_str().unwrap_or_default().to_string();
        let kept = self.seen.entry(provider.clone()).or_default();
        kept.retain(|s| now - s.at <= self.cfg.window_secs);
        let mut trip: Option<(f64, Trip)> = None;
        for (name, to) in &shares {
            // The lowest share of this window inside the span: the widest
            // rise the span holds.
            let from = kept
                .iter()
                .filter_map(|s| Some((s.shares.get(name).copied()?, s.tokens, s.usages)))
                .min_by(|a, b| a.0.total_cmp(&b.0));
            let Some((from, tokens, usages)) = from else {
                continue;
            };
            let rise = to - from;
            let counted = (self.usages > usages).then(|| self.total - tokens);
            let few = counted.is_none_or(|n| n < self.cfg.max_tokens);
            if rise > self.cfg.jump_percent && few && trip.as_ref().is_none_or(|(r, _)| rise > *r) {
                trip = Some((
                    rise,
                    Trip {
                        provider: provider.clone(),
                        window: Some(name.clone()),
                        from,
                        to: *to,
                        tokens_in_window: counted,
                    },
                ));
            }
        }
        kept.push(Seen {
            at: now,
            tokens: self.total,
            usages: self.usages,
            shares,
        });
        trip.map(|(_, t)| t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn guard() -> Guard {
        Guard::new(UsageGuardConfig::default())
    }

    fn at(provider: &str, utilization: f64) -> Value {
        json!({"provider": provider, "utilization": utilization, "status": "allowed", "window": "five_hour"})
    }

    #[test]
    fn a_jump_over_the_threshold_inside_the_window_trips_with_the_local_tokens() {
        let mut g = guard();
        assert_eq!(g.reading(1000, &at("claude_code", 0.10)), None);
        g.tokens(1200);
        g.tokens(300);
        let trip = g.reading(1050, &at("claude_code", 0.60)).expect("trip");
        assert_eq!(trip.provider, "claude_code");
        assert_eq!(trip.window.as_deref(), Some("five_hour"));
        assert_eq!((trip.from, trip.to), (10.0, 60.0));
        assert_eq!(trip.tokens_in_window, Some(1500));
    }

    #[test]
    fn a_move_inside_the_threshold_trips_nothing() {
        let mut g = guard();
        g.reading(1000, &at("p", 0.10));
        assert_eq!(g.reading(1010, &at("p", 0.30)), None);
    }

    #[test]
    fn a_jump_spread_over_more_than_the_window_or_across_providers_trips_nothing() {
        let mut g = guard();
        g.reading(1000, &at("p", 0.10));
        assert_eq!(g.reading(1500, &at("p", 0.90)), None);
        g.reading(2000, &at("a", 0.10));
        assert_eq!(g.reading(2010, &at("b", 0.90)), None);
    }

    #[test]
    fn a_drop_at_a_reset_is_no_jump() {
        let mut g = guard();
        g.reading(1000, &at("p", 0.90));
        assert_eq!(g.reading(1010, &at("p", 0.05)), None);
    }

    #[test]
    fn a_per_window_share_trips_too() {
        let mut g = guard();
        let r = |w: f64| json!({"provider": "p", "status": "allowed", "windows": {"seven_day": w}});
        g.reading(1000, &r(0.10));
        let trip = g.reading(1001, &r(0.50)).expect("trip");
        assert_eq!(trip.window.as_deref(), Some("seven_day"));
    }

    #[test]
    fn a_per_minute_api_window_is_not_watched() {
        let mut g = guard();
        let r = |u: f64| json!({"provider": "p", "utilization": u, "status": "allowed", "window": "requests"});
        g.reading(1000, &r(0.10));
        assert_eq!(g.reading(1010, &r(0.90)), None);
    }

    #[test]
    fn two_windows_are_two_meters() {
        let mut g = guard();
        let r = |w: &str, u: f64| json!({"provider": "p", "utilization": u, "status": "allowed", "window": w});
        g.reading(1000, &r("five_hour", 0.04));
        assert_eq!(g.reading(1010, &r("seven_day", 0.60)), None);
    }

    #[test]
    fn tokens_are_unknown_until_a_usage_event_arrives() {
        let mut g = guard();
        g.reading(1000, &at("p", 0.10));
        let trip = g.reading(1010, &at("p", 0.60)).expect("trip");
        assert!(
            format!("{trip:?}").contains("tokens_in_window: None"),
            "{trip:?}"
        );
    }
}
