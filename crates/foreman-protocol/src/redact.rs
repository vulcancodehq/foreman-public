//! Pure secret redaction for diagnostics and captured process output.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use memchr::memmem;
use serde::Serialize;
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::ids::percent_encode_rfc3986;
use crate::models::ALLOWED_AI_CREDENTIAL_ENV;
use crate::types::OutputStream;

pub const REDACTED: &str = "[REDACTED]";
pub const REDACTED_PEM_BLOCK: &str = "[REDACTED_PEM_BLOCK]";

/// Longest raw line that [`StreamingLineScrubber`] assembles.
pub const MAX_RAW_LINE_BYTES: usize = 64 * 1024;

/// Longest persisted record: envelope, JSON escaping and final newline included.
pub const MAX_ENCODED_RECORD_BYTES: usize = 65_536;

const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_END: &str = "-----END ";
const PEM_DASHES: &str = "-----";
const MAX_ESCAPE_LAYERS: usize = 4;

/// Identifies credential fields after normalizing ASCII case and hyphens.
pub fn is_sensitive_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "token",
        "env",
        "secret",
        "secret_b64",
        "capability",
        "private_key",
        "pem",
        "authorization",
        "proxy_authorization",
        "api_key",
        "password",
        "passphrase",
        "credential",
        "credentials",
        "bearer",
        "jwt",
        "cookie",
        "set_cookie",
    ];
    const SUFFIX: &[&str] = &[
        "_token",
        "_secret",
        "_secret_b64",
        "_pem",
        "_api_key",
        "_private_key",
        "_password",
        "_capability",
        "_credential",
        "_credentials",
        "_authorization",
    ];
    let k = key.to_ascii_lowercase().replace('-', "_");
    EXACT.contains(&k.as_str()) || SUFFIX.iter().any(|s| k.ends_with(s))
}

fn names_credential(key: &str) -> bool {
    is_sensitive_key(key)
        || ALLOWED_AI_CREDENTIAL_ENV
            .iter()
            .any(|name| name.eq_ignore_ascii_case(key))
}

/// Header names whose whole value is secret, spaces included.
fn names_secret_header(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('_', "-");
    ["authorization", "x-api-key", "cookie"]
        .iter()
        .any(|header| key.ends_with(header))
}

pub(crate) fn looks_like_secret(value: &str) -> bool {
    const MARKERS: &[&str] = &[
        "ghs_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghr_",
        "github_pat_",
        "cap_v1_",
        "sk-ant-",
        "sk-proj-",
        "xoxb-",
        "xoxp-",
        "ya29.",
        PEM_BEGIN,
    ];
    let t = value.trim();
    if MARKERS.iter().any(|m| t.contains(m)) || (t.starts_with("sk-") && t.len() >= 16) {
        return true;
    }
    if has_provider_key(t) || has_capability_token(t) {
        return true;
    }
    ["bearer ", "basic "].iter().any(|prefix| {
        t.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            && {
                let rest = t[prefix.len()..].trim();
                !rest.is_empty() && !rest.contains(char::is_whitespace)
            }
    })
}

fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn run_len(text: &str, accept: impl Fn(u8) -> bool) -> usize {
    text.bytes().take_while(|&b| accept(b)).count()
}

fn has_provider_key(text: &str) -> bool {
    let cloud = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();
    let starts_key = |prefix: &str, min: usize, accept: fn(u8) -> bool| {
        text.match_indices(prefix).any(|(at, _)| {
            !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
                && run_len(&text[at + prefix.len()..], accept) >= min
        })
    };
    starts_key("sk-or-", 1, token_byte)
        || starts_key("AIza", 12, token_byte)
        || starts_key("AKIA", 12, cloud)
        || starts_key("ASIA", 12, cloud)
}

/// Matches the lane capability wire format `v1.<payload>.<signature>`.
fn has_capability_token(text: &str) -> bool {
    text.match_indices("v1.").any(|(at, prefix)| {
        let payload = &text[at + prefix.len()..];
        let len = run_len(payload, token_byte);
        len >= 20
            && payload[len..]
                .strip_prefix('.')
                .is_some_and(|signature| run_len(signature, token_byte) >= 32)
    })
}

/// Scrubs non-blank known credentials, PEM blocks, and recognized token forms while retaining surrounding diagnostic text.
pub fn redact_secrets(text: &str, known: &[&str]) -> String {
    let mut known: Vec<_> = known
        .iter()
        .copied()
        .filter(|s| !s.trim().is_empty())
        .collect();
    known.sort_unstable_by_key(|s| Reverse(s.len()));
    let mut text = Cow::Borrowed(text);
    for secret in known {
        if text.contains(secret) {
            text = Cow::Owned(text.replace(secret, REDACTED));
        }
    }
    let (without_pem, _) = replace_pem_blocks(&text, REDACTED, redact_words);
    without_pem
}

