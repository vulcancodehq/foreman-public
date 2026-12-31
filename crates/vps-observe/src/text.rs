use std::str::FromStr;
use std::sync::Arc;

use foreman_protocol::redact::{
    MAX_ENCODED_RECORD_BYTES, RecordSink, SecretScrubber, StreamingLineScrubber, WithheldOutput,
    neutralize_controls, redact_secrets,
};
use foreman_protocol::{DisplayLine, OutputStream, format_agent_record};
use serde::Serialize;
use serde_json::Value;

const MAX_TEXT_BYTES: usize = 4096;
const MAX_CODE_BYTES: usize = 64;

/// Appends `value` as one line of JSON.
pub(crate) fn push_record(out: &mut Vec<u8>, value: &impl Serialize) {
    let start = out.len();
    if serde_json::to_writer(&mut *out, value).is_err() {
        out.truncate(start);
        return;
    }
    out.push(b'\n');
}

/// Accepts text that consists of `allowed` characters and does not look like a credential.
pub(crate) fn bounded(text: &str, max: usize, allowed: impl Fn(char) -> bool) -> Option<String> {
    let fits = !text.is_empty() && text.len() <= max && text.chars().all(allowed);
    (fits && redact_secrets(text, &[]) == text).then(|| text.to_owned())
}

/// Accepts a single name such as a route.
pub(crate) fn name(text: &str) -> Option<String> {
    bounded(text, MAX_CODE_BYTES, |c| {
        c.is_ascii_alphanumeric() || "-_.".contains(c)
    })
}

/// Accepts a model ID such as `@preset/x` or `vendor/model:tag`.
pub(crate) fn model_id(text: &str) -> Option<String> {
    bounded(text, MAX_CODE_BYTES, |c| {
        c.is_ascii_alphanumeric() || "-_./:@".contains(c)
    })
}

/// Accepts a single snake-case word such as an event type.
pub(crate) fn word(text: &str) -> Option<String> {
    bounded(text, MAX_CODE_BYTES, |c| c.is_ascii_lowercase() || c == '_')
}

/// Accepts a printed date and time.
pub(crate) fn date(text: &str) -> Option<String> {
    bounded(text, MAX_CODE_BYTES, |c| {
        c.is_ascii_alphanumeric() || " +-:.".contains(c)
    })
}

/// Reads the known fields of an untrusted JSON object.
#[derive(Clone, Copy)]
pub(crate) struct Fields<'a>(pub(crate) &'a Value);

impl<'a> Fields<'a> {
    pub(crate) fn object(self, key: &str) -> Fields<'a> {
        Fields(self.0.get(key).unwrap_or(&Value::Null))
    }

    pub(crate) fn text(self, key: &str) -> Option<&'a str> {
        self.0.get(key)?.as_str()
    }

    pub(crate) fn unsigned(self, key: &str) -> Option<u64> {
        self.0.get(key)?.as_u64()
    }

    pub(crate) fn signed(self, key: &str) -> Option<i64> {
        self.0.get(key)?.as_i64()
    }

    pub(crate) fn flag(self, key: &str) -> Option<bool> {
        self.0.get(key)?.as_bool()
    }

    pub(crate) fn rows(self, key: &str) -> impl Iterator<Item = Fields<'a>> + use<'a> {
        self.array(key).into_iter().flatten()
    }

    /// Like [`Self::rows`], but tells an array without rows from a missing one.
    pub(crate) fn array(self, key: &str) -> Option<impl Iterator<Item = Fields<'a>> + use<'a>> {
        Some(self.0.get(key)?.as_array()?.iter().map(Fields))
    }

    /// Reads a string that names a variant of `T`.
    pub(crate) fn variant<T: FromStr>(self, key: &str) -> Option<T> {
        self.text(key)?.parse().ok()
    }
}

/// Assembles lines of at most [`MAX_ENCODED_RECORD_BYTES`], final newline included. Longer lines
/// and an unfinished last line are dropped.
#[derive(Default)]
pub(crate) struct Lines {
    line: Vec<u8>,
    oversized: bool,
}

impl Lines {
    pub(crate) fn push(&mut self, bytes: &[u8], mut each: impl FnMut(&[u8])) {
        for piece in bytes.split_inclusive(|&byte| byte == b'\n') {
            self.oversized |= self.line.len() + piece.len() > MAX_ENCODED_RECORD_BYTES;
            if self.oversized {
                self.line.clear();
            } else {
                self.line.extend_from_slice(piece);
            }
            if piece.ends_with(b"\n") {
                if !self.oversized {
                    each(&self.line);
                }
                self.line.clear();
                self.oversized = false;
            }
        }
    }
}

