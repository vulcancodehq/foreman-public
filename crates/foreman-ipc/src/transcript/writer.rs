use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foreman_protocol::OutputStream;
use foreman_protocol::observability::CaptureStatus;
use foreman_protocol::redact::{
    FragmentReason, MAX_ENCODED_RECORD_BYTES, MAX_RAW_LINE_BYTES, Omission, RecordSink,
    SecretScrubber, StreamingLineScrubber, SuppressedReason, WithheldOutput, WithheldReason,
};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::dir::{TranscriptDir, TranscriptFile};

/// Space kept for metadata once output stops being written.
const META_RESERVE_BYTES: u64 = 8 * 1024;
/// Longest text in a tag or metadata field.
const MAX_FIELD_BYTES: usize = 1024;

type NowMs = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    CapReached,
    WriteFailed,
}

struct State {
    file: Option<TranscriptFile>,
    size: u64,
    captured_bytes: u64,
    dropped_bytes: u64,
    /// Inspected and left out on purpose, which is not a loss.
    omitted_bytes: u64,
    /// Output of unknown size is missing.
    lost: bool,
    halted: Option<Halt>,
    closed: bool,
    error: Option<io::Error>,
}

impl State {
    fn fail(&mut self, error: io::Error) {
        self.halted = Some(Halt::WriteFailed);
        self.file = None;
        self.error = Some(error);
    }

    /// Returns whether the record was written.
    fn append(&mut self, record: &[u8], limit: u64) -> bool {
        let Some(file) = self.file.as_mut().filter(|_| !self.closed) else {
            return false;
        };
        if file.size().saturating_add(record.len() as u64) > limit {
            return false;
        }
        match file.append(record) {
            Ok(()) => {
                self.size = file.size();
                true
            }
            Err(error) => {
                self.fail(error);
                false
            }
        }
    }

    fn status(&self) -> CaptureStatus {
        match self.halted {
            Some(Halt::WriteFailed) => CaptureStatus::WriteFailed,
            Some(Halt::CapReached) => CaptureStatus::Truncated,
            None if self.lost && self.captured_bytes == 0 => CaptureStatus::Unavailable,
            None if self.lost || self.dropped_bytes > 0 => CaptureStatus::Partial,
            None => CaptureStatus::Complete,
        }
    }
}

/// Final state of a transcript.
#[derive(Debug)]
pub struct TranscriptResult {
    /// `Unavailable` means that output was lost and none was captured.
    pub status: CaptureStatus,
    /// Size of the file, or `None` if it could not be opened.
    pub transcript_bytes: Option<u64>,
    /// Raw output bytes known to be missing. More can be missing if `status` is not `Complete`.
    /// `None` means that only output of unknown size is.
    pub bytes_dropped: Option<u64>,
    pub error: Option<io::Error>,
}

/// The only writer of one transcript, shared by all producers of its owner.
///
/// Its file never exceeds the size limit, metadata included. A failed write ends the transcript
/// and never fails its owner.
#[derive(Clone)]
pub struct Transcript {
    state: Arc<Mutex<State>>,
    max_bytes: u64,
    now_ms: NowMs,
}

