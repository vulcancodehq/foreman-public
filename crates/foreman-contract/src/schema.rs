//! Offline validation against the embedded contract schemas.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

use jsonschema::error::ValidationErrorKind;
use jsonschema::{Registry, Resource, Validator};
use serde_json::Value;

use crate::config::ForemanConfig;

/// Contract schema documents embedded at compile time for offline use.
pub const SCHEMA_FILES: &[(&str, &str)] = &[
    (
        "foreman-config",
        include_str!("../../../contract/schema/foreman-config.schema.json"),
    ),
    (
        "foreman-block",
        include_str!("../../../contract/schema/foreman-block.schema.json"),
    ),
    (
        "snapshot",
        include_str!("../../../contract/schema/snapshot.schema.json"),
    ),
    (
        "measure-observation",
        include_str!("../../../contract/schema/measure-observation.schema.json"),
    ),
    (
        "performance-decision",
        include_str!("../../../contract/schema/performance-decision.schema.json"),
    ),
    (
        "confirmation-result",
        include_str!("../../../contract/schema/confirmation-result.schema.json"),
    ),
    (
        "foreman-check",
        include_str!("../../../contract/schema/foreman-check.schema.json"),
    ),
    (
        "foreman-check-result",
        include_str!("../../../contract/schema/foreman-check-result.schema.json"),
    ),
    (
        "watch-event",
        include_str!("../../../contract/schema/watch-event.schema.json"),
    ),
    (
        "command-error",
        include_str!("../../../contract/schema/command-error.schema.json"),
    ),
    (
        "command-results",
        include_str!("../../../contract/schema/command-results.schema.json"),
    ),
];

/// Returns the raw JSON text of a named contract schema.
pub fn schema_source(name: &str) -> Option<&'static str> {
    SCHEMA_FILES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, src)| *src)
}

/// Parses a named contract schema document into a JSON value.
pub fn schema_document(name: &str) -> Result<Value, String> {
    let text = schema_source(name).ok_or_else(|| format!("unknown contract schema: {name}"))?;
    serde_json::from_str(text).map_err(|e| format!("invalid JSON in schema {name}: {e}"))
}

/// Validates a canonical 10-character `YYYY-MM-DD` calendar date (rejecting unpadded
/// dates like `2026-9-27` and impossible calendar dates like `2026-02-30`).
pub fn is_valid_calendar_date(value: &str) -> bool {
    value.len() == 10
        && value.is_ascii()
        && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .is_ok_and(|d| d.format("%Y-%m-%d").to_string() == value)
}

/// Compiled JS-compatible regular expression: fast-path [`regex::Regex`] for linear-time
/// patterns, with offline `jsonschema` (`fancy-regex`) fallback for JS lookarounds and
/// backreferences (e.g. `^(?!M0$)M[0-9]+$`).
pub enum JsRegex {
    Standard(regex::Regex),
    Extended(Validator),
}

impl JsRegex {
    /// Compiles `pattern`, returning an error when syntactically invalid.
    pub fn compile(pattern: &str) -> Result<Self, String> {
        if let Ok(re) = regex::Regex::new(pattern) {
            return Ok(Self::Standard(re));
        }
        let schema = serde_json::json!({
            "type": "string",
            "pattern": pattern,
        });
        let validator = jsonschema::options()
            .build(&schema)
            .map_err(|e| format!("invalid regex {pattern:?}: {e}"))?;
        Ok(Self::Extended(validator))
    }

    /// Returns whether `pattern` matches anywhere in `text`.
    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Standard(re) => re.is_match(text),
            Self::Extended(v) => v.is_valid(&Value::String(text.to_owned())),
        }
    }
}

