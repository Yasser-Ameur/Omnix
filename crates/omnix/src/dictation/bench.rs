//! `omnix dictation bench` (`docs/omnix.md` 4.13):
//! the 700 ms target was a comment nobody measured. This module runs the
//! configured `Transcriber` on a ten second WAV and turns the elapsed
//! seconds `Transcriber::transcribe` already times (the wall clock from the
//! moment the trimmed buffer is handed over to the moment text comes back,
//! "release" to text) into pass or fail against `TARGET_SECONDS`, plus a
//! word count and a word error count against a known reference sentence.
//!
//! With no `--wav`, the ten second clip is synthesised through Windows
//! `System.Speech`, rendered to a file with `SetOutputToWaveFile` so nothing
//! reaches the speakers (a test never makes the machine speak), saying `REFERENCE_SENTENCE`. Because that text
//! is fixed, "no dropped words" becomes a number instead of an eyeballed
//! transcript.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::capture::{TARGET_RATE, decode_wav, resample_linear};
use super::transcribe::Transcriber;
use super::vad::trim_silence;

/// The 4.13 latency bar: capture-to-text under this many seconds.
pub const TARGET_SECONDS: f32 = 0.7;

/// Forty words, fixed, so a bench run's expected transcript never needs a
/// human to type it in fresh; `System.Speech` speaks exactly this into the
/// synthesised fixture and a `--wav` file is expected to carry it too.
pub const REFERENCE_SENTENCE: &str = "the quick brown fox jumps over the lazy dog while a curious cat watches quietly from the old wooden fence near the bright red barn under the afternoon summer sky as rain begins to fall softly on the distant hills";

/// One `omnix dictation bench` run, the shape `~/.omnix/dictation.json`
/// already reads (`apps/omnix/src/tui/dictation.rs::LastLatency`) extended
/// with the two numbers a bench needs: word count and word errors.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchResult {
    pub seconds: f32,
    pub word_count: usize,
    pub word_errors: usize,
    pub pass: bool,
    pub text: String,
}

/// Word level edit distance between `reference` and `heard`, case folded and
/// split on whitespace: a simple token diff, not a
/// full WER algorithm with substitutions weighted differently from
/// insertions or deletions. Good enough to turn "did it drop words" into a
/// number a regression can watch.
pub fn word_errors(reference: &str, heard: &str) -> usize {
    let a: Vec<&str> = reference.split_whitespace().collect();
    let b: Vec<&str> = heard
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    let b_lower: Vec<String> = b.iter().map(|w| w.to_lowercase()).collect();
    let a_lower: Vec<String> = a.iter().map(|w| w.to_lowercase()).collect();

    // Classic Levenshtein over the two word sequences.
    let (n, m) = (a_lower.len(), b_lower.len());
    let mut row: Vec<usize> = (0..=m).collect();
    for i in 1..=n {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=m {
            let temp = row[j];
            row[j] = if a_lower[i - 1] == b_lower[j - 1] {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j - 1])
            };
            prev = temp;
        }
    }
    row[m]
}

/// Runs `transcriber` on `samples` (16 kHz mono, already the shape every
/// `Transcriber` takes) and scores the result against `REFERENCE_SENTENCE`.
pub fn run_bench(transcriber: &dyn Transcriber, samples: &[i16]) -> Result<BenchResult> {
    let trimmed = trim_silence(samples, TARGET_RATE);
    let transcript = transcriber.transcribe(trimmed)?;
    let word_count = transcript.text.split_whitespace().count();
    Ok(BenchResult {
        seconds: transcript.seconds,
        word_count,
        word_errors: word_errors(REFERENCE_SENTENCE, &transcript.text),
        pass: transcript.seconds <= TARGET_SECONDS,
        text: transcript.text,
    })
}

/// Loads a WAV file (any sample rate, mono or stereo, 16 bit PCM) and
/// resamples it to the 16 kHz mono every `Transcriber` expects.
pub fn load_wav(path: &Path) -> Result<Vec<i16>> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let (rate, samples) =
        decode_wav(&bytes).with_context(|| format!("decode {}", path.display()))?;
    Ok(resample_linear(&samples, rate))
}

