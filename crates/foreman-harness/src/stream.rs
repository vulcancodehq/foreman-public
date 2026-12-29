use std::collections::HashSet;
use std::fmt;

use foreman_protocol::observability::{StreamActivity, StreamMetrics, UsageReporting};
use foreman_protocol::{HarnessKind, OutputStream};
use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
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

/// The `type` of the JSON object that starts in `prefix`, or `None` if the prefix ends before it.
pub(crate) fn top_level_type(prefix: &[u8]) -> Option<String> {
    struct TypeField<'a>(&'a mut Option<String>);

    impl<'de> Visitor<'de> for TypeField<'_> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "type" {
                    *self.0 = Some(map.next_value()?);
                    break;
                }
                map.next_value::<IgnoredAny>()?;
            }
            Ok(())
        }
    }

    let mut found = None;
    serde_json::Deserializer::from_slice(prefix)
        .deserialize_map(TypeField(&mut found))
        .ok();
    found
}

/// Whether a harness's output tails show that it stopped because its account had no login.
pub fn ended_not_logged_in(harness: HarnessKind, stdout: &[u8], stderr: &[u8]) -> bool {
    driver_for(harness).ended_not_logged_in(stdout, stderr)
}

pub(crate) fn output_lines(tail: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    tail.split(|&b| b == b'\n').map(<[u8]>::trim_ascii)
}

pub(crate) fn last_output_line(tail: &[u8]) -> Option<&str> {
    let line = output_lines(tail).rfind(|line| !line.is_empty())?;
    std::str::from_utf8(line).ok()
}

/// Why the provider behind a routed Claude run refused its last request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeProviderFailure {
    Auth,
    InsufficientCredits,
    /// `retry_after_secs` is `None` if the provider named no delay.
    RateLimited {
        retry_after_secs: Option<u64>,
    },
}

const AUTH_TYPES: &[&str] = &["authentication_error", "invalid_api_key", "unauthorized"];
const CREDIT_TYPES: &[&str] = &["billing_error", "payment_required", "insufficient_credits"];
const RATE_TYPES: &[&str] = &["rate_limit_error", "rate_limit_exceeded", "quota_exceeded"];

const AUTH_MESSAGES: &[&str] = &[
    "not logged in",
    "invalid api key",
    "invalid x-api-key",
    "unauthorized",
];
const CREDIT_MESSAGES: &[&str] = &[
    "payment required",
    "insufficient credits",
    "insufficient balance",
    "credit balance is too low",
    "your credit balance is too low",
    "out of credits",
];
const RATE_MESSAGES: &[&str] = &[
    "rate limited",
    "rate limit exceeded",
    "rate limit reached",
    "too many requests",
    "quota exceeded",
    "usage limit exceeded",
    "usage limit reached",
];
/// Messages that Claude Code writes itself, without an `API Error` prefix.
const CLAUDE_REWRITES: &[&str] = &[
    "not logged in",
    "invalid api key",
    "credit balance is too low",
];
const RETRY_PHRASES: &[&str] = &[
    "retry-after:",
    "retry after ",
    "retry in ",
    "try again in ",
    "resets in ",
];
const RETRY_BOUNDS_SECS: (u64, u64) = (60, 7 * 24 * 60 * 60);

/// Classifies the error in the last stdout line of a Claude run. An HTTP status decides alone,
/// then an error type, then a complete known message. Anything ambiguous is `None`.
pub fn claude_provider_failure(stdout: &[u8]) -> Option<ClaudeProviderFailure> {
    TerminalError::decode(&ndjson_event(last_output_line(stdout)?)?)?.classify()
}

struct TerminalError {
    status: Option<u64>,
    kind: Option<String>,
    /// Decoded, in lower case and with single spaces.
    message: String,
    from_api: bool,
}

impl TerminalError {
    fn decode(event: &Value) -> Option<Self> {
        if event["type"] != "result" || event["is_error"] != true {
            return None;
        }
        let text = event["result"].as_str().unwrap_or("").to_ascii_lowercase();
        let api_text = strip_words(&text, ["api", "error", ":"]);
        let body = api_text.unwrap_or(&text).trim();
        let (text_status, body) = match api_text.and_then(|_| split_status(body)) {
            Some((status, body)) => (Some(status), body),
            None => (None, body),
        };
        let status = match &event["api_error_status"] {
            Value::Null => text_status,
            status => Some(status.as_u64()?),
        };
        let payload = serde_json::from_str::<Value>(body).unwrap_or_default();
        let error = &payload["error"];
        let kind = [&event["api_error_type"], &error["type"], &error["code"]]
            .into_iter()
            .find(|kind| !kind.is_null())
            .map(|kind| {
                kind.as_str()
                    .map_or_else(|| kind.to_string(), str::to_owned)
            });
        let message = error["message"].as_str().unwrap_or(body);
        Some(Self {
            status,
            kind: kind.map(|kind| kind.to_ascii_lowercase()),
            message: message.split_whitespace().collect::<Vec<_>>().join(" "),
            from_api: api_text.is_some(),
        })
    }

