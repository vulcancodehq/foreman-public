//! Versioned JSON RPC request and response envelopes.

use std::{borrow::Cow, cmp::Reverse, fmt};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as DeError, IgnoredAny, MapAccess, Visitor},
    ser::{Error as SerError, SerializeStruct},
};
use serde_json::Value;
use uuid::Uuid;

pub use crate::admin::{
    FounderNoticeAckParams as NoticeAckParams, FounderNoticeAckResult as NoticeAckResult,
};

/// Current Foreman IPC protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Canonical RPC error code returned when a request carries a missing, invalid, or
/// unsupported protocol version.
pub const ERR_UNSUPPORTED_VERSION: &str = "unsupported_version";

/// Canonical RPC error code returned when a request envelope fails validation (such as
/// missing/non-string `op` or unknown/duplicate top-level keys).
pub const ERR_INVALID_REQUEST: &str = "invalid_request";

/// Protocol version field decoded from an incoming RPC request.
///
/// Only encoded and decoded through [`RpcRequest`] so absent `"v"` ([`RpcVersion::Missing`])
/// and explicit invalid values ([`RpcVersion::Invalid`]) round-trip losslessly while
/// preserving `id` for an [`ERR_UNSUPPORTED_VERSION`] reply.
#[derive(Clone, PartialEq, Eq)]
pub enum RpcVersion {
    Number(u32),
    Missing,
    Invalid(Value),
}

impl fmt::Debug for RpcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(v) => f.debug_tuple("Number").field(v).finish(),
            Self::Missing => f.write_str("Missing"),
            Self::Invalid(val) => f
                .debug_tuple("Invalid")
                .field(&RedactedValue(val, 0))
                .finish(),
        }
    }
}

impl RpcVersion {
    /// Returns `true` when `"v"` was omitted from the request envelope.
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    fn decode(value: Value) -> Self {
        if let Value::Number(ref num) = value
            && let Some(unsigned) = num.as_u64()
            && let Ok(v) = u32::try_from(unsigned)
        {
            return Self::Number(v);
        }
        Self::Invalid(value)
    }

    fn error_message(&self) -> String {
        match self {
            Self::Number(v) => {
                format!("unsupported protocol version {v}, expected {PROTOCOL_VERSION}")
            }
            Self::Missing => {
                format!("missing protocol version, expected {PROTOCOL_VERSION}")
            }
            Self::Invalid(val) => {
                format!(
                    "invalid protocol version ({}), expected {PROTOCOL_VERSION}",
                    json_type_name(val)
                )
            }
        }
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RpcOp {
    Valid(String),
    Missing,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestIntegrity {
    Valid,
    DuplicateFields,
    UnknownFields { count: usize },
    DuplicateAndUnknown { unknown_count: usize },
}

/// Request envelope sent from a client to a Foreman daemon.
///
/// Deserializes missing/invalid `v` or `op` values, duplicate non-`id` keys, and unexpected
/// top-level keys without failing so handlers preserve `id` and can return a matched
/// error response after calling [`RpcRequest::validate`]. Re-serializing a request that
/// failed structural validation is refused to prevent silent sanitization across proxies.
#[derive(Clone, PartialEq, Eq)]
pub struct RpcRequest {
    pub v: RpcVersion,
    pub id: Uuid,
    op: RpcOp,
    pub params: Value,
    integrity: RequestIntegrity,
}

impl fmt::Debug for RpcRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcRequest")
            .field("v", &self.v)
            .field("id", &self.id)
            .field("op", &self.op)
            .field("params", &RedactedValue(&self.params, 0))
            .field("integrity", &self.integrity)
            .finish()
    }
}

impl RpcRequest {
    /// Builds a v1 RPC request with a fresh random UUID.
    pub fn new(op: impl Into<String>, params: Value) -> Self {
        Self::with_id(Uuid::new_v4(), op, params)
    }

    /// Builds a v1 RPC request with an explicit request UUID.
    pub fn with_id(id: Uuid, op: impl Into<String>, params: Value) -> Self {
        Self {
            v: RpcVersion::Number(PROTOCOL_VERSION),
            id,
            op: RpcOp::Valid(op.into()),
            params,
            integrity: RequestIntegrity::Valid,
        }
    }

