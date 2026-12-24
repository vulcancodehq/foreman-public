use foreman_protocol::{HarnessKind, OutputStream};
use serde_json::Value;

use crate::driver_for;

const MAX_SCAN_LINE_BYTES: usize = 256 * 1024;

/// Parses a single stdout NDJSON line emitted by an implementer harness and extracts a validated
/// session/thread/conversation identifier (`is_valid_session_id`).
///
/// When `harness` is `Some(h)`, only control events belonging to `h`'s protocol are accepted.
pub fn parse_stream_thread_id_line(line: &str, harness: Option<HarnessKind>) -> Option<String> {
    if let Some(harness) = harness {
        return driver_for(harness).extract_thread_id(line);
    }
    let event = ndjson_event(line)?;
    HarnessKind::ALL
        .iter()
        .rev()
        .find_map(|&kind| driver_for(kind).extract_thread_id_from_event(&event))
}

pub(crate) fn ndjson_event(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// Whether a harness's output tails show that it stopped because its account had no login.
pub fn ended_not_logged_in(harness: HarnessKind, stdout: &[u8], stderr: &[u8]) -> bool {
    driver_for(harness).ended_not_logged_in(stdout, stderr)
}

pub(crate) fn output_lines(tail: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    tail.split(|&b| b == b'\n').map(<[u8]>::trim_ascii)
}

/// Bounded streaming stdout scanner extracting the first validated harness `thread_id`.
#[derive(Debug)]
pub struct ThreadIdStreamScanner {
    harness: Option<HarnessKind>,
    buf: Vec<u8>,
    discard_until_newline: bool,
    captured: Option<String>,
}

impl ThreadIdStreamScanner {
    pub fn new(harness: Option<HarnessKind>) -> Self {
        Self {
            harness,
            buf: Vec::new(),
            discard_until_newline: false,
            captured: None,
        }
    }

    pub fn captured(&self) -> Option<&str> {
        self.captured.as_deref()
    }

    /// Feeds one output chunk and returns `Some(thread_id)` on the chunk that first captures it.
    ///
    /// `truncated` means that chunks were dropped before this one, on either stream. Even when it
    /// arrives with a stderr chunk, any partial buffered line is discarded and scanning
    /// resynchronizes at the next stdout `\n`.
    pub fn push_chunk(
        &mut self,
        stream: OutputStream,
        bytes: &[u8],
        truncated: bool,
    ) -> Option<&str> {
        if self.captured.is_some() {
            return None;
        }
        if truncated {
            self.buf.clear();
            self.discard_until_newline = true;
        }
        if stream != OutputStream::Stdout {
            return None;
        }
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            let terminated = line.strip_suffix(b"\n");
            let piece = terminated.unwrap_or(line);
            if !self.discard_until_newline {
                if piece.len() > MAX_SCAN_LINE_BYTES - self.buf.len() {
                    self.buf.clear();
                    self.discard_until_newline = true;
                } else {
                    self.buf.extend_from_slice(piece);
                }
            }
            if terminated.is_some() {
                self.capture_line();
                self.discard_until_newline = false;
                if self.captured.is_some() {
                    break;
                }
            }
        }
        self.captured()
    }

    /// Flushes any trailing unterminated stdout line at EOF.
    pub fn finish(&mut self) -> Option<&str> {
        if self.captured.is_some() {
            return None;
        }
        self.capture_line();
        self.captured()
    }

    fn capture_line(&mut self) {
        if !self.discard_until_newline {
            self.captured = std::str::from_utf8(&self.buf)
                .ok()
                .and_then(|line| parse_stream_thread_id_line(line, self.harness));
        }
        self.buf.clear();
    }
}
