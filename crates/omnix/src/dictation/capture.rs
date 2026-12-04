//! Microphone capture (`docs/omnix.md` 4.13): a held key opens the default input device at whatever rate
//! it runs at, and this module resamples to 16 kHz mono i16 by linear
//! interpolation, the one shape every `Transcriber` in `transcribe.rs` takes.
//! Device I/O itself lives behind the `mic` feature (on by default, the
//! Windows build the doctor row describes) so a test never opens a real
//! microphone, and `resample_linear`/`encode_wav` are proven directly on
//! synthetic buffers instead.

use anyhow::Result;

/// A stuck key must not record forever: sixty seconds at 16 kHz is under
/// 2 MB of i16 samples, cheap to hold for one clip.
pub const MAX_SECONDS: u32 = 60;
pub const TARGET_RATE: u32 = 16_000;

/// Linear interpolation from `from_rate` to `TARGET_RATE`, mono in, mono
/// out. Good enough for speech at push-to-talk length; a polyphase resampler
/// is the upgrade if a transcriber ever complains about aliasing.
pub fn resample_linear(samples: &[i16], from_rate: u32) -> Vec<i16> {
    if from_rate == TARGET_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = TARGET_RATE as f64 / from_rate as f64;
    let out_len = ((samples.len() as f64) * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    let last = *samples.last().unwrap();
    for i in 0..out_len {
        let src_pos = i as f64 / ratio;
        let idx = src_pos.floor() as usize;
        let frac = src_pos - idx as f64;
        let a = *samples.get(idx).unwrap_or(&last) as f64;
        let b = *samples.get(idx + 1).unwrap_or(&last) as f64;
        out.push((a + (b - a) * frac).round() as i16);
    }
    out
}

/// A canonical 16 bit PCM mono WAV file, the body both `WhisperServer`'s
/// multipart upload and `OpenAi`'s upload send.
pub fn encode_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + data_len as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * 2;
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // block align: 16 bit mono
    buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

/// The inverse of `encode_wav`: reads a canonical PCM WAV (`fmt ` then
/// `data`, any channel count, 16 bit samples) back into a sample rate and
/// mono i16 samples, downmixing multi-channel audio by averaging. `bench`
/// (`dictation/bench.rs`) uses this on both a `--wav` file and the clip
/// Windows `System.Speech` renders, so the bench needs no microphone.
pub fn decode_wav(bytes: &[u8]) -> Result<(u32, Vec<i16>)> {
    anyhow::ensure!(
        bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "not a RIFF/WAVE file"
    );
    let mut channels: u16 = 1;
    let mut sample_rate: u32 = TARGET_RATE;
    let mut bits_per_sample: u16 = 16;
    let mut data: &[u8] = &[];
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = (body_start + len).min(bytes.len());
        let body = &bytes[body_start..body_end];
        if id == b"fmt " {
            anyhow::ensure!(body.len() >= 16, "fmt chunk too short");
            channels = u16::from_le_bytes([body[2], body[3]]);
            sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
        } else if id == b"data" {
            data = body;
        }
        // Chunks are word aligned: an odd length body is followed by one
        // pad byte neither `fmt ` nor `data` ever needs to read.
        pos = body_start + len + (len % 2);
    }
    anyhow::ensure!(
        bits_per_sample == 16,
        "only 16 bit PCM WAV is supported, got {bits_per_sample} bit"
    );
    anyhow::ensure!(channels >= 1, "a WAV with zero channels is not audio");
    let frames = data.len() / 2 / channels as usize;
    let mut mono = Vec::with_capacity(frames);
    for frame in 0..frames {
        let mut sum = 0i32;
        for ch in 0..channels as usize {
            let i = (frame * channels as usize + ch) * 2;
            sum += i16::from_le_bytes([data[i], data[i + 1]]) as i32;
        }
        mono.push((sum / channels as i32) as i16);
    }
    Ok((sample_rate, mono))
}