    /// Returns the operation name when `"op"` was present and decoded as a JSON string.
    pub fn op(&self) -> Option<&str> {
        match &self.op {
            RpcOp::Valid(op) => Some(op.as_str()),
            RpcOp::Missing | RpcOp::Invalid => None,
        }
    }

    /// Returns the exact number of unknown top-level keys observed during deserialization.
    pub const fn unknown_field_count(&self) -> usize {
        match self.integrity {
            RequestIntegrity::Valid | RequestIntegrity::DuplicateFields => 0,
            RequestIntegrity::UnknownFields { count }
            | RequestIntegrity::DuplicateAndUnknown {
                unknown_count: count,
            } => count,
        }
    }

    /// Returns `true` when any non-`id` top-level key appeared more than once.
    pub const fn has_duplicate_fields(&self) -> bool {
        matches!(
            self.integrity,
            RequestIntegrity::DuplicateFields | RequestIntegrity::DuplicateAndUnknown { .. }
        )
    }

    /// Validates that the request protocol version matches [`PROTOCOL_VERSION`].
    pub fn validate_version(&self) -> Result<(), RpcError> {
        match &self.v {
            RpcVersion::Number(PROTOCOL_VERSION) => Ok(()),
            other => Err(RpcError::new(
                ERR_UNSUPPORTED_VERSION,
                other.error_message(),
            )),
        }
    }

    /// Validates protocol version, presence/type of `op`, and absence of duplicate or
    /// unknown top-level fields, returning the validated operation name on success.
    pub fn validate(&self) -> Result<&str, RpcError> {
        self.validate_version()?;
        match self.integrity {
            RequestIntegrity::Valid => {}
            RequestIntegrity::DuplicateFields | RequestIntegrity::DuplicateAndUnknown { .. } => {
                return Err(RpcError::new(
                    ERR_INVALID_REQUEST,
                    "request contains duplicate top-level field(s)",
                ));
            }
            RequestIntegrity::UnknownFields { count } => {
                return Err(RpcError::new(
                    ERR_INVALID_REQUEST,
                    format!("request contains {count} unexpected top-level field(s)"),
                ));
            }
        }
        match &self.op {
            RpcOp::Valid(op) => Ok(op.as_str()),
            RpcOp::Missing => Err(RpcError::new(
                ERR_INVALID_REQUEST,
                "missing request `op` field",
            )),
            RpcOp::Invalid => Err(RpcError::new(
                ERR_INVALID_REQUEST,
                "request `op` field must be a string",
            )),
        }
    }
}

impl Serialize for RpcRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let RpcOp::Valid(op) = &self.op else {
            return Err(S::Error::custom(
                "cannot serialize invalid RpcRequest with missing or non-string `op`",
            ));
        };
        if !matches!(self.integrity, RequestIntegrity::Valid) {
            return Err(S::Error::custom(
                "cannot serialize invalid RpcRequest with unknown or duplicate fields",
            ));
        }

        let field_count = 3 + usize::from(!self.v.is_missing());
        let mut state = serializer.serialize_struct("RpcRequest", field_count)?;
        match &self.v {
            RpcVersion::Number(v) => state.serialize_field("v", v)?,
            RpcVersion::Invalid(raw) => state.serialize_field("v", raw)?,
            RpcVersion::Missing => {}
        }
        state.serialize_field("id", &self.id)?;
        state.serialize_field("op", op)?;
        state.serialize_field("params", &self.params)?;
        state.end()
    }
}

struct RpcRequestVisitor;