impl fmt::Debug for Transcript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transcript")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl Transcript {
    pub fn open(
        dir: &TranscriptDir,
        id: Uuid,
        max_bytes: u64,
        now_ms: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        let mut state = State {
            file: None,
            size: 0,
            captured_bytes: 0,
            dropped_bytes: 0,
            omitted_bytes: 0,
            lost: false,
            halted: None,
            closed: false,
            error: None,
        };
        match dir.open(id) {
            Ok(file) => {
                state.size = file.size();
                state.file = Some(file);
            }
            Err(error) => state.fail(error),
        }
        Self {
            state: Arc::new(Mutex::new(state)),
            max_bytes,
            now_ms: Arc::new(now_ms),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the clock that stamps the records.
    pub fn now_ms(&self) -> i64 {
        (self.now_ms)()
    }

    /// Changes the totals, which are final once the transcript is closed.
    fn account(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state();
        if !state.closed {
            change(&mut state);
        }
    }

    fn encode(&self, tags: &Map<String, Value>, body: Body<'_>) -> Vec<u8> {
        Self::encode_at(self.now_ms(), tags, body)
    }

    fn encode_at(ts_ms: i64, tags: &Map<String, Value>, body: Body<'_>) -> Vec<u8> {
        let record = Record {
            v: 1,
            ts_ms,
            tags,
            body,
        };
        let mut line = serde_json::to_vec(&record).unwrap_or_default();
        line.push(b'\n');
        line
    }

    /// Calls `account` with whether the record was written, unless the transcript is closed.
    fn write_meta(
        &self,
        tags: &Map<String, Value>,
        event: &str,
        fields: Map<String, Value>,
        account: impl FnOnce(&mut State, bool),
    ) {
        let record = self.encode(tags, Body::Meta { event, fields });
        let mut written = false;
        self.account(|state| {
            written =
                record.len() <= MAX_ENCODED_RECORD_BYTES && state.append(&record, self.max_bytes);
            account(state, written);
        });
        if !written {
            self.reach_cap();
        }
    }

    /// Writes a record that stands for `raw_bytes` of output, without the `omitted` part of them.
    fn write_output(&self, record: &[u8], raw_bytes: u64, omitted: u64) {
        let limit = self.max_bytes.saturating_sub(META_RESERVE_BYTES);
        let mut written = false;
        self.account(|state| {
            written = state.halted.is_none() && state.append(record, limit);
            if written {
                state.captured_bytes += raw_bytes - omitted;
                state.omitted_bytes += omitted;
            } else {
                state.dropped_bytes += raw_bytes;
            }
        });
        if !written {
            self.reach_cap();
        }
    }

    /// Ends the output after a record that did not fit.
    fn reach_cap(&self) {
        let mut state = self.state();
        if state.halted.is_some() || state.closed {
            return;
        }
        state.halted = Some(Halt::CapReached);
        let fields = Map::from_iter([("max_bytes".to_owned(), self.max_bytes.into())]);
        let event = "cap_reached";
        let record = self.encode(&Map::new(), Body::Meta { event, fields });
        state.append(&record, self.max_bytes);
    }

    /// Ends the transcript. Producers that still run can no longer write to it.
    pub fn close(&self) -> TranscriptResult {
        let ts_ms = self.now_ms();
        let mut state = self.state();
        let status = state.status();
        let fields = Map::from_iter([
            ("capture_status".to_owned(), status.as_str().into()),
            ("bytes_omitted".to_owned(), state.omitted_bytes.into()),
        ]);
        let event = "transcript_end";
        let end = Self::encode_at(ts_ms, &Map::new(), Body::Meta { event, fields });
        state.append(&end, self.max_bytes);
        state.closed = true;
        let opened = state.file.take().is_some() || state.size > 0;
        let known = !state.lost || state.dropped_bytes > 0;
        TranscriptResult {
            status: state.status(),
            transcript_bytes: opened.then_some(state.size),
            bytes_dropped: known.then_some(state.dropped_bytes),
            error: state.error.take(),
        }
    }
}

#[derive(Serialize)]
struct Record<'a> {
    v: u32,
    ts_ms: i64,
    #[serde(flatten)]
    tags: &'a Map<String, Value>,
    #[serde(flatten)]
    body: Body<'a>,
}

#[derive(Serialize)]
#[serde(tag = "stream", rename_all = "snake_case")]
enum Body<'a> {
    Stdout {
        text: &'a str,
    },
    Stderr {
        text: &'a str,
    },
    Meta {
        event: &'a str,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
}

/// How a process stopped writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputEnd {
    /// It exited, and its output was read to the end.
    Exited,
    /// It was stopped, so its last line may be incomplete.
    Stopped,
}

#[derive(Debug, Clone, Copy)]
pub struct CapturedStream<'a> {
    pub bytes: &'a [u8],
    /// The process wrote more than was kept.
    pub truncated: bool,
}

/// What was kept of the output of a finished process.
#[derive(Debug, Clone, Copy)]
pub struct CapturedOutput<'a> {
    pub stdout: CapturedStream<'a>,
    pub stderr: CapturedStream<'a>,
    pub end: OutputEnd,
}

/// Writes the records of one producer, with its tags and its secrets.
///
/// The default scope discards everything.
#[derive(Clone, Default)]
pub struct TranscriptScope(Option<Arc<Scope>>);

struct Scope {
    transcript: Transcript,
    tags: Map<String, Value>,
    secrets: Arc<SecretScrubber>,
}

impl fmt::Debug for TranscriptScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TranscriptScope")
            .field(&self.0.as_ref().map(|scope| &scope.tags))
            .finish()
    }
}