fn shared_registry() -> Result<&'static Registry<'static>, String> {
    static REG: OnceLock<Result<Registry<'static>, String>> = OnceLock::new();
    REG.get_or_init(|| {
        let mut builder = Registry::new();
        for (name, raw) in SCHEMA_FILES {
            let doc: Value = serde_json::from_str(raw)
                .map_err(|e| format!("failed to parse embedded schema {name}: {e}"))?;
            if let Some(id) = doc.get("$id").and_then(Value::as_str).map(str::to_owned) {
                let resource = Resource::from_contents(doc);
                builder = builder
                    .add(id, resource)
                    .map_err(|e| format!("failed to register schema {name}: {e}"))?;
            }
        }
        builder
            .prepare()
            .map_err(|e| format!("failed to prepare embedded contract schema registry: {e}"))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn build_validator(schema: &Value) -> Result<Validator, String> {
    jsonschema::options()
        .should_validate_formats(true)
        .with_registry(shared_registry()?)
        .build(schema)
        .map_err(|e| format!("failed to compile JSON schema: {e}"))
}

fn compiled_named(name: &str) -> Result<&'static Validator, String> {
    static VALIDATORS: [OnceLock<Result<Validator, String>>; SCHEMA_FILES.len()] =
        [const { OnceLock::new() }; SCHEMA_FILES.len()];
    let idx = SCHEMA_FILES
        .iter()
        .position(|(n, _)| *n == name)
        .ok_or_else(|| format!("unknown contract schema: {name}"))?;
    VALIDATORS[idx]
        .get_or_init(|| build_validator(&schema_document(name)?))
        .as_ref()
        .map_err(Clone::clone)
}

fn run_surface_validator() -> Result<&'static Validator, String> {
    static V: OnceLock<Result<Validator, String>> = OnceLock::new();
    V.get_or_init(|| {
        let doc = schema_document("foreman-block")?;
        let def = doc
            .get("$defs")
            .and_then(|d| d.get("check_reference"))
            .ok_or_else(|| "foreman-block schema missing check_reference definition".to_owned())?;
        build_validator(def)
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn format_validator_errors(validator: &Validator, value: &Value) -> Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|err| {
            let path = err.instance_path().to_string();
            let loc = if path.is_empty() { "/" } else { path.as_str() };
            format!("{loc} {err}")
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Validates a JSON value against a named contract schema.
pub fn validate_schema(name: &str, value: &Value) -> Result<(), String> {
    format_validator_errors(compiled_named(name)?, value)
}

/// Validates a `.github/foreman.yml` JSON value against `foreman-config.schema.json`.
pub fn validate_config(value: &Value) -> Result<(), String> {
    validate_schema("foreman-config", value)
}

/// Validates a `## Foreman` block JSON value against `foreman-block.schema.json`.
pub fn validate_foreman_block(value: &Value) -> Result<(), String> {
    validate_schema("foreman-block", value)
}

/// Validates a `run_surface` or visual QA recipe reference (`<recipe-dir>#<check-id>`).
pub fn validate_run_surface_reference(value: &str) -> bool {
    run_surface_validator().is_ok_and(|v| v.is_valid(&Value::String(value.to_owned())))
}

/// Validates a tracker snapshot JSON value against `snapshot.schema.json`.
pub fn validate_snapshot(value: &Value) -> Result<(), String> {
    validate_schema("snapshot", value)
}

/// Validates a measure observation JSON value against `measure-observation.schema.json`.
pub fn validate_measure_observation(value: &Value) -> Result<(), String> {
    validate_schema("measure-observation", value)
}

/// Returns sorted, distinct JSON Pointers to invalid observation fields. The document root is `""`.
pub fn validate_measure_observation_paths(value: &Value) -> Result<(), Vec<String>> {
    let mut paths = BTreeSet::new();
    let validator = compiled_named("measure-observation").map_err(|_| vec![String::new()])?;
    for error in validator.iter_errors(value) {
        let path = error.instance_path();
        let properties: Vec<&str> = match error.kind() {
            ValidationErrorKind::Required { property } => property.as_str().into_iter().collect(),
            ValidationErrorKind::AdditionalProperties { unexpected } => {
                unexpected.iter().map(String::as_str).collect()
            }
            ValidationErrorKind::Not { schema } => {
                forbidden_observation_properties(schema, error.instance())
            }
            _ => Vec::new(),
        };
        if properties.is_empty() {
            paths.insert(path.to_string());
        } else {
            paths.extend(
                properties
                    .into_iter()
                    .map(|name| path.join(name).to_string()),
            );
        }
    }
    if paths.is_empty() {
        Ok(())
    } else {
        Err(paths.into_iter().collect())
    }
}

fn forbidden_observation_properties<'a>(schema: &'a Value, instance: &Value) -> Vec<&'a str> {
    let alternatives = schema["anyOf"].as_array().into_iter().flatten();
    let mut properties = Vec::new();
    for condition in std::iter::once(schema).chain(alternatives) {
        if let Some(required) = condition["required"].as_array() {
            let names: Vec<_> = required.iter().filter_map(Value::as_str).collect();
            if names.iter().all(|name| instance.get(name).is_some()) {
                properties.extend(names);
            }
        }
    }
    properties
}

/// Validates a performance decision JSON value against `performance-decision.schema.json`.
pub fn validate_performance_decision(value: &Value) -> Result<(), String> {
    validate_schema("performance-decision", value)
}

/// Validates a confirmation result JSON value against `confirmation-result.schema.json`.
pub fn validate_confirmation_result(value: &Value) -> Result<(), String> {
    validate_schema("confirmation-result", value)
}

/// Validates a `foreman-check:v1` schedule or cancellation against `foreman-check.schema.json`.
/// Also refuses control characters and HTML comment delimiters in `summary`, and `.` or `..`
/// segments in `refs.doc`.
pub fn validate_check_record(value: &Value) -> Result<(), String> {
    validate_schema("foreman-check", value)?;
    if let Some(summary) = value["summary"].as_str() {
        if summary.contains(char::is_control) {
            return Err("/summary has a control character".to_owned());
        }
        if summary.contains("<!--") || summary.contains("-->") {
            return Err("/summary has an HTML comment delimiter".to_owned());
        }
    }
    if let Some(doc) = value["refs"]["doc"].as_str()
        && doc.split('/').any(|segment| matches!(segment, "." | ".."))
    {
        return Err(format!("/refs/doc {doc} has a . or .. segment"));
    }
    Ok(())
}

/// Validates a `foreman-check-result:v1` record against `foreman-check-result.schema.json`, and
/// its `sample.data_day` as a calendar date. Rules that depend on the schedule are checked by
/// [`verify_check_result_for_schedule`](crate::check::verify_check_result_for_schedule).
pub fn validate_check_result(value: &Value) -> Result<(), String> {
    validate_schema("foreman-check-result", value)?;
    match value["sample"]["data_day"].as_str() {
        Some(day) if !is_valid_calendar_date(day) => {
            Err(format!("/sample/data_day {day} is not a calendar date"))
        }
        _ => Ok(()),
    }
}

/// Refuses a check record whose `target_issue` is the repository's control or observations issue.
/// The record's shape is checked separately by [`validate_check_record`].
pub fn validate_check_target_issue(value: &Value, config: &ForemanConfig) -> Result<(), String> {
    let Some(target) = value.get("target_issue") else {
        return Ok(());
    };
    let number = target
        .as_u64()
        .ok_or_else(|| format!("target_issue {target} is not an issue number"))?;
    for (key, reserved) in [
        ("control_issue", config.control_issue),
        ("observations_issue", config.observations_issue),
    ] {
        if reserved == Some(number) {
            return Err(format!("target_issue #{number} is the {key}"));
        }
    }
    Ok(())
}

/// Validates a v2 watch event payload with a `type` tag and Unix-second timestamp.
pub fn validate_watch_event(value: &Value) -> Result<(), String> {
    validate_schema("watch-event", value)
}

/// Validates a stream entry containing the event payload, repository, and replay sequence.
pub fn validate_watch_event_envelope(value: &Value) -> Result<(), String> {
    static VALIDATOR: OnceLock<Result<Validator, String>> = OnceLock::new();
    let validator = VALIDATOR
        .get_or_init(|| {
            build_validator(&serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$ref": "urn:foreman:output:2:watch-event#/$defs/event-envelope"
            }))
        })
        .as_ref()
        .map_err(Clone::clone)?;
    format_validator_errors(validator, value)
}

/// Validates a CLI error JSON value against `command-error.schema.json`.
pub fn validate_command_error(value: &Value) -> Result<(), String> {
    validate_schema("command-error", value)
}

/// Validates a command result JSON value against `command-results.schema.json#/$defs/<command>`.
pub fn validate_command_result(command: &str, value: &Value) -> Result<(), String> {
    static CACHE: OnceLock<Mutex<HashMap<String, &'static Validator>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let validator: &'static Validator = {
        let mut guard = cache
            .lock()
            .map_err(|_| "schema cache lock poisoned".to_owned())?;
        if let Some(&v) = guard.get(command) {
            v
        } else {
            let doc = schema_document("command-results")?;
            let id = doc
                .get("$id")
                .and_then(Value::as_str)
                .ok_or_else(|| "command-results schema missing $id".to_owned())?;
            if doc.get("$defs").and_then(|d| d.get(command)).is_none() {
                return Err(format!("unknown command result definition: {command}"));
            }
            let wrapper = serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$ref": format!("{id}#/$defs/{command}")
            });
            let built = build_validator(&wrapper)?;
            let leaked: &'static Validator = Box::leak(Box::new(built));
            guard.insert(command.to_owned(), leaked);
            leaked
        }
    };
    format_validator_errors(validator, value)
}

