//! Canonical model catalogue and effort compatibility for Foreman and Pair.

use foreman_protocol::HarnessKind;
use thiserror::Error;

/// All reasoning effort levels recognized across all harnesses.
pub const ALL_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
pub const CODEX_EFFORTS: &[&str] = ALL_EFFORTS;
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const AGY_NEON_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const AGY_CARBON_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const NO_EFFORTS: &[&str] = &[];

pub const CLAUDE_CREDENTIAL_ENV: &[&str] = &["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"];
pub const CODEX_CREDENTIAL_ENV: &[&str] = &["OPENAI_API_KEY", "CODEX_API_KEY"];
pub const AGY_CREDENTIAL_ENV: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Non-secret runtime flags injected whenever Foreman daemons spawn `agy` under
/// isolated headless OS accounts (`foreman-reviewer`, `foreman-lane`).
pub const AGY_HEADLESS_RUNTIME_ENV: &[(&str, &str)] = &[
    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
    ("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),
];

/// Maximum effort values accepted for unlisted models in `implementer.fallbacks`.
pub const fn fallback_efforts(harness: HarnessKind) -> &'static [&'static str] {
    match harness {
        HarnessKind::Claude => CLAUDE_EFFORTS,
        HarnessKind::Codex => CODEX_EFFORTS,
        HarnessKind::Agy => AGY_NEON_EFFORTS,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogueModel {
    pub id: &'static str,
    pub harness: HarnessKind,
    pub display: &'static str,
    pub efforts: &'static [&'static str],
    pub designer_allowed: bool,
}

impl CatalogueModel {
    pub fn supports_effort(&self, effort: &str) -> bool {
        self.efforts.contains(&effort)
    }
}

/// Canonical catalogue shared across Pair schemas, `pair-cli`, `foremand`, and `foreman-reviewerd`.
pub const MODEL_CATALOGUE: &[CatalogueModel] = &[
    CatalogueModel {
        id: "haiku",
        harness: HarnessKind::Claude,
        display: "Haiku",
        efforts: NO_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "sonnet",
        harness: HarnessKind::Claude,
        display: "Sonnet",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "opus",
        harness: HarnessKind::Claude,
        display: "Opus",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "fable",
        harness: HarnessKind::Claude,
        display: "Fable",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "claude-fable-5-2",
        harness: HarnessKind::Claude,
        display: "Fable-5.2",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: false,
    },
    CatalogueModel {
        id: "gpt-6.2-sol",
        harness: HarnessKind::Codex,
        display: "GPT-6.2-Sol",
        efforts: CODEX_EFFORTS,
        designer_allowed: false,
    },
    CatalogueModel {
        id: "gpt-6.2-astra",
        harness: HarnessKind::Codex,
        display: "GPT-6.2-Astra",
        efforts: CODEX_EFFORTS,
        designer_allowed: false,
    },
    CatalogueModel {
        id: "gpt-6.3-astra",
        harness: HarnessKind::Codex,
        display: "GPT-6.3-Astra",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-6-astra",
        harness: HarnessKind::Codex,
        display: "GPT-6-Astra",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-6-sol",
        harness: HarnessKind::Codex,
        display: "GPT-6-Sol",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-6.1-sol",
        harness: HarnessKind::Codex,
        display: "GPT-6.1-Sol",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-6-luna",
        harness: HarnessKind::Codex,
        display: "GPT-6-Luna",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-5.6-sol",
        harness: HarnessKind::Codex,
        display: "GPT-5.6-Sol",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-5.6-terra",
        harness: HarnessKind::Codex,
        display: "GPT-5.6-Terra",
        efforts: CODEX_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gpt-5.6-luna",
        harness: HarnessKind::Codex,
        display: "GPT-5.6-Luna",
        efforts: CLAUDE_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gemini-4-neon",
        harness: HarnessKind::Agy,
        display: "Gemini 4 Neon",
        efforts: AGY_NEON_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gemini-4-carbon",
        harness: HarnessKind::Agy,
        display: "Gemini 4 Carbon",
        efforts: AGY_CARBON_EFFORTS,
        designer_allowed: true,
    },
    CatalogueModel {
        id: "gemini-helium",
        harness: HarnessKind::Agy,
        display: "Gemini Helium",
        efforts: AGY_NEON_EFFORTS,
        designer_allowed: true,
    },
];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelValidationError {
    #[error("model identifier must contain a non-whitespace character")]
    EmptyModel,
    #[error("unsupported model {model:?}")]
    UnknownModel { model: String },
    #[error("model {model:?} is not supported for designer_model")]
    NotAllowedForDesigner { model: String },
    #[error("effort {effort:?} is not supported for model {model:?}")]
    UnsupportedEffort {
        model: String,
        effort: String,
        supported: &'static [&'static str],
    },
    #[error("model {model:?} embeds effort {embedded:?}, which conflicts with effort {explicit:?}")]
    ConflictingEffort {
        model: String,
        embedded: String,
        explicit: String,
    },
    #[error("model {model:?} belongs to harness {actual}, expected {expected}")]
    HarnessMismatch {
        model: String,
        expected: HarnessKind,
        actual: HarnessKind,
    },
}

