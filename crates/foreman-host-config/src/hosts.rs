use foreman_protocol::HarnessKind;

use crate::models::{
    AGY_CREDENTIAL_ENV, AGY_HEADLESS_RUNTIME_ENV, CLAUDE_CREDENTIAL_ENV, CODEX_CREDENTIAL_ENV,
    find_model,
};
pub use crate::roles::Role as RoleKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDescriptor {
    pub kind: HarnessKind,
    pub id: &'static str,
    pub display_name: &'static str,
    pub skill_prefix: &'static str,
    pub skill_install_dir_rel: &'static str,
    pub skill_discovery: SkillDiscovery,
    pub config_file_rel: &'static str,
    pub cli_binary: &'static str,
    pub state_subpaths: &'static [&'static [&'static str]],
    /// Cache root for versioned installs, or the plugin directory for an unversioned install.
    pub pair_plugin_rel: &'static str,
    pub plugin_discovery: PluginDiscovery,
    pub credential_env: &'static [&'static str],
    pub headless_runtime_env: &'static [(&'static str, &'static str)],
    pub openrouter: Option<OpenRouterFallback>,
    pub supported_roles: &'static [RoleKind],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillDiscovery {
    pub local_dir_rel: &'static str,
    /// Home-relative skill directories and route kinds in lookup order.
    pub user_dirs: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginDiscovery {
    pub source: &'static str,
    pub manifest_rels: &'static [&'static str],
    pub layout: PluginLayout,
    pub list_args: &'static [&'static str],
    pub entries_key: Option<&'static str>,
    pub installed_key: Option<&'static str>,
    pub pair_identity: (&'static str, &'static str),
    pub install_location: PluginInstallLocation,
    pub marketplace: Option<MarketplaceListing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLayout {
    IndexedJson { installed_index_rel: &'static str },
    VersionedTomlCache,
    JsonDirectory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginInstallLocation {
    PathField(&'static str),
    CachedVersionField(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketplaceListing {
    pub entries_key: Option<&'static str>,
    pub root_key: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenRouterFallback {
    pub base_url: (&'static str, &'static str),
    pub credential_env: (&'static str, &'static str),
    pub fixed_env: &'static [(&'static str, &'static str)],
    pub model_env_keys: &'static [&'static str],
    pub token_env: Option<OpenRouterTokenEnv>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenRouterTokenEnv {
    pub context_window: &'static str,
    pub auto_compact_window: &'static str,
    pub max_output: &'static str,
}

pub const OPENROUTER_KEY_ENV: &str = "OPENROUTER_API_KEY";
pub const CLAUDE_BASE_URL_ENV: &str = "ANTHROPIC_BASE_URL";
pub const CLAUDE_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api";
/// Tier and subagent variables that pin every Claude Code request to one provider model.
pub const CLAUDE_MODEL_ENV: &[&str] = &[
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];
pub const CLAUDE_TOKEN_ENV: OpenRouterTokenEnv = OpenRouterTokenEnv {
    context_window: "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    auto_compact_window: "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    max_output: "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
};
pub const PAIR_MARKETPLACE: &str = "vulcancode-local";
pub const PAIR_PLUGIN_ID: &str = "pair@vulcancode-local";
pub const SHARED_SKILLS_DIR_REL: &str = ".agents/skills";
const SHARED_USER_SKILLS: (&str, &str) = (SHARED_SKILLS_DIR_REL, "user-skill");
const CLAUDE_SKILLS_DIR_REL: &str = ".claude/skills";
const AGY_SKILLS_DIR_REL: &str = ".gemini/config/skills";

const CLAUDE: HostDescriptor = HostDescriptor {
    kind: HarnessKind::Claude,
    id: HarnessKind::Claude.as_str(),
    display_name: HarnessKind::Claude.display_name(),
    skill_prefix: "/",
    skill_install_dir_rel: CLAUDE_SKILLS_DIR_REL,
    skill_discovery: SkillDiscovery {
        local_dir_rel: CLAUDE_SKILLS_DIR_REL,
        user_dirs: &[(CLAUDE_SKILLS_DIR_REL, "claude-skill")],
    },
    config_file_rel: ".claude/settings.json",
    cli_binary: "claude",
    state_subpaths: &[&[".claude"]],
    pair_plugin_rel: ".claude/plugins/cache/vulcancode-local/pair",
    plugin_discovery: PluginDiscovery {
        source: "claude-plugin",
        manifest_rels: &[".claude-plugin/plugin.json"],
        layout: PluginLayout::IndexedJson {
            installed_index_rel: ".claude/plugins/installed_plugins.json",
        },
        list_args: &["plugin", "list", "--json"],
        entries_key: None,
        installed_key: None,
        pair_identity: ("id", PAIR_PLUGIN_ID),
        install_location: PluginInstallLocation::PathField("installPath"),
        marketplace: Some(MarketplaceListing {
            entries_key: None,
            root_key: "installLocation",
        }),
    },
    credential_env: CLAUDE_CREDENTIAL_ENV,
    headless_runtime_env: &[],
    openrouter: Some(OpenRouterFallback {
        base_url: (CLAUDE_BASE_URL_ENV, CLAUDE_OPENROUTER_BASE_URL),
        credential_env: (OPENROUTER_KEY_ENV, "ANTHROPIC_AUTH_TOKEN"),
        fixed_env: &[("ANTHROPIC_API_KEY", ""), ("ENABLE_TOOL_SEARCH", "false")],
        model_env_keys: CLAUDE_MODEL_ENV,
        token_env: Some(CLAUDE_TOKEN_ENV),
    }),
    supported_roles: &RoleKind::ALL,
};

const CODEX: HostDescriptor = HostDescriptor {
    kind: HarnessKind::Codex,
    id: HarnessKind::Codex.as_str(),
    display_name: HarnessKind::Codex.display_name(),
    skill_prefix: "$",
    skill_install_dir_rel: SHARED_SKILLS_DIR_REL,
    skill_discovery: SkillDiscovery {
        local_dir_rel: SHARED_SKILLS_DIR_REL,
        user_dirs: &[SHARED_USER_SKILLS, (".codex/skills", "codex-skill")],
    },
    config_file_rel: ".codex/config.toml",
    cli_binary: "codex",
    state_subpaths: &[&[".codex"]],
    pair_plugin_rel: ".codex/plugins/cache/vulcancode-local/pair",
    plugin_discovery: PluginDiscovery {
        source: "codex-plugin",
        manifest_rels: &[".codex-plugin/plugin.json"],
        layout: PluginLayout::VersionedTomlCache,
        // The --marketplace filter skips the wait for Codex's remote plugin catalog.
        list_args: &[
            "plugin",
            "list",
            "--marketplace",
            PAIR_MARKETPLACE,
            "--json",
        ],
        entries_key: Some("installed"),
        installed_key: Some("installed"),
        pair_identity: ("name", "pair"),
        install_location: PluginInstallLocation::CachedVersionField("version"),
        marketplace: Some(MarketplaceListing {
            entries_key: Some("marketplaces"),
            root_key: "root",
        }),
    },
    credential_env: CODEX_CREDENTIAL_ENV,
    headless_runtime_env: &[],
    openrouter: Some(OpenRouterFallback {
        base_url: ("OPENAI_BASE_URL", "https://openrouter.ai/api/v1"),
        credential_env: (OPENROUTER_KEY_ENV, "CODEX_API_KEY"),
        fixed_env: &[],
        model_env_keys: &[],
        token_env: None,
    }),
    supported_roles: &RoleKind::ALL,
};

const AGY: HostDescriptor = HostDescriptor {
    kind: HarnessKind::Agy,
    id: HarnessKind::Agy.as_str(),
    display_name: HarnessKind::Agy.display_name(),
    skill_prefix: "/",
    skill_install_dir_rel: AGY_SKILLS_DIR_REL,
    skill_discovery: SkillDiscovery {
        local_dir_rel: SHARED_SKILLS_DIR_REL,
        user_dirs: &[
            (AGY_SKILLS_DIR_REL, "agy-skill"),
            (".gemini/skills", "agy-skill"),
            SHARED_USER_SKILLS,
        ],
    },
    config_file_rel: ".gemini/config/config.json",
    cli_binary: "agy",
    state_subpaths: &[
        &[".gemini", "antigravity-cli"],
        &[".gemini", "config", "projects"],
    ],
    pair_plugin_rel: ".gemini/config/plugins/pair",
    plugin_discovery: PluginDiscovery {
        source: "agy-plugin",
        manifest_rels: &[
            "plugin.json",
            ".antigravity-plugin/plugin.json",
            ".gemini-plugin/plugin.json",
        ],
        layout: PluginLayout::JsonDirectory,
        list_args: &["plugin", "list", "--json"],
        entries_key: None,
        installed_key: None,
        pair_identity: ("name", "pair"),
        install_location: PluginInstallLocation::PathField("path"),
        marketplace: None,
    },
    credential_env: AGY_CREDENTIAL_ENV,
    headless_runtime_env: AGY_HEADLESS_RUNTIME_ENV,
    openrouter: None,
    supported_roles: &[
        RoleKind::Implementer,
        RoleKind::Designer,
        RoleKind::Reviewer,
        RoleKind::Drafter,
        RoleKind::Verifier,
    ],
};

pub const HOST_DESCRIPTORS: &[HostDescriptor] = &[CLAUDE, CODEX, AGY];

pub const fn host_descriptor(kind: HarnessKind) -> &'static HostDescriptor {
    match kind {
        HarnessKind::Claude => &CLAUDE,
        HarnessKind::Codex => &CODEX,
        HarnessKind::Agy => &AGY,
    }
}

/// Formats a validated refinement choice for the host's subagent tool.
pub fn subagent_model(model: &str, effort: Option<&str>) -> Option<String> {
    let entry = find_model(model)?;
    match (entry.harness, model) {
        (HarnessKind::Claude, "haiku" | "sonnet" | "opus" | "fable") | (HarnessKind::Codex, _) => {
            Some(model.to_owned())
        }
        (HarnessKind::Agy, _) => {
            let name = match model {
                "gemini-4-neon" => "Gemini Neon",
                "gemini-4-carbon" => "Gemini Carbon",
                "gemini-helium" => "Gemini Helium",
                _ => return None,
            };
            let effort = match effort.filter(|value| entry.supports_effort(value))? {
                "low" => "Low",
                "medium" => "Medium",
                "high" => "High",
                "xhigh" => "XHigh",
                _ => return None,
            };
            Some(format!("{name} ({effort})"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Component, Path};

    use super::*;

    #[test]
    fn host_descriptors_have_unique_ids_and_valid_paths() {
        assert_eq!(HOST_DESCRIPTORS.len(), HarnessKind::ALL.len());
        let mut ids = BTreeSet::new();
        for host in HOST_DESCRIPTORS {
            assert!(ids.insert(host.id));
            assert_eq!(
                host_descriptor(host.id.parse::<HarnessKind>().unwrap()),
                host
            );
            assert_eq!(host.kind.as_str(), host.id);
            let plugin = host.plugin_discovery;
            for field in [
                host.display_name,
                host.skill_prefix,
                host.cli_binary,
                plugin.source,
                plugin.pair_identity.0,
                plugin.pair_identity.1,
            ] {
                assert!(!field.is_empty());
            }
            assert!(!host.supported_roles.is_empty());
            assert!(!plugin.list_args.is_empty());
            assert!(plugin.list_args.iter().all(|arg| !arg.is_empty()));
            assert!(!plugin.manifest_rels.is_empty());
            let installed_index_rel = match plugin.layout {
                PluginLayout::IndexedJson {
                    installed_index_rel,
                } => Some(installed_index_rel),
                _ => None,
            };
            for path in [
                host.config_file_rel,
                host.pair_plugin_rel,
                host.skill_install_dir_rel,
                host.skill_discovery.local_dir_rel,
            ]
            .into_iter()
            .chain(plugin.manifest_rels.iter().copied())
            .chain(installed_index_rel)
            .chain(host.skill_discovery.user_dirs.iter().map(|&(rel, _)| rel))
            {
                assert!(!path.is_empty());
                assert!(
                    Path::new(path)
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                );
            }
            assert!(!host.state_subpaths.is_empty());
            for path in host.state_subpaths {
                assert!(!path.is_empty());
                for segment in *path {
                    let mut components = Path::new(segment).components();
                    assert!(matches!(components.next(), Some(Component::Normal(_))));
                    assert!(components.next().is_none());
                }
            }
        }
        assert!(
            HarnessKind::ALL
                .iter()
                .all(|&kind| ids.contains(kind.as_str()))
        );
    }

    #[test]
    fn host_credentials_partition_the_protocol_allowlist() {
        let keys: Vec<_> = HOST_DESCRIPTORS
            .iter()
            .flat_map(|host| host.credential_env.iter().copied())
            .collect();
        assert_eq!(keys, foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV);
        assert_eq!(
            keys.iter().copied().collect::<BTreeSet<_>>().len(),
            keys.len()
        );
    }
}
