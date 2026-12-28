#![forbid(unsafe_code)]

mod agy;
mod drivers;
mod env;
mod implementer;
mod parse;
mod stream;

#[cfg(test)]
mod tests;

pub use agy::build_agy_readonly_settings;
pub use drivers::{AgyDriver, ClaudeDriver, CodexDriver, driver_for};
pub use env::{
    AmbientLaneEnv, CLAUDE_CODE_TMPDIR_ENV, FOREMAN_RESULT_ENV, NativeLaneEnvPaths,
    PAIR_LAUNCHER_ENV, build_implementer_env,
};
pub use implementer::{
    AGY_SEATBELT_SETTINGS_JSON, ClaudeProviderRoute, ImplementerLaunch,
    build_implementer_invocation, encode_agy_stream_json_prompt,
};
pub use parse::{CapturedOutput, FromObject, StructuredOutput};
pub use stream::{
    ClaudeProviderFailure, ThreadIdStreamScanner, UsageTally, claude_provider_failure,
    ended_not_logged_in, parse_stream_thread_id_line,
};

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use foreman_host_config::hosts::host_descriptor;
use foreman_protocol::HarnessKind;
use secrecy::SecretString;
use serde_json::Value;

#[derive(Clone, Copy)]
pub enum ReadonlyTools<'a> {
    Review { git_commands: &'a [&'a str] },
    Vision { images: &'a [&'a str] },
}

pub struct ReadonlyRequest<'a> {
    pub workspace_dir: &'a Path,
    pub home: &'a Path,
    pub credential_env: &'a HashMap<String, SecretString>,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub command: Option<&'a Path>,
    pub resume_session_id: Option<&'a str>,
    pub tools: ReadonlyTools<'a>,
    pub schema_json: &'a str,
    pub schema_file: &'a Path,
    pub result_file: Option<&'a Path>,
}

pub trait HarnessDriver: Send + Sync {
    fn kind(&self) -> HarnessKind;

    fn default_program(&self) -> &'static str {
        host_descriptor(self.kind()).cli_binary
    }

    /// Model identity known at launch when the primary model argument determines it.
    fn resolved_primary_model<'a>(&self, model: &'a str) -> Option<&'a str> {
        Some(model)
    }

    fn supports_result_file(&self) -> bool {
        false
    }

    fn build_scrubbed_env(
        &self,
        ambient: &HashMap<String, String>,
        home: &Path,
        credentials: &HashMap<String, SecretString>,
    ) -> BTreeMap<String, SecretString> {
        env::build(self, ambient, home, credentials)
    }

    fn scrub_headless_env(&self, _env: &mut BTreeMap<String, SecretString>) {}

    /// Use [`Self::build_implementer_invocation`] for launch validation and optional stdin.
    fn build_implementer_argv(&self, request: &ImplementerLaunch<'_>) -> Vec<String>;

    fn build_implementer_invocation(
        &self,
        request: &ImplementerLaunch<'_>,
    ) -> Result<(Vec<String>, Option<Vec<u8>>), String> {
        Ok((self.build_implementer_argv(request), None))
    }

    fn extract_thread_id(&self, line: &str) -> Option<String> {
        self.extract_thread_id_from_event(&stream::ndjson_event(line)?)
    }

    fn extract_thread_id_from_event(&self, event: &Value) -> Option<String>;

    /// Adds what a stdout event reports about tokens and compaction to `tally`.
    fn observe_usage(&self, event: &Value, tally: &mut UsageTally);

    /// Whether a stdout line that starts with `prefix` is an event without usage or compaction.
    fn is_usage_free(&self, _prefix: &[u8]) -> bool {
        false
    }

    fn detect_login_failure(&self, line: &str) -> bool;

    fn ended_not_logged_in(&self, _stdout: &[u8], stderr: &[u8]) -> bool {
        stream::output_lines(stderr)
            .any(|line| self.detect_login_failure(&String::from_utf8_lossy(line)))
    }

    fn build_readonly_invocation(
        &self,
        request: &ReadonlyRequest<'_>,
    ) -> Result<(PathBuf, Vec<String>), String>;

    fn encode_stdin(&self, prompt: &str) -> Vec<u8> {
        prompt.as_bytes().to_vec()
    }

    fn parse_structured_output(
        &self,
        output: CapturedOutput<'_>,
    ) -> Result<StructuredOutput, String>;

    /// Supplies exact credentials for drivers that redact captured diagnostics before clipping them.
    fn parse_structured_output_with_secrets(
        &self,
        output: CapturedOutput<'_>,
        _known: &[&str],
    ) -> Result<StructuredOutput, String> {
        self.parse_structured_output(output)
    }
}
