//! The terminal side of dictation (`docs/omnix.md` 4.13): builds the
//! `Transcriber` `[dictation] engine` names, runs capture on its own thread
//! so the render loop in `mod.rs` never blocks on the microphone, and wraps
//! a transcript in marker characters before it reaches the input box. The
//! model level arm/disarm and phase live on `App` in `app.rs`, testable with
//! no thread and no device; this module is the one piece that touches a
//! real microphone, and no test in this file opens one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use crossterm::event::KeyCode;

use omnix::dictation::vad::trim_silence;
use omnix::dictation::{NoEngine, OpenAi, Transcriber, WhisperServer};

use crate::config::{Config, DictationConfig};

/// `[dictation] key` (default `"F5"`), parsed once at startup. `F1`..`F24`
/// parse as function keys; anything else is read as its first character, so
/// a config typo degrades to a plain letter key rather than a startup error.
pub fn parse_dictation_key(name: &str) -> KeyCode {
    if let Some(rest) = name.strip_prefix('F')
        && let Ok(n) = rest.parse::<u8>()
    {
        return KeyCode::F(n);
    }
    match name.chars().next() {
        Some(c) => KeyCode::Char(c.to_ascii_lowercase()),
        None => KeyCode::F(5),
    }
}

/// The marker pair a transcript is wrapped in before insertion, so a
/// misheard word is easy to spot against typed text (4.13). UTF-8 terminals
/// get the guillemets; anything else falls back to plain ASCII, the same
/// split `mod.rs::detect_utf8` already draws for the rest of the client.
pub fn mark(text: &str, utf8: bool) -> String {
    if utf8 {
        format!("\u{2039}{text}\u{203a}")
    } else {
        format!("<{text}>")
    }
}

/// Builds the engine `[dictation] engine` names. `openai` reuses the
/// `openai_api_key` credential store entry the `openai` provider already
/// writes, per 4.13's "the key from the keyring like the other providers".
pub fn build_transcriber(cfg: &DictationConfig) -> Box<dyn Transcriber> {
    match cfg.engine.as_str() {
        "whisper_server" => {
            let url = cfg
                .url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8178".to_string());
            Box::new(WhisperServer::new(url))
        }
        "openai" => {
            let key = crate::keys::resolve("openai")
                .ok()
                .flatten()
                .unwrap_or_default();
            let base_url = cfg
                .url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com".to_string());
            Box::new(OpenAi::new(base_url, key))
        }
        _ => Box::new(NoEngine),
    }
}

/// Recording state a controller can be in; the status line names the first
/// two ("listening", "transcribing"), idle shows nothing extra.
#[derive(Debug)]
enum Recording {
    Idle,
    Listening {
        stop: Arc<AtomicBool>,
        handle: JoinHandle<Result<Vec<i16>>>,
    },
}

/// Owns the transcriber and the in flight capture thread, if any. `App`
/// holds only whether it is armed and which phase it is showing; this struct
/// is the I/O side `mod.rs`'s event loop drives directly, the same split
/// `apply_command` draws for the network commands.
pub struct DictationController {
    transcriber: Box<dyn Transcriber>,
    recording: Recording,
}

impl DictationController {
    pub fn from_config(cfg: &Config) -> Self {
        DictationController {
            transcriber: build_transcriber(&cfg.dictation),
            recording: Recording::Idle,
        }
    }

    /// Starts capture on its own thread. A second `start` while one is
    /// already running is a caller bug the model layer prevents (`App` only
    /// emits `StartDictation` from `Idle`), so this simply replaces it.
    pub fn start(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let handle = std::thread::spawn(move || capture_on_this_thread(&stop_for_thread));
        self.recording = Recording::Listening { stop, handle };
    }

