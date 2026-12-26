use std::collections::HashSet;

use foreman_protocol::observability::StreamMetrics;
use foreman_protocol::{HarnessKind, OutputStream};
use serde_json::Value;

use crate::driver_for;

const MAX_SCAN_LINE_BYTES: usize = 256 * 1024;
const MAX_TURN_CALLS: usize = 4096;
const MAX_MESSAGE_ID_BYTES: usize = 128;

/// Parses a single stdout NDJSON line emitted by an implementer harness and extracts a validated
/// session/thread/conversation identifier (`is_valid_session_id`).
///
/// When `harness` is `Some(h)`, only control events belonging to `h`'s protocol are accepted.
pub fn parse_stream_thread_id_line(line: &str, harness: Option<HarnessKind>) -> Option<String> {
    event_thread_id(&ndjson_event(line)?, harness)
}

fn event_thread_id(event: &Value, harness: Option<HarnessKind>) -> Option<String> {
    if let Some(harness) = harness {
        return driver_for(harness).extract_thread_id_from_event(event);
    }
    HarnessKind::ALL
        .iter()
        .rev()
        .find_map(|&kind| driver_for(kind).extract_thread_id_from_event(event))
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

/// Reads a token count that SQLite can store.
pub(crate) fn token_count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&count| i64::try_from(count).is_ok())
}

pub(crate) fn token_count_or_zero(value: &Value) -> Option<u64> {
    if value.is_null() {
        Some(0)
    } else {
        token_count(value)
    }
}