/// Decodes UTF-8 whose characters can be split between chunks.
#[derive(Default)]
struct Decoder {
    /// Start of a character whose remaining bytes have not arrived.
    partial: Vec<u8>,
}

impl Decoder {
    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut input = std::mem::take(&mut self.partial);
        input.extend_from_slice(bytes);
        let mut text = String::with_capacity(input.len());
        let mut chunks = input.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            text.push_str(chunk.valid());
            let invalid = chunk.invalid();
            let unfinished = chunks.peek().is_none()
                && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
            if unfinished {
                self.partial = invalid.to_vec();
            } else if !invalid.is_empty() {
                text.push(char::REPLACEMENT_CHARACTER);
            }
        }
        text
    }
}

/// What became of one line of free text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Scrubbed {
    Text(String),
    Withheld(&'static str),
}

struct Collector {
    lines: Vec<Scrubbed>,
    max_bytes: usize,
}

impl RecordSink for Collector {
    fn encode(&mut self, _: OutputStream, text: &str) -> Vec<u8> {
        text.as_bytes().to_vec()
    }

    fn append(&mut self, record: Vec<u8>, _: u64) {
        let text = String::from_utf8_lossy(&record);
        let safe = neutralize_controls(&text);
        let end = safe.floor_char_boundary(self.max_bytes);
        self.lines.push(Scrubbed::Text(safe[..end].to_owned()));
    }

    fn withheld(&mut self, _: OutputStream, output: WithheldOutput, _: u64) {
        self.lines.push(Scrubbed::Withheld(match output {
            WithheldOutput::RecordSuppressed(_) => "record_suppressed",
            WithheldOutput::FragmentDiscarded(_) => "fragment_discarded",
            WithheldOutput::TextWithheld(_) => "text_withheld",
        }));
    }
}

/// One stored stdout record. `display` replaces the text of an agent record, and is empty for one
/// that only carries telemetry. `event` tells why text is missing.
pub(crate) struct AgentOutput {
    pub(crate) text: Option<String>,
    pub(crate) event: Option<String>,
    pub(crate) display: Vec<DisplayLine>,
}

/// Redacts credentials, neutralizes controls and then bounds each line of one stream.
pub(crate) struct Scrubber {
    decoder: Decoder,
    lines: StreamingLineScrubber,
}

impl Scrubber {
    pub(crate) fn new(stream: OutputStream) -> Self {
        let secrets = Arc::new(SecretScrubber::new(std::iter::empty()));
        Self {
            decoder: Decoder::default(),
            lines: StreamingLineScrubber::new(secrets, stream),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<Scrubbed> {
        self.push_with_limit(bytes, MAX_TEXT_BYTES)
    }

    fn push_with_limit(&mut self, bytes: &[u8], max_bytes: usize) -> Vec<Scrubbed> {
        let lines = Vec::new();
        let mut collected = Collector { lines, max_bytes };
        let text = self.decoder.decode(bytes);
        self.lines.push(text.as_bytes(), &mut collected);
        collected.lines
    }

    pub(crate) fn finish(&mut self) -> Vec<Scrubbed> {
        let mut collected = Collector {
            lines: Vec::new(),
            max_bytes: MAX_TEXT_BYTES,
        };
        self.lines.finish(false, &mut collected);
        collected.lines
    }

    /// Scrubs one complete text, which stays one record. `None` means that it is withheld.
    pub(crate) fn scrub_whole(&mut self, text: &str) -> Option<String> {
        self.scrub_whole_with_limit(text, MAX_TEXT_BYTES)
    }

    /// Redacts all of `text` before anything reads its structure or cuts it.
    pub(crate) fn scrub_agent_output(&mut self, text: &str) -> AgentOutput {
        let scrubbed = self.scrub_whole_with_limit(text, MAX_ENCODED_RECORD_BYTES);
        let event = scrubbed.is_none().then(|| "text_withheld".to_owned());
        let display = scrubbed.as_deref().and_then(format_agent_record);
        let text = scrubbed.filter(|_| display.is_none()).map(|mut text| {
            text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES));
            text
        });
        AgentOutput {
            text,
            event,
            display: display.unwrap_or_default(),
        }
    }