    fn classify(&self) -> Option<ClaudeProviderFailure> {
        let (auth, credits, rate) = if let Some(status) = self.status {
            (status == 401, status == 402, status == 429)
        } else if let Some(kind) = self.kind.as_deref() {
            let is = |types: &[&str]| types.contains(&kind);
            (is(AUTH_TYPES), is(CREDIT_TYPES), is(RATE_TYPES))
        } else {
            let message = self.message.split(" \u{b7} ").next()?;
            let message = message.strip_suffix('.').unwrap_or(message);
            if !self.from_api && !CLAUDE_REWRITES.contains(&message) {
                return None;
            }
            let is = |messages: &[&str]| messages.contains(&message);
            (is(AUTH_MESSAGES), is(CREDIT_MESSAGES), is(RATE_MESSAGES))
        };
        if auth {
            Some(ClaudeProviderFailure::Auth)
        } else if credits {
            Some(ClaudeProviderFailure::InsufficientCredits)
        } else {
            rate.then(|| ClaudeProviderFailure::RateLimited {
                retry_after_secs: retry_after_secs(&self.message),
            })
        }
    }
}

/// Strips two words with whitespace between them, then `mark`, and leaves the rest as it is.
fn strip_words<'a>(text: &'a str, [first, second, mark]: [&str; 3]) -> Option<&'a str> {
    let rest = text.trim_start().strip_prefix(first)?;
    let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
    rest.strip_prefix(second)?.trim_start().strip_prefix(mark)
}

/// Splits `429`, `429 message` or `request rejected (429) message`.
fn split_status(text: &str) -> Option<(u64, &str)> {
    let (status, rest) = match strip_words(text, ["request", "rejected", "("]) {
        Some(rejected) => rejected.split_once(')')?,
        None => text.split_at_checked(3)?,
    };
    let status = status.trim();
    let delimiter = |c: char| c.is_whitespace() || matches!(c, ':' | '\u{b7}');
    let is_status = status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit());
    if !is_status || !(rest.is_empty() || rest.starts_with(delimiter)) {
        return None;
    }
    Some((status.parse().ok()?, rest.trim_start_matches(delimiter)))
}

fn retry_after_secs(message: &str) -> Option<u64> {
    let (min, max) = RETRY_BOUNDS_SECS;
    RETRY_PHRASES
        .iter()
        .filter_map(|phrase| message.split_once(phrase))
        .find_map(|(_, delay)| parse_delay_secs(delay.trim_start()))
        .map(|secs| secs.clamp(min, max))
}

/// Reads `120`, `120 seconds` or `1h30m`, rounded up to whole seconds. A delay that is not fully
/// understood, such as `3,600` or `1 hour and 5 minutes`, is `None`.
fn parse_delay_secs(text: &str) -> Option<u64> {
    let (mut total, mut rest) = split_number(text)?;
    if !ends_delay(rest) {
        (total, rest) = (0.0, text);
        while rest.starts_with(|c: char| c.is_ascii_digit()) {
            let (amount, tail) = split_number(rest)?;
            let tail = tail.trim_start();
            let unit = tail
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(tail.len());
            let (unit, tail) = tail.split_at(unit);
            total += amount
                * match unit {
                    "ms" => 0.001,
                    "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
                    "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
                    "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
                    "d" | "day" | "days" => 86_400.0,
                    _ => return None,
                };
            rest = tail;
        }
        if !(rest.starts_with(' ') || ends_delay(rest)) {
            return None;
        }
    }
    let next = rest.trim_start_matches([',', '-', ' ']);
    let next = next.strip_prefix("and ").unwrap_or(next);
    let continues = next.starts_with(|c: char| c.is_ascii_digit());
    (!continues).then_some(total.ceil() as u64)
}

fn split_number(text: &str) -> Option<(f64, &str)> {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits(text);
    let fraction = text[whole..].strip_prefix('.').map_or(0, digits);
    let end = whole + if fraction > 0 { fraction + 1 } else { 0 };
    let (number, rest) = text.split_at(end);
    Some((number.parse().ok()?, rest))
}