/// Exact lookup by catalogue model ID.
pub fn find_model(id: &str) -> Option<&'static CatalogueModel> {
    MODEL_CATALOGUE.iter().find(|entry| entry.id == id)
}

struct PrefixMatch<'a> {
    exact: bool,
    prefix_len: usize,
    tail: &'a str,
}

fn match_model_prefix<'a>(entry: &CatalogueModel, model: &'a str) -> Option<PrefixMatch<'a>> {
    if model == entry.id {
        return Some(PrefixMatch {
            exact: true,
            prefix_len: entry.id.len(),
            tail: "",
        });
    }
    if let Some(tail) = model
        .strip_prefix(entry.id)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|tail| !tail.is_empty())
    {
        return Some(PrefixMatch {
            exact: false,
            prefix_len: entry.id.len(),
            tail,
        });
    }
    if entry.harness == HarnessKind::Claude
        && !entry.id.starts_with("claude-")
        && let Some(after_claude) = model.strip_prefix("claude-")
    {
        if after_claude == entry.id {
            return Some(PrefixMatch {
                exact: true,
                prefix_len: "claude-".len() + entry.id.len(),
                tail: "",
            });
        }
        if let Some(tail) = after_claude
            .strip_prefix(entry.id)
            .and_then(|rest| rest.strip_prefix('-'))
            .filter(|tail| !tail.is_empty())
        {
            return Some(PrefixMatch {
                exact: false,
                prefix_len: "claude-".len() + entry.id.len(),
                tail,
            });
        }
    }
    None
}

/// Returns whether `model` matches `entry` by exact ID, `<id>-<suffix>`, or
/// (for non-prefixed Claude aliases) `claude-<id>` / `claude-<id>-<suffix>`.
pub fn matches_model_prefix(entry: &CatalogueModel, model: &str) -> bool {
    match_model_prefix(entry, model).is_some()
}

fn find_best_prefix_match(model: &str) -> Option<(&'static CatalogueModel, PrefixMatch<'_>)> {
    let mut best: Option<(&'static CatalogueModel, PrefixMatch<'_>)> = None;
    for entry in MODEL_CATALOGUE {
        let Some(matched) = match_model_prefix(entry, model) else {
            continue;
        };
        let rank = (matched.exact, matched.prefix_len);
        let replace = best
            .as_ref()
            .is_none_or(|(_, cur)| rank > (cur.exact, cur.prefix_len));
        if replace {
            best = Some((entry, matched));
        }
    }
    best
}

/// Resolves the most specific catalogue model matching `model` by exact ID
/// or versioned/effort-suffixed prefix (deterministic first-match tie-breaking).
pub fn find_model_by_prefix(model: &str) -> Option<&'static CatalogueModel> {
    find_best_prefix_match(model).map(|(entry, _)| entry)
}

/// The line that names the reviewer model and effort at the end of a posted review.
pub fn reviewer_attribution(model: &str, effort: &str) -> String {
    let display = find_model_by_prefix(model).map_or(model, |entry| entry.display);
    format!("Review performed by {display}, effort {effort}")
}

/// Returns whether `effort` is any known reasoning effort level.
pub fn is_valid_effort(effort: &str) -> bool {
    ALL_EFFORTS.contains(&effort)
}

/// Validates that `model_id` exists in [`MODEL_CATALOGUE`] and is permitted for `designer_model`.
pub fn validate_designer_model(
    model_id: &str,
) -> Result<&'static CatalogueModel, ModelValidationError> {
    let entry = find_model(model_id).ok_or_else(|| ModelValidationError::UnknownModel {
        model: model_id.to_owned(),
    })?;
    if !entry.designer_allowed {
        return Err(ModelValidationError::NotAllowedForDesigner {
            model: model_id.to_owned(),
        });
    }
    Ok(entry)
}

/// Validates that `model_id` exists in [`MODEL_CATALOGUE`] and supports `effort`.
pub fn validate_model_effort(
    model_id: &str,
    effort: &str,
) -> Result<&'static CatalogueModel, ModelValidationError> {
    let entry = find_model(model_id).ok_or_else(|| ModelValidationError::UnknownModel {
        model: model_id.to_owned(),
    })?;
    if !entry.supports_effort(effort) {
        return Err(ModelValidationError::UnsupportedEffort {
            model: model_id.to_owned(),
            effort: effort.to_owned(),
            supported: entry.efforts,
        });
    }
    Ok(entry)
}