impl<'de> Visitor<'de> for RpcRequestVisitor {
    type Value = RpcRequest;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON RPC request object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut v: Option<RpcVersion> = None;
        let mut id: Option<Uuid> = None;
        let mut op = RpcOp::Missing;
        let mut params: Option<Value> = None;
        let mut unknown_field_count = 0usize;
        let mut has_duplicate_fields = false;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "v" => {
                    if v.is_some() {
                        let _: IgnoredAny = map.next_value()?;
                        has_duplicate_fields = true;
                    } else {
                        v = Some(RpcVersion::decode(map.next_value()?));
                    }
                }
                "id" => {
                    if id.is_some() {
                        return Err(DeError::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                "op" => {
                    if !matches!(op, RpcOp::Missing) {
                        let _: IgnoredAny = map.next_value()?;
                        has_duplicate_fields = true;
                    } else {
                        let raw: Value = map.next_value()?;
                        op = match raw {
                            Value::String(s) => RpcOp::Valid(s),
                            _ => RpcOp::Invalid,
                        };
                    }
                }
                "params" => {
                    if params.is_some() {
                        let _: IgnoredAny = map.next_value()?;
                        has_duplicate_fields = true;
                    } else {
                        params = Some(map.next_value()?);
                    }
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                    unknown_field_count += 1;
                }
            }
        }

        let id = id.ok_or_else(|| DeError::missing_field("id"))?;
        let integrity = match (has_duplicate_fields, unknown_field_count) {
            (false, 0) => RequestIntegrity::Valid,
            (true, 0) => RequestIntegrity::DuplicateFields,
            (false, count) => RequestIntegrity::UnknownFields { count },
            (true, unknown_count) => RequestIntegrity::DuplicateAndUnknown { unknown_count },
        };

        Ok(RpcRequest {
            v: v.unwrap_or(RpcVersion::Missing),
            id,
            op,
            params: params.unwrap_or(Value::Null),
            integrity,
        })
    }
}

impl<'de> Deserialize<'de> for RpcRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(RpcRequestVisitor)
    }
}

/// Structured error returned inside an `ok: false` RPC response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
}

impl fmt::Debug for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ds = f.debug_struct("RpcError");
        if looks_like_secret(&self.code) {
            ds.field("code", &Redacted);
        } else {
            ds.field("code", &self.code);
        }
        if looks_like_secret(&self.message) {
            ds.field("message", &Redacted);
        } else {
            ds.field("message", &self.message);
        }
        ds.field("retry_at", &self.retry_at).finish()
    }
}

impl RpcError {
    /// Builds an RPC error without a retry hint.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retry_at: None,
        }
    }

    /// Builds an RPC error carrying a Unix-epoch `retry_at` timestamp.
    pub fn with_retry_at(
        code: impl Into<String>,
        message: impl Into<String>,
        retry_at: i64,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retry_at: Some(retry_at),
        }
    }
}

/// Discriminated RPC response payload preventing invalid `ok`/`error`/`stream` combinations.
#[derive(Clone, PartialEq, Eq)]
pub enum RpcPayload {
    Ok { result: Value },
    StreamChunk { result: Value },
    StreamDone { result: Value },
    Err { error: RpcError },
}

const MAX_DEBUG_DEPTH: usize = 32;
const REDACTED: &str = "[REDACTED]";
const PEM_BEGIN: &str = "-----BEGIN ";

struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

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

fn looks_like_secret(value: &str) -> bool {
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
    ["bearer ", "basic "].iter().any(|prefix| {
        t.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            && {
                let rest = t[prefix.len()..].trim();
                !rest.is_empty() && !rest.contains(char::is_whitespace)
            }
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

    let mut redacted = String::with_capacity(text.len());
    let mut remaining = text.as_ref();
    while let Some((before, pem)) = remaining.split_once(PEM_BEGIN) {
        redact_words(before, &mut redacted);
        redacted.push_str(REDACTED);
        remaining = pem
            .split_once("-----END ")
            .and_then(|(_, end)| end.split_once("-----"))
            .map_or("", |(_, after)| after);
    }
    redact_words(remaining, &mut redacted);
    redacted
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

struct RedactedValue<'a>(&'a Value, usize);

impl fmt::Debug for RedactedValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.1 >= MAX_DEBUG_DEPTH {
            return f.write_str(REDACTED);
        }
        match self.0 {
            Value::Object(map) => {
                let mut dm = f.debug_map();
                for (k, v) in map {
                    if is_sensitive_key(k) {
                        dm.entry(k, &Redacted);
                    } else {
                        dm.entry(k, &RedactedValue(v, self.1 + 1));
                    }
                }
                dm.finish()
            }
            Value::Array(items) => {
                let mut dl = f.debug_list();
                for item in items {
                    dl.entry(&RedactedValue(item, self.1 + 1));
                }
                dl.finish()
            }
            Value::String(s) if looks_like_secret(s) => f.write_str(REDACTED),
            other => fmt::Debug::fmt(other, f),
        }
    }
}