fn redact_words(text: &str, output: &mut String) {
    for (index, chunk) in text.split(REDACTED).enumerate() {
        if index != 0 {
            output.push_str(REDACTED);
        }
        let mut after_auth_scheme = false;
        for segment in chunk.split_inclusive(word_separator) {
            let word = segment.trim_end_matches(word_separator);
            if !word.is_empty() {
                let hide = after_auth_scheme || looks_like_secret(word);
                output.push_str(if hide { REDACTED } else { word });
                after_auth_scheme =
                    word.eq_ignore_ascii_case("Bearer") || word.eq_ignore_ascii_case("Basic");
            }
            output.push_str(&segment[word.len()..]);
        }
    }
}

fn word_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '=' | ':' | ',' | ';' | '[' | ']' | '{' | '}' | '(' | ')'
        )
}

/// Redacts any embedded userinfo credentials (`scheme://userinfo@host`) inside
/// URLs or diagnostic strings, including userinfo containing punctuation, quotes,
/// apostrophes, whitespace, or newlines, so tokens never leak in errors or logs.
pub fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;

    while let Some(rel_sep) = input[cursor..].find("://") {
        let authority_start = cursor + rel_sep + 3;
        out.push_str(&input[cursor..authority_start]);

        let authority = &input[authority_start..];
        let authority = &authority[..authority_len(authority)];

        if let Some(at_pos) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push_str(&authority[at_pos..]);
        } else {
            out.push_str(authority);
        }

        cursor = authority_start + authority.len();
    }

    out.push_str(&input[cursor..]);
    out
}

/// Length of the authority at the start of `rest`. One without a path ends where the scheme of
/// the next URL starts.
fn authority_len(rest: &str) -> usize {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].strip_suffix(':') {
        Some(before) if rest[end..].starts_with("//") => before
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || "+-.".contains(c))
            .len(),
        _ => end,
    }
}

/// Makes terminal control characters and bidirectional overrides visible and inert. Keeps tabs.
pub fn neutralize_controls(text: &str) -> Cow<'_, str> {
    if !text.contains(unsafe_control) {
        return Cow::Borrowed(text);
    }
    text.chars()
        .map(|c| match c {
            '\u{7f}' => '\u{2421}',
            c if unsafe_control(c) => char::from_u32(0x2400 + u32::from(c))
                .filter(|_| c.is_ascii())
                .unwrap_or(char::REPLACEMENT_CHARACTER),
            c => c,
        })
        .collect::<String>()
        .into()
}

fn unsafe_control(c: char) -> bool {
    c != '\t'
        && (c.is_control()
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            ))
}

/// Matches known secrets in their literal and common encoded forms, and credentials by shape.
pub struct SecretScrubber {
    needles: Vec<Zeroizing<Vec<u8>>>,
}