impl TranscriptScope {
    /// Texts in `tags` are scrubbed and shortened.
    pub fn new(transcript: Transcript, tags: Value, secrets: Arc<SecretScrubber>) -> Self {
        let tags = fields(&secrets, tags);
        Self(Some(Arc::new(Scope {
            transcript,
            tags,
            secrets,
        })))
    }

    /// Writes a metadata record. Texts in `fields` are scrubbed and shortened.
    pub fn event(&self, event: &'static str, values: Value) {
        if let Some(scope) = &self.0 {
            let values = fields(&scope.secrets, values);
            scope
                .transcript
                .write_meta(&scope.tags, event, values, |_, _| {});
        }
    }

    /// Records that output of unknown size is missing.
    pub fn lose_output(&self) {
        if let Some(scope) = &self.0 {
            scope.transcript.account(|state| state.lost = true);
        }
    }

    /// Scrubs and writes the output of one process. Its streams share no scrubber state with each
    /// other or with any other process. This can take long, so keep it off async threads.
    ///
    /// A process without any output counts as one whose output was lost, because a reader that gave
    /// up returns nothing either.
    pub fn output(&self, output: CapturedOutput<'_>) {
        let Some(scope) = &self.0 else {
            return;
        };
        for (stream, captured) in [
            (OutputStream::Stdout, output.stdout),
            (OutputStream::Stderr, output.stderr),
        ] {
            scope.write_stream(stream, captured, output.end);
        }
        let empty = output.stdout.bytes.is_empty() && output.stderr.bytes.is_empty();
        let truncated = output.stdout.truncated || output.stderr.truncated;
        if empty || truncated || output.end == OutputEnd::Stopped {
            self.lose_output();
        }
    }
}

impl Scope {
    fn write_stream(&self, stream: OutputStream, captured: CapturedStream<'_>, end: OutputEnd) {
        let mut lines = StreamingLineScrubber::new(Arc::clone(&self.secrets), stream);
        let mut sink = self;
        let mut rest = captured.bytes;
        while !rest.is_empty() {
            if self.transcript.state().halted.is_some() {
                let bytes = rest.len() as u64;
                self.transcript
                    .account(|state| state.dropped_bytes += bytes);
                return lines.finish(true, &mut sink);
            }
            let (chunk, later) = rest.split_at(rest.len().min(MAX_RAW_LINE_BYTES));
            lines.push(chunk, &mut sink);
            rest = later;
        }
        let whole = end == OutputEnd::Exited && !captured.truncated;
        if whole && ends_with_json_document(captured.bytes) {
            lines.complete_last_line(&mut sink);
        }
        lines.finish(!whole, &mut sink);
    }
}

/// Whether the unterminated last line is a complete JSON object or array. One that was cut off
/// does not parse.
fn ends_with_json_document(output: &[u8]) -> bool {
    let last = output.rsplit(|&b| b == b'\n').next().unwrap_or_default();
    matches!(last.trim_ascii_start().first(), Some(b'{' | b'['))
        && serde_json::from_slice::<serde::de::IgnoredAny>(last).is_ok()
}

fn fields(secrets: &SecretScrubber, values: Value) -> Map<String, Value> {
    let Value::Object(mut values) = values else {
        return Map::new();
    };
    for value in values.values_mut() {
        if let Value::String(text) = value {
            let mut scrubbed = secrets.scrub_line(text);
            if scrubbed.len() > MAX_FIELD_BYTES {
                scrubbed.truncate(scrubbed.floor_char_boundary(MAX_FIELD_BYTES));
                scrubbed.push('…');
            }
            *text = scrubbed;
        }
    }
    values
}

impl RecordSink for &Scope {
    fn encode(&mut self, stream: OutputStream, text: &str) -> Vec<u8> {
        let body = match stream {
            OutputStream::Stdout => Body::Stdout { text },
            OutputStream::Stderr => Body::Stderr { text },
        };
        self.transcript.encode(&self.tags, body)
    }

    fn append(&mut self, record: Vec<u8>, raw_bytes: u64) {
        self.transcript.write_output(&record, raw_bytes, 0);
    }

    fn append_compacted(&mut self, record: Vec<u8>, raw_bytes: u64, omitted: u64) {
        self.transcript.write_output(&record, raw_bytes, omitted);
    }