/// Whether the text behind a number starts with a delimiter that ends the sentence or clause.
fn ends_delay(rest: &str) -> bool {
    let behind = rest.strip_prefix(['.', ',', ';', '!', ')']);
    behind.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        || rest.is_empty()
        || rest.trim_start().starts_with(['\u{b7}', '('])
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Turn {
    #[default]
    NotStarted,
    Open,
    Settled,
}

/// Distinct identifiers of one turn, in bounded memory.
#[derive(Debug, Default)]
pub(crate) struct DistinctIds {
    turn: HashSet<String>,
    pub(crate) total: u64,
}

impl DistinctIds {
    pub(crate) fn observe(&mut self, id: &str) {
        if self.turn.len() < MAX_TURN_CALLS
            && id.len() <= MAX_MESSAGE_ID_BYTES
            && self.turn.insert(id.to_owned())
        {
            self.total += 1;
        }
    }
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
    turn: Turn,
    clean_turns: u64,
    /// What the usage reports say, or `None` before any event.
    usage: Option<UsageReporting>,
    scanner_lost: bool,
    /// Main-thread assistant messages.
    pub(crate) assistant_turns: DistinctIds,
    /// Main-thread tool calls.
    pub(crate) tool_calls: DistinctIds,
}

impl UsageTally {
    pub(crate) fn usage_reported(&mut self, positive: bool) {
        self.usage = Some(match self.usage {
            Some(UsageReporting::Reported) => UsageReporting::Reported,
            _ if positive => UsageReporting::Reported,
            _ => UsageReporting::ZeroFromProvider,
        });
    }

    /// Notes tokens or compactions that were not measured. The next total still covers the tokens.
    pub(crate) fn miss_measurement(&mut self) {
        self.lost_measurement = true;
        self.await_total();
    }

    /// Notes lost output. It can hide the end of a turn, so only a session total covers it.
    fn lose_output(&mut self) {
        self.lost_measurement = true;
        self.scanner_lost = true;
        self.cannot_bill();
    }

    pub(crate) fn cannot_bill(&mut self) {
        self.billing = Billing::Unknown;
    }

    /// Starts a turn. The total of this turn does not cover an earlier turn that has none.
    pub(crate) fn begin_turn(&mut self) {
        if self.turn == Turn::Open || self.open.is_some() || self.billing != Billing::Known {
            self.cannot_bill();
        }
        self.reopen_turn();
    }

    /// Notes main-thread work, which no earlier total covers.
    pub(crate) fn reopen_turn(&mut self) {
        self.turn = Turn::Open;
    }

    pub(crate) fn span_sessions(&mut self) {
        self.totals_span_sessions = true;
    }

    pub(crate) fn await_total(&mut self) {
        self.billing = self.billing.max(Billing::AwaitsTotal);
        self.turn = Turn::Open;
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
        if input == 0 {
            self.await_total();
            return;
        }
        self.occupied(input);
        if self.open_calls.len() == MAX_TURN_CALLS || message.len() > MAX_MESSAGE_ID_BYTES {
            self.await_total();
            return;
        }
        self.open_calls.insert(message.to_owned());
        self.open = self.sum(self.open, tokens);
    }

    /// Ends a turn whose total covers only that turn.
    pub(crate) fn settle_turn(&mut self, usage: &Value, total: Option<BilledTokens>) {
        let total = self.reported_total(usage, total);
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
    pub(crate) fn settle_session(&mut self, usage: &Value, total: Option<BilledTokens>) {
        let total = self.reported_total(usage, total);
        self.totals_span_sessions = true;
        self.settled = total;
        self.billing = match total {
            Some(_) => Billing::Known,
            None => Billing::AwaitsTotal,
        };
    }

    /// Usage that is present but gives no total is a lost measurement.
    fn reported_total(
        &mut self,
        usage: &Value,
        total: Option<BilledTokens>,
    ) -> Option<BilledTokens> {
        if total.is_none() && !usage.is_null() {
            self.miss_measurement();
        }
        self.turn = Turn::Settled;
        self.clean_turns += u64::from(!self.scanner_lost);
        self.assistant_turns.turn.clear();
        self.tool_calls.turn.clear();
        let reported = total.and_then(BilledTokens::reported);
        if total.is_some() {
            self.usage_reported(reported.is_some());
        }
        reported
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
            (Some(_), None) if self.turn == Turn::Open => None,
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

    fn activity(&self) -> StreamActivity {
        let lost = self.lost_measurement.then_some(UsageReporting::Lost);
        let usage_reporting = lost.or(self.usage);
        let count = |ids: &DistinctIds| usage_reporting.map(|_| ids.total);
        StreamActivity {
            usage_reporting,
            assistant_turns: count(&self.assistant_turns),
            tool_calls: count(&self.tool_calls),
            result_observed: self.turn == Turn::Settled,
            clean_turns: self.clean_turns,
            scanner_lost: self.scanner_lost,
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

    /// Activity seen so far. Without a known harness, nothing is.
    pub fn activity(&self) -> StreamActivity {
        self.harness
            .map_or_else(StreamActivity::default, |_| self.tally.activity())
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
        let may_hold_event = matches!(self.buf.trim_ascii_start().first(), None | Some(b'{'));
        if may_hold_event && !self.line_is_usage_free() {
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
        if !(self.discard_until_newline || done) {
            self.scan_event();
        }
        self.buf.clear();
    }

    fn scan_event(&mut self) {
        if !self.buf.trim_ascii_start().starts_with(b"{") {
            return;
        }
        let Ok(event) = serde_json::from_slice::<Value>(&self.buf) else {
            if !self.line_is_usage_free() {
                self.tally.lose_output();
            }
            return;
        };
        if self.captured.is_none() {
            self.captured = event_thread_id(&event, self.harness);
        }
        if let Some(harness) = self.harness {
            self.tally.usage.get_or_insert(UsageReporting::Absent);
            driver_for(harness).observe_usage(&event, &mut self.tally);
        }
    }
}