impl fmt::Debug for RpcPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok { result } => f
                .debug_struct("Ok")
                .field("result", &RedactedValue(result, 0))
                .finish(),
            Self::StreamChunk { result } => f
                .debug_struct("StreamChunk")
                .field("result", &RedactedValue(result, 0))
                .finish(),
            Self::StreamDone { result } => f
                .debug_struct("StreamDone")
                .field("result", &RedactedValue(result, 0))
                .finish(),
            Self::Err { error } => f.debug_struct("Err").field("error", error).finish(),
        }
    }
}

/// Response envelope sent from a Foreman daemon back to a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcResponse {
    pub v: u32,
    pub id: Uuid,
    pub payload: RpcPayload,
}

impl RpcResponse {
    /// Builds a unary success response.
    pub fn ok(id: Uuid, result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            payload: RpcPayload::Ok { result },
        }
    }

    /// Builds a non-terminal streaming chunk response (`stream: true, done: false`).
    pub fn stream_chunk(id: Uuid, result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            payload: RpcPayload::StreamChunk { result },
        }
    }

    /// Builds the terminal streaming response (`stream: true, done: true`).
    pub fn stream_done(id: Uuid, result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            payload: RpcPayload::StreamDone { result },
        }
    }

    /// Builds an error response (`ok: false`).
    pub fn err(id: Uuid, error: RpcError) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            payload: RpcPayload::Err { error },
        }
    }

    /// Builds a matched v1 error response for an unsupported or malformed request version.
    ///
    /// Never echoes raw attacker-supplied values in the error message.
    pub fn unsupported_version(id: Uuid, received_version: &RpcVersion) -> Self {
        Self::err(
            id,
            RpcError::new(ERR_UNSUPPORTED_VERSION, received_version.error_message()),
        )
    }

    /// Returns `true` when the response represents a success or stream frame.
    pub fn is_ok(&self) -> bool {
        !matches!(self.payload, RpcPayload::Err { .. })
    }

    /// Returns `true` when the response is part of a streaming sequence.
    pub fn is_stream(&self) -> bool {
        matches!(
            self.payload,
            RpcPayload::StreamChunk { .. } | RpcPayload::StreamDone { .. }
        )
    }

    /// Returns `true` for unary responses or the terminal streaming frame.
    pub fn is_done(&self) -> bool {
        !matches!(self.payload, RpcPayload::StreamChunk { .. })
    }

    /// Returns the JSON result payload if this is a success or stream frame.
    pub fn result(&self) -> Option<&Value> {
        match &self.payload {
            RpcPayload::Ok { result }
            | RpcPayload::StreamChunk { result }
            | RpcPayload::StreamDone { result } => Some(result),
            RpcPayload::Err { .. } => None,
        }
    }

    /// Returns the error payload if this is an error response.
    pub fn error(&self) -> Option<&RpcError> {
        match &self.payload {
            RpcPayload::Err { error } => Some(error),
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct WireRpcResponse<'a> {
    v: u32,
    id: Uuid,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    done: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a RpcError>,
}

impl Serialize for RpcResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match &self.payload {
            RpcPayload::Ok { result } => WireRpcResponse {
                v: self.v,
                id: self.id,
                ok: true,
                result: Some(result),
                stream: None,
                done: None,
                error: None,
            },
            RpcPayload::StreamChunk { result } => WireRpcResponse {
                v: self.v,
                id: self.id,
                ok: true,
                result: Some(result),
                stream: Some(true),
                done: Some(false),
                error: None,
            },
            RpcPayload::StreamDone { result } => WireRpcResponse {
                v: self.v,
                id: self.id,
                ok: true,
                result: Some(result),
                stream: Some(true),
                done: Some(true),
                error: None,
            },
            RpcPayload::Err { error } => WireRpcResponse {
                v: self.v,
                id: self.id,
                ok: false,
                result: None,
                stream: None,
                done: None,
                error: Some(error),
            },
        };
        wire.serialize(serializer)
    }
}

fn deserialize_present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRpcResponseDe {
    v: u32,
    id: Uuid,
    ok: bool,
    #[serde(default, deserialize_with = "deserialize_present")]
    result: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present")]
    stream: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present")]
    done: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present")]
    error: Option<Value>,
}