impl SecretScrubber {
    /// Blank secrets are ignored.
    pub fn new<'a>(known: impl IntoIterator<Item = &'a str>) -> Self {
        let mut scrubber = Self {
            needles: Vec::new(),
        };
        for secret in known.into_iter().filter(|s| !s.trim().is_empty()) {
            let basic = Zeroizing::new(format!("x-access-token:{secret}"));
            scrubber.add_with_percent_forms(secret);
            for raw in [secret, basic.as_str()] {
                for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
                    scrubber.add_with_percent_forms(&Zeroizing::new(engine.encode(raw)));
                }
            }
        }
        scrubber.needles.sort_by_key(|n| Reverse(n.len()));
        scrubber
    }

    fn add_with_percent_forms(&mut self, value: &str) {
        let upper = Zeroizing::new(percent_encode_rfc3986(value));
        let lower = lowercase_percent_escapes(&upper);
        for form in [value.as_bytes(), upper.as_bytes(), lower.as_slice()] {
            if !self.needles.iter().any(|known| known.as_slice() == form) {
                self.needles.push(Zeroizing::new(form.to_vec()));
            }
        }
    }

    /// Replaces known secrets only, and leaves all other bytes intact.
    pub fn redact_known_bytes<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        let mut owned: Option<Zeroizing<Vec<u8>>> = None;
        for needle in &self.needles {
            let src = owned.as_deref().map_or(input, Vec::as_slice);
            let mut matches = memmem::find_iter(src, needle.as_slice()).peekable();
            if matches.peek().is_none() {
                continue;
            }
            let mut out = Zeroizing::new(Vec::with_capacity(src.len()));
            let mut last = 0;
            for pos in matches {
                out.extend_from_slice(&src[last..pos]);
                out.extend_from_slice(REDACTED.as_bytes());
                last = pos + needle.len();
            }
            out.extend_from_slice(&src[last..]);
            owned = Some(out);
        }
        owned.map_or(Cow::Borrowed(input), |mut out| {
            Cow::Owned(std::mem::take(&mut *out))
        })
    }

    /// Scrubs one line of output. JSON objects and arrays are scrubbed by value and key.
    pub fn scrub_line(&self, line: &str) -> String {
        self.scrub_line_with_pem(line).0
    }

    /// Also returns `InsideBlock` when a PEM block opens in a text of the line that does not
    /// close it.
    fn scrub_line_with_pem(&self, line: &str) -> (String, PemState) {
        match parse_container(line) {
            Some(mut value) => match self.scrub_value(&mut value, 0) {
                PemState::InsideBlock => (REDACTED_PEM_BLOCK.to_owned(), PemState::InsideBlock),
                pem => (value.to_string(), pem),
            },
            None => self.scrub_text(line, 0),
        }
    }

    /// Returns `InsideBlock` when a string opens a PEM block that it does not close.
    fn scrub_value(&self, value: &mut Value, depth: usize) -> PemState {
        match value {
            Value::String(text) => {
                let (scrubbed, pem) = self.scrub_text(text, depth);
                *text = scrubbed;
                pem
            }
            Value::Array(items) => items.iter_mut().fold(PemState::Clear, |pem, item| {
                pem.or(self.scrub_value(item, depth))
            }),
            Value::Object(fields) => {
                let mut pem = PemState::Clear;
                let mut scrubbed = Map::new();
                for (key, mut field) in std::mem::take(fields) {
                    pem = pem.or(self.scrub_value(&mut field, depth));
                    if names_credential(&key) && !is_blank(&field) {
                        field = REDACTED.into();
                    }
                    let (key, key_pem) = self.scrub_text(&key, depth);
                    pem = pem.or(key_pem);
                    scrubbed.insert(key, field);
                }
                *fields = scrubbed;
                pem
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => PemState::Clear,
        }
    }

    fn scrub_text(&self, text: &str, depth: usize) -> (String, PemState) {
        if depth < MAX_ESCAPE_LAYERS
            && let Some(original) = parse_container(text)
        {
            let mut nested = original.clone();
            let pem = self.scrub_value(&mut nested, depth + 1);
            if nested != original {
                return (nested.to_string(), pem);
            }
        }
        let (mut shown, mut pem) = self.scrub_layer(text);
        let mut layer = shown.clone();
        for _ in 0..MAX_ESCAPE_LAYERS {
            let decoded = decode_escapes(&layer);
            if *decoded == *layer {
                break;
            }
            let (scrubbed, state) = self.scrub_layer(&decoded);
            if scrubbed != *decoded {
                shown.clone_from(&scrubbed);
                pem = pem.or(state);
            }
            layer = scrubbed;
        }
        (neutralize_controls(&shown).into_owned(), pem)
    }

    fn scrub_layer(&self, text: &str) -> (String, PemState) {
        let known = self.redact_known_bytes(text.as_bytes());
        let known = String::from_utf8_lossy(&known);
        replace_pem_blocks(&known, REDACTED_PEM_BLOCK, |text, out| {
            let mut words = String::with_capacity(text.len());
            redact_words(&redact_url_credentials(text), &mut words);
            redact_assignments(&words, out);
        })
    }
}

fn is_blank(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(str::is_empty)
}

fn parse_container(text: &str) -> Option<Value> {
    text.trim_start()
        .starts_with(['{', '['])
        .then(|| serde_json::from_str(text).ok())?
}

/// Lowercases only the two hex digits of `%XX` escapes while keeping literal characters intact.
fn lowercase_percent_escapes(encoded: &str) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(encoded.as_bytes().to_vec());
    let mut at = 0;
    while let Some(offset) = out[at..].iter().position(|&b| b == b'%') {
        let digits = at + offset + 1;
        let end = out.len().min(digits + 2);
        out[digits..end].make_ascii_lowercase();
        at = end;
    }
    out
}

