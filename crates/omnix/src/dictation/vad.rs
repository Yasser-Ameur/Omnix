//! Energy based silence trim (`docs/omnix.md` 4.13). Leading and trailing
//! 300 ms windows whose RMS stays under a threshold are cut before a clip
//! reaches a `Transcriber`, so the second either side of a held key does not
//! cost transcription time or show up as leading silence in the transcript.
//! Silero VAD through ONNX (`silero-vad-rust`) is the upgrade once measured
//! latency wants better accuracy at the edges of speech; this energy trim
//! is deliberately the simple step, with no model to load.

/// RMS below this, on the i16 scale (max 32767), counts as silence. Chosen
/// low enough that a quiet room does not eat the start of a soft word, high
/// enough that mic self noise does not read as speech.
pub const SILENCE_RMS_THRESHOLD: f32 = 500.0;
const SILENCE_WINDOW_MS: u32 = 300;

fn window_len(sample_rate: u32) -> usize {
    ((sample_rate as u64 * SILENCE_WINDOW_MS as u64) / 1000) as usize
}

fn rms(window: &[i16]) -> f32 {
    if window.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = window.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum_sq / window.len() as f64).sqrt() as f32
}

/// Trims whole silent windows off each end, leaving everything from the
/// first loud window to the last untouched. A clip shorter than one window
/// is returned whole rather than guessed at.
pub fn trim_silence(samples: &[i16], sample_rate: u32) -> &[i16] {
    let window = window_len(sample_rate).max(1);
    if samples.len() < window {
        return samples;
    }
    let loud = |chunk: &[i16]| rms(chunk) >= SILENCE_RMS_THRESHOLD;

    let mut start = 0;
    while start + window <= samples.len() && !loud(&samples[start..start + window]) {
        start += window;
    }
    let mut end = samples.len();
    while end > start && end - window >= start && !loud(&samples[end - window..end]) {
        end -= window;
    }
    &samples[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_synthetic_clip_loses_its_leading_and_trailing_silence_but_keeps_its_voice() {
        let sample_rate = 16_000;
        let window = window_len(sample_rate);
        let silence = vec![0i16; window * 2];
        let voice: Vec<i16> = (0..window * 3)
            .map(|i| ((i as f32 * 0.5).sin() * 5000.0) as i16)
            .collect();
        let mut clip = silence.clone();
        clip.extend_from_slice(&voice);
        clip.extend_from_slice(&silence);
        let trimmed = trim_silence(&clip, sample_rate);
        assert!(trimmed.len() < clip.len());
        assert!(trimmed.len() >= voice.len());
    }

    #[test]
    fn a_clip_shorter_than_one_window_is_returned_whole() {
        let samples = vec![0i16; 10];
        assert_eq!(trim_silence(&samples, 16_000), &samples[..]);
    }

    #[test]
    fn all_silence_trims_down_to_nothing() {
        let sample_rate = 16_000;
        let window = window_len(sample_rate);
        let silence = vec![0i16; window * 4];
        assert_eq!(trim_silence(&silence, sample_rate).len(), 0);
    }
}