impl<'de> Deserialize<'de> for RpcResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RpcResponseMapVisitor;

        impl<'de> Visitor<'de> for RpcResponseMapVisitor {
            type Value = WireRpcResponseDe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON RPC response object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                WireRpcResponseDe::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        let raw = deserializer.deserialize_map(RpcResponseMapVisitor)?;
        if raw.v != PROTOCOL_VERSION {
            return Err(DeError::custom(format!(
                "unsupported protocol version {}, expected {PROTOCOL_VERSION}",
                raw.v
            )));
        }

        let payload = if raw.ok {
            if raw.error.is_some() {
                return Err(DeError::custom(
                    "ok=true RPC response must not include `error`",
                ));
            }
            let result = raw.result.ok_or_else(|| DeError::missing_field("result"))?;
            let is_stream = match raw.stream {
                None => false,
                Some(Value::Bool(b)) => b,
                Some(_) => return Err(DeError::custom("`stream` field must be a boolean")),
            };

            if is_stream {
                let done = match raw.done {
                    Some(Value::Bool(b)) => b,
                    None => return Err(DeError::missing_field("done")),
                    Some(_) => return Err(DeError::custom("`done` field must be a boolean")),
                };
                if done {
                    RpcPayload::StreamDone { result }
                } else {
                    RpcPayload::StreamChunk { result }
                }
            } else {
                if raw.done.is_some() {
                    return Err(DeError::custom(
                        "non-streaming RPC response must not include `done`",
                    ));
                }
                RpcPayload::Ok { result }
            }
        } else {
            if raw.result.is_some() || raw.stream.is_some() || raw.done.is_some() {
                return Err(DeError::custom(
                    "ok=false RPC response must not include `result`, `stream`, or `done`",
                ));
            }
            let error_val = raw.error.ok_or_else(|| DeError::missing_field("error"))?;
            let error: RpcError = serde_json::from_value(error_val).map_err(DeError::custom)?;
            RpcPayload::Err { error }
        };

        Ok(RpcResponse {
            v: raw.v,
            id: raw.id,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_roundtrip_and_default_params() {
        let id = Uuid::new_v4();
        let req = RpcRequest::with_id(id, "broker.mint", json!({ "repo": "org/repo" }));
        assert_eq!(req.validate().unwrap(), "broker.mint");
        assert_eq!(req.op(), Some("broker.mint"));
        let raw = serde_json::to_string(&req).unwrap();
        let parsed: RpcRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, req);

        let no_params: RpcRequest =
            serde_json::from_value(json!({ "v": 1, "id": id, "op": "health" })).unwrap();
        assert_eq!(no_params.validate().unwrap(), "health");
        assert_eq!(no_params.params, Value::Null);
    }

    #[test]
    fn preserves_id_on_missing_or_non_string_op_and_refuses_reserialization() {
        let id = Uuid::new_v4();

        for raw in [
            json!({ "v": 1, "id": id, "op": 42, "params": {} }),
            json!({ "v": 1, "id": id, "params": {} }),
        ] {
            let req: RpcRequest = serde_json::from_value(raw).unwrap();
            assert_eq!(req.id, id);
            assert_eq!(req.op(), None);
            let err = req.validate().unwrap_err();
            assert_eq!(err.code, ERR_INVALID_REQUEST);
            assert!(serde_json::to_vec(&req).is_err());
        }
    }

    #[test]
    fn rejects_unknown_and_duplicate_request_fields_and_refuses_reserialization() {
        let id = Uuid::new_v4();

        let mut obj = serde_json::Map::new();
        obj.insert("v".to_owned(), json!(1));
        obj.insert("id".to_owned(), json!(id));
        obj.insert("op".to_owned(), json!("broker.mint"));
        for idx in 0..20 {
            obj.insert(format!("extra_{idx}"), json!(idx));
        }
        let req: RpcRequest = serde_json::from_value(Value::Object(obj)).unwrap();
        assert_eq!(req.id, id);
        assert_eq!(req.unknown_field_count(), 20);
        assert!(!req.has_duplicate_fields());
        let err = req.validate().unwrap_err();
        assert_eq!(err.code, ERR_INVALID_REQUEST);
        assert!(serde_json::to_vec(&req).is_err());

        let dup_raw =
            format!(r#"{{"v":1,"id":"{id}","op":"health","op":"broker.mint","params":{{}}}}"#);
        let dup_req: RpcRequest = serde_json::from_str(&dup_raw).unwrap();
        assert_eq!(dup_req.id, id);
        assert!(dup_req.has_duplicate_fields());
        let dup_err = dup_req.validate().unwrap_err();
        assert_eq!(dup_err.code, ERR_INVALID_REQUEST);
        assert!(serde_json::to_vec(&dup_req).is_err());

        let dup_id_raw = format!(r#"{{"v":1,"id":"{id}","id":"{id}","op":"health"}}"#);
        assert!(serde_json::from_str::<RpcRequest>(&dup_id_raw).is_err());
    }

    #[test]
    fn preserves_request_id_with_lossless_version_roundtrip_and_bounded_reply() {
        let id = Uuid::new_v4();

        let missing_req: RpcRequest =
            serde_json::from_value(json!({ "id": id, "op": "health" })).unwrap();
        assert_eq!(missing_req.v, RpcVersion::Missing);
        assert_eq!(missing_req.id, id);
        let missing_reencoded = serde_json::to_value(&missing_req).unwrap();
        assert!(!missing_reencoded.as_object().unwrap().contains_key("v"));
        assert_eq!(
            missing_req.validate().unwrap_err().code,
            ERR_UNSUPPORTED_VERSION
        );

        let null_req: RpcRequest =
            serde_json::from_value(json!({ "v": null, "id": id, "op": "health" })).unwrap();
        assert_eq!(null_req.v, RpcVersion::Invalid(Value::Null));
        let null_reencoded = serde_json::to_value(&null_req).unwrap();
        assert_eq!(
            null_reencoded.as_object().unwrap().get("v"),
            Some(&Value::Null)
        );
        assert_eq!(
            null_req.validate().unwrap_err().code,
            ERR_UNSUPPORTED_VERSION
        );

        let attacker_payload = "A".repeat(4096);
        let attacker_req: RpcRequest =
            serde_json::from_value(json!({ "v": attacker_payload, "id": id, "op": "health" }))
                .unwrap();
        assert_eq!(attacker_req.id, id);
        let reply = RpcResponse::unsupported_version(attacker_req.id, &attacker_req.v);
        assert_eq!(reply.v, PROTOCOL_VERSION);
        assert_eq!(reply.id, id);
        assert_eq!(reply.error().unwrap().code, ERR_UNSUPPORTED_VERSION);
        let reply_bytes = serde_json::to_vec(&reply).unwrap();
        assert!(reply_bytes.len() < 4096);

        let bad_requests = [
            json!({ "v": -1, "id": id, "op": "health" }),
            json!({ "v": 5_000_000_000u64, "id": id, "op": "health" }),
            json!({ "v": 2, "id": id, "op": "health" }),
            json!({ "v": 0, "id": id, "op": "health" }),
        ];

        for raw in bad_requests {
            let req: RpcRequest = serde_json::from_value(raw).unwrap();
            assert_eq!(req.id, id);
            assert_eq!(
                req.validate_version().unwrap_err().code,
                ERR_UNSUPPORTED_VERSION
            );

            let reply = RpcResponse::unsupported_version(req.id, &req.v);
            assert_eq!(reply.v, PROTOCOL_VERSION);
            assert_eq!(reply.id, id);
            assert_eq!(reply.error().unwrap().code, ERR_UNSUPPORTED_VERSION);
        }

        for bad_v in [0u32, 2u32] {
            let bad_resp = json!({ "v": bad_v, "id": id, "ok": true, "result": {} });
            assert!(serde_json::from_value::<RpcResponse>(bad_resp).is_err());
        }
    }

    #[test]
    fn response_wire_shapes_roundtrip_table() {
        let id = Uuid::new_v4();
        let cases = [
            (
                RpcResponse::ok(id, json!({ "status": "ready" })),
                json!({ "v": 1, "id": id, "ok": true, "result": { "status": "ready" } }),
                true,
                false,
                true,
            ),
            (
                RpcResponse::ok(id, Value::Null),
                json!({ "v": 1, "id": id, "ok": true, "result": null }),
                true,
                false,
                true,
            ),
            (
                RpcResponse::stream_chunk(id, json!({ "seq": 1 })),
                json!({ "v": 1, "id": id, "ok": true, "result": { "seq": 1 }, "stream": true, "done": false }),
                true,
                true,
                false,
            ),
            (
                RpcResponse::stream_done(id, Value::Null),
                json!({ "v": 1, "id": id, "ok": true, "result": null, "stream": true, "done": true }),
                true,
                true,
                true,
            ),
            (
                RpcResponse::err(id, RpcError::new("denied", "unauthorized")),
                json!({ "v": 1, "id": id, "ok": false, "error": { "code": "denied", "message": "unauthorized" } }),
                false,
                false,
                true,
            ),
            (
                RpcResponse::err(
                    id,
                    RpcError::with_retry_at("rate_limited", "try later", 1_750_000_000),
                ),
                json!({ "v": 1, "id": id, "ok": false, "error": { "code": "rate_limited", "message": "try later", "retry_at": 1_750_000_000 } }),
                false,
                false,
                true,
            ),
        ];
        for (resp, expected_json, is_ok, is_stream, is_done) in cases {
            let val = serde_json::to_value(&resp).unwrap();
            assert_eq!(val, expected_json);
            let decoded: RpcResponse = serde_json::from_value(val).unwrap();
            assert_eq!(decoded, resp);
            assert_eq!(decoded.is_ok(), is_ok);
            assert_eq!(decoded.is_stream(), is_stream);
            assert_eq!(decoded.is_done(), is_done);
        }
    }

    #[test]
    fn rejects_malformed_duplicate_and_unknown_key_response_envelopes() {
        let id = Uuid::new_v4();
        let malformed_cases = [
            json!({ "v": 1, "id": id, "ok": true }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "error": { "code": "x", "message": "y" } }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "error": null }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "stream": true }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "done": true }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "stream": false, "done": false }),
            json!({ "v": 1, "id": id, "ok": false }),
            json!({ "v": 1, "id": id, "ok": false, "error": null }),
            json!({ "v": 1, "id": id, "ok": false, "result": null, "error": { "code": "x", "message": "y" } }),
            json!({ "v": 1, "id": id, "ok": false, "stream": false, "error": { "code": "x", "message": "y" } }),
            json!({ "v": 1, "id": id, "ok": true, "result": {}, "extra": 1 }),
            json!({ "v": 1, "id": id, "ok": false, "error": { "code": "x", "message": "y" }, "extra": true }),
            json!({ "v": 1, "id": id, "ok": false, "error": { "code": "x", "message": "y", "detail": "extra" } }),
            json!([1, id, true, {}]),
        ];

        for case in malformed_cases {
            assert!(
                serde_json::from_value::<RpcResponse>(case.clone()).is_err(),
                "expected malformed envelope to fail: {case}"
            );
        }

        let dup_ok = format!(r#"{{"v":1,"id":"{id}","ok":true,"ok":false,"result":{{}}}}"#);
        assert!(serde_json::from_str::<RpcResponse>(&dup_ok).is_err());

        let dup_result = format!(r#"{{"v":1,"id":"{id}","ok":true,"result":1,"result":2}}"#);
        assert!(serde_json::from_str::<RpcResponse>(&dup_result).is_err());
    }

    #[test]
    fn diagnostic_redaction_retains_surrounding_text() {
        for (text, known, expected) in [
            (
                "key=fixture-long; Bearer fixture",
                &["fixture", " ", "fixture-long"][..],
                "key=[REDACTED]; Bearer [REDACTED]",
            ),
            (
                "Authorization: bEaReR opaque; proxy: Basic Zml4dHVyZQ==",
                &[],
                "Authorization: bEaReR [REDACTED]; proxy: Basic [REDACTED]==",
            ),
            (
                r#"invalid ("ghs_fixture", "ya29.fixture")"#,
                &[],
                r#"invalid ("[REDACTED]", "[REDACTED]")"#,
            ),
            (
                r#"key=-----BEGIN TEST KEY-----\nfixture\n-----END TEST KEY-----; retry"#,
                &[],
                "key=[REDACTED]; retry",
            ),
            (
                "broken -----BEGIN TEST KEY-----\nfixture",
                &[],
                "broken [REDACTED]",
            ),
        ] {
            assert_eq!(redact_secrets(text, known), expected);
        }
    }

    #[test]
    fn debug_redacts_sensitive_fields_recursively_while_preserving_safe_metadata() {
        let cases: &[(&str, RpcPayload, &[&str], &[&str])] = &[
            (
                "token",
                RpcPayload::Ok {
                    result: json!({"token": "ghs_tok1", "cached": true}),
                },
                &["ghs_tok1"],
                &["cached"],
            ),
            (
                "env",
                RpcPayload::Ok {
                    result: json!({"env": {"OPENAI_API_KEY": "sk-raw-9"}, "role": "reviewer"}),
                },
                &["OPENAI_API_KEY", "sk-raw-9"],
                &["reviewer"],
            ),
            (
                "secret_b64",
                RpcPayload::Ok {
                    result: json!({"secret_b64": "YWJjZGVmMTIz", "gen": "g1"}),
                },
                &["YWJjZGVmMTIz"],
                &["g1"],
            ),
            (
                "nested",
                RpcPayload::StreamChunk {
                    result: json!({"seq": 7, "o": {"capability": "cap_v1_sec", "Authorization": "Bearer b1", "private-key": "pk1", "pem": "-----BEGIN KEY-----", "a": [{"access_token": "at1"}]}}),
                },
                &["cap_v1_sec", "Bearer b1", "pk1", "BEGIN KEY", "at1"],
                &["seq"],
            ),
            (
                "nested broker fields",
                RpcPayload::StreamChunk {
                    result: json!([{
                        "details": [{
                            "token": "installation-fixture",
                            "secret_b64": "signing-fixture",
                            "env": {"FIXTURE_KEY": "provider-fixture"}
                        }],
                        "status": "ready"
                    }]),
                },
                &[
                    "installation-fixture",
                    "signing-fixture",
                    "FIXTURE_KEY",
                    "provider-fixture",
                ],
                &["ready"],
            ),
            (
                "done",
                RpcPayload::StreamDone {
                    result: json!({"reason": "done", "x": "cap_v1_raw", "hdr": "Bearer hdr_sec_9", "url": "https://x-access-token:ghs_url_emb@github.com/o/r", "google": "ya29.fixture", "tokens_used": 1234, "max_tokens": 4096}),
                },
                &["cap_v1_raw", "hdr_sec_9", "ghs_url_emb", "ya29.fixture"],
                &["1234", "4096"],
            ),
        ];
        for (label, payload, secrets, keep) in cases {
            let dbg = format!("{payload:?}");
            assert!(secrets.iter().all(|s| !dbg.contains(s)), "{label}: {dbg}");
            assert!(
                dbg.contains("[REDACTED]") && keep.iter().all(|text| dbg.contains(text)),
                "{label}: {dbg}"
            );
        }
        let payload = RpcPayload::Ok {
            result: json!({"status": "ready", "stream": [{"count": 7}]}),
        };
        let dbg = format!("{payload:?}");
        assert!(dbg.contains("ready") && dbg.contains("count") && dbg.contains('7'));
        assert!(!dbg.contains("[REDACTED]"));

        let req_dbg = format!(
            "{:?}",
            RpcRequest::new(
                "lane.park_armed",
                json!({"capability": "cap_v1_req", "pr": 42})
            )
        );
        assert!(
            !req_dbg.contains("cap_v1_req")
                && req_dbg.contains("[REDACTED]")
                && req_dbg.contains("42")
        );

        let err_dbg = format!(
            "{:?}",
            RpcError::new(
                "denied",
                "auth failed for https://x:ghs_err_secret@github.com"
            )
        );
        assert!(!err_dbg.contains("ghs_err_secret") && err_dbg.contains("[REDACTED]"));
        let benign_err_dbg = format!("{:?}", RpcError::new("invalid", "basic validation failed"));
        assert!(
            benign_err_dbg.contains("basic validation failed")
                && !benign_err_dbg.contains("[REDACTED]")
        );

        let ver_dbg = format!(
            "{:?}",
            RpcVersion::Invalid(json!({"token": "ghs_ver_sec", "cookie": "sid=abc"}))
        );
        assert!(
            !ver_dbg.contains("ghs_ver_sec")
                && !ver_dbg.contains("sid=abc")
                && ver_dbg.contains("[REDACTED]")
        );

        let mut deep = json!("deep_leaf_secret");
        for _ in 0..33 {
            deep = json!({"n": deep});
        }
        let deep_dbg = format!("{:?}", RpcPayload::Ok { result: deep });
        assert!(!deep_dbg.contains("deep_leaf_secret") && deep_dbg.contains("[REDACTED]"));
    }
}
