//! A capability names an ordered list of candidates; the router runs the
//! first whose candidate is not cooling down and whose measured score
//! clears the capability's floor. A 429 parks the whole provider, because a
//! rate limit is an account wide ceiling that every model behind it shares;
//! a 5xx that survives every retry parks just that `provider/model`,
//! because a server error is a fault in one deployment, not its siblings.
//! Either way the router moves to the next candidate, once per candidate; a
//! run never switches models mid turn (`docs/omnix.md` 4.3), only run to
//! run.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::model::{Request, StreamEvent};
use crate::prices::Price;
use crate::providers::{Provider, ProviderError};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    pub candidates: Vec<Candidate>,
    /// Fraction of the capability's golden set a candidate's model must
    /// clear (`omnix bench`, step 5); a model with no score yet is allowed.
    pub floor: Option<f64>,
    /// The app's per-route dollar cap (`apps/omnix/src/config.rs`), read
    /// into `Request::max_budget_usd` before `Router::run`. Defaults to
    /// 1.00 so a route nobody configured still refuses a runaway candidate
    /// rather than reading as "no cap".
    #[serde(default = "default_budget_usd")]
    pub budget_usd: f64,
}

fn default_budget_usd() -> f64 {
    1.0
}

impl Default for Route {
    fn default() -> Self {
        Route {
            candidates: Vec::new(),
            floor: None,
            budget_usd: default_budget_usd(),
        }
    }
}

/// The key a candidate's own three-strikes cooldown lives under: a server
/// error is a fault in one deployment, so it must not park a sibling model
/// that never touched that deployment (LiteLLM isolates cooldowns the same
/// way, by hashing the deployment's own params rather than its model group).
fn candidate_key(candidate: &Candidate) -> String {
    format!("{}/{}", candidate.provider, candidate.model)
}

/// A 5xx that survives every retry parks just the failing `provider/model`
/// after three strikes within `cooldown_secs` (LiteLLM's `allowed_fails`
/// shape, kept per deployment); a 429 parks the whole provider immediately,
/// honouring its `retry-after` when the response carried one, because a
/// rate limit is a ceiling on the account behind the provider, not on the
/// one model that happened to hit it.
#[derive(Clone)]
pub struct Cooldown {
    window: Duration,
    park_for: Duration,
    candidate_failures: BTreeMap<String, Vec<Instant>>,
    candidate_parked_until: BTreeMap<String, Instant>,
    provider_parked_until: BTreeMap<String, Instant>,
}

impl Cooldown {
    pub fn new(cooldown_secs: u64) -> Cooldown {
        let d = Duration::from_secs(cooldown_secs.max(1));
        Cooldown {
            window: d,
            park_for: d,
            candidate_failures: BTreeMap::new(),
            candidate_parked_until: BTreeMap::new(),
            provider_parked_until: BTreeMap::new(),
        }
    }

    /// True when either the candidate's own deployment cooldown or its
    /// provider's account wide cooldown still holds.
    pub fn is_parked(&self, candidate: &Candidate) -> bool {
        let now = Instant::now();
        self.provider_parked_until
            .get(&candidate.provider)
            .is_some_and(|until| now < *until)
            || self
                .candidate_parked_until
                .get(&candidate_key(candidate))
                .is_some_and(|until| now < *until)
    }

    /// Every key still parked, provider names and `provider/model` keys
    /// alike, with the instant each reopens; the app's `GET /routes` reads
    /// this to render cooldown state without reaching into either map.
    pub fn parked(&self) -> Vec<(String, Instant)> {
        let now = Instant::now();
        self.provider_parked_until
            .iter()
            .chain(self.candidate_parked_until.iter())
            .filter(|(_, until)| now < **until)
            .map(|(key, until)| (key.clone(), *until))
            .collect()
    }

    /// Folds another copy's observations into this one: the later reopen
    /// instant wins per key, and failures inside the window are unioned. A
    /// turn runs on its own copy of the router so no lock is held across a
    /// provider call (a foreground child turn would otherwise wait forever on
    /// the lock its parent held); this is how that copy's rate limits and
    /// failures still reach every other session.
    pub fn merge(&mut self, other: &Cooldown) {
        let now = Instant::now();
        for (map, theirs) in [
            (
                &mut self.candidate_parked_until,
                &other.candidate_parked_until,
            ),
            (
                &mut self.provider_parked_until,
                &other.provider_parked_until,
            ),
        ] {
            for (key, until) in theirs {
                if now < *until {
                    let slot = map.entry(key.clone()).or_insert(*until);
                    if *slot < *until {
                        *slot = *until;
                    }
                }
            }
        }
        for (key, times) in &other.candidate_failures {
            let mine = self.candidate_failures.entry(key.clone()).or_default();
            for t in times {
                if now.duration_since(*t) < self.window && !mine.contains(t) {
                    mine.push(*t);
                }
            }
        }
    }

    /// Records one failure for `candidate` and returns the key it counted
    /// against, so the caller can name that key in a skip reason. A rate
    /// limit parks the provider on the spot, since the server already told
    /// the account to back off; a server error only parks the candidate
    /// once it has struck out three times in the window, the same
    /// tolerance a single flaky request always had.
    pub fn record_failure(&mut self, candidate: &Candidate, err: &ProviderError) -> String {
        match err {
            ProviderError::RateLimited { retry_after, .. } => {
                let now = Instant::now();
                let park_for = retry_after.unwrap_or(self.park_for);
                self.provider_parked_until
                    .insert(candidate.provider.clone(), now + park_for);
                candidate.provider.clone()
            }
            ProviderError::UsageLimit { resets_at, .. } => {
                let park_for = self.usage_limit_park(*resets_at);
                self.provider_parked_until
                    .insert(candidate.provider.clone(), Instant::now() + park_for);
                candidate.provider.clone()
            }
            // None is a fault of the deployment: the loop compacts an
            // overflow, a Stop is the user's, and a CLI's own failure ends
            // the turn (`run` never records it).
            ProviderError::ContextOverflow { .. }
            | ProviderError::Cancelled
            | ProviderError::Cli { .. }
            | ProviderError::UnreadBlock { .. } => candidate_key(candidate),
            ProviderError::ServerError { .. } => {
                let key = candidate_key(candidate);
                let now = Instant::now();
                let entry = self.candidate_failures.entry(key.clone()).or_default();
                entry.retain(|t| now.duration_since(*t) < self.window);
                entry.push(now);
                if entry.len() >= 3 {
                    self.candidate_parked_until
                        .insert(key.clone(), now + self.park_for);
                    entry.clear();
                }
                key
            }
        }
    }
}

