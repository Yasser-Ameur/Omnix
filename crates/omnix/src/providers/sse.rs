//! One SSE line reader shared by the three streaming providers: `data:`
//! lines accumulate into one event, a blank line ends it, and `[DONE]`
//! (OpenAI's and the local Chat Completions shape) ends the stream cleanly.
//!
//! `reqwest::blocking`'s `ClientBuilder` has no per-chunk read timeout, only
//! a whole-request `timeout` that would fire on a slow-but-healthy long
//! stream. So the socket read runs on its own thread that forwards lines
//! through a channel, and this loop waits on that channel with
//! `recv_timeout(STALL_TIMEOUT)`: a stream silent for that long looks like a
//! connection error to the caller, one failed attempt for `retry_send`'s
//! purposes. A retry re-sends the whole request from scratch; nothing here
//! is emitted twice, because the sink is only called for an event that
//! finished parsing, so a mid-stream stall or read error emits nothing
//! further for the event in progress and returns the error, letting the
//! router move on to the next candidate exactly as a failed `complete` does.

use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;

use super::ProviderError;

pub const STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a stream still being written is read once a Stop is seen.
const STOP_GRACE: Duration = Duration::from_millis(75);

/// One parsed SSE event: the `event:` name if the server sent one (`None`
/// when the shape carries its type inside the JSON payload instead, as
/// OpenAI's Chat Completions deltas do), and the `data:` lines joined with
/// `\n`.
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Reads `resp` and calls `on_event` for each parsed SSE event, stopping at
/// `[DONE]`, a clean end of stream, or a stall past `STALL_TIMEOUT`.
pub fn read_events(
    resp: reqwest::blocking::Response,
    mut on_event: impl FnMut(SseEvent) -> Result<()>,
) -> Result<()> {
    let (tx, rx) = mpsc::channel::<std::io::Result<Option<String>>>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(resp);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Ok(None));
                    return;
                }
                Ok(_) => {
                    if tx.send(Ok(Some(line))).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            }
        }
    });

    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    let mut stop_seen: Option<std::time::Instant> = None;
    // A Stop cuts a stream only once its reply began: one still waiting on
    // its first line is waited for, and that reply logged (the abort row).
    let mut started = false;
    loop {
        // A connection-level failure here (a stall, a dropped socket) is
        // reported as `ProviderError::ServerError` rather than a plain
        // `anyhow::Error`, so `Router::run`'s existing classification (a
        // `ProviderError` is retryable, anything else stops the run) treats
        // a mid-stream disconnect exactly like a non-streaming 5xx: a
        // cooldown failure on this candidate, then on to the next one. A
        // semantic error the provider itself sent (an `error` SSE event)
        // stays a plain error, the streaming equivalent of a non-2xx
        // `complete` response, which is not retried either.
        // Waited in short slices so a Stop (`super::with_cancel`) ends the
        // stream as a clean end, the words that arrived kept as the reply
        // (`docs/omnix.md` 4.10, the abort row): lines still arriving are read until
        // a slice passes with none or `STOP_GRACE` has gone by since the
        // Stop was seen. The reader thread then ends on its next line, its
        // send finding no receiver.
        let silent_since = std::time::Instant::now();
        let received = loop {
            let stopped = started && super::cancelled();
            if stopped
                && stop_seen
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    >= STOP_GRACE
            {
                return Ok(());
            }
            match rx.recv_timeout(super::CANCEL_POLL) {
                Err(mpsc::RecvTimeoutError::Timeout) if stopped => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) if silent_since.elapsed() < STALL_TIMEOUT => {}
                other => break other,
            }
        };
        let line = match received {
            Ok(Ok(Some(l))) => {
                started = true;
                l
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                return Err(ProviderError::ServerError {
                    status: 0,
                    body: format!("stream read error: {e}"),
                }
                .into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(ProviderError::ServerError {
                    status: 0,
                    body: format!(
                        "stream stalled for {}s with no data",
                        STALL_TIMEOUT.as_secs()
                    ),
                }
                .into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data_lines.is_empty() || event_name.is_some() {
                let data = data_lines.join("\n");
                if data == "[DONE]" {
                    return Ok(());
                }
                on_event(SseEvent {
                    event: event_name.take(),
                    data,
                })?;
                data_lines.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start().to_string());
        }
        // `id:`, `retry:` and `:`-comments carry nothing any of the three
        // providers' shapes need, so they are read and ignored.
    }
    Ok(())
}

#[cfg(test)]
/// A one-shot raw TCP server that claims a `Content-Length` larger than the
/// body it actually sends, then closes the connection: the shape of a
/// mid-stream disconnect (the peer vanished, not a clean end of stream), so
/// the client sees a read error instead of a tidy EOF. Every streaming
/// provider's "a mid stream disconnect surfaces as an error" test uses this,
/// rather than each re-implementing its own broken server.
pub(crate) fn spawn_truncated_sse_server(partial_body: &'static str) -> String {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut discard = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut discard);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                partial_body.len() + 10_000,
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(partial_body.as_bytes());
            let _ = stream.flush();
            // Dropping `stream` here closes the socket mid-body, well short
            // of the declared Content-Length.
        }
    });
    format!("http://{addr}")
}