#[cfg(feature = "mic")]
mod device {
    //! Real `cpal` enumeration and stream setup. No test calls this module:
    //! a test never opens a real microphone, so the device path is proven by `omnix doctor` and by hand on the
    //! real home instead.
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// Records from the default input device until `stop` flips true or
    /// `MAX_SECONDS` elapses, then returns 16 kHz mono i16 samples.
    pub fn record_until(stop: &Arc<AtomicBool>) -> Result<Vec<i16>> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| anyhow::anyhow!("no input device"))?;
        let config = device.default_input_config()?;
        let sample_rate = config.sample_rate().0;
        let channels = config.channels() as usize;
        let buffer = Arc::new(Mutex::new(Vec::<i16>::new()));
        let buffer_cb = buffer.clone();
        let stream = device.build_input_stream(
            &config.into(),
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let mut buf = buffer_cb.lock().expect("capture buffer lock");
                for frame in data.chunks(channels.max(1)) {
                    let mono = frame.iter().sum::<f32>() / channels.max(1) as f32;
                    buf.push(
                        (mono * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    );
                }
            },
            |err| tracing::warn!("dictation capture stream error: {err}"),
            None,
        )?;
        stream.play()?;
        let start = std::time::Instant::now();
        while !stop.load(Ordering::Relaxed) && start.elapsed().as_secs() < MAX_SECONDS as u64 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(stream);
        let raw = buffer.lock().expect("capture buffer lock").clone();
        Ok(resample_linear(&raw, sample_rate))
    }
}

#[cfg(feature = "mic")]
pub use device::record_until;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_buffer_encodes_the_documented_wav_header_bytes() {
        let samples = [1i16, -1, 2, -2];
        let wav = encode_wav(&samples, 16_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        let channels = u16::from_le_bytes([wav[22], wav[23]]);
        assert_eq!(channels, 1);
        let rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        assert_eq!(rate, 16_000);
        let bits_per_sample = u16::from_le_bytes([wav[34], wav[35]]);
        assert_eq!(bits_per_sample, 16);
        assert_eq!(&wav[36..40], b"data");
        let data_len = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]);
        assert_eq!(data_len, 8);
        assert_eq!(wav.len(), 44 + 8);
    }

    #[test]
    fn resampling_a_synthetic_tone_scales_its_length_by_the_rate_ratio() {
        let samples: Vec<i16> = (0..480)
            .map(|i| ((i as f32 * 0.2).sin() * 1000.0) as i16)
            .collect();
        let resampled = resample_linear(&samples, 48_000);
        // 48 kHz down to 16 kHz is a third as many samples.
        assert_eq!(resampled.len(), 160);
    }

    #[test]
    fn resampling_at_the_target_rate_is_a_no_op() {
        let samples = vec![1, 2, 3];
        assert_eq!(resample_linear(&samples, TARGET_RATE), samples);
    }

    #[test]
    fn decode_wav_reads_back_what_encode_wav_wrote() {
        let samples: Vec<i16> = vec![100, -100, 32767, -32768, 0, 42];
        let wav = encode_wav(&samples, 22_050);
        let (rate, back) = decode_wav(&wav).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(back, samples);
    }

    #[test]
    fn decode_wav_downmixes_stereo_by_averaging_channels() {
        // A two channel, two frame WAV built by hand: L/R pairs (10, 20) and
        // (-10, -20) average to (15, -15).
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36u32 + 8).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buf.extend_from_slice(&16_000u32.to_le_bytes());
        buf.extend_from_slice(&(16_000u32 * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&8u32.to_le_bytes());
        for s in [10i16, 20, -10, -20] {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        let (rate, mono) = decode_wav(&buf).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(mono, vec![15, -15]);
    }

    #[test]
    fn decode_wav_refuses_a_file_with_no_riff_header() {
        assert!(decode_wav(b"not a wav").is_err());
    }
}