    fn withheld(&mut self, source: OutputStream, output: WithheldOutput, raw_bytes: u64) {
        let (event, reason) = describe(output);
        let fields = missing(source, reason, "dropped_bytes", raw_bytes);
        self.transcript
            .write_meta(&self.tags, event, fields, |state, _| {
                state.dropped_bytes += raw_bytes;
            });
    }

    fn omit(&mut self, source: OutputStream, omission: Omission, raw_bytes: u64) -> bool {
        let transcript = &self.transcript;
        match omission {
            Omission::ThinkingTokens => {
                transcript.account(|state| state.omitted_bytes += raw_bytes);
            }
            Omission::OversizedRecord => {
                let fields = missing(source, "oversized_record", "omitted_bytes", raw_bytes);
                transcript.write_meta(&self.tags, "record_omitted", fields, |state, written| {
                    if written {
                        state.omitted_bytes += raw_bytes;
                    } else {
                        state.dropped_bytes += raw_bytes;
                    }
                });
            }
        }
        true
    }
}

/// Tells which output a metadata record stands for.
fn missing(source: OutputStream, reason: &str, counter: &str, bytes: u64) -> Map<String, Value> {
    let source = match source {
        OutputStream::Stdout => "stdout",
        OutputStream::Stderr => "stderr",
    };
    Map::from_iter([
        ("source".to_owned(), source.into()),
        ("reason".to_owned(), reason.into()),
        (counter.to_owned(), bytes.into()),
    ])
}

