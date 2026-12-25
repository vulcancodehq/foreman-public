use foreman_host_config::hosts::OpenRouterFallback;
use foreman_protocol::HarnessKind;

use crate::{AgyDriver, driver_for};

/// macOS forbids nesting Antigravity's terminal sandbox inside the lane's Seatbelt profile.
pub const AGY_SEATBELT_SETTINGS_JSON: &str = r#"{"enableTerminalSandbox":false}"#;

pub struct ImplementerLaunch<'a> {
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub resume_session_id: Option<&'a str>,
    pub prompt: &'a str,
    /// OpenRouter wiring for a routed fallback, or `None` on the primary subscription route.
    pub openrouter: Option<&'a OpenRouterFallback>,
}

/// Encodes one Antigravity NDJSON user message and rejects empty or NUL-containing lane prompts.
pub fn encode_agy_stream_json_prompt(prompt: &str) -> Result<Vec<u8>, String> {
    AgyDriver.encode_lane_prompt(prompt)
}

/// Builds lane argv and optional stdin from a validated route, session ID and prompt.
pub fn build_implementer_invocation(
    harness: HarnessKind,
    launch: &ImplementerLaunch<'_>,
) -> Result<(Vec<String>, Option<Vec<u8>>), String> {
    driver_for(harness).build_implementer_invocation(launch)
}
