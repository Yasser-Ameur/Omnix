//! `~/.omnix/scores.json`: the file `omnix bench` (`bench.rs`) writes and
//! the one `Router::pick` reads (`docs/omnix.md`
//! 4.3, 4.9). Kept as its own module because the router side and the bench
//! side both need the shape without needing each other.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// One candidate's measured fitness for one capability: the fraction of a
/// golden set's rows it passed, how many rows that was over, and when the
/// score was last written. `n` is kept alongside `score` so a future reader
/// can tell a score of 1.0 over two rows from one over two hundred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    pub score: f64,
    pub n: u32,
    pub at: String,
}

/// `capability -> "<provider>/<model>" -> Score`. The key is a plain
/// `String` map rather than `Candidate` itself, since the file is read back
/// by `for_router`, which only ever needs the model id `Router::pick` keys
/// its `scores` map by.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scores(pub BTreeMap<String, BTreeMap<String, Score>>);

impl Scores {
    /// `Scores::default()` (empty) when `<home>/scores.json` does not exist,
    /// the same "missing file is the documented default" rule `Config::load`
    /// follows.
    pub fn load(home: &Path) -> Result<Scores> {
        let path = home.join("scores.json");
        if !path.exists() {
            return Ok(Scores::default());
        }
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
        let text = serde_json::to_string_pretty(self).context("serialise scores.json")?;
        std::fs::write(home.join("scores.json"), text).context("write scores.json")
    }
}

/// One capability's slice of `scores.json` in the shape `Router::scores`
/// takes: `"<provider>/<model>"` to its measured score, the `n` and `at`
/// dropped since `pick` only ever compares the number against a floor.
pub fn for_router(scores: &Scores, capability: &str) -> BTreeMap<String, f64> {
    scores
        .0
        .get(capability)
        .map(|by_candidate| {
            by_candidate
                .iter()
                .map(|(key, score)| (key.clone(), score.score))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(v: f64, n: u32) -> Score {
        Score {
            score: v,
            n,
            at: "2026-09-26T00:00:00Z".into(),
        }
    }

    #[test]
    fn a_missing_scores_file_reads_as_empty() {
        let dir =
            std::env::temp_dir().join(format!("omnix-test-scores-missing-{}", std::process::id()));
        let scores = Scores::load(&dir).unwrap();
        assert!(scores.0.is_empty());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "omnix-test-scores-roundtrip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut scores = Scores::default();
        scores
            .0
            .entry("extraction".into())
            .or_default()
            .insert("anthropic/claude-haiku-4-5".into(), score(0.9, 20));
        scores.save(&dir).unwrap();
        let back = Scores::load(&dir).unwrap();
        assert_eq!(
            back.0["extraction"]["anthropic/claude-haiku-4-5"],
            score(0.9, 20)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn for_router_keys_by_provider_and_model() {
        let mut scores = Scores::default();
        scores
            .0
            .entry("extraction".into())
            .or_default()
            .insert("local/gpt-oss:20b".into(), score(0.6, 10));
        scores
            .0
            .entry("extraction".into())
            .or_default()
            .insert("anthropic/claude-haiku-4-5".into(), score(0.95, 10));
        let map = for_router(&scores, "extraction");
        assert_eq!(map.get("local/gpt-oss:20b"), Some(&0.6));
        assert_eq!(map.get("anthropic/claude-haiku-4-5"), Some(&0.95));
    }

    #[test]
    fn for_router_on_an_unscored_capability_is_empty() {
        let scores = Scores::default();
        assert!(for_router(&scores, "default").is_empty());
    }
}