fn describe(output: WithheldOutput) -> (&'static str, &'static str) {
    match output {
        WithheldOutput::RecordSuppressed(reason) => (
            "record_suppressed",
            match reason {
                SuppressedReason::OversizedRecord => "oversized_record",
                SuppressedReason::UndecodableUtf8 => "undecodable_utf8",
            },
        ),
        WithheldOutput::FragmentDiscarded(reason) => (
            "fragment_discarded",
            match reason {
                FragmentReason::UnterminatedEof => "unterminated_eof",
                FragmentReason::StreamLoss => "stream_loss",
            },
        ),
        WithheldOutput::TextWithheld(reason) => (
            "text_withheld",
            match reason {
                WithheldReason::PemBlock => "pem_block",
                WithheldReason::UnknownAfterLoss => "unknown_after_loss",
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::thread;

    use foreman_protocol::redact::sink_cases::sink_cases;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const ID: Uuid = Uuid::from_u128(5);
    const SECRET: &str = "known-secret-value";
    const LIMIT: u64 = 64 * 1024;

    struct Fixture {
        transcript: Transcript,
        path: PathBuf,
        _tmp: TempDir,
    }

    impl Fixture {
        fn new(max_bytes: u64) -> Self {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("transcripts");
            let dir = TranscriptDir::new(root.clone());
            Self {
                transcript: Transcript::open(&dir, ID, max_bytes, || 7),
                path: root.join(format!("{ID}.jsonl")),
                _tmp: tmp,
            }
        }

        fn scope(&self, producer: &str) -> TranscriptScope {
            let secrets = Arc::new(SecretScrubber::new([SECRET]));
            TranscriptScope::new(
                self.transcript.clone(),
                json!({ "producer": producer }),
                secrets,
            )
        }

        fn records(&self) -> Vec<Value> {
            let stored = fs::read_to_string(&self.path).unwrap();
            assert!(stored.is_empty() || stored.ends_with('\n'));
            stored
                .lines()
                .map(|line| {
                    assert!(line.len() < MAX_ENCODED_RECORD_BYTES);
                    serde_json::from_str(line).unwrap()
                })
                .collect()
        }

        fn texts(&self, producer: &str, stream: &str) -> Vec<String> {
            self.records()
                .iter()
                .filter(|r| r["producer"] == producer && r["stream"] == stream)
                .map(|r| r["text"].as_str().unwrap().to_owned())
                .collect()
        }

        fn events(&self) -> Vec<String> {
            self.records()
                .iter()
                .filter_map(|r| Some(r.get("event")?.as_str()?.to_owned()))
                .collect()
        }
    }

    fn exited<'a>(stdout: &'a str, stderr: &'a str) -> CapturedOutput<'a> {
        let stream = |text: &'a str| CapturedStream {
            bytes: text.as_bytes(),
            truncated: false,
        };
        CapturedOutput {
            stdout: stream(stdout),
            stderr: stream(stderr),
            end: OutputEnd::Exited,
        }
    }

    #[test]
    fn output_and_metadata_are_scrubbed_and_tagged() {
        let fixture = Fixture::new(LIMIT);
        let scope = fixture.scope(&format!("p-{SECRET}"));
        scope.event(
            "started",
            json!({"reason": format!("{SECRET}\u{1b}[2J"), "n": 3}),
        );
        scope.output(exited(
            &format!("saw {SECRET}\n{{\"password\":\"x y\",\"n\":1}}"),
            "ghs_0123456789\nplain\n",
        ));
        let result = fixture.transcript.close();
        assert_eq!(result.status, CaptureStatus::Complete);
        assert_eq!(result.bytes_dropped, Some(0));
        let size = fs::metadata(&fixture.path).unwrap().len();
        assert_eq!(result.transcript_bytes, Some(size));
        let producer = "p-[REDACTED]";
        assert_eq!(
            fixture.texts(producer, "stdout"),
            ["saw [REDACTED]", r#"{"n":1,"password":"[REDACTED]"}"#]
        );
        assert_eq!(fixture.texts(producer, "stderr"), ["[REDACTED]", "plain"]);
        let records = fixture.records();
        assert_eq!(records[0]["event"], "started");
        assert_eq!(records[0]["reason"], "[REDACTED]␛[2J");
        assert_eq!(
            (&records[0]["n"], &records[0]["ts_ms"]),
            (&json!(3), &json!(7))
        );
        assert_eq!(fixture.events(), ["started", "transcript_end"]);
    }

    #[test]
    fn no_line_of_a_known_secret_is_written_and_other_lines_stay() {
        let json = "{\n  \"id\": \"private-row-1\",\n  \"private-row-2\"\n}";
        let cases = [
            (
                "J7qh1m\nP2wBz9",
                "J7qh1m\nP2wBz9\n",
                "[REDACTED]\n[REDACTED]\n",
            ),
            (
                "J7qh1m\r\n\r\n  P2wBz9\r\n",
                "P2wBz9 xJ7qh1mx\n",
                "[REDACTED] x[REDACTED]x\n",
            ),
            (
                "J7qh1m\nP2wBz9",
                "{\"a\":\"P2wBz9\"}\n",
                "{\"a\":\"[REDACTED]\"}\n",
            ),
            (
                "k9\n7\nq\"\nJ7qh1m",
                "k9\n7\nq\"\n",
                "[REDACTED]\n[REDACTED]\n[REDACTED]\n",
            ),
            (
                "k9\n7\nq\"",
                "{\"a\":\"k9, q\\\"\"}\n7 of 70 in ok9\n",
                "{\"a\":\"[REDACTED], [REDACTED]\"}\n[REDACTED] of 70 in ok9\n",
            ),
            ("P2w", "P2w\n", "[REDACTED]\n"),
            (
                "[1234]\n[5678]",
                "[1234]\n[5678]\n[90]\n",
                "[REDACTED]\n[REDACTED]\n[90]\n",
            ),
            (
                "[123456]\n[789012]",
                "[123456]\n[789012]\n",
                "[REDACTED]\n[REDACTED]\n",
            ),
            (
                "[true]\n[false]\n[null]",
                "[true]\n[false]\n[null]\n{\"ok\":true}\n",
                "[REDACTED]\n[REDACTED]\n[REDACTED]\n{\"ok\":true}\n",
            ),
            (
                "{\n\"id\": 1234,\ntrue,\nnull\n}",
                "\"id\": 1234,\n{\"ok\":true}\n",
                "[REDACTED]\n{\"ok\":true}\n",
            ),
            (
                "719\n432",
                "“719”\n“432”\né719\n",
                "“[REDACTED]”\n“[REDACTED]”\né719\n",
            ),
            (
                "ab\\\"cd",
                "{\"a\":\"hello ab\\\"cd world\"}\n",
                "[REDACTED]\n",
            ),
            (
                "{\"pin\": 1234}\n5678",
                "{\"pin\": 1234}\n5678\n{\"n\":5678}\n{\"n\":56}\n",
                "[REDACTED]\n[REDACTED]\n[REDACTED]\n{\"n\":56}\n",
            ),
            (
                "-----\nabcd",
                "-----BEGIN PRIVATE KEY-----\\nb3RoZXI\\n-----END PRIVATE KEY-----\nplain\n",
                "[REDACTED_PEM_BLOCK]\nplain\n",
            ),
            (
                json,
                "  \"id\": \"private-row-1\",\ngot \"private-row-2\"\n{\nplain, text\n",
                "  [REDACTED]\ngot [REDACTED]\n{\nplain, text\n",
            ),
            (
                "-----BEGIN PRIVATE KEY-----\na2V5\n-----END PRIVATE KEY-----",
                "-----BEGIN PRIVATE KEY-----\\nb3RoZXI\\n-----END PRIVATE KEY-----\n",
                "[REDACTED_PEM_BLOCK]\n",
            ),
        ];
        for (secret, written, expected) in cases {
            let fixture = Fixture::new(LIMIT);
            let secrets = Arc::new(SecretScrubber::new([secret]));
            let tags = json!({"producer": "p"});
            let scope = TranscriptScope::new(fixture.transcript.clone(), tags, secrets);
            scope.output(exited(written, written));
            scope.event("note", json!({"reason": written.lines().next()}));
            assert_eq!(fixture.transcript.close().status, CaptureStatus::Complete);
            let expected: Vec<_> = expected.lines().collect();
            for stream in ["stdout", "stderr"] {
                assert_eq!(fixture.texts("p", stream), expected, "{secret:?}");
            }
            let records = fixture.records();
            let note = records.iter().find(|record| record["event"] == "note");
            assert_eq!(note.unwrap()["reason"], expected[0]);
        }
        let fixture = Fixture::new(LIMIT);
        let secrets = Arc::new(SecretScrubber::new(["719\n432"]));
        let tags = json!({"producer": "p"});
        let scope = TranscriptScope::new(fixture.transcript.clone(), tags, secrets);
        let invalid = CapturedStream {
            bytes: b"ok\n\xff719\xff\n",
            truncated: false,
        };
        scope.output(CapturedOutput {
            stdout: invalid,
            stderr: invalid,
            end: OutputEnd::Exited,
        });
        for stream in ["stdout", "stderr"] {
            assert_eq!(fixture.texts("p", stream), ["ok"]);
        }
    }

    #[test]
    fn missing_output_is_accounted_as_omitted_or_dropped() {
        for case in sink_cases(SECRET) {
            let name = case.name;
            let fixture = Fixture::new(1 << 22);
            let stream = |bytes| CapturedStream {
                bytes,
                truncated: false,
            };
            fixture.scope("p").output(CapturedOutput {
                stdout: stream(&case.output),
                stderr: stream(b"{\"n\":1}"),
                end: OutputEnd::Exited,
            });
            let result = fixture.transcript.close();
            assert_eq!(fixture.texts("p", "stdout"), case.texts, "{name}");
            assert_eq!(fixture.texts("p", "stderr"), [r#"{"n":1}"#], "{name}");
            let mut events = fixture.events();
            assert_eq!(events.pop().unwrap(), "transcript_end");
            assert_eq!(events, case.events, "{name}");
            assert_eq!(result.bytes_dropped, Some(case.bytes_dropped), "{name}");
            let status = if case.bytes_dropped > 0 {
                CaptureStatus::Partial
            } else {
                CaptureStatus::Complete
            };
            assert_eq!(result.status, status, "{name}");
            let records = fixture.records();
            let end = records.last().unwrap();
            assert_eq!(end["bytes_omitted"], case.bytes_omitted, "{name}");
            let marked = records.iter().filter(|r| r["event"] == "record_omitted");
            assert!(marked.clone().all(|r| r["reason"] == "oversized_record"
                && r["source"] == "stdout"
                && r["omitted_bytes"].as_u64() > Some(0)));
            let captured = fixture.transcript.state().captured_bytes;
            let total = captured + case.bytes_dropped + case.bytes_omitted;
            assert_eq!(total, case.output.len() as u64 + 7, "{name}");
        }
    }

    #[test]
    fn a_last_line_without_a_newline_is_accounted_without_one() {
        let tick = r#"{"type":"system","subtype":"thinking_tokens"}"#;
        let long = json!({"text": "x".repeat(MAX_RAW_LINE_BYTES)}).to_string();
        let result = json!({"tool_result": "x".repeat(MAX_RAW_LINE_BYTES)}).to_string();
        for (line, omitted) in [
            (tick, tick.len()),
            (&long, long.len()),
            (&result, MAX_RAW_LINE_BYTES - 1024),
            (r#"{"n":1}"#, 0),
        ] {
            for newline in ["", "\n"] {
                let fixture = Fixture::new(1 << 22);
                let output = format!("{line}{newline}");
                fixture.scope("p").output(exited(&output, ""));
                let captured = fixture.transcript.state().captured_bytes;
                let result = fixture.transcript.close();
                let whole_record = omitted == line.len();
                let omitted = omitted + if whole_record { newline.len() } else { 0 };
                let records = fixture.records();
                assert_eq!(records.last().unwrap()["bytes_omitted"], omitted);
                assert_eq!(captured + omitted as u64, output.len() as u64);
                assert_eq!(result.bytes_dropped, Some(0));
            }
        }
    }

    #[test]
    fn the_end_record_counts_every_omission_before_it_and_none_after_it() {
        let tick = "{\"type\":\"system\",\"subtype\":\"thinking_tokens\"}\n";
        let long = "x".repeat(MAX_RAW_LINE_BYTES);
        let marked = format!("{long}\n");
        let compacted = format!("{}\n", json!({"tool_result": long}));
        for (output, omitted) in [
            (tick, tick.len()),
            (&marked, marked.len()),
            (&compacted, MAX_RAW_LINE_BYTES - 1024),
        ] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("transcripts");
            let late: Arc<Mutex<Option<TranscriptScope>>> = Arc::default();
            let producer = Arc::clone(&late);
            let last_output = output.to_owned();
            let clock = move || {
                let scope = producer.lock().unwrap().take();
                if let Some(scope) = scope {
                    scope.output(exited(&last_output, ""));
                }
                7
            };
            let transcript =
                Transcript::open(&TranscriptDir::new(root.clone()), ID, 1 << 22, clock);
            let secrets = Arc::new(SecretScrubber::new([]));
            let scope = TranscriptScope::new(transcript.clone(), json!({}), secrets);
            *late.lock().unwrap() = Some(scope.clone());
            let result = transcript.close();
            let path = root.join(format!("{ID}.jsonl"));
            let stored = fs::read_to_string(&path).unwrap();
            let end: Value = serde_json::from_str(stored.lines().last().unwrap()).unwrap();
            assert_eq!(end["event"], "transcript_end");
            assert_eq!(end["bytes_omitted"], omitted);
            assert_eq!(result.bytes_dropped, Some(0));
            scope.output(exited(output, "late"));
            scope.lose_output();
            assert_eq!(fs::read_to_string(&path).unwrap(), stored);
            assert_eq!(transcript.close().status, result.status);
            assert_eq!(transcript.state().omitted_bytes, omitted as u64);
        }
    }

    #[test]
    fn output_after_the_cap_counts_as_dropped_with_its_pending_line() {
        let fixture = Fixture::new(LIMIT);
        let line = format!("{}\n", "0123456789 ".repeat(20));
        let mut output = line.repeat(2 * MAX_RAW_LINE_BYTES / line.len());
        output.push_str(&"x".repeat(MAX_RAW_LINE_BYTES));
        fixture.scope("p").output(exited(&output, ""));
        let result = fixture.transcript.close();
        assert_eq!(result.status, CaptureStatus::Truncated);
        let kept = fixture.texts("p", "stdout").len() * line.len();
        assert_eq!(result.bytes_dropped, Some((output.len() - kept) as u64));
    }

    #[test]
    fn output_that_may_be_incomplete_is_never_reported_as_complete() {
        let stream = |text: &'static str, truncated| CapturedStream {
            bytes: text.as_bytes(),
            truncated,
        };
        let cases = [
            (
                stream("one\ntw", false),
                OutputEnd::Exited,
                CaptureStatus::Partial,
                Some(2),
            ),
            (
                stream("one\n{\"a\":1", false),
                OutputEnd::Exited,
                CaptureStatus::Partial,
                Some(6),
            ),
            (
                stream("one\n{\"a\":1}", true),
                OutputEnd::Exited,
                CaptureStatus::Partial,
                Some(7),
            ),
            (
                stream("one\n{\"a\":1}", false),
                OutputEnd::Stopped,
                CaptureStatus::Partial,
                Some(7),
            ),
            (
                stream("one\n", true),
                OutputEnd::Exited,
                CaptureStatus::Partial,
                None,
            ),
            (
                stream("", false),
                OutputEnd::Exited,
                CaptureStatus::Unavailable,
                None,
            ),
            (
                stream("", false),
                OutputEnd::Stopped,
                CaptureStatus::Unavailable,
                None,
            ),
            (
                stream("one\n{\"a\":1}", false),
                OutputEnd::Exited,
                CaptureStatus::Complete,
                Some(0),
            ),
        ];
        for (stdout, end, status, dropped) in cases {
            let fixture = Fixture::new(LIMIT);
            fixture.scope("p").output(CapturedOutput {
                stdout,
                stderr: stream("", false),
                end,
            });
            let result = fixture.transcript.close();
            assert_eq!((result.status, result.bytes_dropped), (status, dropped));
            let texts = fixture.texts("p", "stdout");
            assert!(texts.iter().all(|text| text == "one" || dropped == Some(0)));
        }
    }

    #[test]
    fn a_full_transcript_stays_within_its_limit_whatever_is_written() {
        let fixture = Fixture::new(LIMIT);
        let scope = fixture.scope("p");
        let line = format!("{}\n", "0123456789 ".repeat(20));
        for _ in 0..20 {
            scope.output(exited(&line.repeat(30), &line));
        }
        for n in 0..2000 {
            scope.event("noise", json!({ "n": n }));
        }
        let result = fixture.transcript.close();
        assert_eq!(result.status, CaptureStatus::Truncated);
        let size = fs::metadata(&fixture.path).unwrap().len();
        assert!(size <= LIMIT && size > LIMIT - 512, "{size}");
        let kept = fixture.texts("p", "stdout").len() + fixture.texts("p", "stderr").len();
        let written = (kept * line.len()) as u64;
        assert_eq!(
            result.bytes_dropped,
            Some(20 * 31 * line.len() as u64 - written)
        );
        let caps = fixture
            .events()
            .iter()
            .filter(|e| *e == "cap_reached")
            .count();
        assert_eq!(caps, 1);
    }

    #[test]
    fn concurrent_producers_write_whole_records_and_share_no_pem_state() {
        let fixture = Fixture::new(1 << 22);
        let open = format!(
            concat!("-----BE", "GIN PRIVATE KEY-----\n{}"),
            "a2V5\n".repeat(200)
        );
        thread::scope(|threads| {
            for (producer, stderr) in [("correctness", open.as_str()), ("security", "e\n")] {
                let scope = fixture.scope(producer);
                threads.spawn(move || {
                    for n in 0..50 {
                        let stdout = format!("{producer} {n}\n").repeat(20);
                        scope.output(exited(&stdout, stderr));
                    }
                });
            }
        });
        assert_eq!(fixture.transcript.close().status, CaptureStatus::Partial);
        for producer in ["correctness", "security"] {
            let texts = fixture.texts(producer, "stdout");
            assert_eq!(texts.len(), 1000);
            assert!(texts.iter().all(|text| text.starts_with(producer)));
        }
        assert_eq!(fixture.texts("security", "stderr").len(), 50);
        let keys = fixture.texts("correctness", "stderr");
        assert!(keys.iter().all(|text| text == "[REDACTED_PEM_BLOCK]"));
    }

    #[test]
    fn a_closed_transcript_takes_no_late_records() {
        let fixture = Fixture::new(LIMIT);
        let scope = fixture.scope("p");
        scope.lose_output();
        assert_eq!(
            fixture.transcript.close().status,
            CaptureStatus::Unavailable
        );
        let before = fs::read(&fixture.path).unwrap();
        scope.output(exited("late\n", ""));
        scope.event("late", json!({}));
        assert_eq!(fs::read(&fixture.path).unwrap(), before);
    }

    #[test]
    fn a_transcript_that_cannot_be_written_fails_without_failing_its_owner() {
        let fixture = Fixture::new(LIMIT);
        fs::set_permissions(&fixture.path, fs::Permissions::from_mode(0o644)).unwrap();
        let dir = TranscriptDir::new(fixture.path.parent().unwrap().to_owned());
        let refused = Transcript::open(&dir, ID, LIMIT, || 7);
        let scope = TranscriptScope::new(
            refused.clone(),
            json!({}),
            Arc::new(SecretScrubber::new([])),
        );
        scope.event("started", json!({}));
        scope.output(exited("one\n", ""));
        let result = refused.close();
        assert_eq!(result.status, CaptureStatus::WriteFailed);
        assert_eq!(
            (result.transcript_bytes, result.bytes_dropped),
            (None, Some(4))
        );
        assert!(result.error.is_some());
    }
}
