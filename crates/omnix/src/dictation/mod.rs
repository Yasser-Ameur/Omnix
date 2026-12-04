//! Dictation (`docs/omnix.md` 4.13): hold a key, speak, release, and the
//! transcript lands in the input box like typed text. This crate owns the
//! parts that need no terminal: `capture` turns a held key into 16 kHz mono
//! i16 samples, `vad` trims the silence either side of them, and
//! `transcribe` turns the trimmed clip into text through whichever engine
//! `[dictation] engine` names. The terminal client
//! (`apps/omnix/src/tui/dictation.rs`) is the only caller that touches a key
//! or a screen; this module is plain library code so it tests with no
//! terminal and no real microphone.

pub mod bench;
pub mod capture;
pub mod sidecar;
pub mod transcribe;
pub mod vad;

pub use bench::{BenchResult, REFERENCE_SENTENCE, run_bench, word_errors};
pub use transcribe::{NoEngine, OpenAi, Transcriber, Transcript, WhisperServer};