fn add(a: u64, b: u64) -> Option<u64> {
    a.checked_add(b).filter(|&sum| i64::try_from(sum).is_ok())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BilledTokens {
    pub(crate) uncached: u64,
    pub(crate) cached: u64,
    pub(crate) cache_creation: Option<u64>,
    pub(crate) output: Option<u64>,
}

impl BilledTokens {
    pub(crate) fn input(self) -> Option<u64> {
        add(
            add(self.uncached, self.cached)?,
            self.cache_creation.unwrap_or(0),
        )
    }

    /// Harnesses report zeros when a run ends before it has counted its tokens.
    pub(crate) fn reported(self) -> Option<Self> {
        (self.input() != Some(0) || self.output.is_some_and(|output| output > 0)).then_some(self)
    }

    fn plus(self, other: Self) -> Option<Self> {
        let both = |a: Option<u64>, b: Option<u64>| match a.zip(b) {
            Some((a, b)) => add(a, b).map(Some),
            None => Some(None),
        };
        Some(Self {
            uncached: add(self.uncached, other.uncached)?,
            cached: add(self.cached, other.cached)?,
            cache_creation: both(self.cache_creation, other.cache_creation)?,
            output: both(self.output, other.output)?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Billing {
    #[default]
    Known,
    /// Tokens were used that only the total of the current turn or the session can cover.
    AwaitsTotal,
    /// Tokens were used that no total of a turn covers.
    Unknown,
}

/// Token use and compaction that one harness process has reported so far.
#[derive(Debug, Default)]
pub struct UsageTally {
    peak_input: Option<u64>,
    compactions: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) model: Option<String>,
    /// Totals that the harness stated.
    settled: Option<BilledTokens>,
    /// Model calls that no stated total covers yet.
    open: Option<BilledTokens>,
    /// Messages whose tokens are in `open`.
    open_calls: HashSet<String>,
    lost_measurement: bool,
    billing: Billing,
    totals_span_sessions: bool,
}

impl UsageTally {
    /// Notes tokens or compactions that were not measured. The next total still covers the tokens.
    pub(crate) fn miss_measurement(&mut self) {
        self.lost_measurement = true;
        self.await_total();
    }

    /// Notes lost output. It can hide the end of a turn, so only a session total covers it.
    fn lose_output(&mut self) {
        self.lost_measurement = true;
        self.cannot_bill();
    }

    pub(crate) fn cannot_bill(&mut self) {
        self.billing = Billing::Unknown;
    }

    /// Starts a turn. The total of this turn does not cover an earlier turn that has none.
    pub(crate) fn begin_turn(&mut self) {
        if self.open.is_some() || self.billing != Billing::Known {
            self.cannot_bill();
        }
    }

    pub(crate) fn span_sessions(&mut self) {
        self.totals_span_sessions = true;
    }

    pub(crate) fn await_total(&mut self) {
        self.billing = self.billing.max(Billing::AwaitsTotal);
    }

    pub(crate) fn observe_compactions(&mut self) {
        self.compactions.get_or_insert(0);
    }

    pub(crate) fn compacted(&mut self) {
        *self.compactions.get_or_insert(0) += 1;
    }

    pub(crate) fn occupied(&mut self, input: u64) {
        self.peak_input = self.peak_input.max(Some(input).filter(|&input| input > 0));
    }

    /// Counts a model call of the current turn once, however many events repeat its message.
    pub(crate) fn call(&mut self, message: &str, tokens: BilledTokens) {
        if self.open_calls.contains(message) {
            return;
        }
        let Some(input) = tokens.input() else {
            self.miss_measurement();
            return;
        };
        self.occupied(input);
        if self.open_calls.len() == MAX_TURN_CALLS || message.len() > MAX_MESSAGE_ID_BYTES {
            self.await_total();
            return;
        }
        self.open_calls.insert(message.to_owned());
        self.open = self.sum(self.open, tokens);
    }

    /// Ends a turn whose total covers only that turn.
    pub(crate) fn settle_turn(&mut self, total: Option<BilledTokens>) {
        self.open_calls.clear();
        let open = self.open.take();
        let open = open.filter(|_| self.billing != Billing::AwaitsTotal);
        if self.billing == Billing::AwaitsTotal {
            self.billing = Billing::Known;
        }
        match total.or(open) {
            Some(tokens) => self.settled = self.sum(self.settled, tokens),
            None => self.cannot_bill(),
        }
    }

    /// Replaces the totals by one that covers the whole session.
    pub(crate) fn settle_session(&mut self, total: Option<BilledTokens>) {
        self.totals_span_sessions = true;
        self.settled = total;
        self.billing = match total {
            Some(_) => Billing::Known,
            None => Billing::AwaitsTotal,
        };
    }

    fn sum(&mut self, sum: Option<BilledTokens>, tokens: BilledTokens) -> Option<BilledTokens> {
        let sum = sum.map_or(Some(tokens), |sum| sum.plus(tokens));
        if sum.is_none() {
            self.cannot_bill();
        }
        sum
    }

    fn metrics(&self, resumed: bool) -> StreamMetrics {
        let known = self.billing == Billing::Known && !(resumed && self.totals_span_sessions);
        let billed = match (self.settled, self.open) {
            _ if !known => None,
            (Some(settled), Some(open)) => settled.plus(open),
            (settled, open) => settled.or(open),
        };
        StreamMetrics {
            peak_input_tokens: self.peak_input.filter(|_| !self.lost_measurement),
            context_window_tokens: self.context_window,
            compaction_count: self.compactions.filter(|_| !self.lost_measurement),
            uncached_input_tokens: billed.map(|tokens| tokens.uncached),
            cached_input_tokens: billed.map(|tokens| tokens.cached),
            cache_creation_input_tokens: billed.and_then(|tokens| tokens.cache_creation),
            output_tokens: billed.and_then(|tokens| tokens.output),
        }
    }
}

/// Bounded streaming stdout scanner extracting the first validated harness `thread_id` and the
/// usage that the harness reports.
#[derive(Debug)]
pub struct ThreadIdStreamScanner {
    harness: Option<HarnessKind>,
    previous_thread: Option<String>,
    buf: Vec<u8>,
    discard_until_newline: bool,
    captured: Option<String>,
    tally: UsageTally,
}

impl ThreadIdStreamScanner {
    pub fn new(harness: Option<HarnessKind>) -> Self {
        Self {
            harness,
            previous_thread: None,
            buf: Vec::new(),
            discard_until_newline: false,
            captured: None,
            tally: UsageTally::default(),
        }
    }

    /// Names the thread that this process may resume. Totals that include the earlier use of that
    /// thread are left out of the metrics.
    pub fn after_thread(mut self, previous: Option<String>) -> Self {
        self.previous_thread = previous;
        self
    }

    pub fn captured(&self) -> Option<&str> {
        self.captured.as_deref()
    }

    /// Usage reported so far. Without a known harness, every value is `None`.
    pub fn metrics(&self) -> StreamMetrics {
        let resumed = self.previous_thread.is_some()
            && (self.captured.is_none() || self.captured == self.previous_thread);
        self.tally.metrics(resumed)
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
        let known = self.captured.is_some();
        if truncated {
            self.buf.clear();
            self.discard_until_newline = true;
            self.tally.lose_output();
        }
        if stream != OutputStream::Stdout {
            return None;
        }
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            let terminated = line.strip_suffix(b"\n");
            let piece = terminated.unwrap_or(line);
            if !self.discard_until_newline {
                let room = MAX_SCAN_LINE_BYTES - self.buf.len();
                self.buf.extend_from_slice(&piece[..piece.len().min(room)]);
                if piece.len() > room {
                    self.skip_oversized_line();
                }
            }
            if terminated.is_some() {
                self.scan_line();
                self.discard_until_newline = false;
            }
        }
        self.captured().filter(|_| !known)
    }

    /// Flushes any trailing unterminated stdout line at EOF.
    pub fn finish(&mut self) -> Option<&str> {
        let known = self.captured.is_some();
        self.scan_line();
        self.captured().filter(|_| !known)
    }

    fn skip_oversized_line(&mut self) {
        if self.buf.trim_ascii_start().starts_with(b"{") && !self.line_is_usage_free() {
            self.tally.lose_output();
        }
        self.buf.clear();
        self.discard_until_newline = true;
    }

    fn line_is_usage_free(&self) -> bool {
        self.harness
            .is_some_and(|harness| driver_for(harness).is_usage_free(&self.buf))
    }

    fn scan_line(&mut self) {
        let done = self.captured.is_some() && self.harness.is_none();
        if !(self.discard_until_newline || done || self.line_is_usage_free()) {
            self.scan_event();
        }
        self.buf.clear();
    }

    fn scan_event(&mut self) {
        if !self.buf.trim_ascii_start().starts_with(b"{") {
            return;
        }
        let Ok(event) = serde_json::from_slice::<Value>(&self.buf) else {
            self.tally.lose_output();
            return;
        };
        if self.captured.is_none() {
            self.captured = event_thread_id(&event, self.harness);
        }
        if let Some(harness) = self.harness {
            driver_for(harness).observe_usage(&event, &mut self.tally);
        }
    }
}
