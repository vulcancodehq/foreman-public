//! Pure secret redaction for diagnostics and captured process output.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::Serialize;
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::ids::percent_encode_rfc3986;
use crate::models::ALLOWED_AI_CREDENTIAL_ENV;
use crate::types::OutputStream;

pub const REDACTED: &str = "[REDACTED]";
pub const REDACTED_PEM_BLOCK: &str = "[REDACTED_PEM_BLOCK]";

/// Longest raw line that is persisted when it holds a PEM block, redacted or not.
pub const MAX_RAW_LINE_BYTES: usize = 64 * 1024;

/// Longest raw line that [`StreamingLineScrubber`] assembles and inspects.
pub const MAX_INSPECTED_LINE_BYTES: usize = 1024 * 1024;

/// Longest persisted record: envelope, JSON escaping and final newline included.
pub const MAX_ENCODED_RECORD_BYTES: usize = 65_536;

const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_END: &str = "-----END ";
const PEM_DASHES: &str = "-----";
const MAX_ESCAPE_LAYERS: usize = 4;
/// Layers that [`SecretScrubber`] can look through: a JSON line, containers nested in its strings,
/// and escapes in the innermost string.
const MAX_INSPECTED_LAYERS: usize = 1 + 2 * MAX_ESCAPE_LAYERS;
/// A shorter line of a secret is part of many ordinary words and numbers.
const MIN_EMBEDDED_LINE_BYTES: usize = 4;
/// Longest string that compaction leaves in a tool result.
const MAX_COMPACTED_STRING_BYTES: usize = 1024;

/// Identifies credential fields after normalizing ASCII case and hyphens.
pub fn is_sensitive_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "token",
        "env",
        "secret",
        "secret_b64",
        "capability",
        "foreman_lane_cap",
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
        "_cap",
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
    let (without_pem, _) = replace_pem_blocks(&text, REDACTED, |around, out| {
        redact_words(&text[around], out)
    });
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
    /// Sorted by their bytes, without duplicates.
    needles: Vec<Needle>,
    by_first_byte: [Range<usize>; 256],
}

struct Needle {
    bytes: Zeroizing<Vec<u8>>,
    /// Ignores occurrences inside a longer word.
    standalone: bool,
}

impl Needle {
    fn matches_at(&self, text: &[u8], start: usize) -> bool {
        let end = start + self.bytes.len();
        !self.standalone
            || !(inside_word(&text[..start], &self.bytes) || inside_word(&self.bytes, &text[end..]))
    }
}

/// Whether a word continues from `left` into `right`. Bytes that are not UTF-8 end a word.
fn inside_word(left: &[u8], right: &[u8]) -> bool {
    let last = left[left.len().saturating_sub(char::MAX_LEN_UTF8)..]
        .utf8_chunks()
        .last()
        .filter(|chunk| chunk.invalid().is_empty())
        .and_then(|chunk| chunk.valid().chars().next_back());
    let first = right[..right.len().min(char::MAX_LEN_UTF8)]
        .utf8_chunks()
        .next()
        .and_then(|chunk| chunk.valid().chars().next());
    [last, first]
        .into_iter()
        .all(|c| c.is_some_and(char::is_alphanumeric))
}

/// The lines of a secret that spans several, because output is scrubbed line by line. Leaves out
/// lines that ordinary JSON output shares.
fn secret_lines(secret: &str) -> impl Iterator<Item = &str> {
    let lines = secret.contains('\n').then(|| secret.lines().map(str::trim));
    lines.into_iter().flatten().filter(|line| {
        let only_delimiters = line.chars().all(|c| "{}[](),;:\"' ".contains(c));
        !only_delimiters && !matches!(line.trim_end_matches(','), "true" | "false" | "null")
    })
}

