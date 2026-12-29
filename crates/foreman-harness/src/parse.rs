use std::{collections::HashSet, fmt};

use foreman_protocol::redact_secrets;
use serde::de::{DeserializeOwned, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, value::RawValue};

#[derive(Default)]
pub struct CapturedOutput<'a> {
    pub stdout: &'a [u8],
    /// Bytes read from the caller's private result file after the subprocess exits.
    pub result_file: Option<&'a [u8]>,
}

#[derive(Debug)]
pub struct StructuredOutput {
    pub value: Map<String, Value>,
    pub session_id: Option<String>,
}

impl StructuredOutput {
    /// The whole error of a Codex answer that is complete and valid but names no thread.
    pub const MISSING_THREAD_ID: &'static str = "Codex ended without a thread ID";

    pub fn decode<T: DeserializeOwned>(self) -> Result<(T, Option<String>), serde_json::Error> {
        Ok((
            serde_json::from_value(Value::Object(self.value))?,
            self.session_id,
        ))
    }
}

/// Requires an object and rejects repeated keys anywhere in it before deserializing the payload.
pub struct FromObject<T>(pub T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for FromObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if !raw.get().starts_with('{') {
            return Err(D::Error::custom("expected a JSON object"));
        }
        serde_json::from_str::<NoRepeatedKeys>(raw.get()).map_err(D::Error::custom)?;
        serde_json::from_str(raw.get())
            .map(Self)
            .map_err(D::Error::custom)
    }
}

struct NoRepeatedKeys;

impl<'de> Deserialize<'de> for NoRepeatedKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for NoRepeatedKeys {
    type Value = Self;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("JSON without repeated keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(A::Error::custom("repeated JSON object key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}

fn object<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice::<FromObject<T>>(bytes).map(|FromObject(value)| value)
}

pub(crate) fn claude(stdout: &[u8]) -> Result<StructuredOutput, String> {
    #[derive(Deserialize)]
    struct Envelope {
        subtype: String,
        is_error: bool,
        session_id: Option<String>,
        structured_output: Option<Map<String, Value>>,
    }
    let envelope: Envelope =
        object(stdout).map_err(|e| format!("stdout is not the expected Claude envelope: {e}"))?;
    if envelope.is_error || envelope.subtype != "success" {
        return Err(format!("Claude reported {:?}", envelope.subtype));
    }
    Ok(StructuredOutput {
        value: envelope
            .structured_output
            .ok_or("Claude returned no structured output")?,
        session_id: envelope.session_id,
    })
}

pub(crate) fn codex(output: CapturedOutput<'_>) -> Result<StructuredOutput, String> {
    let (value, session_id) = match (output.result_file, codex_turn(output.stdout)) {
        (_, Ok(CodexTurn::Failed)) => return Err("Codex reported a failed turn".into()),
        (Some(file), turn) => (
            object(file).map_err(|e| format!("invalid Codex result file: {e}"))?,
            match turn {
                Ok(CodexTurn::Answered { session_id, .. }) => session_id,
                _ => None,
            },
        ),
        (
            None,
            Ok(CodexTurn::Answered {
                session_id,
                message,
            }),
        ) => (
            object(message.as_bytes()).map_err(|e| format!("invalid Codex answer: {e}"))?,
            Some(session_id.ok_or(StructuredOutput::MISSING_THREAD_ID)?),
        ),
        (None, Err(error)) => return Err(error),
    };
    Ok(StructuredOutput { value, session_id })
}

fn event_lines(stdout: &[u8]) -> Result<impl Iterator<Item = &str>, String> {
    let stdout = std::str::from_utf8(stdout).map_err(|e| format!("non-UTF-8 stdout: {e}"))?;
    Ok(stdout.lines().filter(|line| !line.trim().is_empty()))
}

enum CodexTurn {
    Failed,
    Answered {
        session_id: Option<String>,
        message: String,
    },
}

fn codex_turn(stdout: &[u8]) -> Result<CodexTurn, String> {
    #[derive(Deserialize)]
    struct Event {
        r#type: String,
        thread_id: Option<String>,
        item: Option<FromObject<Item>>,
    }
    #[derive(Deserialize)]
    struct Item {
        r#type: String,
        text: Option<String>,
    }
    let (mut session_id, mut message) = (None, None);
    let (mut started, mut completed, mut failed) = (false, false, false);
    for line in event_lines(stdout)? {
        let event: Event = object(line.as_bytes())
            .map_err(|e| format!("stdout is not a Codex event stream: {e}"))?;
        match event.r#type.as_str() {
            "thread.started" if started || message.is_some() => {
                return Err(
                    "Codex reported more than one thread or started after an answer".into(),
                );
            }
            "thread.started" => {
                (session_id, started) = (event.thread_id, true);
            }
            "turn.started" => (message, completed) = (None, false),
            "turn.completed" => completed = true,
            "turn.failed" => failed = true,
            "item.completed" => {
                if let Some(FromObject(item)) = event.item
                    && item.r#type == "agent_message"
                {
                    (message, completed) = (item.text, false);
                }
            }
            _ => {}
        }
    }
    if failed {
        return Ok(CodexTurn::Failed);
    }
    Ok(CodexTurn::Answered {
        session_id,
        message: message
            .filter(|_| completed)
            .ok_or("Codex ended without a completed answer")?,
    })
}