impl Cooldown {
    /// When `provider`'s park for a usage or rate limit (a 429, a spent
    /// quota) ends, in unix seconds rounded up, while one holds it; a
    /// deployment's park for server errors is not one (the session
    /// wait, `apps/omnix`'s `turn.rs`).
    pub fn limit_reopens(&self, provider: &str) -> Option<i64> {
        let left = self
            .provider_parked_until
            .get(provider)?
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())?;
        Some(crate::providers::limits::now_secs() + left.as_secs_f64().ceil() as i64)
    }

    /// Lifts `providers`' limit parks at once: the user asked a waiting
    /// turn to try now (`POST /sessions/{id}/continue`).
    pub fn lift_limits(&mut self, providers: &[String]) {
        for p in providers {
            self.provider_parked_until.remove(p);
        }
    }

    /// How long a spent limit parks its provider: until the vendor's
    /// reset while that is ahead, else this cooldown's own span, so a
    /// reset already past never reads as lifted now.
    fn usage_limit_park(&self, resets_at: Option<i64>) -> Duration {
        resets_at
            .and_then(|at| {
                let secs = at - crate::providers::limits::now_secs();
                (secs > 0).then(|| Duration::from_secs(secs as u64))
            })
            .unwrap_or(self.park_for)
    }
}

impl Default for Cooldown {
    fn default() -> Self {
        Cooldown::new(300)
    }
}

#[derive(Clone)]
pub struct Router {
    pub routes: BTreeMap<String, Route>,
    pub cooldown: Cooldown,
    /// Capability to `provider/model` to measured fitness (`omnix bench`,
    /// `docs/omnix.md` 4.3); a candidate scored below its route's floor is
    /// dropped by `pick`, one absent from this map is treated as unscored
    /// and let through. Set once with `with_scores`, not mutated per call:
    /// scores never swap a route mid run, only decide whether a candidate is
    /// offered at all.
    pub scores: BTreeMap<String, BTreeMap<String, f64>>,
    /// Asked once per attempt with the candidate about to run: the effort
    /// to run it at instead, or `None` to keep its own. How a steer typed
    /// into a running turn raises the rest of that turn (`apps/omnix`);
    /// a clone shares it.
    pub effort_raise: Option<EffortRaise>,
}

/// See [`Router::effort_raise`].
pub type EffortRaise = Arc<dyn Fn(&Candidate) -> Option<String> + Send + Sync>;

/// The dollar cap and the price table `Router::run` checks a candidate
/// against before dispatch (`docs/omnix.md` 4.3). A borrowed price table
/// rather than an owned one: every call site already holds its own table
/// (the app's merged defaults, or a host program's own) and would
/// otherwise clone it once per run for no reason.
pub struct Budget<'a> {
    pub max_usd: f64,
    pub prices: &'a BTreeMap<String, Price>,
}

/// Names the answering provider on a rate-limit signal, which a provider
/// sends without one (`StreamEvent::RateLimit`), and masks the secret values
/// in a delegated tool result and call; every other event passes through
/// untouched.
fn tag_limit(ev: StreamEvent, provider: &str) -> StreamEvent {
    match ev {
        StreamEvent::RateLimit(mut data) => {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("provider".into(), provider.into());
            }
            StreamEvent::RateLimit(data)
        }
        // A vendor CLI's own tool result (a Bash step printing a key) is
        // text the loop logs and the next model call reads, and Codex's
        // call carries its whole completed item, output included when no
        // `item.started` came first: both masked here, once, for every
        // provider that delegates.
        StreamEvent::Delegated { item, mut data } if item == "result" || item == "call" => {
            crate::process::mask_json(&mut data, &crate::process::secret_values());
            StreamEvent::Delegated { item, data }
        }
        other => other,
    }
}

/// The price of `input_estimate + max_output_tokens` for `candidate`
/// against `prices`, at `prices::budget_price`'s row: the model's own, or
/// the dearest of its provider's vendor when it has none, so an unpriced
/// model is never let past the budget for free. `None` only where that
/// function finds no price at all (`local`). Input is estimated as the byte
/// length of the whole request divided by four, since the exact tokenizer
/// is the provider's, not this crate's, to run before a candidate is even
/// chosen.
fn estimate_cost(
    req: &Request,
    candidate: &Candidate,
    prices: &BTreeMap<String, Price>,
) -> Option<f64> {
    let (price, _) = crate::prices::budget_price_at(
        prices,
        &candidate.provider,
        &candidate.model,
        crate::providers::limits::now_secs(),
    )?;
    let input_bytes = serde_json::to_vec(req).map(|v| v.len()).unwrap_or(0);
    let input_estimate = input_bytes as f64 / 4.0;
    let output_estimate = req.max_output_tokens.unwrap_or(0) as f64;
    Some((input_estimate * price.input + output_estimate * price.output) / 1_000_000.0)
}

#[derive(Debug)]
pub struct Skipped {
    pub candidate: Candidate,
    pub reason: String,
}

#[derive(Debug)]
pub struct Outcome {
    pub candidate: Candidate,
    pub response: crate::model::Response,
    pub skipped: Vec<Skipped>,
    /// The context window resolved for the answering candidate
    /// (`attempt.context_window` below), carried out so a caller can write
    /// it into the `route` log item without re-deriving it from the price
    /// table itself (`docs/omnix.md` 4.10).
    pub context_window: u64,
}

/// A failover `Router::run_switching` is about to make: from the candidate
/// that failed, for `reason` (its error), to the next one.
pub struct Switch<'a> {
    pub from: &'a Candidate,
    pub to: &'a Candidate,
    pub reason: &'a str,
}