impl SecretScrubber {
    /// Blank secrets are ignored. Each line of a secret that spans several is matched too.
    pub fn new<'a>(known: impl IntoIterator<Item = &'a str>) -> Self {
        let mut needles = Vec::new();
        for secret in known.into_iter().filter(|s| !s.trim().is_empty()) {
            add_secret(&mut needles, secret, false);
            for line in secret_lines(secret) {
                add_secret(&mut needles, line, line.len() < MIN_EMBEDDED_LINE_BYTES);
            }
        }
        needles.sort_unstable_by(|a, b| (&*a.bytes, a.standalone).cmp(&(&*b.bytes, b.standalone)));
        needles.dedup_by(|later, kept| later.bytes == kept.bytes);
        let by_first_byte = std::array::from_fn(|first| {
            let start = needles.partition_point(|n| usize::from(n.bytes[0]) < first);
            start..needles.partition_point(|n| usize::from(n.bytes[0]) <= first)
        });
        Self {
            needles,
            by_first_byte,
        }
    }

    /// Replaces known secrets only, and leaves all other bytes intact.
    pub fn redact_known_bytes<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        replace_ranges(input, 0..input.len(), &self.find_known(input))
    }

    /// Where `text` shows known secrets, in order. Overlapping ones count as one.
    fn find_known(&self, text: &[u8]) -> Vec<Range<usize>> {
        let mut found: Vec<Range<usize>> = Vec::new();
        for (start, &first) in text.iter().enumerate() {
            let Some(end) = self.longest_match(text, start, first) else {
                continue;
            };
            match found.last_mut().filter(|last| start < last.end) {
                Some(last) => last.end = last.end.max(end),
                None => found.push(start..end),
            }
        }
        found
    }

    /// Narrows the sorted needles byte by byte to those that `text` shows at `start`.
    fn longest_match(&self, text: &[u8], start: usize, first: u8) -> Option<usize> {
        let mut candidates = &self.needles[self.by_first_byte[usize::from(first)].clone()];
        let mut end = None;
        let mut length = 1;
        while let Some(shortest) = candidates.first() {
            if shortest.bytes.len() == length {
                if shortest.matches_at(text, start) {
                    end = Some(start + length);
                }
                candidates = &candidates[1..];
                continue;
            }
            let Some(&next) = text.get(start + length) else {
                break;
            };
            let from = candidates.partition_point(|needle| needle.bytes[length] < next);
            let to = candidates.partition_point(|needle| needle.bytes[length] <= next);
            candidates = &candidates[from..to];
            length += 1;
        }
        end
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
                pem => {
                    let shown = self.show_json(line, &value);
                    (shown.unwrap_or_else(|| REDACTED.to_owned()), pem)
                }
            },
            None => self.scrub_text(line, 0),
        }
    }

    /// Renders the scrubbed `value` of the JSON `text`. Returns `None` when a known secret covers
    /// more than the inside of one string, such as a number, an array or several fields, or still
    /// shows in the result.
    fn show_json(&self, text: &str, value: &Value) -> Option<String> {
        let shown = value.to_string();
        let strings = count_strings(value);
        let inside_strings = match self.redact_known_bytes(text.as_bytes()) {
            Cow::Borrowed(_) => true,
            Cow::Owned(rest) => serde_json::from_slice::<Value>(&rest)
                .is_ok_and(|rest| count_strings(&rest) == strings),
        };
        (inside_strings && self.find_known(shown.as_bytes()).is_empty()).then_some(shown)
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
            match self.show_json(text, &nested) {
                None => return (REDACTED.to_owned(), pem),
                Some(shown) if nested != original => return (shown, pem),
                Some(_) => {}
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

    /// Finds known secrets and PEM blocks independently, because either can contain a part of the
    /// other.
    fn scrub_layer(&self, text: &str) -> (String, PemState) {
        let known = self.find_known(text.as_bytes());
        replace_pem_blocks(text, REDACTED_PEM_BLOCK, |around, out| {
            let shown = replace_ranges(text.as_bytes(), around, &known);
            let shown = String::from_utf8_lossy(&shown);
            let mut words = String::with_capacity(shown.len());
            redact_words(&redact_url_credentials(&shown), &mut words);
            redact_assignments(&words, out);
        })
    }
}

/// Returns the part `within` of `text`, without what `hidden` covers of it.
fn replace_ranges<'a>(
    text: &'a [u8],
    within: Range<usize>,
    hidden: &[Range<usize>],
) -> Cow<'a, [u8]> {
    let mut hidden = hidden
        .iter()
        .filter(|range| range.start < within.end && range.end > within.start)
        .peekable();
    if hidden.peek().is_none() {
        return Cow::Borrowed(&text[within]);
    }
    let mut shown = Vec::with_capacity(within.len());
    let mut rest = within.start;
    for range in hidden {
        shown.extend_from_slice(&text[rest..range.start.max(rest)]);
        shown.extend_from_slice(REDACTED.as_bytes());
        rest = range.end.min(within.end);
    }
    shown.extend_from_slice(&text[rest..within.end]);
    Cow::Owned(shown)
}

