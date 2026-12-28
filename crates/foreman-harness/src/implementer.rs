use std::collections::BTreeMap;

use foreman_host_config::hosts::{
    CLAUDE_BASE_URL_ENV, CLAUDE_MODEL_ENV, CLAUDE_TOKEN_ENV, OpenRouterFallback,
};
use foreman_host_config::providers::{ProviderAuthMode, ProviderConfig};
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

/// A Claude Code launch on an Anthropic-compatible provider.
#[derive(Debug, Clone, Copy)]
pub struct ClaudeProviderRoute<'a> {
    pub provider: &'a ProviderConfig,
    pub model: &'a str,
    pub context_window_tokens: Option<u64>,
    pub auto_compact_window_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

impl<'a> ClaudeProviderRoute<'a> {
    /// The key to read from the lane's `model-env.json` and the variable that receives its value.
    pub fn credential_env(&self) -> (&'a str, &'static str) {
        let (target, _) = self.auth_env();
        (&self.provider.credential_key, target)
    }

    /// Non-secret variables for the route. The unused auth variable is blank so that Claude Code
    /// cannot fall back to another login.
    pub fn env(&self) -> BTreeMap<String, String> {
        let (_, unused_auth) = self.auth_env();
        let tokens = [
            (CLAUDE_TOKEN_ENV.context_window, self.context_window_tokens),
            (
                CLAUDE_TOKEN_ENV.auto_compact_window,
                self.auto_compact_window_tokens,
            ),
            (CLAUDE_TOKEN_ENV.max_output, self.max_output_tokens),
        ];
        let mut env = BTreeMap::from([
            (
                CLAUDE_BASE_URL_ENV.to_owned(),
                self.provider.base_url.clone(),
            ),
            (unused_auth.to_owned(), String::new()),
        ]);
        if self.provider.disable_tool_search {
            env.insert("ENABLE_TOOL_SEARCH".to_owned(), "false".to_owned());
        }
        env.extend(
            CLAUDE_MODEL_ENV
                .iter()
                .map(|&key| (key.to_owned(), self.model.to_owned())),
        );
        env.extend(
            tokens
                .into_iter()
                .filter_map(|(key, tokens)| Some((key.to_owned(), tokens?.to_string()))),
        );
        env
    }

    const fn auth_env(&self) -> (&'static str, &'static str) {
        match self.provider.auth_mode {
            ProviderAuthMode::Bearer => ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"),
            ProviderAuthMode::ApiKey => ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"),
        }
    }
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