    fn scrub_whole_with_limit(&mut self, text: &str, max_bytes: usize) -> Option<String> {
        let mut shown = String::new();
        for part in self.push_with_limit(format!("{text}\n").as_bytes(), max_bytes) {
            let Scrubbed::Text(line) = part else {
                return None;
            };
            if !shown.is_empty() {
                shown.push('\u{240a}');
            }
            shown.push_str(&line);
        }
        if shown.is_empty() && !text.is_empty() {
            return None;
        }
        shown.truncate(shown.floor_char_boundary(max_bytes));
        Some(shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

    fn scrub_in_chunks(output: &[u8], size: usize) -> Vec<Scrubbed> {
        let mut scrubber = Scrubber::new(OutputStream::Stdout);
        let mut shown: Vec<_> = output
            .chunks(size)
            .flat_map(|chunk| scrubber.push(chunk))
            .collect();
        shown.extend(scrubber.finish());
        shown
    }

    fn text(line: &str) -> Scrubbed {
        Scrubbed::Text(line.to_owned())
    }

    #[test]
    fn free_text_is_the_same_for_every_split_between_reads() {
        let mut output = "héllo 🦀 \u{202e}x\u{9b}31m\n".as_bytes().to_vec();
        output.extend_from_slice(b"bad \xff\xe2\x82 byte\n");
        output
            .extend_from_slice(b"\x1b]7501;state=done\x1b\\\x1b]52;c;QQ==\x07\x1b]7577;x\x7f\r\n");
        output.extend_from_slice(format!("Authorization: Bearer {TOKEN}\n").as_bytes());
        output.extend_from_slice(format!("{{\"token\":\"{TOKEN}\",\"a\":1}}\n").as_bytes());
        output.extend_from_slice(
            b"-----BEGIN PRIVATE KEY-----\nMIIsecret\n-----END PRIVATE KEY-----\n",
        );
        output.extend_from_slice(b"after\nunfinished");
        let expected = vec![
            text("héllo 🦀 \u{fffd}x\u{fffd}31m"),
            text("bad \u{fffd}\u{fffd} byte"),
            text("␛]7501;state=done␛\\␛]52;c;QQ==␇␛]7577;x␡"),
            text("Authorization: [REDACTED]"),
            text("{\"a\":1,\"token\":\"[REDACTED]\"}"),
            text("[REDACTED_PEM_BLOCK]"),
            Scrubbed::Withheld("text_withheld"),
            text("after"),
            Scrubbed::Withheld("fragment_discarded"),
        ];
        for size in 1..=output.len() {
            let shown = scrub_in_chunks(&output, size);
            assert_eq!(shown, expected, "chunks of {size}");
        }
    }

    #[test]
    fn display_text_is_cut_after_redaction_at_a_character() {
        let line = format!("{}{TOKEN}\n", "é ".repeat(1364));
        let shown = scrub_in_chunks(line.as_bytes(), 1000);
        let [Scrubbed::Text(shown)] = shown.as_slice() else {
            panic!("expected one line, got {shown:?}");
        };
        assert!(shown.len() <= MAX_TEXT_BYTES && shown.len() > MAX_TEXT_BYTES - 4);
        assert!(!shown.contains("ghp"), "{shown}");
        let oversized = vec![b'a'; MAX_ENCODED_RECORD_BYTES + 1];
        let shown = scrub_in_chunks(&[oversized.as_slice(), b"\n"].concat(), 4096);
        assert_eq!(shown, [Scrubbed::Withheld("record_suppressed")]);
    }

    #[test]
    fn records_are_assembled_up_to_their_limit() {
        let longest = [vec![b'a'; MAX_ENCODED_RECORD_BYTES - 1], vec![b'\n']].concat();
        let output = [b"one\n", longest.as_slice(), b"b", &longest, b"two\ncut"].concat();
        for size in [1, 7, 4096, output.len()] {
            let (mut lines, mut seen) = (Lines::default(), Vec::new());
            for chunk in output.chunks(size) {
                lines.push(chunk, |line| seen.push(line.len()));
            }
            assert_eq!(seen, [4, MAX_ENCODED_RECORD_BYTES, 4], "chunks of {size}");
        }
    }

    #[test]
    fn codes_never_carry_prose_controls_or_credentials() {
        for refused in ["", "two words", "a\u{1b}", "a/b", TOKEN, &"a".repeat(65)] {
            assert_eq!(name(refused), None, "{refused}");
            assert_eq!(word(refused), None, "{refused}");
        }
        assert_eq!(name("codex-1.x").as_deref(), Some("codex-1.x"));
        assert_eq!(word("lane_exited").as_deref(), Some("lane_exited"));
        assert_eq!(word("deadbeef01"), None);
    }
}
