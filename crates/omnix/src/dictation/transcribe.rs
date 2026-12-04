//! Speech to text (`docs/omnix.md` 4.13) behind `[dictation] engine`:
//! `whisper_server` posts to a local whisper.cpp `whisper-server`'s
//! `/inference` multipart endpoint, `openai` posts to
//! `POST /v1/audio/transcriptions`, and `none` names the setup command
//! instead of guessing at a default. No `whisper-rs` and no CUDA build sit in
//! this crate: the local engine is a sidecar process this module only speaks
//! HTTP to, so dictation adds no GPU build step to `cargo build`.
//!
//! **Starting the local sidecar** (from `ggml-org/whisper.cpp`,
//! `tools/server/README.md`, fetched 2026-09-26): build `whisper-server`
//! (`cmake --build build --target whisper-server` in a whisper.cpp checkout,
//! or the prebuilt binary from a release), then run it as
//! `./whisper-server -m models/ggml-base.en.bin --host 127.0.0.1 --port 8178`.
//! Its `/inference` endpoint takes a multipart `file` field (the WAV) and an
//! optional `response_format=json`, and answers `{"text": "..."}`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::blocking::{Client, multipart};
use serde::Deserialize;

use super::capture::encode_wav;

/// One transcription result: the recognised text and how long the engine
/// took, the number `omnix doctor` and the 700 ms target (4.13) both read.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub seconds: f32,
}

/// `transcribe` takes 16 kHz mono i16 samples, already silence trimmed by
/// `vad::trim_silence`, and returns the text or why it could not.
pub trait Transcriber: Send + Sync {
    fn transcribe(&self, wav_16k_mono: &[i16]) -> Result<Transcript>;
}

fn timed<T>(f: impl FnOnce() -> Result<T>) -> Result<(T, f32)> {
    let start = Instant::now();
    let value = f()?;
    Ok((value, start.elapsed().as_secs_f32()))
}

/// A local `whisper-server` (ggml-org/whisper.cpp `tools/server`), reached
/// over plain HTTP on the machine that runs it; no key, no network egress
/// once the server is up.
pub struct WhisperServer {
    pub url: String,
    client: Client,
}

impl WhisperServer {
    pub fn new(url: impl Into<String>) -> Self {
        WhisperServer {
            url: url.into(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("build reqwest client"),
        }
    }

    /// `omnix doctor`'s reachability check: a GET against the server's own
    /// root, which whisper.cpp's server answers even with no audio posted.
    pub fn reachable(&self) -> bool {
        self.client
            .get(&self.url)
            .timeout(Duration::from_secs(2))
            .send()
            .is_ok()
    }
}

#[derive(Deserialize)]
struct WhisperServerResponse {
    text: String,
}

impl Transcriber for WhisperServer {
    fn transcribe(&self, wav_16k_mono: &[i16]) -> Result<Transcript> {
        let wav = encode_wav(wav_16k_mono, super::capture::TARGET_RATE);
        let endpoint = format!("{}/inference", self.url.trim_end_matches('/'));
        let (text, seconds) = timed(|| -> Result<String> {
            let part = multipart::Part::bytes(wav)
                .file_name("dictation.wav")
                .mime_str("audio/wav")
                .context("build the WAV multipart part")?;
            let form = multipart::Form::new()
                .part("file", part)
                .text("response_format", "json");
            let resp = self
                .client
                .post(&endpoint)
                .multipart(form)
                .send()
                .with_context(|| format!("POST {endpoint}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().unwrap_or_default();
                bail!("whisper-server {status}: {body}");
            }
            let parsed: WhisperServerResponse =
                resp.json().context("parse whisper-server response")?;
            Ok(parsed.text)
        })?;
        Ok(Transcript { text, seconds })
    }
}

/// OpenAI's hosted transcription endpoint (`POST /v1/audio/transcriptions`,
/// model `gpt-4o-transcribe`, developers.openai.com/api/docs/guides/speech-to-text,
/// fetched 2026-09-26), the setting for a machine with no local model.
pub struct OpenAi {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    client: Client,
}

impl OpenAi {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        OpenAi {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: "gpt-4o-transcribe".to_string(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("build reqwest client"),
        }
    }
}

#[derive(Deserialize)]
struct OpenAiResponse {
    text: String,
}

impl Transcriber for OpenAi {
    fn transcribe(&self, wav_16k_mono: &[i16]) -> Result<Transcript> {
        let wav = encode_wav(wav_16k_mono, super::capture::TARGET_RATE);
        let endpoint = format!(
            "{}/v1/audio/transcriptions",
            self.base_url.trim_end_matches('/')
        );
        let (text, seconds) = timed(|| -> Result<String> {
            let part = multipart::Part::bytes(wav)
                .file_name("dictation.wav")
                .mime_str("audio/wav")
                .context("build the WAV multipart part")?;
            let form = multipart::Form::new()
                .part("file", part)
                .text("model", self.model.clone());
            let resp = self
                .client
                .post(&endpoint)
                .bearer_auth(&self.api_key)
                .multipart(form)
                .send()
                .with_context(|| format!("POST {endpoint}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().unwrap_or_default();
                bail!("openai transcription {status}: {body}");
            }
            let parsed: OpenAiResponse = resp.json().context("parse openai response")?;
            Ok(parsed.text)
        })?;
        Ok(Transcript { text, seconds })
    }
}

/// No engine configured: names the fix instead of guessing at a default
/// (`omnix setup dictation --engine whisper_server|openai`).
pub struct NoEngine;

impl Transcriber for NoEngine {
    fn transcribe(&self, _wav_16k_mono: &[i16]) -> Result<Transcript> {
        Err(anyhow!(
            "no dictation engine configured, run `omnix setup dictation`"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::MockServer;

    fn tone() -> Vec<i16> {
        (0..1600)
            .map(|i| ((i as f32 * 0.3).sin() * 8000.0) as i16)
            .collect()
    }

    #[test]
    fn whisper_server_posts_the_wav_and_parses_the_text_field() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/inference");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({"text": " hello there "}));
        });
        let engine = WhisperServer::new(server.base_url());
        let out = engine.transcribe(&tone()).unwrap();
        assert_eq!(out.text, " hello there ");
        mock.assert();
    }

    #[test]
    fn whisper_server_turns_a_non_200_into_an_error_naming_the_body() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/inference");
            then.status(500).body("model not loaded");
        });
        let engine = WhisperServer::new(server.base_url());
        let err = engine.transcribe(&tone()).unwrap_err();
        assert!(err.to_string().contains("model not loaded"));
    }

    #[test]
    fn openai_posts_the_model_field_and_bearer_token_and_parses_text() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/audio/transcriptions")
                .header("authorization", "Bearer sk-test");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({"text": "hi"}));
        });
        let engine = OpenAi::new(server.base_url(), "sk-test");
        let out = engine.transcribe(&tone()).unwrap();
        assert_eq!(out.text, "hi");
        mock.assert();
    }

    #[test]
    fn openai_turns_an_error_body_into_an_error_message() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/audio/transcriptions");
            then.status(401).body("invalid api key");
        });
        let engine = OpenAi::new(server.base_url(), "sk-bad");
        let err = engine.transcribe(&tone()).unwrap_err();
        assert!(err.to_string().contains("invalid api key"));
    }

    #[test]
    fn the_none_engine_names_setup_dictation_instead_of_guessing() {
        let err = NoEngine.transcribe(&tone()).unwrap_err();
        assert!(err.to_string().contains("omnix setup dictation"));
    }
}