#[cfg(test)]
mod tests {
    use foreman_protocol::WatchEvent;
    use serde_json::Value;

    use super::{
        SCHEMA_FILES, build_validator, compiled_named, schema_document, validate_watch_event,
    };

    #[test]
    fn every_contract_schema_compiles_offline() {
        for &(name, _) in SCHEMA_FILES {
            compiled_named(name).unwrap_or_else(|e| panic!("schema {name} failed to compile: {e}"));
        }

        let results = schema_document("command-results").unwrap();
        let id = results["$id"].as_str().unwrap();
        for name in results["$defs"].as_object().unwrap().keys() {
            let entry = serde_json::json!({ "$ref": format!("{id}#/$defs/{name}") });
            build_validator(&entry)
                .unwrap_or_else(|e| panic!("command result {name} failed to compile: {e}"));
        }
    }

    #[test]
    fn canonical_watch_event_samples_serialize_to_schema() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../contract/examples/output-formats.json"
        ))
        .unwrap();
        for sample in fixtures["events"].as_array().unwrap() {
            let event: WatchEvent = serde_json::from_value(sample.clone()).unwrap();
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(sample, &value);
            assert_eq!(value["type"], event.kind_str());
            assert_eq!(value["ts_unix"], event.ts_unix());
            assert_eq!(validate_watch_event(&value), Ok(()), "{}", event.kind_str());
        }
    }
}