/// Renders `REFERENCE_SENTENCE` to `out` with Windows `System.Speech`,
/// `SetOutputToWaveFile` so the clip never reaches the speakers: a test
/// never makes the machine speak. PowerShell is
/// the same pattern `scripts/dictation-sidecar.ps1` documents for a person;
/// here it is one `Add-Type` and three lines, no script file needed.
pub fn synthesize_reference_wav(out: &Path) -> Result<()> {
    let out_str = out.display().to_string();
    let escaped_out = out_str.replace('\'', "''");
    let escaped_sentence = REFERENCE_SENTENCE.replace('\'', "''");
    // A 16 kHz mono format handed to `SetOutputToWaveFile` directly, so the
    // clip lands in the exact shape `Transcriber::transcribe` takes with no
    // resample step (`crates/omnix/tests/fixtures/dictation_reference.wav`
    // was rendered the same way, so a `--wav` fixture and a fresh synthesis
    // are the same clip).
    let script = format!(
        "Add-Type -AssemblyName System.Speech; \
         $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
         $fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono); \
         $s.SetOutputToWaveFile('{escaped_out}', $fmt); \
         $s.Speak('{escaped_sentence}'); \
         $s.Dispose();"
    );
    let status = crate::process::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .context("run powershell to synthesise the bench clip")?;
    if !status.success() {
        bail!("powershell System.Speech synthesis exited {status}");
    }
    anyhow::ensure!(
        out.is_file(),
        "System.Speech did not write {}",
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::capture::encode_wav;
    use crate::dictation::transcribe::Transcript;
    use anyhow::Result as AResult;

    struct FixedTranscriber {
        text: String,
        seconds: f32,
    }

    impl Transcriber for FixedTranscriber {
        fn transcribe(&self, _wav_16k_mono: &[i16]) -> AResult<Transcript> {
            Ok(Transcript {
                text: self.text.clone(),
                seconds: self.seconds,
            })
        }
    }

    #[test]
    fn an_exact_transcript_has_zero_word_errors() {
        assert_eq!(word_errors(REFERENCE_SENTENCE, REFERENCE_SENTENCE), 0);
    }

    #[test]
    fn a_dropped_word_counts_as_one_error() {
        let heard = "the quick brown fox jumps the lazy dog while a curious cat watches quietly from the old wooden fence near the bright red barn under the afternoon summer sky as rain begins to fall softly on the distant hills";
        assert_eq!(word_errors(REFERENCE_SENTENCE, heard), 1);
    }

    #[test]
    fn punctuation_and_case_from_a_transcriber_do_not_count_as_errors() {
        let heard = REFERENCE_SENTENCE
            .split_whitespace()
            .map(|w| w.to_uppercase() + ",")
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(word_errors(REFERENCE_SENTENCE, &heard), 0);
    }

    #[test]
    fn bench_passes_under_the_700ms_target_and_fails_over_it() {
        let samples = vec![0i16; TARGET_RATE as usize * 10];
        let fast = FixedTranscriber {
            text: REFERENCE_SENTENCE.to_string(),
            seconds: 0.5,
        };
        let result = run_bench(&fast, &samples).unwrap();
        assert!(result.pass);
        assert_eq!(result.word_errors, 0);
        assert_eq!(result.word_count, 40);

        let slow = FixedTranscriber {
            text: REFERENCE_SENTENCE.to_string(),
            seconds: 1.2,
        };
        let result = run_bench(&slow, &samples).unwrap();
        assert!(!result.pass);
    }

    #[test]
    fn load_wav_resamples_a_file_to_16khz() {
        let dir = std::env::temp_dir().join(format!("omnix-bench-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.wav");
        let samples: Vec<i16> = (0..480).map(|i| (i % 100) as i16).collect();
        std::fs::write(&path, encode_wav(&samples, 48_000)).unwrap();
        let loaded = load_wav(&path).unwrap();
        assert_eq!(loaded.len(), 160);
        std::fs::remove_dir_all(&dir).ok();
    }
}
