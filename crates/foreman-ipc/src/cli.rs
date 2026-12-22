//! Shared synchronous CLI output, error formatting, flag validation, and JSON view helpers.
//!
//! Strictly zero-Tokio so synchronous CLI binaries (`foreman`, `pair`) keep cold-start `<5ms`.

use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde::Serialize;
use serde_json::{Map, Value, json};

/// Maximum unary RPC timeout accepted via `--timeout-ms` (1 hour).
pub const MAX_RPC_TIMEOUT_MS: u64 = 3_600_000;

/// Unified synchronous CLI error preserving structured error codes and exit statuses.
#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Runtime {
        message: String,
        code: Option<String>,
        exit_code: i32,
    },
    BrokenPipe,
}

impl CliError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime {
            message: message.into(),
            code: None,
            exit_code: EXIT_USAGE_OR_ERROR,
        }
    }

    pub fn runtime_coded(message: impl Into<String>, code: Option<String>, exit_code: i32) -> Self {
        Self::Runtime {
            message: message.into(),
            code,
            exit_code,
        }
    }
}

/// Returns `true` when `err` is `io::ErrorKind::BrokenPipe`.
pub fn is_broken_pipe(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::BrokenPipe
}

/// Writes a single line to stdout, converting `BrokenPipe` into [`CliError::BrokenPipe`].
pub fn write_stdout_line(text: &str) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    match writeln!(stdout, "{text}") {
        Ok(()) => Ok(()),
        Err(err) if is_broken_pipe(&err) => Err(CliError::BrokenPipe),
        Err(err) => Err(CliError::runtime(format!("failed to write stdout: {err}"))),
    }
}

fn pretty_json_enabled(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

fn render_json<T: Serialize>(value: &T, pretty: bool) -> Result<String, CliError> {
    let result = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    result.map_err(|e| CliError::runtime(format!("failed to serialize JSON output: {e}")))
}

/// Emits compact JSON, with indentation enabled by `FOREMAN_PRETTY_JSON=1`, or runs `human`.
pub fn emit_result<T: Serialize>(
    json_mode: bool,
    value: &T,
    human: impl FnOnce() -> Result<(), CliError>,
) -> Result<(), CliError> {
    if json_mode {
        let pretty = pretty_json_enabled(std::env::var_os("FOREMAN_PRETTY_JSON").as_deref());
        write_stdout_line(&render_json(value, pretty)?)
    } else {
        human()
    }
}

/// Emits `value` via [`emit_result`] in JSON mode, or prints the single line returned
/// by `human`, returning `Ok(EXIT_OK)`.
pub fn emit_json_or<T: Serialize>(
    json_mode: bool,
    value: &T,
    human: impl FnOnce() -> String,
) -> Result<i32, CliError> {
    emit_result(json_mode, value, || write_stdout_line(&human()))?;
    Ok(EXIT_OK)
}

/// Validates and converts an optional `--timeout-ms` CLI flag into a [`Duration`].
pub fn resolve_timeout_ms(timeout_ms: Option<u64>) -> Result<Option<Duration>, CliError> {
    match timeout_ms {
        None => Ok(None),
        Some(0) => Err(CliError::usage(
            "--timeout-ms must be a positive number of milliseconds",
        )),
        Some(ms) if ms > MAX_RPC_TIMEOUT_MS => Err(CliError::usage(format!(
            "--timeout-ms must be <= {MAX_RPC_TIMEOUT_MS}, got {ms}"
        ))),
        Some(ms) => Ok(Some(Duration::from_millis(ms))),
    }
}

/// Validates that an explicit socket path override flag is neither empty nor whitespace-only.
pub fn validate_socket_override(flag: &str, value: Option<&Path>) -> Result<(), CliError> {
    if let Some(path) = value
        && (path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()))
    {
        return Err(CliError::usage(format!("{flag} must not be empty")));
    }
    Ok(())
}

fn strip_program_prefix<'a>(program: &str, message: &'a str) -> &'a str {
    let mut clean = message;
    while let Some(rest) = clean
        .strip_prefix(program)
        .and_then(|s| s.strip_prefix(": "))
    {
        clean = rest;
    }
    if clean.is_empty() {
        "runtime failure"
    } else {
        clean
    }
}

