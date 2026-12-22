//! Harness identifiers and validation shared across the Foreman wire protocol.

use serde::{Deserialize, Serialize};

/// Model and effort settings formerly accepted from ordinary Pair config layers.
pub const PAIR_ROLE_KEYS: &[&str] = &[
    "implementer_model",
    "implementer_effort",
    "designer_model",
    "designer_effort",
    "reviewer_model",
    "reviewer_effort",
];

/// Canonical Foreman / Pair harness identifier.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    strum::IntoStaticStr,
    strum::EnumString,
    strum::Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(
    serialize_all = "lowercase",
    parse_err_ty = crate::types::ParseEnumError,
    parse_err_fn = crate::types::ParseEnumError::for_type::<Self>,
)]
pub enum HarnessKind {
    Claude,
    Codex,
    Agy,
}

impl HarnessKind {
    /// All supported harnesses in canonical order.
    pub const ALL: &'static [Self] = &[Self::Claude, Self::Codex, Self::Agy];

    /// Canonical lowercase CLI/config identifier (`"claude"`, `"codex"`, `"agy"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// Human-readable display name.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
        }
    }
}

/// Allowlisted AI provider credential environment variables accepted by `foreman-brokerd`
/// and forwarded into isolated AI CLI subprocesses (`claude`, `codex`, `agy`).
pub const ALLOWED_AI_CREDENTIAL_ENV: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Ambient variables inherited by isolated AI backends. Callers set `HOME` explicitly.
pub const ALLOWED_BASE_ENV: &[&str] = &["PATH", "LANG", "LC_ALL", "TMPDIR", "TERM"];

/// Credential prefixes excluded from isolated AI backend environments.
pub const FORBIDDEN_PREFIXES: &[&str] = &[
    "GH_",
    "GITHUB_",
    "PAIR_APP_",
    "PAIR_LAUNCHER_",
    "PAIR_QA_",
    "FOREMAN_LANE_CAP",
    "XDG_CONFIG_HOME",
    "LD_",
    "DYLD_",
];

pub const CLAUDE_SUBPROCESS_ENV_SCRUB_KEY: &str = "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB";
pub const CLAUDE_CODE_TMPDIR_ENV: &str = "CLAUDE_CODE_TMPDIR";

pub fn is_forbidden_env_key(key: &str, forbidden_prefixes: &[&str]) -> bool {
    let upper = key.to_ascii_uppercase();
    forbidden_prefixes.iter().any(|p| upper.starts_with(p))
}

/// Maximum byte length accepted for opaque AI harness session/thread identifiers.
pub const MAX_SESSION_ID_BYTES: usize = 128;

/// Validates an opaque AI harness session, thread, or conversation identifier to prevent CLI
/// option injection and path traversal (alphanumeric leading byte, no `..`, bounded length,
/// strict `[A-Za-z0-9._:-]+` alphabet).
pub fn is_valid_session_id(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= MAX_SESSION_ID_BYTES
        && sid.as_bytes()[0].is_ascii_alphanumeric()
        && !sid.contains("..")
        && sid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_kind_serde_and_parse_enum_error_roundtrip() {
        for (kind, raw, display) in [
            (HarnessKind::Claude, "claude", "Claude"),
            (HarnessKind::Codex, "codex", "Codex"),
            (HarnessKind::Agy, "agy", "Antigravity"),
        ] {
            assert_eq!(kind.as_str(), raw);
            assert_eq!(kind.to_string(), raw);
            assert_eq!(kind.display_name(), display);
            assert_eq!(raw.parse::<HarnessKind>().unwrap(), kind);
            let encoded = serde_json::to_string(&kind).unwrap();
            assert_eq!(encoded, format!("\"{raw}\""));
            assert_eq!(serde_json::from_str::<HarnessKind>(&encoded).unwrap(), kind);
        }
        let err: crate::types::ParseEnumError = "bogus".parse::<HarnessKind>().unwrap_err();
        assert!(err.to_string().contains("HarnessKind"));
    }
}