/// Counts the keys and string values of `value`.
fn count_strings(value: &Value) -> usize {
    match value {
        Value::String(_) => 1,
        Value::Array(items) => items.iter().map(count_strings).sum(),
        Value::Object(fields) => fields.values().map(|field| 1 + count_strings(field)).sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

/// Adds the forms in which output can show `secret`. JSON is also added as [`SecretScrubber`]
/// renders it.
fn add_secret(needles: &mut Vec<Needle>, secret: &str, standalone: bool) {
    let rendered = parse_container(secret).map(|json| Zeroizing::new(json.to_string()));
    for secret in [Some(secret), rendered.as_ref().map(|json| json.as_str())]
        .into_iter()
        .flatten()
    {
        let basic = Zeroizing::new(format!("x-access-token:{secret}"));
        add_with_percent_forms(needles, secret, standalone);
        for raw in [secret, basic.as_str()] {
            for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
                let encoded = Zeroizing::new(engine.encode(raw));
                add_with_percent_forms(needles, &encoded, standalone);
            }
        }
    }
}

fn add_with_percent_forms(needles: &mut Vec<Needle>, value: &str, standalone: bool) {
    let upper = Zeroizing::new(percent_encode_rfc3986(value));
    let lower = lowercase_percent_escapes(&upper);
    for form in [value.as_bytes(), upper.as_bytes(), lower.as_slice()] {
        needles.push(Needle {
            bytes: Zeroizing::new(form.to_vec()),
            standalone,
        });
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

fn is_thinking_tick(record: &str) -> bool {
    record.contains("\"thinking_tokens\"")
        && parse_container(record).is_some_and(|record| {
            record["type"] == "system" && record["subtype"] == "thinking_tokens"
        })
}

/// Shortens the long strings of the tool results in the scrubbed JSON `record`. Returns it with
/// the number of bytes cut, or `None` when nothing can be cut.
fn compact_record(record: &str) -> Option<(String, u64)> {
    let mut value = parse_container(record)?;
    let cut = compact_tool_results(&mut value, false);
    (cut > 0).then(|| (value.to_string(), cut))
}

fn compact_tool_results(value: &mut Value, in_result: bool) -> u64 {
    match value {
        Value::String(text) if in_result && text.len() > MAX_COMPACTED_STRING_BYTES => {
            let kept = text.floor_char_boundary(MAX_COMPACTED_STRING_BYTES);
            let cut = text.len() - kept;
            text.truncate(kept);
            text.push_str(&format!("… [{cut} bytes omitted]"));
            cut as u64
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| compact_tool_results(item, in_result))
            .sum(),
        Value::Object(fields) => {
            let is_result = fields.get("type").is_some_and(|kind| kind == "tool_result");
            fields
                .iter_mut()
                .map(|(key, field)| {
                    let holds_result = matches!(key.as_str(), "tool_use_result" | "tool_result")
                        || is_result && key == "content";
                    compact_tool_results(field, in_result || holds_result)
                })
                .sum()
        }
        _ => 0,
    }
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
    for _ in 1..MAX_INSPECTED_LAYERS {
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
    /// Lost output could have opened or closed a block. Lasts until the stream ends.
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

/// Replaces each PEM block, up to the end of `text` if it does not close, and passes the ranges
/// around the blocks to `scrub`.
fn replace_pem_blocks(
    text: &str,
    placeholder: &str,
    scrub: impl Fn(Range<usize>, &mut String),
) -> (String, PemState) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, block)) = rest.split_once(PEM_BEGIN) {
        let start = text.len() - rest.len();
        scrub(start..start + before.len(), &mut out);
        out.push_str(placeholder);
        let Some(after) = skip_past_pem_end(block) else {
            return (out, PemState::InsideBlock);
        };
        rest = after;
    }
    scrub(text.len() - rest.len()..text.len(), &mut out);
    (out, PemState::Clear)
}

/// Output that [`StreamingLineScrubber`] withheld from its [`RecordSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldOutput {
    /// A complete line that was not persisted in any form.
    RecordSuppressed(SuppressedReason),
    /// An unfinished last line.
    FragmentDiscarded(FragmentReason),
    /// Lines from a PEM opening to its end marker, lines after a loss, or a line too long to
    /// persist that holds a PEM block.
    TextWithheld(WithheldReason),
}

/// Output left out on purpose after all of it was inspected and no PEM block was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Omission {
    ThinkingTokens,
    /// A record that does not fit [`MAX_ENCODED_RECORD_BYTES`] even after compaction.
    OversizedRecord,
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
    /// Persists a record whose tool results were cut by `omitted` of its `raw_bytes`. The cut is
    /// not a loss.
    fn append_compacted(&mut self, record: Vec<u8>, raw_bytes: u64, omitted: u64) {
        self.append(record, raw_bytes - omitted);
    }
    fn withheld(&mut self, stream: OutputStream, output: WithheldOutput, raw_bytes: u64);
    /// Accounts for an omission, which is not a loss. A sink that returns `false` does not tell
    /// them apart: it gets thinking ticks as records and oversized records as withheld output.
    fn omit(&mut self, _stream: OutputStream, _omission: Omission, _raw_bytes: u64) -> bool {
        false
    }
}