/// Formats and emits a [`CliError`] (stderr always; structured JSON envelope on stdout for
/// runtime errors when `json_mode` is true) and returns the process exit code.
pub fn emit_cli_error(program: &str, err: &CliError, json_mode: bool) -> i32 {
    match err {
        CliError::BrokenPipe => EXIT_OK,
        CliError::Usage(message) => {
            let clean = strip_program_prefix(program, message);
            let _ = writeln!(io::stderr().lock(), "{program}: {clean}");
            EXIT_USAGE_OR_ERROR
        }
        CliError::Runtime {
            message,
            code,
            exit_code,
        } => {
            let clean = strip_program_prefix(program, message);
            if json_mode {
                let mut obj = Map::from_iter([
                    ("error".into(), json!(clean)),
                    ("exit".into(), json!(exit_code)),
                ]);
                if let Some(c) = code {
                    obj.insert("code".into(), json!(c));
                }
                if let Ok(encoded) = serde_json::to_string(&Value::Object(obj)) {
                    let _ = writeln!(io::stdout().lock(), "{encoded}");
                }
            }
            let _ = writeln!(io::stderr().lock(), "{program}: {clean}");
            *exit_code
        }
    }
}

/// Compact read-only accessor over a [`serde_json::Value`] for CLI human formatters.
#[derive(Debug, Clone, Copy)]
pub struct JsonView<'a>(pub &'a Value);

impl<'a> JsonView<'a> {
    pub fn str(self, key: &str, default: &'a str) -> &'a str {
        self.0.get(key).and_then(Value::as_str).unwrap_or(default)
    }

    pub fn ptr_str(self, ptr: &str, default: &'a str) -> &'a str {
        self.0
            .pointer(ptr)
            .and_then(Value::as_str)
            .unwrap_or(default)
    }

    pub fn u64(self, key: &str) -> u64 {
        self.0.get(key).and_then(Value::as_u64).unwrap_or(0)
    }

    pub fn i64(self, key: &str) -> i64 {
        self.0.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    pub fn bool(self, key: &str, default: bool) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn arr(self, key: &str) -> &'a [Value] {
        self.0
            .get(key)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    pub fn arr_len(self, key: &str) -> usize {
        self.arr(key).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_json_requires_an_explicit_one() {
        for (setting, expected) in [
            (Some("1"), true),
            (Some("0"), false),
            (Some("false"), false),
            (None, false),
        ] {
            assert_eq!(pretty_json_enabled(setting.map(OsStr::new)), expected);
        }
    }

    #[test]
    fn cli_json_formats_preserve_the_same_payload() -> Result<(), CliError> {
        let payload = json!({"nested": {"text": "line one\nline two", "flag": false}});
        let compact = render_json(&payload, false)?;
        let pretty = render_json(&payload, true)?;

        assert_eq!(compact.lines().count(), 1);
        assert!(pretty.lines().count() > 1);
        for rendered in [compact, pretty] {
            assert_eq!(
                serde_json::from_str::<Value>(&rendered).ok(),
                Some(payload.clone())
            );
        }
        Ok(())
    }

    #[test]
    fn cli_helpers_validate_timeouts_sockets_prefixes_and_json_views() {
        assert_eq!(
            strip_program_prefix("foreman", "foreman: foreman: boom"),
            "boom"
        );
        assert_eq!(strip_program_prefix("pair", "pair: "), "runtime failure");
        assert_eq!(strip_program_prefix("pair", "other: msg"), "other: msg");

        assert_eq!(resolve_timeout_ms(None).unwrap(), None);
        assert_eq!(
            resolve_timeout_ms(Some(500)).unwrap(),
            Some(Duration::from_millis(500))
        );
        assert!(matches!(
            resolve_timeout_ms(Some(0)),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            resolve_timeout_ms(Some(MAX_RPC_TIMEOUT_MS + 1)),
            Err(CliError::Usage(_))
        ));

        assert!(validate_socket_override("--socket", None).is_ok());
        assert!(validate_socket_override("--socket", Some(Path::new("/tmp/a.sock"))).is_ok());
        for bad in ["", "   "] {
            assert!(matches!(
                validate_socket_override("--socket", Some(Path::new(bad))),
                Err(CliError::Usage(msg)) if msg == "--socket must not be empty"
            ));
        }

        let payload = json!({
            "name": "ok",
            "count": 7,
            "cursor": -3,
            "dry_run": true,
            "nested": {"id": "n-1"},
            "items": [1, 2, 3],
        });
        let v = JsonView(&payload);
        assert_eq!(v.str("name", "?"), "ok");
        assert_eq!(v.str("missing", "?"), "?");
        assert_eq!(v.ptr_str("/nested/id", "?"), "n-1");
        assert_eq!(v.ptr_str("/nested/none", "-"), "-");
        assert_eq!(v.u64("count"), 7);
        assert_eq!(v.i64("cursor"), -3);
        assert!(v.bool("dry_run", false));
        assert!(!v.bool("missing_bool", false));
        assert_eq!(v.arr_len("items"), 3);
        assert_eq!(v.arr_len("missing_arr"), 0);
    }
}