/// Redacts the value in `NAME=value` and `name: value` when the name denotes a credential.
fn redact_assignments(text: &str, out: &mut String) {
    let mut copied = 0;
    for (at, _) in text.match_indices(['=', ':']) {
        if at < copied {
            continue;
        }
        let (name, enclosing_quote) = assigned_name(&text[copied..at]);
        let whole_line = names_secret_header(name);
        if !whole_line && !names_credential(name) {
            continue;
        }
        let start = at + run_len(&text[at..], |b| b"=:> \t".contains(&b));
        let value = value_span(&text[start..], whole_line, enclosing_quote);
        if value.is_empty() || !whole_line && text[start..].starts_with(REDACTED) {
            continue;
        }
        out.push_str(&text[copied..start + value.start]);
        out.push_str(REDACTED);
        copied = start + value.end;
    }
    out.push_str(&text[copied..]);
}

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`')
}

/// Returns the name that ends `before`, and the quote that opened directly in front of it, as in
/// `'Authorization: value'`.
fn assigned_name(before: &str) -> (&str, Option<char>) {
    let head = before.trim_end_matches([' ', '\t']);
    let bare = head.trim_end_matches(|c| is_quote(c) || c == '\\');
    let len = bare.bytes().rev().take_while(|&b| token_byte(b)).count();
    let (prefix, name) = bare.split_at(bare.len() - len);
    let quote = prefix.chars().next_back().filter(|&c| is_quote(c));
    (name, quote.filter(|_| bare.len() == head.len()))
}

fn value_span(value: &str, whole_line: bool, enclosing_quote: Option<char>) -> Range<usize> {
    let escapes = run_len(value, |b| b == b'\\');
    if let Some(quote) = value[escapes..].chars().next().filter(|&c| is_quote(c)) {
        let start = escapes + 1;
        let end = value[start..]
            .match_indices(quote)
            .map(|(at, _)| start + at)
            .find_map(|at| {
                let before = value[start..at]
                    .bytes()
                    .rev()
                    .take_while(|&b| b == b'\\')
                    .count();
                (before == escapes || escapes == 0 && before % 2 == 0).then_some(at - escapes)
            });
        return start..end.unwrap_or(value.len());
    }
    let ends_word = |c: char| c.is_whitespace() || is_quote(c) || ",;)}]&".contains(c);
    let end = match enclosing_quote {
        Some(quote) => value.find([quote, '\n', '\r']),
        None if whole_line || value.starts_with(['{', '[']) => value.find(['\n', '\r']),
        None => value.find(ends_word),
    };
    0..end.unwrap_or(value.len())
}

fn decode_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, escaped)) = rest.split_once('\\') {
        decoded.push_str(before);
        match decode_escape(escaped) {
            Some((c, consumed)) => {
                decoded.push(c);
                rest = &escaped[consumed..];
            }
            None => {
                decoded.push('\\');
                rest = escaped;
            }
        }
    }
    decoded.push_str(rest);
    Cow::Owned(decoded)
}

fn decode_escape(escaped: &str) -> Option<(char, usize)> {
    let c = match *escaped.as_bytes().first()? {
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        byte @ (b'"' | b'/' | b'\\') => char::from(byte),
        b'u' => return decode_unicode_escape(escaped),
        _ => return None,
    };
    Some((c, 1))
}

fn decode_unicode_escape(escaped: &str) -> Option<(char, usize)> {
    let hex = |digits: &str| {
        digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u16::from_str_radix(digits, 16).ok())?
    };
    let first = hex(escaped.get(1..5)?)?;
    if let Some(c) = char::from_u32(u32::from(first)) {
        return Some((c, 5));
    }
    let second = hex(escaped.get(5..)?.strip_prefix("\\u")?.get(..4)?)?;
    let c = char::decode_utf16([first, second]).next()?.ok()?;
    Some((c, 11))
}

fn decode_all_escapes(text: &str) -> Cow<'_, str> {
    let mut decoded = decode_escapes(text);
    for _ in 1..MAX_ESCAPE_LAYERS {
        let next = decode_escapes(&decoded).into_owned();
        if *decoded == next {
            break;
        }
        decoded = Cow::Owned(next);
    }
    decoded
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PemState {
    Clear,
    InsideBlock,
    /// Lost output could have opened a block.
    UnknownAfterLoss,
}

impl PemState {
    fn or(self, other: Self) -> Self {
        if self == Self::Clear { other } else { self }
    }

    /// The state after `text`, read from outside any block.
    fn after(text: &str) -> Self {
        replace_pem_blocks(text, "", |_, _| {}).1
    }

    /// The state after a withheld `line`, or `None` when it does not end the block.
    fn released_by(line: &str) -> Option<Self> {
        skip_past_pem_end(line).map(Self::after)
    }
}

fn skip_past_pem_end(text: &str) -> Option<&str> {
    let (_, label) = text.split_once(PEM_END)?;
    label.split_once(PEM_DASHES).map(|(_, after)| after)
}

/// Replaces each PEM block, up to the end of `text` if it does not close, and passes the text
/// around the blocks to `scrub`.
fn replace_pem_blocks(
    text: &str,
    placeholder: &str,
    scrub: impl Fn(&str, &mut String),
) -> (String, PemState) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, block)) = rest.split_once(PEM_BEGIN) {
        scrub(before, &mut out);
        out.push_str(placeholder);
        let Some(after) = skip_past_pem_end(block) else {
            return (out, PemState::InsideBlock);
        };
        rest = after;
    }
    scrub(rest, &mut out);
    (out, PemState::Clear)
}

/// Output that [`StreamingLineScrubber`] withheld from its [`RecordSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldOutput {
    /// A complete line that was not persisted in any form.
    RecordSuppressed(SuppressedReason),
    /// An unfinished last line.
    FragmentDiscarded(FragmentReason),
    /// Lines between an opening or a loss and the next PEM end marker.
    TextWithheld(WithheldReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressedReason {
    OversizedRecord,
    UndecodableUtf8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FragmentReason {
    UnterminatedEof,
    StreamLoss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WithheldReason {
    PemBlock,
    UnknownAfterLoss,
}

/// Receives the scrubbed records of one stream in order.
pub trait RecordSink {
    /// Serializes a text record with its envelope and final newline, without persisting it.
    fn encode(&mut self, stream: OutputStream, text: &str) -> Vec<u8>;
    /// Persists a record from [`Self::encode`] that stands for `raw_bytes` of output.
    fn append(&mut self, record: Vec<u8>, raw_bytes: u64);
    fn withheld(&mut self, stream: OutputStream, output: WithheldOutput, raw_bytes: u64);
}

/// Assembles and scrubs the lines of one stream of one producer in constant memory.
///
/// Streams must not share a scrubber: a PEM block on one says nothing about the other.
pub struct StreamingLineScrubber {
    scrubber: Arc<SecretScrubber>,
    stream: OutputStream,
    line: Zeroizing<Vec<u8>>,
    /// Exceeds `line.len()` once the line outgrew [`MAX_RAW_LINE_BYTES`].
    line_bytes: usize,
    pem: PemState,
    withheld_bytes: u64,
}

impl StreamingLineScrubber {
    pub fn new(scrubber: Arc<SecretScrubber>, stream: OutputStream) -> Self {
        Self {
            scrubber,
            stream,
            line: Zeroizing::default(),
            line_bytes: 0,
            pem: PemState::Clear,
            withheld_bytes: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8], sink: &mut impl RecordSink) {
        for piece in bytes.split_inclusive(|&b| b == b'\n') {
            let body = piece.strip_suffix(b"\n").unwrap_or(piece);
            self.line_bytes = self.line_bytes.saturating_add(body.len());
            if self.line_bytes <= MAX_RAW_LINE_BYTES {
                self.line.extend_from_slice(body);
            } else {
                self.line.clear();
            }
            if body.len() < piece.len() {
                self.complete_line(sink);
            }
        }
    }

    /// Whether complete lines are withheld until a PEM end marker.
    pub fn is_withholding(&self) -> bool {
        self.pem != PemState::Clear
    }

    /// Records that output was lost at this point, possibly on this stream.
    pub fn interrupt(&mut self, sink: &mut impl RecordSink) {
        self.discard_fragment(FragmentReason::StreamLoss, sink);
        self.lose_track();
    }

    /// Ends the stream. An unfinished last line is discarded, because nothing proves it complete.
    /// Set `lost` when any output of this producer was dropped before the end.
    pub fn finish(&mut self, lost: bool, sink: &mut impl RecordSink) {
        let reason = if lost {
            FragmentReason::StreamLoss
        } else {
            FragmentReason::UnterminatedEof
        };
        self.discard_fragment(reason, sink);
        self.report_withheld(sink);
    }

    fn discard_fragment(&mut self, reason: FragmentReason, sink: &mut impl RecordSink) {
        let bytes = std::mem::take(&mut self.line_bytes) as u64;
        self.line.clear();
        if bytes > 0 {
            sink.withheld(
                self.stream,
                WithheldOutput::FragmentDiscarded(reason),
                bytes,
            );
        }
    }

    fn complete_line(&mut self, sink: &mut impl RecordSink) {
        let raw_bytes = self.line_bytes as u64 + 1;
        let oversized = self.line_bytes > MAX_RAW_LINE_BYTES;
        self.line_bytes = 0;
        let line = std::mem::take(&mut self.line);
        if oversized {
            return self.suppress(SuppressedReason::OversizedRecord, raw_bytes, sink);
        }
        match std::str::from_utf8(&line) {
            Ok(text) => self.accept(text.trim_end_matches('\r'), raw_bytes, sink),
            Err(_) => self.suppress(SuppressedReason::UndecodableUtf8, raw_bytes, sink),
        }
    }

    fn accept(&mut self, text: &str, raw_bytes: u64, sink: &mut impl RecordSink) {
        let decoded = decode_all_escapes(text);
        if self.pem != PemState::Clear {
            self.withheld_bytes = self.withheld_bytes.saturating_add(raw_bytes);
            if let Some(next) = PemState::released_by(&decoded) {
                self.report_withheld(sink);
                self.pem = next;
            }
            return;
        }
        let (scrubbed, opened) = self.scrubber.scrub_line_with_pem(text);
        self.pem = if decoded.contains(PEM_BEGIN) {
            PemState::after(&decoded)
        } else {
            opened
        };
        let record = sink.encode(self.stream, &scrubbed);
        if record.len() > MAX_ENCODED_RECORD_BYTES {
            self.suppress(SuppressedReason::OversizedRecord, raw_bytes, sink);
        } else {
            sink.append(record, raw_bytes);
        }
    }

    fn suppress(&mut self, reason: SuppressedReason, raw_bytes: u64, sink: &mut impl RecordSink) {
        sink.withheld(
            self.stream,
            WithheldOutput::RecordSuppressed(reason),
            raw_bytes,
        );
        self.lose_track();
    }

    fn lose_track(&mut self) {
        if self.pem == PemState::Clear {
            self.pem = PemState::UnknownAfterLoss;
        }
    }

    fn report_withheld(&mut self, sink: &mut impl RecordSink) {
        let reason = match self.pem {
            PemState::Clear => return,
            PemState::InsideBlock => WithheldReason::PemBlock,
            PemState::UnknownAfterLoss => WithheldReason::UnknownAfterLoss,
        };
        let bytes = std::mem::take(&mut self.withheld_bytes);
        if bytes > 0 {
            sink.withheld(self.stream, WithheldOutput::TextWithheld(reason), bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const KNOWN: &str = "lane/cap+value&42";
    const CAPABILITY: &str =
        "v1.eyJjYXBfaWQiOiJhYmNkZWYifQ.c2lnbmF0dXJlLXNpZ25hdHVyZS1zaWduYXR1cmU";

    #[derive(Default)]
    struct Recorded {
        records: Vec<String>,
        withheld: Vec<(WithheldOutput, u64)>,
        raw_bytes: u64,
    }

    impl RecordSink for Recorded {
        fn encode(&mut self, stream: OutputStream, text: &str) -> Vec<u8> {
            let mut record = json!({"stream": stream, "text": text}).to_string();
            record.push('\n');
            record.into_bytes()
        }

        fn append(&mut self, record: Vec<u8>, raw_bytes: u64) {
            assert!(record.len() <= MAX_ENCODED_RECORD_BYTES);
            let record: Value = serde_json::from_slice(&record).unwrap();
            self.records.push(record["text"].as_str().unwrap().into());
            self.raw_bytes += raw_bytes;
        }

        fn withheld(&mut self, _: OutputStream, output: WithheldOutput, raw_bytes: u64) {
            self.withheld.push((output, raw_bytes));
            self.raw_bytes += raw_bytes;
        }
    }

    fn scrubber() -> Arc<SecretScrubber> {
        Arc::new(SecretScrubber::new([KNOWN, "  "]))
    }

    fn stream() -> StreamingLineScrubber {
        StreamingLineScrubber::new(scrubber(), OutputStream::Stdout)
    }

    fn scrub_all(output: &[u8]) -> Recorded {
        let (mut lines, mut sink) = (stream(), Recorded::default());
        lines.push(output, &mut sink);
        lines.finish(false, &mut sink);
        assert_eq!(sink.raw_bytes, output.len() as u64);
        sink
    }

    #[test]
    fn known_secrets_are_scrubbed_in_every_encoded_form() {
        let upper = percent_encode_rfc3986(KNOWN);
        let basic = STANDARD.encode(format!("x-access-token:{KNOWN}"));
        let forms = [
            KNOWN.to_owned(),
            STANDARD.encode(KNOWN),
            STANDARD_NO_PAD.encode(KNOWN),
            URL_SAFE_NO_PAD.encode(KNOWN),
            String::from_utf8(lowercase_percent_escapes(&upper).to_vec()).unwrap(),
            percent_encode_rfc3986(&basic),
            upper,
            basic,
        ];
        for form in forms {
            for (line, expected) in [
                (format!("saw <{form}> here"), "saw <[REDACTED]> here"),
                (
                    json!({"note": format!("<{form}>")}).to_string(),
                    r#"{"note":"<[REDACTED]>"}"#,
                ),
            ] {
                assert_eq!(scrubber().scrub_line(&line), expected, "{form}");
            }
        }
    }

    #[test]
    fn credentials_are_scrubbed_by_shape() {
        for (line, expected) in [
            (
                format!("cap {CAPABILITY} end"),
                "cap [REDACTED] end".to_owned(),
            ),
            ("v1.2.3 released".into(), "v1.2.3 released".into()),
            ("key sk-or-v1-abc123 x".into(), "key [REDACTED] x".into()),
            ("a task-or-skill name".into(), "a task-or-skill name".into()),
            (
                "AIzaSyA1234567890abcdef AKIAIOSFODNN7EXAMPLE ASIAIOSFODNN7EXAMPLE".into(),
                "[REDACTED] [REDACTED] [REDACTED]".into(),
            ),
            ("ASIA PACIFIC".into(), "ASIA PACIFIC".into()),
            (
                "curl -H 'Authorization: token abc def' https://x.test/a".into(),
                "curl -H 'Authorization: [REDACTED]' https://x.test/a".into(),
            ),
            (
                "set-cookie: a=b; Path=/; Secure".into(),
                "set-cookie: [REDACTED]".into(),
            ),
            ("Cookie: a=1; b=2".into(), "Cookie: [REDACTED]".into()),
            ("Cookie: ghs_a; b=2".into(), "Cookie: [REDACTED]".into()),
            ("X-Api-Key: a b".into(), "X-Api-Key: [REDACTED]".into()),
            (
                "ANTHROPIC_API_KEY=abc next CODEX_API_KEY='a b' AGY_ADC_AUTH=x".into(),
                "ANTHROPIC_API_KEY=[REDACTED] next CODEX_API_KEY='[REDACTED]' AGY_ADC_AUTH=[REDACTED]"
                    .into(),
            ),
            (
                "password: Bearer abc, ok".into(),
                "password: [REDACTED] [REDACTED], ok".into(),
            ),
            (
                "git clone https://user:p'w d@host.test/r".into(),
                "git clone https://[REDACTED]@host.test/r".into(),
            ),
            ("tokens used: 1,234".into(), "tokens used: 1,234".into()),
        ] {
            assert_eq!(scrubber().scrub_line(&line), expected);
        }
    }

    #[test]
    fn credentials_are_scrubbed_from_every_url_of_a_text() {
        for (text, expected) in [
            (
                "see https://h1 and https://u:s@h2/repo",
                "see https://h1 and https://[REDACTED]@h2/repo",
            ),
            (
                "https://a:s@h1 https://c:s@h2/p",
                "https://[REDACTED]@h1 https://[REDACTED]@h2/p",
            ),
            (
                "https://h1,git+ssh://b:s@h2\nftp://h3 https://c:s@h4",
                "https://h1,git+ssh://[REDACTED]@h2\nftp://h3 https://[REDACTED]@h4",
            ),
            (
                "https://h1:8443 https://u:p's \"x\"\ny@h2 https://h3?q https://s@h4#f",
                "https://h1:8443 https://[REDACTED]@h2 https://h3?q https://[REDACTED]@h4#f",
            ),
            (
                "https://https://u:s@h1/a https://h2/b@c",
                "https://https://[REDACTED]@h1/a https://h2/b@c",
            ),
            ("https://u:s@h1:/x", "https://[REDACTED]@h1:/x"),
        ] {
            assert_eq!(redact_url_credentials(text), expected);
        }
        let line = r#"{"a":"https://h1 https:\/\/u:s@h2\/r","b":"x"}"#;
        let expected = r#"{"a":"https://h1 https://[REDACTED]@h2/r","b":"x"}"#;
        assert_eq!(scrubber().scrub_line(line), expected);
    }

    #[test]
    fn json_is_scrubbed_after_decoding_escapes_at_any_depth() {
        let nested = json!({"password": "hunter two", "n": 1}).to_string();
        let twice = json!({"inner": nested}).to_string();
        for (line, secret) in [
            (r#"{"a":"lane\/cap+value\u002642"}"#.to_owned(), "value"),
            (r#"{"a":"token=\"q\\u0071q zz\""}"#.into(), "zz"),
            (json!({"GEMINI_API_KEY": ["qq"], "b": 1}).to_string(), "qq"),
            (json!({"out": nested}).to_string(), "hunter"),
            (json!({"out": twice}).to_string(), "hunter"),
            (format!("log: {}", json!(twice)), "hunter"),
            (json!({KNOWN: 1}).to_string(), "value"),
            (r#"text lane\/cap+value\u002642"#.into(), "value"),
            (r#"{"broken": "lane\/cap+value\u002642"#.into(), "value"),
        ] {
            let scrubbed = scrubber().scrub_line(&line);
            assert!(!scrubbed.contains(secret), "{line} -> {scrubbed}");
            assert!(scrubbed.contains(REDACTED), "{line} -> {scrubbed}");
        }
        let harmless = r"C:\new\table and \u0041";
        assert_eq!(scrubber().scrub_line(harmless), harmless);
    }

    #[test]
    fn terminal_controls_and_bidi_overrides_become_visible() {
        assert_eq!(
            neutralize_controls("a\tb\u{1b}[2J\u{7f}\u{9b}\u{202e}c\n"),
            "a\tb\u{241b}[2J\u{2421}\u{fffd}\u{fffd}c\u{240a}"
        );
        assert_eq!(
            scrubber().scrub_line(r#"{"a":"x\ty\u001b[0m\u202e"}"#),
            "{\"a\":\"x\\ty\u{241b}[0m\u{fffd}\"}"
        );
    }

    #[test]
    fn a_secret_split_across_chunks_is_scrubbed_once_its_line_completes() {
        let output = format!("one {KNOWN} two\n{{\"token\":\"{CAPABILITY}\"}}\n");
        for size in [1, 7, 40] {
            let (mut lines, mut sink) = (stream(), Recorded::default());
            for chunk in output.as_bytes().chunks(size) {
                lines.push(chunk, &mut sink);
            }
            assert_eq!(
                sink.records,
                ["one [REDACTED] two", r#"{"token":"[REDACTED]"}"#]
            );
        }
    }

    #[test]
    fn unpersistable_lines_are_suppressed_and_hide_what_follows_until_a_pem_end() {
        use SuppressedReason::{OversizedRecord, UndecodableUtf8};
        let tabs = "\t".repeat(MAX_RAW_LINE_BYTES / 2 + 1);
        let long = "x".repeat(MAX_RAW_LINE_BYTES + 1);
        for (line, reason) in [
            (long.as_bytes(), OversizedRecord),
            (tabs.as_bytes(), OversizedRecord),
            (b"bad \xff utf8", UndecodableUtf8),
        ] {
            let mut output = b"before\n".to_vec();
            output.extend_from_slice(line);
            output.extend_from_slice(b"\nhidden\n-----END KEY-----\nafter\n");
            let sink = scrub_all(&output);
            assert_eq!(sink.records, ["before", "after"]);
            assert_eq!(
                sink.withheld,
                [
                    (
                        WithheldOutput::RecordSuppressed(reason),
                        line.len() as u64 + 1
                    ),
                    (
                        WithheldOutput::TextWithheld(WithheldReason::UnknownAfterLoss),
                        25
                    ),
                ]
            );
        }
        let fits = "x".repeat(MAX_RAW_LINE_BYTES - 64);
        assert_eq!(scrub_all(format!("{fits}\n").as_bytes()).records, [fits]);
    }

    #[test]
    fn pem_blocks_are_discarded_until_their_end_marker() {
        let pem = |body: &str| format!("-----BEGIN KEY-----{body}-----END KEY-----");
        let long_body = "MIIE\n".repeat(20_000);
        for (output, expected) in [
            (
                format!("a\n{}\nb\n", pem("\nMIIE\n")),
                vec!["a", REDACTED_PEM_BLOCK, "b"],
            ),
            (
                format!("a {} b\n", pem("MIIE")),
                vec!["a [REDACTED_PEM_BLOCK] b"],
            ),
            (
                format!("{}\n", json!({"k": pem("\nMIIE\n"), "z": 1})),
                vec![r#"{"k":"[REDACTED_PEM_BLOCK]","z":1}"#],
            ),
            (
                format!(
                    "{}\nb\n",
                    json!(["-----BEGIN KEY-----", "MIIE", "-----END KEY-----"])
                ),
                vec![REDACTED_PEM_BLOCK, "b"],
            ),
            (
                format!("{}\nMIIE\n", json!({"k": "-----BEGIN KEY-----\nMIIE"})),
                vec![REDACTED_PEM_BLOCK],
            ),
            (
                "x \\u002d----BEGIN KEY-----\nMIIE\n".into(),
                vec!["x [REDACTED_PEM_BLOCK]"],
            ),
            (
                format!("-----BEGIN KEY-----\n{long_body}"),
                vec![REDACTED_PEM_BLOCK],
            ),
            (
                "-----BEGIN A-----\n-----END A----- -----BEGIN B-----\nMIIE\n-----END B-----\nc\n"
                    .into(),
                vec![REDACTED_PEM_BLOCK, "c"],
            ),
        ] {
            assert_eq!(
                scrub_all(output.as_bytes()).records,
                expected,
                "{output:.80}"
            );
        }
    }

    #[test]
    fn a_pem_block_opened_in_json_hides_the_whole_line_and_what_follows() {
        const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
        const END: &str = "-----END PRIVATE KEY-----";
        let escaped = [
            r"lane\/cap+value\u002642".to_owned(),
            r"g\u0068s_abcdefghijkl".to_owned(),
        ];
        let deep = (1..MAX_ESCAPE_LAYERS).fold(BEGIN.replacen('-', r"\u002d", 1), |text, _| {
            text.replace('\\', r"\\")
        });
        let mut openings = vec![
            json!({BEGIN: 1, "b": "MIIEsibling"}),
            json!({"a": [{BEGIN: "x"}], "b": "MIIEsibling"}),
            json!({"a": json!({BEGIN: 1}).to_string(), "b": "MIIEsibling"}),
            json!({"a": deep, "b": "MIIEsibling"}),
        ];
        for secret in &escaped {
            openings.push(json!({"a": format!("{secret} {BEGIN}"), "b": "MIIEsibling"}));
            openings.push(json!([format!("{secret} {BEGIN}"), "MIIEsibling"]));
        }
        for opening in openings {
            let output = format!("{opening}\nMIIEnext\n{END}\nafter\n");
            let records = scrub_all(output.as_bytes()).records;
            assert_eq!(records, [REDACTED_PEM_BLOCK, "after"], "{opening}");
        }
        for secret in escaped {
            let closed = json!([format!("{secret} {BEGIN}"), "MIIEsibling", END]);
            let harmless = json!({"a": secret, "b": "kept"});
            let records = scrub_all(format!("{closed}\n{harmless}\nafter\n").as_bytes()).records;
            assert_eq!(
                records,
                [
                    REDACTED_PEM_BLOCK,
                    r#"{"a":"[REDACTED]","b":"kept"}"#,
                    "after"
                ]
            );
        }
    }

    #[test]
    fn a_suppressed_line_inside_a_pem_block_does_not_end_the_block() {
        let (mut lines, mut sink) = (stream(), Recorded::default());
        lines.push(b"-----BEGIN KEY-----\n\xff\n", &mut sink);
        lines.interrupt(&mut sink);
        assert_eq!(lines.pem, PemState::InsideBlock);
        lines.push(b"MIIE\n-----END KEY-----\nafter\n", &mut sink);
        assert_eq!(sink.records, [REDACTED_PEM_BLOCK, "after"]);
    }

    #[test]
    fn lost_output_discards_the_partial_line_and_hides_text_until_a_pem_end() {
        let (mut lines, mut sink) = (stream(), Recorded::default());
        lines.push(b"kept\npart", &mut sink);
        lines.interrupt(&mut sink);
        lines.push(b"ial\nMIIE\n-----END KEY-----\nafter\nlast", &mut sink);
        lines.finish(true, &mut sink);
        let lost = WithheldOutput::FragmentDiscarded(FragmentReason::StreamLoss);
        assert_eq!(sink.records, ["kept", "after"]);
        assert_eq!(
            sink.withheld,
            [
                (lost, 4),
                (
                    WithheldOutput::TextWithheld(WithheldReason::UnknownAfterLoss),
                    27
                ),
                (lost, 4),
            ]
        );
    }

    #[test]
    fn an_unterminated_last_line_is_discarded() {
        let sink = scrub_all(b"done\nghp_partial");
        assert_eq!(sink.records, ["done"]);
        assert_eq!(
            sink.withheld,
            [(
                WithheldOutput::FragmentDiscarded(FragmentReason::UnterminatedEof),
                11
            )]
        );
    }
}