/// What decides a failover (the hooks' PreModelSwitch
/// and PostModelSwitch): `Ok` with texts the next candidate's request
/// carries, each a block of its last user message, or `Err` with why the
/// run keeps the failed candidate, which then ends on its error.
pub type SwitchGate<'g> = &'g mut dyn FnMut(&Switch<'_>) -> Result<Vec<String>, String>;

impl Router {
    pub fn new(routes: BTreeMap<String, Route>, cooldown_secs: u64) -> Router {
        Router {
            routes,
            cooldown: Cooldown::new(cooldown_secs),
            scores: BTreeMap::new(),
            effort_raise: None,
        }
    }

    /// Sets the scores `pick` reads (`apps/omnix/src/scores.rs::for_router`,
    /// from `<home>/scores.json`). Takes `self` by
    /// value so it reads as part of construction (`Router::new(..).with_scores(..)`)
    /// rather than a separate mutation the caller has to remember.
    pub fn with_scores(mut self, scores: BTreeMap<String, BTreeMap<String, f64>>) -> Router {
        self.scores = scores;
        self
    }

    /// Every cooldown key still in effect, provider names and
    /// `provider/model` keys alike, with the instant each reopens. `GET
    /// /routes` renders cooldown state through it, since `is_parked` takes
    /// a whole `Candidate`.
    pub fn cooldowns(&self) -> Vec<(String, Instant)> {
        self.cooldown.parked()
    }

    /// The capability's route, falling back to `default`; candidates whose
    /// deployment or provider is cooling down, or whose `provider/model`
    /// scores below the floor, are dropped. A candidate absent from
    /// `self.scores` is treated as unscored and allowed through.
    pub fn pick(&self, capability: &str) -> Vec<Candidate> {
        let Some(route) = self
            .routes
            .get(capability)
            .or_else(|| self.routes.get("default"))
        else {
            return Vec::new();
        };
        let scored = self.scores.get(capability);
        route
            .candidates
            .iter()
            .filter(|c| {
                if self.cooldown.is_parked(c) {
                    return false;
                }
                let key = format!("{}/{}", c.provider, c.model);
                match (route.floor, scored.and_then(|m| m.get(&key))) {
                    (Some(floor), Some(score)) => *score >= floor,
                    _ => true,
                }
            })
            .cloned()
            .collect()
    }

    /// Tries each candidate for `capability` in order. A 429 or a 5xx that
    /// outlasted the provider's own retries records a cooldown failure and
    /// moves to the next candidate; any other error stops the run, since it
    /// is not the kind a different model would fix.
    ///
    /// `sink` is a parameter here rather than a `run_streaming` sibling: a
    /// second method would have to duplicate candidate selection, cooldown
    /// bookkeeping and the skip-and-continue loop, and `Option<&mut dyn
    /// FnMut>` reborrows cleanly across the loop's iterations (each arm
    /// takes `sink.as_deref_mut()`, which borrows for exactly that one call
    /// and releases before the next candidate is tried), so nothing about
    /// the borrow shape forces a split. `None` calls `complete` on every
    /// candidate, and so logs no
    /// `rate_limit` item: a sinkless run's headers and 429s are read only
    /// into the cooldown, never onto a session's log.
    pub fn run(
        &mut self,
        capability: &str,
        req: &Request,
        providers: &BTreeMap<String, Box<dyn Provider>>,
        sink: Option<&mut dyn FnMut(StreamEvent)>,
        budget: Option<Budget<'_>>,
    ) -> Result<Outcome> {
        self.run_switching(capability, req, providers, sink, budget, None)
    }

    /// [`Router::run`] with `switch` asked before each failover: once a
    /// candidate failed in a way that moves to the next, `switch` sees the
    /// two and the error before the next one is tried. Its texts ride every
    /// later attempt's request, a later switch's replacing them; its `Err`
    /// ends the run on the failed candidate's error, the hook's reason after
    /// it. A candidate skipped
    /// before it ran (not registered, over budget) is no switch.
    pub fn run_switching(
        &mut self,
        capability: &str,
        req: &Request,
        providers: &BTreeMap<String, Box<dyn Provider>>,
        mut sink: Option<&mut dyn FnMut(StreamEvent)>,
        budget: Option<Budget<'_>>,
        mut switch: Option<SwitchGate<'_>>,
    ) -> Result<Outcome> {
        let candidates = self.pick(capability);
        anyhow::ensure!(
            !candidates.is_empty(),
            "no candidate for capability `{capability}` (and no `default` route, or every candidate is cooling down)"
        );
        let mut skipped = Vec::new();
        // The candidate that failed over and its error, and the texts the
        // switch gate added for the attempts after it.
        let mut failed: Option<(Candidate, String)> = None;
        let mut carried: Vec<String> = Vec::new();
        for candidate in candidates {
            let Some(provider) = providers.get(&candidate.provider) else {
                skipped.push(Skipped {
                    candidate: candidate.clone(),
                    reason: format!("provider `{}` is not registered", candidate.provider),
                });
                continue;
            };
            if let Some(b) = &budget
                && b.max_usd > 0.0
                && estimate_cost(req, &candidate, b.prices).is_some_and(|c| c > b.max_usd)
            {
                skipped.push(Skipped {
                    candidate: candidate.clone(),
                    reason: "over budget before the first turn".into(),
                });
                continue;
            }
            if let (Some((from, why)), Some(gate)) = (failed.take(), switch.as_deref_mut()) {
                match gate(&Switch {
                    from: &from,
                    to: &candidate,
                    reason: &why,
                }) {
                    // Only the last switch's texts ride the request, as
                    // Claude Code delivers the last target's output alone.
                    Ok(texts) => carried = texts,
                    Err(kept) => {
                        anyhow::bail!("{why}; a PreModelSwitch hook kept {}: {kept}", from.model)
                    }
                }
            }
            let mut attempt = req.clone();
            attempt.model = candidate.model.clone();
            attempt.effort = candidate.effort.clone();
            if let Some(raised) = self.effort_raise.as_ref().and_then(|f| f(&candidate)) {
                attempt.effort = Some(raised);
            }
            for text in &carried {
                let block = crate::model::Block::Text { text: text.clone() };
                match attempt.messages.last_mut() {
                    Some(m) if m.role == crate::model::Role::User => m.content.push(block),
                    _ => attempt.messages.push(crate::model::Message {
                        role: crate::model::Role::User,
                        content: vec![block],
                    }),
                }
            }
            // The context budget row (`docs/omnix.md` 1b, 4.7): resolved
            // here, once, from whichever price table this call was given,
            // rather than by every provider re-deriving it, since only the
            // router knows which candidate is about to run.
            attempt.context_window = budget
                .as_ref()
                .map_or(crate::prices::DEFAULT_CONTEXT_WINDOW, |b| {
                    crate::prices::context_window(b.prices, &candidate.model)
                });
            // Whether this attempt already sent text to the sink: a stream
            // that then fails is retried on the next candidate after a
            // `Reset`, so a client drops the partial reply (`reset`,
            // `docs/omnix.md` 4.10) and the log never holds it as a message.
            let mut sent_text = false;
            let result = match sink.as_deref_mut() {
                Some(s) => {
                    let mut tagged = |ev: StreamEvent| {
                        sent_text |= matches!(ev, StreamEvent::TextDelta(_));
                        s(tag_limit(ev, &candidate.provider))
                    };
                    provider.stream(&attempt, &mut tagged)
                }
                None => provider.complete(&attempt),
            };
            // Headers are read here, once for every HTTP provider, and a 429
            // is logged as a hit limit before the next candidate is tried.
            let limit = match &result {
                Ok(response) => crate::providers::limits::from_headers(
                    response.rate_limits.as_ref(),
                    None,
                    false,
                ),
                Err(e) => match e.downcast_ref::<ProviderError>() {
                    Some(ProviderError::RateLimited {
                        retry_after,
                        headers,
                    }) => {
                        // A 429 naming no reset lifts when the cooldown
                        // below unparks the provider, so it says that time
                        // rather than reading as hit for good.
                        let parked = retry_after.unwrap_or(self.cooldown.park_for);
                        crate::providers::limits::from_headers(headers.as_ref(), Some(parked), true)
                    }
                    Some(ProviderError::UsageLimit { resets_at, .. })
                    | Some(ProviderError::Cli {
                        plan_limit: Some(resets_at),
                        ..
                    }) => {
                        let parked = self.cooldown.usage_limit_park(*resets_at);
                        crate::providers::limits::from_headers(None, Some(parked), true)
                    }
                    _ => None,
                },
            };
            if let (Some(s), Some(limit)) = (sink.as_deref_mut(), limit) {
                s(tag_limit(
                    StreamEvent::RateLimit(limit),
                    &candidate.provider,
                ));
            }
            match result {
                Ok(response) => {
                    return Ok(Outcome {
                        candidate,
                        response,
                        skipped,
                        context_window: attempt.context_window,
                    });
                }
                Err(e) => {
                    let typed = e.downcast_ref::<ProviderError>();
                    // A Stop and an overflow are the loop's, never a reason
                    // to try another model; a Stop keeps the words drawn. A
                    // CLI's own failure (an expired login) ends the turn as
                    // that error, never hidden behind another candidate.
                    // A CLI's plan limit after its run
                    // did work parks the provider, as a `UsageLimit` does,
                    // and still ends the turn here.
                    if let Some(ProviderError::Cli {
                        plan_limit: Some(resets_at),
                        ..
                    }) = typed
                    {
                        let at = *resets_at;
                        self.cooldown.record_failure(
                            &candidate,
                            &ProviderError::UsageLimit {
                                resets_at: at,
                                message: String::new(),
                            },
                        );
                    }
                    if matches!(
                        typed,
                        Some(
                            ProviderError::Cancelled
                                | ProviderError::ContextOverflow { .. }
                                | ProviderError::Cli { .. }
                        )
                    ) {
                        return Err(e);
                    }
                    if sent_text && let Some(s) = sink.as_deref_mut() {
                        s(StreamEvent::Reset);
                    }
                    // A reply that broke after its text began fails over
                    // whatever the error, as a strike on this deployment.
                    let broken;
                    let provider_err = match typed {
                        Some(err) => err,
                        None if sent_text => {
                            broken = ProviderError::ServerError {
                                status: 0,
                                body: format!("stream failed mid reply: {e}"),
                            };
                            &broken
                        }
                        None => return Err(e),
                    };
                    let key = self.cooldown.record_failure(&candidate, provider_err);
                    failed = Some((candidate.clone(), e.to_string()));
                    skipped.push(Skipped {
                        candidate,
                        reason: format!("{e} (cooldown key `{key}`)"),
                    });
                    continue;
                }
            }
        }
        anyhow::bail!(
            "every candidate for capability `{capability}` failed{}: {}",
            budget
                .as_ref()
                .map(|b| format!(" (budget ${:.2})", b.max_usd))
                .unwrap_or_default(),
            skipped
                .iter()
                .map(|s| format!(
                    "{}/{}: {}",
                    s.candidate.provider, s.candidate.model, s.reason
                ))
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

#[cfg(test)]
mod tests {
    /// A 429's park names when it reopens and lifts on
    /// ask; a deployment parked on server errors is no limit.
    #[test]
    fn a_limit_park_names_its_reopening_and_a_server_error_park_does_not() {
        let mut cooldown = Cooldown::new(300);
        let c = Candidate {
            provider: "p".into(),
            model: "m".into(),
            effort: None,
        };
        assert_eq!(cooldown.limit_reopens("p"), None);
        cooldown.record_failure(
            &c,
            &ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
                headers: None,
            },
        );
        let now = crate::providers::limits::now_secs();
        let at = cooldown.limit_reopens("p").expect("parked on a limit");
        assert!((now + 29..=now + 31).contains(&at), "{at} vs {now}");
        cooldown.lift_limits(&["p".to_string()]);
        assert_eq!(cooldown.limit_reopens("p"), None);
        assert!(!cooldown.is_parked(&c));
        for _ in 0..3 {
            cooldown.record_failure(
                &c,
                &ProviderError::ServerError {
                    status: 500,
                    body: String::new(),
                },
            );
        }
        assert!(cooldown.is_parked(&c));
        assert_eq!(cooldown.limit_reopens("p"), None);
    }

    #[test]
    fn merging_a_copys_cooldown_keeps_the_later_park_and_the_new_failures() {
        let cand = Candidate {
            provider: "anthropic".into(),
            model: "m".into(),
            effort: None,
        };
        let mut shared = Cooldown::new(60);
        let mut copy = shared.clone();
        copy.record_failure(
            &cand,
            &ProviderError::RateLimited {
                retry_after: None,
                headers: None,
            },
        );
        assert!(!shared.is_parked(&cand));
        shared.merge(&copy);
        assert!(shared.is_parked(&cand));
    }

    use super::*;

    /// A delegated tool result (claude's `tool_result` content,
    /// codex's `aggregated_output`) and a delegated call (codex's, whose
    /// input is the whole completed item) are masked on their way to the
    /// log; other events pass untouched.
    #[test]
    fn a_delegated_result_and_a_delegated_call_are_masked() {
        let _one = crate::process::TEST_SECRETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // SAFETY: a name no other test reads.
        unsafe { std::env::set_var("OMNIX_ROUTER_MASK_TEST_API_KEY", "sk-router-0123456789") };
        let masked = |item: &str, data: serde_json::Value| {
            let ev = StreamEvent::Delegated {
                item: item.into(),
                data,
            };
            let StreamEvent::Delegated { data, .. } = tag_limit(ev, "codex") else {
                panic!("not delegated");
            };
            data
        };
        let result = masked(
            "result",
            serde_json::json!({"id": "i1", "aggregated_output": "k=sk-router-0123456789\n"}),
        );
        assert_eq!(result["aggregated_output"], "k=[masked]\n");
        let call = masked(
            "call",
            serde_json::json!({"id": "i1", "input": {"aggregated_output": "sk-router-0123456789"}}),
        );
        assert_eq!(call["input"]["aggregated_output"], "[masked]");
        let steer = masked("steer", serde_json::json!({"text": "sk-router-0123456789"}));
        assert_eq!(steer["text"], "sk-router-0123456789");
    }
    use crate::model::{Block, Message, Role};
    use crate::prices::Price;
    use crate::providers::anthropic::AnthropicProvider;
    use httpmock::MockServer;
    use serde_json::json;

    fn routes(candidates: Vec<Candidate>) -> BTreeMap<String, Route> {
        let mut m = BTreeMap::new();
        m.insert(
            "work".into(),
            Route {
                candidates,
                ..Default::default()
            },
        );
        m
    }

    fn req() -> Request {
        Request {
            model: "placeholder".into(),
            system: "s".into(),
            messages: vec![Message {
                role: Role::User,
                content: vec![Block::Text { text: "hi".into() }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn outcome_carries_the_context_window_the_budgets_price_table_resolved() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "hi"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "primary".into(),
            Box::new(AnthropicProvider::new(server.base_url(), "k")),
        );
        let mut router = Router::new(
            routes(vec![Candidate {
                provider: "primary".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            }]),
            300,
        );
        let mut prices = BTreeMap::new();
        prices.insert(
            "claude-sonnet-5".to_string(),
            Price {
                input: 1.0,
                output: 1.0,
                cache_read: 0.1,
                cache_write: 2.0,
                output_policy: None,
                context_window: 42_000,
                long_prompt: None,
            },
        );
        let outcome = router
            .run(
                "work",
                &req(),
                &providers,
                None,
                Some(Budget {
                    max_usd: 0.0,
                    prices: &prices,
                }),
            )
            .unwrap();
        assert_eq!(outcome.context_window, 42_000);
    }

    #[test]
    fn outcome_falls_back_to_the_default_context_window_with_no_budget() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "hi"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "primary".into(),
            Box::new(AnthropicProvider::new(server.base_url(), "k")),
        );
        let mut router = Router::new(
            routes(vec![Candidate {
                provider: "primary".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            }]),
            300,
        );
        let outcome = router.run("work", &req(), &providers, None, None).unwrap();
        assert_eq!(
            outcome.context_window,
            crate::prices::DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn a_429_moves_to_the_next_candidate_and_records_a_cooldown_failure() {
        let bad = MockServer::start();
        bad.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(429).body("slow down");
        });
        let good = MockServer::start();
        good.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "from the second"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "primary".into(),
            Box::new(AnthropicProvider::new(bad.base_url(), "k")),
        );
        providers.insert(
            "backup".into(),
            Box::new(AnthropicProvider::new(good.base_url(), "k")),
        );
        let mut router = Router::new(
            routes(vec![
                Candidate {
                    provider: "primary".into(),
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
                Candidate {
                    provider: "backup".into(),
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
            ]),
            300,
        );
        let outcome = router.run("work", &req(), &providers, None, None).unwrap();
        assert_eq!(outcome.candidate.provider, "backup");
        assert_eq!(outcome.skipped.len(), 1);
        assert!(
            router.cooldown.is_parked(&Candidate {
                provider: "primary".into(),
                model: "claude-sonnet-5".into(),
                effort: None,
            }),
            "a 429 parks the whole provider on the very first failure"
        );
        assert!(
            outcome.skipped[0].reason.contains("primary"),
            "the skip reason names the key that parked it: {}",
            outcome.skipped[0].reason
        );
    }

    #[test]
    fn a_deepseek_429_parks_deepseek_alone_logs_its_limit_and_the_next_candidate_answers() {
        let deepseek = MockServer::start();
        deepseek.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions");
            then.status(429)
                .header("retry-after", "42")
                .json_body(json!({"error": {"message": "Rate limit reached"}}));
        });
        let local = MockServer::start();
        local.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/chat/completions");
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "from local"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "deepseek".into(),
            Box::new(crate::providers::deepseek::DeepSeekProvider::new(
                deepseek.base_url(),
                "k",
            )),
        );
        providers.insert(
            "local".into(),
            Box::new(crate::providers::local::LocalProvider::new(
                local.base_url(),
            )),
        );
        let pro = Candidate {
            provider: "deepseek".into(),
            model: "deepseek-v4-pro".into(),
            effort: Some("high".into()),
        };
        let backup = Candidate {
            provider: "local".into(),
            model: "qwen".into(),
            effort: None,
        };
        let mut router = Router::new(routes(vec![pro.clone(), backup.clone()]), 300);
        let mut limits = Vec::new();
        let mut sink = |ev: StreamEvent| {
            if let StreamEvent::RateLimit(data) = ev {
                limits.push(data);
            }
        };
        let outcome = router
            .run("work", &req(), &providers, Some(&mut sink), None)
            .unwrap();
        assert_eq!(outcome.candidate.provider, "local");
        assert!(router.cooldown.is_parked(&pro));
        assert!(!router.cooldown.is_parked(&backup));
        let flash = Candidate {
            model: "deepseek-flash".into(),
            ..pro.clone()
        };
        assert!(
            router.cooldown.is_parked(&flash),
            "the limit is DeepSeek's account's, so its other model waits too"
        );
        let hit = limits
            .iter()
            .find(|l| l["provider"] == "deepseek")
            .expect("deepseek's 429 is logged as a rate limit");
        assert_eq!(hit["status"], "rejected");
        let resets_in = hit["resets_at"].as_i64().unwrap() - crate::providers::limits::now_secs();
        assert!((40..=43).contains(&resets_in), "{hit}");
    }

    /// A session that answered on one vendor, holding that vendor's
    /// reasoning, then a user turn.
    fn after_reasoning(raw: serde_json::Value) -> Request {
        Request {
            model: String::new(),
            system: "s".into(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text { text: "a".into() }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![Block::Reasoning { raw }, Block::Text { text: "b".into() }],
                },
                Message {
                    role: Role::User,
                    content: vec![Block::Text { text: "c".into() }],
                },
            ],
            ..Default::default()
        }
    }

    fn deepseek_and_anthropic(
        deepseek: &MockServer,
        anthropic: &MockServer,
    ) -> BTreeMap<String, Box<dyn Provider>> {
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "deepseek".into(),
            Box::new(crate::providers::deepseek::DeepSeekProvider::new(
                deepseek.base_url(),
                "k",
            )),
        );
        providers.insert(
            "anthropic".into(),
            Box::new(AnthropicProvider::new(anthropic.base_url(), "k")),
        );
        providers
    }

    fn ds() -> Candidate {
        Candidate {
            provider: "deepseek".into(),
            model: "deepseek-v4-pro".into(),
            effort: None,
        }
    }

    fn claude() -> Candidate {
        Candidate {
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            effort: None,
        }
    }

    fn sent(r: &httpmock::HttpMockRequest) -> String {
        String::from_utf8_lossy(r.body().as_ref()).into_owned()
    }

    #[test]
    fn a_deepseek_429_falls_over_to_anthropic_without_deepseeks_reasoning() {
        let deepseek = MockServer::start();
        let own = deepseek.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .is_true(|r| sent(r).contains("\"reasoning_content\":\"mine\""));
            then.status(429);
        });
        let anthropic = MockServer::start();
        let answered = anthropic.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| !sent(r).contains("deepseek_reasoning") && !sent(r).contains("mine"));
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "from claude"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let providers = deepseek_and_anthropic(&deepseek, &anthropic);
        let mut router = Router::new(routes(vec![ds(), claude()]), 300);
        let req =
            after_reasoning(json!({"type": "deepseek_reasoning", "reasoning_content": "mine"}));
        let outcome = router.run("work", &req, &providers, None, None).unwrap();
        own.assert();
        answered.assert();
        assert_eq!(outcome.candidate.provider, "anthropic");
    }

    #[test]
    fn an_anthropic_429_falls_over_to_deepseek_without_claudes_thinking() {
        let anthropic = MockServer::start();
        let own = anthropic.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .is_true(|r| sent(r).contains("\"signature\":\"sig\""));
            then.status(429);
        });
        let deepseek = MockServer::start();
        let answered = deepseek.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions")
                .is_true(|r| {
                    let s = sent(r);
                    !s.contains("sig") && !s.contains("reasoning_content") && s.contains("\"b\"")
                });
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "from deepseek"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let providers = deepseek_and_anthropic(&deepseek, &anthropic);
        let mut router = Router::new(routes(vec![claude(), ds()]), 300);
        let req =
            after_reasoning(json!({"type": "thinking", "thinking": "hmm", "signature": "sig"}));
        let outcome = router.run("work", &req, &providers, None, None).unwrap();
        own.assert();
        answered.assert();
        assert_eq!(outcome.candidate.provider, "deepseek");
    }

    #[test]
    fn a_400_naming_a_block_the_vendor_cannot_read_falls_over_and_parks_nothing() {
        let anthropic = MockServer::start();
        anthropic.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(400).json_body(json!({"type": "error", "error": {"type": "invalid_request_error",
                "message": "messages.1.content.0: Input tag 'mystery' found using 'type' does not match any of the expected tags"}}));
        });
        let deepseek = MockServer::start();
        deepseek.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions");
            then.status(200).json_body(json!({
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }));
        });
        let providers = deepseek_and_anthropic(&deepseek, &anthropic);
        let mut router = Router::new(routes(vec![claude(), ds()]), 300);
        let outcome = router.run("work", &req(), &providers, None, None).unwrap();
        assert_eq!(outcome.candidate.provider, "deepseek");
        assert!(!router.cooldown.is_parked(&claude()));
    }

    #[test]
    fn a_429_parks_the_whole_provider() {
        let mut c = Cooldown::new(300);
        let a = Candidate {
            provider: "p".into(),
            model: "a".into(),
            effort: None,
        };
        let b = Candidate {
            provider: "p".into(),
            model: "b".into(),
            effort: None,
        };
        c.record_failure(
            &a,
            &ProviderError::RateLimited {
                retry_after: None,
                headers: None,
            },
        );
        assert!(
            c.is_parked(&a),
            "the candidate that hit the limit is parked"
        );
        assert!(
            c.is_parked(&b),
            "a rate limit is account wide, so a sibling model on the same provider is parked too"
        );
    }

    #[test]
    fn a_5xx_parks_one_model_and_its_sibling_on_the_same_provider_still_runs() {
        let mut c = Cooldown::new(300);
        let flaky = Candidate {
            provider: "p".into(),
            model: "flaky".into(),
            effort: None,
        };
        let sibling = Candidate {
            provider: "p".into(),
            model: "steady".into(),
            effort: None,
        };
        let err = ProviderError::ServerError {
            status: 500,
            body: "boom".into(),
        };
        assert!(!c.is_parked(&flaky));
        c.record_failure(&flaky, &err);
        c.record_failure(&flaky, &err);
        assert!(!c.is_parked(&flaky), "two server errors do not park it yet");
        c.record_failure(&flaky, &err);
        assert!(
            c.is_parked(&flaky),
            "a third server error within the window parks the failing deployment"
        );
        assert!(
            !c.is_parked(&sibling),
            "a sibling model on the same provider is keyed separately and still runs"
        );
    }

    #[test]
    fn the_parked_window_expires() {
        let mut c = Cooldown::new(1);
        let candidate = Candidate {
            provider: "p".into(),
            model: "m".into(),
            effort: None,
        };
        c.record_failure(
            &candidate,
            &ProviderError::RateLimited {
                retry_after: None,
                headers: None,
            },
        );
        assert!(c.is_parked(&candidate));
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!c.is_parked(&candidate), "the park window has expired");
    }

    #[test]
    fn pick_falls_back_to_the_default_route_when_the_capability_is_unknown() {
        let mut m = routes(vec![]);
        m.insert(
            "default".into(),
            Route {
                candidates: vec![Candidate {
                    provider: "p".into(),
                    model: "m".into(),
                    effort: None,
                }],
                ..Default::default()
            },
        );
        let r = Router::new(m, 300);
        let picked = r.pick("unheard_of");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].provider, "p");
    }

    #[test]
    fn a_candidate_below_the_floor_is_dropped_but_an_unscored_one_is_allowed() {
        let mut m = BTreeMap::new();
        m.insert(
            "extraction".into(),
            Route {
                candidates: vec![
                    Candidate {
                        provider: "local".into(),
                        model: "small".into(),
                        effort: None,
                    },
                    Candidate {
                        provider: "anthropic".into(),
                        model: "claude-haiku-4-5".into(),
                        effort: None,
                    },
                ],
                floor: Some(0.9),
                ..Default::default()
            },
        );
        let mut scores = BTreeMap::new();
        let mut extraction_scores = BTreeMap::new();
        extraction_scores.insert("local/small".to_string(), 0.5);
        scores.insert("extraction".to_string(), extraction_scores);
        let r = Router::new(m, 300).with_scores(scores);
        let picked = r.pick("extraction");
        assert_eq!(
            picked.len(),
            1,
            "the scored-low model is dropped, the unscored one is kept"
        );
        assert_eq!(picked[0].model, "claude-haiku-4-5");
    }

    #[test]
    fn a_mid_stream_disconnect_on_the_first_candidate_moves_to_the_second_with_a_sink() {
        let bad_url = crate::providers::sse::spawn_truncated_sse_server(
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\"",
        );
        let good = MockServer::start();
        let good_sse = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from the second\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        good.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(good_sse);
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "primary".into(),
            Box::new(AnthropicProvider::new(bad_url, "k")),
        );
        providers.insert(
            "backup".into(),
            Box::new(AnthropicProvider::new(good.base_url(), "k")),
        );
        let mut router = Router::new(
            routes(vec![
                Candidate {
                    provider: "primary".into(),
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
                Candidate {
                    provider: "backup".into(),
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
            ]),
            300,
        );
        let mut deltas = Vec::new();
        let mut sink = |ev: StreamEvent| {
            if let StreamEvent::TextDelta(t) = ev {
                deltas.push(t);
            }
        };
        let outcome = router
            .run("work", &req(), &providers, Some(&mut sink), None)
            .unwrap();
        assert_eq!(outcome.candidate.provider, "backup");
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(deltas, vec!["from the second".to_string()]);
    }

    #[test]
    fn a_candidate_over_budget_is_skipped_with_the_reason_and_the_next_runs() {
        let good = MockServer::start();
        good.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "from the cheap one"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "expensive_p".into(),
            Box::new(AnthropicProvider::new(good.base_url(), "k")),
        );
        providers.insert(
            "cheap_p".into(),
            Box::new(AnthropicProvider::new(good.base_url(), "k")),
        );
        let mut router = Router::new(
            routes(vec![
                Candidate {
                    provider: "expensive_p".into(),
                    model: "pricey".into(),
                    effort: None,
                },
                Candidate {
                    provider: "cheap_p".into(),
                    model: "affordable".into(),
                    effort: None,
                },
            ]),
            300,
        );
        let mut prices = BTreeMap::new();
        prices.insert(
            "pricey".to_string(),
            Price {
                input: 1_000_000.0,
                output: 1_000_000.0,
                cache_read: 0.0,
                cache_write: 0.0,
                output_policy: None,
                context_window: crate::prices::DEFAULT_CONTEXT_WINDOW,
                long_prompt: None,
            },
        );
        prices.insert(
            "affordable".to_string(),
            Price {
                input: 0.01,
                output: 0.01,
                cache_read: 0.0,
                cache_write: 0.0,
                output_policy: None,
                context_window: crate::prices::DEFAULT_CONTEXT_WINDOW,
                long_prompt: None,
            },
        );
        let budget = Budget {
            max_usd: 0.01,
            prices: &prices,
        };
        let outcome = router
            .run("work", &req(), &providers, None, Some(budget))
            .unwrap();
        assert_eq!(outcome.candidate.provider, "cheap_p");
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(
            outcome.skipped[0].reason,
            "over budget before the first turn"
        );
    }

    #[test]
    fn no_affordable_candidate_fails_naming_the_cap() {
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert(
            "primary".into(),
            Box::new(AnthropicProvider::new("http://127.0.0.1:1", "k")),
        );
        let mut router = Router::new(
            routes(vec![Candidate {
                provider: "primary".into(),
                model: "pricey".into(),
                effort: None,
            }]),
            300,
        );
        let mut prices = BTreeMap::new();
        prices.insert(
            "pricey".to_string(),
            Price {
                input: 1_000_000.0,
                output: 1_000_000.0,
                cache_read: 0.0,
                cache_write: 0.0,
                output_policy: None,
                context_window: crate::prices::DEFAULT_CONTEXT_WINDOW,
                long_prompt: None,
            },
        );
        let budget = Budget {
            max_usd: 0.01,
            prices: &prices,
        };
        let err = router
            .run("work", &req(), &providers, None, Some(budget))
            .unwrap_err()
            .to_string();
        assert!(err.contains("$0.01"), "{err}");
        assert!(err.contains("over budget before the first turn"), "{err}");
    }

    #[test]
    fn an_unpriced_model_is_checked_at_its_vendors_dearest_price_never_skipped() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200).json_body(json!({
                "content": [{"type": "text", "text": "hi"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });
        let row = |input: f64| Price {
            input,
            output: input,
            cache_read: 0.0,
            cache_write: 0.0,
            output_policy: None,
            context_window: crate::prices::DEFAULT_CONTEXT_WINDOW,
            long_prompt: None,
        };
        let mut prices = BTreeMap::new();
        prices.insert("gpt-dear".to_string(), row(1_000_000.0));
        prices.insert("claude-cheap".to_string(), row(0.01));
        let run_on = |provider: &str| {
            let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
            providers.insert(
                provider.into(),
                Box::new(AnthropicProvider::new(server.base_url(), "k")),
            );
            let mut router = Router::new(
                routes(vec![Candidate {
                    provider: provider.into(),
                    model: "unlisted".into(),
                    effort: None,
                }]),
                300,
            );
            router.run(
                "work",
                &req(),
                &providers,
                None,
                Some(Budget {
                    max_usd: 0.01,
                    prices: &prices,
                }),
            )
        };
        // Counted at gpt-dear, its vendor's dearest row: over the cap.
        let err = run_on("openai").unwrap_err().to_string();
        assert!(err.contains("over budget before the first turn"), "{err}");
        // Counted at claude-cheap, the only Claude row: it runs.
        assert_eq!(run_on("anthropic").unwrap().candidate.provider, "anthropic");
    }

    #[test]
    fn a_usage_limit_parks_its_provider_until_the_named_reset() {
        let cand = Candidate {
            provider: "openai".into(),
            model: "m".into(),
            effort: None,
        };
        let mut cooldown = Cooldown::new(60);
        cooldown.record_failure(
            &cand,
            &ProviderError::UsageLimit {
                resets_at: Some(crate::providers::limits::now_secs() + 600),
                message: "spent".into(),
            },
        );
        let (key, until) = cooldown.parked().into_iter().next().expect("parked");
        assert_eq!(key, "openai");
        let left = until.duration_since(Instant::now()).as_secs();
        assert!((590..=600).contains(&left), "{left}");
    }

    /// Answers every request with a spent limit whose reset has passed.
    struct SpentLongAgo;
    impl Provider for SpentLongAgo {
        fn id(&self) -> &str {
            "spent"
        }
        fn complete(&self, _req: &Request) -> Result<crate::model::Response> {
            Err(ProviderError::UsageLimit {
                resets_at: Some(crate::providers::limits::now_secs() - 100),
                message: "spent".into(),
            }
            .into())
        }
    }

    #[test]
    fn a_reset_already_past_logs_the_cooldowns_end_not_now() {
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert("openai".into(), Box::new(SpentLongAgo));
        let mut router = Router::new(
            routes(vec![Candidate {
                provider: "openai".into(),
                model: "m".into(),
                effort: None,
            }]),
            60,
        );
        let mut limits = Vec::new();
        let mut sink = |ev: StreamEvent| {
            if let StreamEvent::RateLimit(data) = ev {
                limits.push(data);
            }
        };
        assert!(
            router
                .run("work", &req(), &providers, Some(&mut sink), None)
                .is_err()
        );
        assert_eq!(limits.len(), 1, "{limits:?}");
        let ahead = limits[0]["resets_at"].as_i64().unwrap() - crate::providers::limits::now_secs();
        assert!((58..=61).contains(&ahead), "{ahead}");
    }

    /// Answers once and remembers the effort each request carried.
    struct Efforts(std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>);
    impl Provider for Efforts {
        fn id(&self) -> &str {
            "seen"
        }
        fn complete(&self, req: &Request) -> Result<crate::model::Response> {
            self.0.lock().unwrap().push(req.effort.clone());
            Ok(crate::model::Response {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Block::Text { text: "ok".into() }],
                },
                stop: crate::model::Stop::EndTurn,
                usage: Default::default(),
                raw: json!({}),
                rate_limits: None,
            })
        }
    }

    /// The hook is asked at each attempt, its answer
    /// replaces the candidate's effort for that request only, and `None`
    /// keeps it.
    #[test]
    fn the_effort_raise_hook_decides_each_attempts_effort() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert("seen".into(), Box::new(Efforts(seen.clone())));
        let mut router = Router::new(
            routes(vec![Candidate {
                provider: "seen".into(),
                model: "m".into(),
                effort: Some("low".into()),
            }]),
            60,
        );
        router.run("work", &req(), &providers, None, None).unwrap();
        let raise = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let hook = raise.clone();
        router.effort_raise = Some(std::sync::Arc::new(move |_| hook.lock().unwrap().clone()));
        router.run("work", &req(), &providers, None, None).unwrap();
        *raise.lock().unwrap() = Some("xhigh".into());
        router.run("work", &req(), &providers, None, None).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [Some("low".into()), Some("low".into()), Some("xhigh".into())]
        );
        assert_eq!(
            router.routes["work"].candidates[0].effort.as_deref(),
            Some("low"),
            "the candidate itself is never changed"
        );
    }

    /// A subscription CLI whose login expired.
    struct LoggedOut;
    impl Provider for LoggedOut {
        fn id(&self) -> &str {
            "claude_code"
        }
        fn complete(&self, _req: &Request) -> Result<crate::model::Response> {
            Err(crate::providers::cli_error(
                "claude",
                "Failed to authenticate",
                "Failed to authenticate",
            )
            .into())
        }
    }

    #[test]
    fn a_cli_error_ends_the_run_without_trying_the_next_candidate() {
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        providers.insert("claude_code".into(), Box::new(LoggedOut));
        providers.insert("spent".into(), Box::new(SpentLongAgo));
        let mut router = Router::new(
            routes(vec![
                Candidate {
                    provider: "claude_code".into(),
                    model: "m".into(),
                    effort: None,
                },
                Candidate {
                    provider: "spent".into(),
                    model: "m".into(),
                    effort: None,
                },
            ]),
            60,
        );
        let e = router
            .run("work", &req(), &providers, None, None)
            .unwrap_err();
        assert!(
            matches!(
                e.downcast_ref::<ProviderError>(),
                Some(ProviderError::Cli { kind: "auth", .. })
            ),
            "{e}"
        );
        assert!(
            router.cooldowns().is_empty(),
            "no strike for a CLI's own failure"
        );
    }
}
