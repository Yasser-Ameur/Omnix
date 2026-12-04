//! `POST /sessions/{id}/handoff` (`docs/omnix.md` 4.10's Server
//! table, `docs/omnix.md` 4.7): a drafted prompt for a fresh session, from
//! the session's transcript as a turn rebuilds it, through compaction's own
//! summariser (`omnix::compact::handoff`) on the cheapest candidate of the
//! `compaction` route, else the session capability's first candidate. The
//! summariser's call is priced and logged as one `usage` item of kind
//! `handoff`, which counts toward the session's cost and
//! never toward a turn. It answers 409 while a turn runs and 429 within
//! [`HANDOFF_GAP_MS`] of the session's last handoff, read off that item, so
//! a client cannot spend completions in a loop, and 409 while another
//! handoff of the session drafts ([`InFlight`]), so two
//! posts sent together never both read "no handoff yet" and spend twice.
//! The session is not held.

use std::path::Path;
use std::sync::Arc;

use anyhow::anyhow;
use serde_json::{Value, json};

use crate::serve::ServeState;

/// The least time between two handoffs of one session.
const HANDOFF_GAP_MS: u64 = 30_000;

/// The run folders a handoff is drafting for right now: one draft per
/// session at a time, taken before the log is read and let go once the
/// draft's `usage` item is logged (or it failed). Keyed by the run folder,
/// which holds the server's home, so two servers in one process never
/// share a key.
struct InFlight(std::path::PathBuf);

fn drafting() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    static DRAFTING: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    DRAFTING.get_or_init(Default::default)
}

impl InFlight {
    /// The session's draft slot, `None` while another draft holds it.
    fn take(dir: &Path) -> Option<InFlight> {
        let mut held = drafting().lock().unwrap_or_else(|p| p.into_inner());
        held.insert(dir.to_path_buf())
            .then(|| InFlight(dir.to_path_buf()))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        drafting()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

/// The route's answer, `None` for a session that is not there (404).
pub async fn answer(state: Arc<ServeState>, id: String) -> Option<(u16, Value)> {
    let dir = state.home.join("runs").join(&id);
    if state.sessions.is_deleted(&id) || !dir.join(omnix::log::FILE_NAME).is_file() {
        return None;
    }
    if state.sessions.is_running(&id) {
        return Some((
            409,
            json!({"error": "A turn is running; ask for a handoff once it ends."}),
        ));
    }
    let Some(slot) = InFlight::take(&dir) else {
        return Some((
            409,
            json!({"error": "A handoff of this session is already being drafted."}),
        ));
    };
    let drafted = tokio::task::spawn_blocking(move || {
        let drafted = draft(&state, &dir, &id);
        drop(slot);
        drafted
    })
    .await;
    Some(match drafted {
        Ok(Ok(Drafted::Text(text))) => (200, json!({"text": text})),
        Ok(Ok(Drafted::Empty)) => (
            409,
            json!({"error": "The session has nothing to hand off yet."}),
        ),
        Ok(Ok(Drafted::TooSoon { ago, left })) => (
            429,
            json!({"error": format!("A handoff was drafted {ago} s ago; ask again in {left} s.")}),
        ),
        Ok(Err(e)) => (500, json!({"error": format!("handoff: {e:#}")})),
        Err(_) => (500, json!({"error": "handoff: the draft panicked"})),
    })
}

enum Drafted {
    Text(String),
    Empty,
    /// Seconds since the last handoff, and until the next is allowed.
    TooSoon {
        ago: u64,
        left: u64,
    },
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn draft(state: &ServeState, dir: &Path, id: &str) -> anyhow::Result<Drafted> {
    let items = crate::turn::read_retried(dir)?;
    let last = items
        .iter()
        .rev()
        .find(|i| i["item"] == "usage" && i["data"]["kind"] == "handoff")
        .and_then(|i| i["data"]["drafted_at"].as_u64());
    let now = now_ms();
    if let Some(last) = last
        && now.saturating_sub(last) < HANDOFF_GAP_MS
    {
        let ago = now.saturating_sub(last);
        return Ok(Drafted::TooSoon {
            ago: ago / 1000,
            left: (HANDOFF_GAP_MS - ago).div_ceil(1000),
        });
    }
    let messages = crate::turn::rebuild_messages(&items);
    if messages.is_empty() {
        return Ok(Drafted::Empty);
    }
    let capability = items
        .first()
        .and_then(|h| h["capability"].as_str())
        .unwrap_or("default");
    // A copy of the live router, as a compaction's (`turn::compact_session`):
    // no lock is held across the provider call.
    let router = state.router.lock().unwrap().clone();
    let fallback = router
        .pick(capability)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no candidate is configured for `{capability}`"))?;
    let cheap = omnix::compact::cheapest_candidate(&router, &state.prices, &fallback);
    let provider = state
        .providers
        .get(&cheap.provider)
        .ok_or_else(|| anyhow!("no provider `{}` is configured", cheap.provider))?;
    let drafted = omnix::compact::handoff(provider.as_ref(), &cheap.model, &messages)?;
    let usage = &drafted.usage;
    let mut data = json!({
        "input": usage.input,
        "output": usage.output,
        "cache_read": usage.cache_read,
        "cache_write": usage.cache_write,
        "reasoning": usage.reasoning,
        "kind": "handoff",
        "drafted_at": now,
    });
    if omnix::prices::is_subscription_provider(&cheap.provider) {
        data["billing"] = json!(omnix::run::Billing::Plan.as_str());
    } else if let Some(cost) = omnix::prices::cost(usage, state.prices.get(&cheap.model)) {
        data["cost_usd"] = json!(cost);
    }
    crate::turn::record(dir, &state.sessions, id, "usage", data);
    Ok(Drafted::Text(drafted.text))
}
