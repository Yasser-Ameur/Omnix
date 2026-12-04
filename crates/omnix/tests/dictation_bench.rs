//! `omnix dictation bench`'s timing and word diff, proven on a fixture WAV
//! (`tests/fixtures/dictation_reference.wav`, System.Speech's own rendering
//! of `omnix::dictation::REFERENCE_SENTENCE` at 16 kHz mono, checked in
//! under 400 KB) against a whisper-server double over httpmock, exactly the
//! shape a bench needs: no microphone, a
//! known expected transcript, and a real elapsed time.

use std::path::Path;

use httpmock::MockServer;
use omnix::dictation::bench::load_wav;
use omnix::dictation::{REFERENCE_SENTENCE, WhisperServer, run_bench};

fn fixture() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/dictation_reference.wav"
    ))
}

#[test]
fn the_fixture_wav_is_checked_in_small_and_at_the_documented_shape() {
    let bytes = std::fs::read(fixture()).expect("fixture WAV is checked in");
    assert!(
        bytes.len() < 400 * 1024,
        "fixture must stay under 400 KB, is {} bytes",
        bytes.len()
    );
    let (rate, samples) = omnix::dictation::capture::decode_wav(&bytes).unwrap();
    assert_eq!(rate, 16_000, "fixture was rendered at 16 kHz mono");
    assert!(!samples.is_empty());
}

#[test]
fn bench_reports_zero_word_errors_and_a_measured_latency_against_a_mock_server() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/inference");
        then.status(200)
            .header("content-type", "application/json")
            .delay(std::time::Duration::from_millis(5))
            .json_body(serde_json::json!({"text": REFERENCE_SENTENCE}));
    });
    let engine = WhisperServer::new(server.base_url());
    let samples = load_wav(fixture()).unwrap();
    let result = run_bench(&engine, &samples).unwrap();

    assert_eq!(
        result.word_errors, 0,
        "the mock echoes the reference exactly"
    );
    assert_eq!(
        result.word_count,
        REFERENCE_SENTENCE.split_whitespace().count()
    );
    assert!(
        result.seconds > 0.0,
        "a real wall clock elapsed measuring the mock call"
    );
    assert!(
        result.seconds < 1.0,
        "a five millisecond mock delay must not read as seconds, got {}",
        result.seconds
    );
    assert!(
        result.pass,
        "well under the 700ms target against a local mock"
    );
    mock.assert();
}

#[test]
fn bench_counts_a_dropped_word_from_the_fixture_as_one_word_error() {
    let server = MockServer::start();
    let missing_one_word: String = REFERENCE_SENTENCE
        .split_whitespace()
        .enumerate()
        .filter(|(i, _)| *i != 3)
        .map(|(_, w)| w)
        .collect::<Vec<_>>()
        .join(" ");
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/inference");
        then.status(200)
            .header("content-type", "application/json")
            .json_body(serde_json::json!({"text": missing_one_word}));
    });
    let engine = WhisperServer::new(server.base_url());
    let samples = load_wav(fixture()).unwrap();
    let result = run_bench(&engine, &samples).unwrap();
    assert_eq!(result.word_errors, 1);
}

#[test]
fn bench_fails_the_700ms_target_against_a_deliberately_slow_mock() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(httpmock::Method::POST).path("/inference");
        then.status(200)
            .header("content-type", "application/json")
            .delay(std::time::Duration::from_millis(750))
            .json_body(serde_json::json!({"text": REFERENCE_SENTENCE}));
    });
    let engine = WhisperServer::new(server.base_url());
    let samples = load_wav(fixture()).unwrap();
    let result = run_bench(&engine, &samples).unwrap();
    assert!(!result.pass, "750ms must fail the 700ms bar");
}