/// Assembles and scrubs the lines of one stream of one producer in constant memory.
///
/// Streams must not share a scrubber: a PEM block on one says nothing about the other.
pub struct StreamingLineScrubber {
    scrubber: Arc<SecretScrubber>,
    stream: OutputStream,
    line: Zeroizing<Vec<u8>>,
    /// Exceeds `line.len()` once the line outgrew [`MAX_INSPECTED_LINE_BYTES`].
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
            if self.line_bytes <= MAX_INSPECTED_LINE_BYTES {
                self.line.extend_from_slice(body);
            } else {
                self.line.clear();
            }
            if body.len() < piece.len() {
                self.complete_line(1, sink);
            }
        }
    }

    /// Completes a last line without a newline, which the caller has proven to be whole.
    pub fn complete_last_line(&mut self, sink: &mut impl RecordSink) {
        if self.line_bytes > 0 {
            self.complete_line(0, sink);
        }
    }

    /// Whether complete lines are withheld, because of an open PEM block or a loss.
    pub fn is_withholding(&self) -> bool {
        self.pem != PemState::Clear
    }

    /// Records that output was lost at this point, possibly on this stream.
    pub fn interrupt(&mut self, sink: &mut impl RecordSink) {
        self.lose_track(sink);
        self.discard_fragment(FragmentReason::StreamLoss, sink);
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

    fn complete_line(&mut self, delimiter_bytes: u64, sink: &mut impl RecordSink) {
        let raw_bytes = self.line_bytes as u64 + delimiter_bytes;
        let oversized = self.line_bytes > MAX_INSPECTED_LINE_BYTES;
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
        if self.pem == PemState::UnknownAfterLoss {
            self.withheld_bytes = self.withheld_bytes.saturating_add(raw_bytes);
            return;
        }
        let decoded = decode_all_escapes(text);
        let released = PemState::released_by(&decoded);
        if self.pem == PemState::InsideBlock && released.is_none() {
            self.withheld_bytes = self.withheld_bytes.saturating_add(raw_bytes);
            return;
        }
        let (scrubbed, opened) = self.scrubber.scrub_line_with_pem(text);
        let shows_begin = decoded.contains(PEM_BEGIN);
        if self.pem == PemState::InsideBlock {
            self.withheld_bytes = self.withheld_bytes.saturating_add(raw_bytes);
            self.report_withheld(sink);
            self.pem = released.filter(|_| shows_begin).unwrap_or(opened);
            return;
        }
        self.pem = if shows_begin {
            PemState::after(&decoded)
        } else {
            opened
        };
        let has_pem = shows_begin || scrubbed.contains(REDACTED_PEM_BLOCK);
        if !has_pem
            && is_thinking_tick(&scrubbed)
            && sink.omit(self.stream, Omission::ThinkingTokens, raw_bytes)
        {
            return;
        }
        let record = sink.encode(self.stream, &scrubbed);
        let fits = record.len() <= MAX_ENCODED_RECORD_BYTES;
        if has_pem && (!fits || text.len() > MAX_RAW_LINE_BYTES) {
            let withheld = WithheldOutput::TextWithheld(WithheldReason::PemBlock);
            sink.withheld(self.stream, withheld, raw_bytes);
        } else if fits {
            sink.append(record, raw_bytes);
        } else {
            self.shorten(&scrubbed, raw_bytes, sink);
        }
    }

    /// Persists what fits of a scrubbed record that is too long and holds no PEM block.
    fn shorten(&self, scrubbed: &str, raw_bytes: u64, sink: &mut impl RecordSink) {
        if let Some((compacted, cut)) = compact_record(scrubbed) {
            let record = sink.encode(self.stream, &compacted);
            if record.len() <= MAX_ENCODED_RECORD_BYTES {
                return sink.append_compacted(record, raw_bytes, cut.min(raw_bytes));
            }
        }
        if !sink.omit(self.stream, Omission::OversizedRecord, raw_bytes) {
            let suppressed = WithheldOutput::RecordSuppressed(SuppressedReason::OversizedRecord);
            sink.withheld(self.stream, suppressed, raw_bytes);
        }
    }

    fn suppress(&mut self, reason: SuppressedReason, raw_bytes: u64, sink: &mut impl RecordSink) {
        self.lose_track(sink);
        sink.withheld(
            self.stream,
            WithheldOutput::RecordSuppressed(reason),
            raw_bytes,
        );
    }

    fn lose_track(&mut self, sink: &mut impl RecordSink) {
        if self.pem == PemState::InsideBlock {
            self.report_withheld(sink);
        }
        self.pem = PemState::UnknownAfterLoss;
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

/// Streams that every persistent [`RecordSink`] must store alike.
#[cfg(any(test, feature = "test-support"))]
pub mod sink_cases {
    use serde_json::json;

    use super::*;

    pub struct SinkCase {
        pub name: &'static str,
        pub output: Vec<u8>,
        pub texts: Vec<String>,
        /// Names of the metadata events that tell what is missing.
        pub events: Vec<&'static str>,
        pub bytes_omitted: u64,
        pub bytes_dropped: u64,
    }

    /// A PEM opener whose dash is escaped `escapes` times, inside `containers` nested JSON texts.
    pub(super) fn deep_pem_opener(containers: usize, escapes: usize, padding: &str) -> String {
        let dash = (0..escapes).fold("-".to_owned(), |dash, _| match dash.as_str() {
            "-" => r"\u002d".to_owned(),
            _ => dash.replace('\\', r"\\"),
        });
        let opener = format!("{padding}{dash}----BEGIN PRIVATE KEY-----");
        (0..containers).fold(opener, |inner, _| json!({ "k": inner }).to_string())
    }

    /// `secret` is known to the scrubber of the sink, and needs no escape in JSON.
    pub fn sink_cases(secret: &str) -> Vec<SinkCase> {
        const BEGIN: &str = concat!("-----BE", "GIN PRIVATE KEY-----");
        const END: &str = "-----END PRIVATE KEY-----";
        const TICK: &str = r#"{"type":"system","subtype":"thinking_tokens","tokens":3}"#;
        let pem = REDACTED_PEM_BLOCK;
        let text = |text: &str| json!({ "text": text }).to_string();
        let result = |text: &str| json!({ "tool_use_result": text }).to_string();
        let blocks = |text: &str| {
            let content =
                json!([{"type": "tool_result", "content": [{"type": "text", "text": text}]}]);
            json!({"message": {"content": content}}).to_string()
        };
        let escaped = |line: String| {
            let first = format!(r"\u{:04x}", u32::from(secret.as_bytes()[0]));
            line.replace("-----BEGIN", r"\u002d----BEGIN")
                .replace("-----END", r"\u002d----END")
                .replace(secret, &format!("{first}{}", &secret[1..]))
        };
        let long = "x".repeat(MAX_RAW_LINE_BYTES);
        let cut = |kept: &str, bytes: usize| format!("{kept}… [{bytes} bytes omitted]");
        let filler = "x".repeat(MAX_COMPACTED_STRING_BYTES);
        let long_cut = cut(&filler, MAX_RAW_LINE_BYTES - MAX_COMPACTED_STRING_BYTES);
        let hidden = REDACTED.len() + 1;
        let secret_cut = cut(
            &format!("{REDACTED} {}", &filler[hidden..]),
            MAX_RAW_LINE_BYTES + hidden - MAX_COMPACTED_STRING_BYTES,
        );
        let quotes = "\"".repeat(MAX_RAW_LINE_BYTES * 3 / 8);
        let quotes_cut = cut(
            &quotes[..MAX_COMPACTED_STRING_BYTES],
            quotes.len() - MAX_COMPACTED_STRING_BYTES,
        );
        let nested_key = json!({"key": format!("{BEGIN}\n{long}\n{END}")}).to_string();
        let too_long = text(&"x".repeat(MAX_INSPECTED_LINE_BYTES));

        let case = |name, lines: &[&str], texts: &[&str], events: &[&'static str], missing| {
            let (bytes_omitted, bytes_dropped): (usize, usize) = missing;
            SinkCase {
                name,
                output: format!("{}\n", lines.join("\n")).into_bytes(),
                texts: texts.iter().map(|&text| text.to_owned()).collect(),
                events: events.to_vec(),
                bytes_omitted: bytes_omitted as u64,
                bytes_dropped: bytes_dropped as u64,
            }
        };
        let bytes = |lines: &[&str]| lines.iter().map(|line| line.len() + 1).sum::<usize>();
        let after = text("after");
        let after = after.as_str();
        let opener = text(&format!("{BEGIN}\nMIIE"));
        let body = text("MIIEbody");
        let closer = text(&format!("MIIE\n{END} trailing"));
        let reopener = text(&format!("{END} {BEGIN} MIIE"));
        let closed_tick = TICK.replace("}", &format!(r#","x":"{END}"}}"#));
        let deep = deep_pem_opener(MAX_ESCAPE_LAYERS, MAX_ESCAPE_LAYERS, "");
        let closed_then_deep = json!([format!("{BEGIN} MIIE {END}"), deep]).to_string();
        let end_then_deep = json!([END, deep]).to_string();
        let nested = deep_pem_opener(MAX_ESCAPE_LAYERS, 0, &long);
        let closed_then_nested = json!([format!("{BEGIN} MIIE {END}"), nested]).to_string();
        let end_then_nested = json!([END, nested]).to_string();
        let closed = json!([deep, END]).to_string();
        let oversized_key = escaped(result(&nested_key));
        let oversized_opener = escaped(result(&format!("{long}{BEGIN}")));
        let mut cases = vec![
            case(
                "a PEM block over several records",
                &[&opener, &body, &closer, after],
                &[pem, after],
                &["text_withheld"],
                (0, bytes(&[&body, &closer])),
            ),
            case(
                "a block that opens in the record after a closing one",
                &[&opener, &closer, &opener, &body, &closer, after],
                &[pem, pem, after],
                &["text_withheld", "text_withheld"],
                (0, bytes(&[&closer, &body, &closer])),
            ),
            case(
                "a closed PEM block and a deeply escaped opener",
                &[&closed_then_deep, &body, &closer, after, &closed, after],
                &[pem, after, pem, after],
                &["text_withheld"],
                (0, bytes(&[&body, &closer])),
            ),
            case(
                "a closed PEM block and a nested opener in an oversized record",
                &[&closed_then_nested, &body, &closer, after],
                &[after],
                &["text_withheld", "text_withheld"],
                (0, bytes(&[&closed_then_nested, &body, &closer])),
            ),
            case(
                "an oversized record with a nested, escaped PEM block",
                &[&oversized_key, after],
                &[after],
                &["text_withheld"],
                (0, bytes(&[&oversized_key])),
            ),
            case(
                "an oversized record that opens an escaped PEM block",
                &[&oversized_opener, &body, &closer, after],
                &[after],
                &["text_withheld", "text_withheld"],
                (0, bytes(&[&oversized_opener, &body, &closer])),
            ),
            case(
                "oversized tool results",
                &[&result(&long), after, &blocks(&long), after],
                &[&result(&long_cut), after, &blocks(&long_cut), after],
                &[],
                (2 * (MAX_RAW_LINE_BYTES - MAX_COMPACTED_STRING_BYTES), 0),
            ),
            case(
                "an escaped secret in an oversized tool result",
                &[&escaped(result(&format!("{secret} {long}"))), after],
                &[&result(&secret_cut), after],
                &[],
                (MAX_RAW_LINE_BYTES + hidden - MAX_COMPACTED_STRING_BYTES, 0),
            ),
            case(
                "a tool result that only its encoding makes oversized",
                &[&result(&quotes), after],
                &[&result(&quotes_cut), after],
                &[],
                (quotes.len() - MAX_COMPACTED_STRING_BYTES, 0),
            ),
            case(
                "oversized records without a tool result",
                &[&text(&long), after, &text(&quotes), after],
                &[after, after],
                &["record_omitted", "record_omitted"],
                (bytes(&[&text(&long), &text(&quotes)]), 0),
            ),
            case(
                "thinking ticks",
                &[TICK, after, TICK],
                &[after],
                &[],
                (bytes(&[TICK, TICK]), 0),
            ),
            case(
                "a thinking tick that closes a PEM block",
                &[&opener, TICK, &closed_tick, TICK, after],
                &[pem, after],
                &["text_withheld"],
                (bytes(&[TICK]), bytes(&[TICK, &closed_tick])),
            ),
            case(
                "a record too long to inspect",
                &[after, &too_long, &closer, after],
                &[after],
                &["record_suppressed", "text_withheld"],
                (0, bytes(&[&too_long, &closer, after])),
            ),
        ];
        for (name, line) in [
            ("an opener in a closing record", &reopener),
            (
                "a deeply escaped opener in a closing record",
                &end_then_deep,
            ),
            ("a nested opener in a closing record", &end_then_nested),
        ] {
            cases.push(case(
                name,
                &[&opener, line, &body, &closer, after],
                &[pem, after],
                &["text_withheld", "text_withheld"],
                (0, bytes(&[line, &body, &closer])),
            ));
        }
        let mut undecodable = case(
            "a record that is not UTF-8",
            &[after, "?", &closer, after],
            &[after],
            &["record_suppressed", "text_withheld"],
            (0, bytes(&["?", &closer, after])),
        );
        undecodable.output[after.len() + 1] = 0xff;
        cases.push(undecodable);
        cases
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
    fn capability_keys_are_sensitive_and_similar_words_are_not() {
        for key in "FOREMAN_LANE_CAP foreman-lane-cap lane_cap QA-CAP".split(' ') {
            assert!(is_sensitive_key(key), "{key}");
            let line = format!("{key}=abc123 ok");
            let shown = scrubber().scrub_line(&line);
            assert_eq!(shown, format!("{key}=[REDACTED] ok"));
            let shown = scrubber().scrub_line(&json!({key: "abc123"}).to_string());
            assert_eq!(shown, json!({key: REDACTED}).to_string());
        }
        for key in "cap capacity capabilities max_capacity capture lane_capture recap cap_reached"
            .split(' ')
        {
            assert!(!is_sensitive_key(key), "{key}");
            let line = format!("{key}=abc123 ok");
            assert_eq!(scrubber().scrub_line(&line), line);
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
    fn known_secrets_and_their_lines_are_hidden_in_any_json_and_other_text_stays() {
        const OTHER_KEY: &str =
            r"-----BEGIN PRIVATE KEY-----\nb3RoZXI\n-----END PRIVATE KEY----- x";
        const SERVICE_ACCOUNT: &str = r#"{"id":"x9y8","key":"-----BEGIN PRIVATE KEY-----\na2V5\n-----END PRIVATE KEY-----","mail":"m@h"}"#;
        const KEY: &str = "-----BEGIN PRIVATE KEY-----\na2V5\n-----END PRIVATE KEY-----";
        for (known, line, expected) in [
            ("[1234]\n[5678]", "[1234]", REDACTED),
            ("[123456]\n[789012]", "[789012]", REDACTED),
            ("[1234]\n[5678]", r#"[12345,{"a":1}]"#, r#"[12345,{"a":1}]"#),
            (
                "[1234]\n[5678]",
                r#"{"out":"[1234]"}"#,
                r#"{"out":"[REDACTED]"}"#,
            ),
            ("[123456]\nabcd", r#"{"a":[ 123456 ],"b":2}"#, REDACTED),
            ("[true]\n[false]\n[null]", "[true]", REDACTED),
            ("[true]\n[false]\n[null]", "[ false ]", REDACTED),
            ("[true]\n[false]\n[null]", r#"{"a":[null]}"#, REDACTED),
            ("{\"a\":true}\nabcd", r#"{"a": true}"#, REDACTED),
            (
                "[true]\n[false]\n[null]",
                r#"{"n":null,"ok":true}"#,
                r#"{"n":null,"ok":true}"#,
            ),
            ("[1, 2]\n[3, 4]", "[1, 2]", REDACTED),
            ("[1, 2]\n[3, 4]", "[1,2 ]", REDACTED),
            ("[\n  1,\n  [8]\n]", "[1,[8]]", REDACTED),
            ("{\"pin\": 1234}\nabcd", r#"{"pin": 1234}"#, REDACTED),
            ("{\"b\":1,\"a\":2}\nabcd", r#"{"b":1,"a":2}"#, REDACTED),
            ("123456", r#"{"pin":123456}"#, REDACTED),
            ("4321\n98.5", r#"{"n":4321}"#, REDACTED),
            ("4321\n98.5", "98.5", REDACTED),
            ("4321\n98.5", r#"[98.5,"ok"]"#, REDACTED),
            (
                "4321\nabcd",
                r#"{"out":"{\"p\":4321,\"q\":\"abcd\"}"}"#,
                r#"{"out":"[REDACTED]"}"#,
            ),
            (
                "4321\nabcd",
                r#"{"a":"abcd","n":5}"#,
                r#"{"a":"[REDACTED]","n":5}"#,
            ),
            (
                "\"id\": \"x9y8\",\nabcd",
                r#"{"id": "x9y8", "n": 5}"#,
                REDACTED,
            ),
            (
                "{\ntrue,\nnull\n7\n}",
                r#"{"n":70,"ok":true}"#,
                r#"{"n":70,"ok":true}"#,
            ),
            ("{\ntrue,\nnull\n7\n}", r#"{"n":7}"#, REDACTED),
            (
                "k9\nq\"\n7",
                r#"{"a":"k9, q\""}"#,
                r#"{"a":"[REDACTED], [REDACTED]"}"#,
            ),
            (
                "k9\nq\"\n7",
                "7 of 70 in ok9 and ék9",
                "[REDACTED] of 70 in ok9 and ék9",
            ),
            ("k9\nabcd", "k9é “k9”", "k9é “[REDACTED]”"),
            ("é9\nabcd", "xé9 “é9”", "xé9 “[REDACTED]”"),
            (
                "719\n432",
                "“719” and “432”, not 7190",
                "“[REDACTED]” and “[REDACTED]”, not 7190",
            ),
            (
                "719\n432",
                r#"{"a":"“719”","b":"\u201c432\u201d"}"#,
                r#"{"a":"“[REDACTED]”","b":"“[REDACTED]”"}"#,
            ),
            (r#"ab\"cd"#, r#"{"a":"hello ab\"cd world"}"#, REDACTED),
            (r#"ab\"cd"#, r#"{"a":"hello ab\u0022cd world"}"#, REDACTED),
            (r#"ab\"cd"#, r#"{"ab\"cd":1}"#, REDACTED),
            (r#"ab\"cd"#, r#"{"a":"ab\"ce"}"#, r#"{"a":"ab\"ce"}"#),
            (r"pass\\word", r#"{"a":"pass\\word"}"#, REDACTED),
            (r"pass\\word", r"pass\\word", REDACTED),
            (
                r#"ab\"cd"#,
                r#"{"out":"{\"a\":\"ab\\\"cd\"}"}"#,
                r#"{"out":"[REDACTED]"}"#,
            ),
            ("ED\nabcd", "ED abcd", "[REDACTED] [REDACTED]"),
            ("k9\nabcd\nk9", "k9", REDACTED),
            ("-----\nabcd", OTHER_KEY, "[REDACTED_PEM_BLOCK] x"),
            ("-\nabcd", OTHER_KEY, "[REDACTED_PEM_BLOCK] x"),
            (KEY, OTHER_KEY, "[REDACTED_PEM_BLOCK] x"),
            (KEY, "a2V5", REDACTED),
            ("BEGIN\nabcd", OTHER_KEY, "[REDACTED_PEM_BLOCK] x"),
            (
                SERVICE_ACCOUNT,
                &format!("loaded {SERVICE_ACCOUNT} ok"),
                "loaded [REDACTED][REDACTED_PEM_BLOCK][REDACTED] ok",
            ),
            (SERVICE_ACCOUNT, SERVICE_ACCOUNT, REDACTED),
            ("foo\", \"bar\nabcd", r#"["foo", "bar"]"#, REDACTED),
            ("foo\",\"bar\nabcd", r#"["foo", "bar"]"#, REDACTED),
            ("abcdef\ndefghi", "abcdefghi", REDACTED),
            ("abcd\nabcdefgh", "xabcdefg", "x[REDACTED]efg"),
            (
                "abcd\nabcdefgh",
                "abcdefgh abcdabcd",
                "[REDACTED] [REDACTED][REDACTED]",
            ),
        ] {
            let scrubbed = SecretScrubber::new([known]).scrub_line(line);
            assert_eq!(scrubbed, expected, "{known:?} in {line}");
        }
        let both = SecretScrubber::new(["x\nk9", "k9"]);
        assert_eq!(both.scrub_line("ok9"), "o[REDACTED]");
        let short = SecretScrubber::new(["719\n432"]);
        for (bytes, expected) in [
            (&b"\xff719\xff"[..], &b"\xff[REDACTED]\xff"[..]),
            (b"a\xa9719", b"a\xa9[REDACTED]"),
            (b"432\xe2\x80", b"[REDACTED]\xe2\x80"),
            (b"\xff\xc3\xa9719", b"\xff\xc3\xa9719"),
            (b"432\xc3\xa9\xff", b"432\xc3\xa9\xff"),
        ] {
            assert_eq!(*short.redact_known_bytes(bytes), *expected);
        }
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
    fn uninspected_lines_are_suppressed_and_hide_the_rest_of_the_stream() {
        use SuppressedReason::{OversizedRecord, UndecodableUtf8};
        let long = "x".repeat(MAX_INSPECTED_LINE_BYTES + 1);
        for (line, reason) in [
            (long.as_bytes(), OversizedRecord),
            (b"bad \xff utf8", UndecodableUtf8),
        ] {
            let mut output = b"before\n".to_vec();
            output.extend_from_slice(line);
            output.extend_from_slice(b"\nhidden\n-----END KEY-----\nafter\n");
            let sink = scrub_all(&output);
            assert_eq!(sink.records, ["before"]);
            assert_eq!(
                sink.withheld,
                [
                    (
                        WithheldOutput::RecordSuppressed(reason),
                        line.len() as u64 + 1
                    ),
                    (
                        WithheldOutput::TextWithheld(WithheldReason::UnknownAfterLoss),
                        31
                    ),
                ]
            );
        }
    }

    #[test]
    fn inspected_lines_that_do_not_fit_are_suppressed_alone() {
        let suppressed = WithheldOutput::RecordSuppressed(SuppressedReason::OversizedRecord);
        for line in [
            "\t".repeat(MAX_RAW_LINE_BYTES / 2 + 1),
            "x".repeat(MAX_INSPECTED_LINE_BYTES),
        ] {
            let sink = scrub_all(format!("before\n{line}\nafter\n").as_bytes());
            assert_eq!(sink.records, ["before", "after"]);
            assert_eq!(sink.withheld, [(suppressed, line.len() as u64 + 1)]);
        }
        let fits = "x".repeat(MAX_RAW_LINE_BYTES - 64);
        assert_eq!(scrub_all(format!("{fits}\n").as_bytes()).records, [fits]);
        let tick = r#"{"subtype":"thinking_tokens","type":"system"}"#;
        assert_eq!(scrub_all(format!("{tick}\n").as_bytes()).records, [tick]);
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
                format!(
                    "{}\nMIIE\n",
                    json!({"k": concat!("-----BE", "GIN KEY-----\nMIIE")})
                ),
                vec![REDACTED_PEM_BLOCK],
            ),
            (
                concat!("x \\u002d----BE", "GIN KEY-----\nMIIE\n").into(),
                vec!["x [REDACTED_PEM_BLOCK]"],
            ),
            (
                format!(concat!("-----BE", "GIN KEY-----\n{}"), long_body),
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
    fn a_split_pem_opener_is_withheld_when_evaluated_but_not_as_source() {
        let source = r#""security" => concat!("-----BE", "GIN PRIVATE KEY-----\na2V5\n"),"#;
        let shown = scrub_all(format!("{source}\nsentinel\n").as_bytes());
        assert_eq!(shown.records, [source, "sentinel"]);
        assert_eq!(shown.withheld, []);

        let evaluated = concat!("-----BE", "GIN PRIVATE KEY-----\na2V5\n");
        let hidden = scrub_all(format!("{evaluated}sentinel\n").as_bytes());
        assert_eq!(hidden.records, [REDACTED_PEM_BLOCK]);
        assert_eq!(
            hidden.withheld,
            [(WithheldOutput::TextWithheld(WithheldReason::PemBlock), 14)]
        );
    }

    #[test]
    fn a_pem_block_opened_in_json_hides_the_whole_line_and_what_follows() {
        const BEGIN: &str = concat!("-----BE", "GIN PRIVATE KEY-----");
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
    fn an_opener_after_a_closed_block_is_tracked_at_every_inspected_depth() {
        const BEGIN: &str = concat!("-----BE", "GIN KEY-----");
        const END: &str = "-----END KEY-----";
        for containers in 0..=MAX_ESCAPE_LAYERS {
            for escapes in 0..=MAX_ESCAPE_LAYERS {
                let deep = sink_cases::deep_pem_opener(containers, escapes, "");
                for (before, first) in [("", format!("{BEGIN}{END}")), (BEGIN, END.to_owned())] {
                    let line = json!([first, deep]);
                    let output = format!("{before}\n{line}\nBODY\n{END}\nafter\n");
                    let sink = scrub_all(output.as_bytes());
                    let shown: Vec<_> = sink.records.iter().filter(|r| !r.is_empty()).collect();
                    assert_eq!(shown, [REDACTED_PEM_BLOCK, "after"], "{line}");
                }
                let closed = json!([deep, END]);
                let sink = scrub_all(format!("{closed}\nafter\n").as_bytes());
                assert_eq!(sink.records, [REDACTED_PEM_BLOCK, "after"], "{closed}");
            }
        }
    }

    #[test]
    fn a_loss_inside_a_pem_block_hides_the_rest_of_the_stream() {
        let (mut lines, mut sink) = (stream(), Recorded::default());
        lines.push(
            &[b"-----BE".as_slice(), b"GIN KEY-----\nMIIE\n\xff\n"].concat(),
            &mut sink,
        );
        lines.interrupt(&mut sink);
        lines.push(b"MIIE\n-----END KEY-----\nafter\n", &mut sink);
        lines.finish(true, &mut sink);
        assert_eq!(sink.records, [REDACTED_PEM_BLOCK]);
        assert_eq!(
            sink.withheld,
            [
                (WithheldOutput::TextWithheld(WithheldReason::PemBlock), 5),
                (
                    WithheldOutput::RecordSuppressed(SuppressedReason::UndecodableUtf8),
                    2
                ),
                (
                    WithheldOutput::TextWithheld(WithheldReason::UnknownAfterLoss),
                    29
                ),
            ]
        );
    }

    #[test]
    fn lost_output_discards_the_partial_line_and_hides_the_rest_of_the_stream() {
        let (mut lines, mut sink) = (stream(), Recorded::default());
        lines.push(b"kept\npart", &mut sink);
        lines.interrupt(&mut sink);
        lines.push(b"ial\nMIIE\n-----END KEY-----\nafter\nlast", &mut sink);
        lines.finish(true, &mut sink);
        let lost = WithheldOutput::FragmentDiscarded(FragmentReason::StreamLoss);
        assert_eq!(sink.records, ["kept"]);
        assert_eq!(
            sink.withheld,
            [
                (lost, 4),
                (lost, 4),
                (
                    WithheldOutput::TextWithheld(WithheldReason::UnknownAfterLoss),
                    33
                ),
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