    /// Stops capture, trims silence, and transcribes, all before returning:
    /// `mod.rs` calls this from the render loop's thread while the status
    /// line already reads "transcribing", so the 700 ms target (4.13) is
    /// measured end to end, not hidden behind an unawaited future.
    pub fn stop_and_transcribe(&mut self) -> Result<omnix::dictation::Transcript> {
        let previous = std::mem::replace(&mut self.recording, Recording::Idle);
        let Recording::Listening { stop, handle } = previous else {
            anyhow::bail!("not recording");
        };
        stop.store(true, Ordering::Relaxed);
        let samples = handle
            .join()
            .map_err(|_| anyhow::anyhow!("dictation capture thread panicked"))??;
        let trimmed = trim_silence(&samples, omnix::dictation::capture::TARGET_RATE);
        self.transcriber.transcribe(trimmed)
    }
}

#[cfg(feature = "mic")]
fn capture_on_this_thread(stop: &Arc<AtomicBool>) -> Result<Vec<i16>> {
    omnix::dictation::capture::record_until(stop)
}

#[cfg(not(feature = "mic"))]
fn capture_on_this_thread(stop: &Arc<AtomicBool>) -> Result<Vec<i16>> {
    // A Linux machine without the ALSA headers cannot build `cpal`
    // (docs/omnix.md 4.13); with `mic` off,
    // a held key fails with one status line message instead of a build
    // error, and this branch never runs on the Windows binary that ships.
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::bail!("built without the `mic` feature, no microphone capture available")
}

/// `~/.omnix/dictation.json`: the one number `omnix doctor` reads back, the
/// latency of the last transcription, written after every attempt whether
/// it succeeded or not so a repeatedly failing engine still shows how long
/// it took to fail.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct LastLatency {
    pub seconds: f32,
    pub at: String,
}

pub fn record_latency(home: &std::path::Path, seconds: f32) -> Result<()> {
    let record = LastLatency {
        seconds,
        at: chrono::Utc::now().to_rfc3339(),
    };
    let text = serde_json::to_string_pretty(&record).context("serialise dictation.json")?;
    std::fs::write(home.join("dictation.json"), text).context("write dictation.json")
}

pub fn read_last_latency(home: &std::path::Path) -> Option<LastLatency> {
    let text = std::fs::read_to_string(home.join("dictation.json")).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f5_and_other_function_key_names_parse_to_the_matching_function_key() {
        assert_eq!(parse_dictation_key("F5"), KeyCode::F(5));
        assert_eq!(parse_dictation_key("F12"), KeyCode::F(12));
    }

    #[test]
    fn an_unrecognised_key_name_falls_back_to_its_first_character() {
        assert_eq!(parse_dictation_key("q"), KeyCode::Char('q'));
    }

    #[test]
    fn a_utf8_terminal_gets_guillemets_and_an_ascii_one_gets_angle_brackets() {
        assert_eq!(mark("hello", true), "\u{2039}hello\u{203a}");
        assert_eq!(mark("hello", false), "<hello>");
    }

    #[test]
    fn no_engine_configured_builds_a_transcriber_that_names_setup_dictation() {
        let cfg = DictationConfig {
            engine: "none".into(),
            url: None,
            key: "F5".into(),
        };
        let transcriber = build_transcriber(&cfg);
        let err = transcriber.transcribe(&[0i16; 10]).unwrap_err();
        assert!(err.to_string().contains("omnix setup dictation"));
    }

    #[test]
    fn a_missing_dictation_json_reads_as_no_last_latency() {
        let dir =
            std::env::temp_dir().join(format!("omnix-dictation-missing-{}", std::process::id()));
        assert!(read_last_latency(&dir).is_none());
    }

    #[test]
    fn recording_then_writing_latency_round_trips_through_the_file() {
        let dir =
            std::env::temp_dir().join(format!("omnix-dictation-latency-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        record_latency(&dir, 0.42).unwrap();
        let back = read_last_latency(&dir).unwrap();
        assert_eq!(back.seconds, 0.42);
        std::fs::remove_dir_all(&dir).ok();
    }
}