const MAX_AGY_DETAIL_BYTES: usize = 1024;

pub(crate) fn agy(stdout: &[u8], known: &[&str]) -> Result<StructuredOutput, String> {
    let (mut session_id, mut result) = (None, None);
    for (index, line) in event_lines(stdout)?.enumerate() {
        let event: Map<String, Value> = object(line.as_bytes())
            .map_err(|e| format!("invalid Antigravity stream-json line {}: {e}", index + 1))?;
        match event
            .get("event")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            Some("init") if session_id.is_none() => {
                session_id = conversation_id(event.get("conversation_id")).or_else(|| {
                    conversation_id(event.get("init").and_then(|v| v.get("conversation_id")))
                });
            }
            Some("error") => return Err(agy_error_event(event, known)),
            Some("result") if result.is_none() => result = Some(event),
            Some("result") => return Err("Antigravity emitted multiple result events".into()),
            Some("init" | "step_update" | "message" | "tool_use" | "tool_result") => {}
            Some(_) if index > 0 => {}
            _ => return Err("stdout is not an Antigravity stream-json envelope".into()),
        }
    }
    agy_result(
        result.ok_or("Antigravity ended without a result event")?,
        session_id,
        known,
    )
}

fn agy_error_event(mut event: Map<String, Value>, known: &[&str]) -> String {
    const ERROR: &str = "Antigravity reported an error event";
    let detail = match event
        .get("error")
        .filter(|value| !value.is_null())
        .or_else(|| event.get("message").filter(|value| !value.is_null()))
    {
        Some(value) => agy_detail(value, known),
        None => {
            event.remove("event");
            if event.is_empty() {
                return ERROR.into();
            }
            agy_detail(&Value::Object(event), known)
        }
    };
    if detail.is_empty() {
        ERROR.into()
    } else {
        format!("{ERROR}: {detail}")
    }
}

fn agy_detail(value: &Value, known: &[&str]) -> String {
    let detail = match redact_agy_payload(value, known) {
        Value::String(text) => text,
        value => value.to_string(),
    };
    let detail = detail.trim();
    detail[..detail.floor_char_boundary(MAX_AGY_DETAIL_BYTES)].to_owned()
}

fn redact_agy_payload(value: &Value, known: &[&str]) -> Value {
    let redact = |text: &str| redact_secrets(text, known).replace(char::is_control, " ");
    match value {
        Value::String(text) => Value::String(redact(text)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_agy_payload(item, known))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (redact(key), redact_agy_payload(value, known)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn conversation_id(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    (!value.chars().any(char::is_control) && !value.trim().is_empty())
        .then(|| value.trim().to_owned())
}

fn has_error(value: &Value) -> bool {
    !value.is_null() && value.as_str().is_none_or(|s| !s.trim().is_empty())
}

fn agy_result(
    mut event: Map<String, Value>,
    init_session_id: Option<String>,
    known: &[&str],
) -> Result<StructuredOutput, String> {
    let Some(Value::Object(mut result)) = event.remove("result") else {
        return Err("Antigravity result event is missing its result object".into());
    };
    let status = result.get("status");
    let error = [result.get("error"), event.get("error")]
        .into_iter()
        .flatten()
        .find(|value| has_error(value));
    if status.and_then(Value::as_str) != Some("SUCCESS") || error.is_some() {
        let status = status
            .map(|value| agy_detail(value, known))
            .unwrap_or_else(|| "missing".into());
        let mut message = format!("Antigravity result was unsuccessful (status: {status})");
        if let Some(error) = error {
            message.push_str(": ");
            message.push_str(&agy_detail(error, known));
        }
        return Err(message);
    }
    let session_id = conversation_id(result.get("conversation_id"))
        .or_else(|| conversation_id(event.get("conversation_id")))
        .or(init_session_id);
    let value = match result.remove("structured_output") {
        Some(Value::Object(value)) => value,
        None | Some(Value::Null) => {
            let response = result
                .get("response")
                .and_then(Value::as_str)
                .ok_or("Antigravity returned no structured output or response")?;
            object(response.as_bytes()).map_err(|e| format!("invalid Antigravity response: {e}"))?
        }
        Some(_) => return Err("Antigravity structured output must be an object".into()),
    };
    Ok(StructuredOutput { value, session_id })
}