/// Validates `model` and optional `effort` for `harness`:
/// - rejects empty/whitespace-only `model`;
/// - when `model` matches a catalogue entry (by exact ID or prefix), verifies `entry.harness == harness`,
///   enforces any embedded `-<effort>` suffix against `entry.efforts`, rejects explicit `effort` values
///   that conflict with an embedded suffix, and validates explicit `effort` against `entry.efforts`;
/// - for unlisted custom backend model slugs, validates explicit `effort` against
///   [`fallback_efforts`].
pub fn validate_harness_model_effort(
    harness: HarnessKind,
    model: &str,
    effort: Option<&str>,
) -> Result<Option<&'static CatalogueModel>, ModelValidationError> {
    if model.trim().is_empty() {
        return Err(ModelValidationError::EmptyModel);
    }
    if let Some((entry, matched)) = find_best_prefix_match(model) {
        if entry.harness != harness {
            return Err(ModelValidationError::HarnessMismatch {
                model: model.to_owned(),
                expected: harness,
                actual: entry.harness,
            });
        }
        if !matched.tail.is_empty() && is_valid_effort(matched.tail) {
            if !entry.supports_effort(matched.tail) {
                return Err(ModelValidationError::UnsupportedEffort {
                    model: model.to_owned(),
                    effort: matched.tail.to_owned(),
                    supported: entry.efforts,
                });
            }
            if let Some(eff) = effort
                && eff != matched.tail
            {
                return Err(ModelValidationError::ConflictingEffort {
                    model: model.to_owned(),
                    embedded: matched.tail.to_owned(),
                    explicit: eff.to_owned(),
                });
            }
        }
        if let Some(eff) = effort
            && !entry.supports_effort(eff)
        {
            return Err(ModelValidationError::UnsupportedEffort {
                model: model.to_owned(),
                effort: eff.to_owned(),
                supported: entry.efforts,
            });
        }
        return Ok(Some(entry));
    }
    if let Some(eff) = effort
        && !fallback_efforts(harness).contains(&eff)
    {
        return Err(ModelValidationError::UnsupportedEffort {
            model: model.to_owned(),
            effort: eff.to_owned(),
            supported: fallback_efforts(harness),
        });
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_ids_are_unique_and_efforts_are_subsets_of_all_efforts() {
        let mut seen = std::collections::HashSet::new();
        for entry in MODEL_CATALOGUE {
            assert!(seen.insert(entry.id), "duplicate model id {}", entry.id);
            for effort in entry.efforts {
                assert!(
                    is_valid_effort(effort),
                    "unknown effort {effort:?} on {}",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn catalogue_models_and_efforts_match_verified_matrix() {
        struct ModelCase {
            id: &'static str,
            harness: HarnessKind,
            display: &'static str,
            designer_ok: bool,
            accepted: &'static [&'static str],
            rejected: &'static [&'static str],
        }

        let cases = [
            ModelCase {
                id: "gemini-4-neon",
                harness: HarnessKind::Agy,
                display: "Gemini 4 Neon",
                designer_ok: true,
                accepted: &["low", "medium", "high", "xhigh"],
                rejected: &["max", "ultra", "invalid"],
            },
            ModelCase {
                id: "gemini-4-carbon",
                harness: HarnessKind::Agy,
                display: "Gemini 4 Carbon",
                designer_ok: true,
                accepted: &["low", "medium", "high"],
                rejected: &["xhigh", "max", "ultra", "invalid"],
            },
            ModelCase {
                id: "gemini-helium",
                harness: HarnessKind::Agy,
                display: "Gemini Helium",
                designer_ok: true,
                accepted: &["low", "medium", "high", "xhigh"],
                rejected: &["max", "ultra", "invalid"],
            },
            ModelCase {
                id: "haiku",
                harness: HarnessKind::Claude,
                display: "Haiku",
                designer_ok: true,
                accepted: &[],
                rejected: &["low", "medium", "high", "xhigh", "max", "ultra"],
            },
            ModelCase {
                id: "claude-fable-5-2",
                harness: HarnessKind::Claude,
                display: "Fable-5.2",
                designer_ok: false,
                accepted: &["low", "medium", "high", "xhigh", "max"],
                rejected: &["ultra"],
            },
            ModelCase {
                id: "gpt-6-luna",
                harness: HarnessKind::Codex,
                display: "GPT-6-Luna",
                designer_ok: true,
                accepted: &["low", "medium", "high", "xhigh", "max"],
                rejected: &["ultra"],
            },
            ModelCase {
                id: "gpt-6.3-astra",
                harness: HarnessKind::Codex,
                display: "GPT-6.3-Astra",
                designer_ok: true,
                accepted: &["low", "medium", "high", "xhigh", "max", "ultra"],
                rejected: &["turbo"],
            },
            ModelCase {
                id: "gpt-6.2-sol",
                harness: HarnessKind::Codex,
                display: "GPT-6.2-Sol",
                designer_ok: false,
                accepted: &["low", "medium", "high", "xhigh", "max", "ultra"],
                rejected: &["turbo"],
            },
        ];

        for case in cases {
            let entry = find_model(case.id).unwrap_or_else(|| panic!("missing model {}", case.id));
            assert_eq!(entry.harness, case.harness);
            assert_eq!(entry.display, case.display);
            assert_eq!(entry.designer_allowed, case.designer_ok);
            assert_eq!(validate_designer_model(case.id).is_ok(), case.designer_ok);
            for &eff in case.accepted {
                assert!(
                    validate_model_effort(case.id, eff).is_ok(),
                    "expected {} to accept {eff}",
                    case.id
                );
            }
            for &eff in case.rejected {
                assert!(
                    validate_model_effort(case.id, eff).is_err(),
                    "expected {} to reject {eff}",
                    case.id
                );
            }
        }
    }

    #[test]
    fn prefix_matching_prefers_most_specific_and_rejects_malformed_prefixes() {
        let cases = [
            ("gemini-4-neon", Some("gemini-4-neon")),
            ("gemini-4-neon-xhigh", Some("gemini-4-neon")),
            ("gemini-4-carbon-high", Some("gemini-4-carbon")),
            ("gemini-helium-high", Some("gemini-helium")),
            ("claude-haiku", Some("haiku")),
            ("claude-opus", Some("opus")),
            ("claude-sonnet-4-6", Some("sonnet")),
            ("claude-fable-5-2", Some("claude-fable-5-2")),
            ("claude-fable-5-2-20261201", Some("claude-fable-5-2")),
            ("gpt-6.2-sol-preview", Some("gpt-6.2-sol")),
            ("gpt-5.4", None),
            ("gemini-4-neon-", None),
            ("claude-opus-", None),
            ("claude-claude-fable-5-2-20261201", None),
            ("gemini-4-neonx", None),
            ("unknown-model", None),
        ];
        for (input, expected) in cases {
            assert_eq!(
                find_model_by_prefix(input).map(|e| e.id),
                expected,
                "input={input}"
            );
        }
    }

    #[test]
    fn harness_validation_enforces_cross_harness_embedded_suffix_and_blank_boundaries() {
        assert!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-neon", Some("xhigh")).is_ok()
        );
        assert!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-neon-xhigh", None).is_ok()
        );
        assert!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-neon-xhigh", Some("xhigh"))
                .is_ok()
        );
        assert!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-carbon", Some("high"))
                .is_ok()
        );
        assert!(
            validate_harness_model_effort(HarnessKind::Claude, "claude-opus-4-6", Some("high"))
                .is_ok()
        );
        assert!(validate_harness_model_effort(HarnessKind::Claude, "claude-haiku", None).is_ok());
        assert!(
            validate_harness_model_effort(HarnessKind::Codex, "gpt-5.4", Some("ultra")).is_ok()
        );
        assert!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-custom", Some("xhigh"))
                .is_ok()
        );

        for blank in ["", "   ", "\t\n"] {
            assert_eq!(
                validate_harness_model_effort(HarnessKind::Agy, blank, None),
                Err(ModelValidationError::EmptyModel)
            );
        }

        for (harness, model, effort) in [
            (HarnessKind::Agy, "gemini-4-carbon", Some("xhigh")),
            (HarnessKind::Agy, "gemini-4-carbon-xhigh", None),
            (HarnessKind::Agy, "gemini-4-carbon-xhigh", Some("high")),
            (HarnessKind::Agy, "gemini-4-neon-max", None),
            (HarnessKind::Agy, "gemini-4-neon-ultra", Some("xhigh")),
            (HarnessKind::Claude, "haiku-high", None),
            (HarnessKind::Claude, "claude-haiku", Some("high")),
            (HarnessKind::Agy, "gemini-4-custom", Some("max")),
        ] {
            assert!(
                matches!(
                    validate_harness_model_effort(harness, model, effort),
                    Err(ModelValidationError::UnsupportedEffort { .. })
                ),
                "expected UnsupportedEffort for ({harness}, {model:?}, {effort:?})"
            );
        }

        assert!(matches!(
            validate_harness_model_effort(HarnessKind::Agy, "gemini-4-neon-low", Some("xhigh")),
            Err(ModelValidationError::ConflictingEffort { .. })
        ));

        assert!(matches!(
            validate_harness_model_effort(HarnessKind::Claude, "gemini-4-neon", Some("high")),
            Err(ModelValidationError::HarnessMismatch {
                expected: HarnessKind::Claude,
                actual: HarnessKind::Agy,
                ..
            })
        ));
    }
}
