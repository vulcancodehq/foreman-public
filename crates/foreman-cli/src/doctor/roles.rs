use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use foreman_host_config::pair_config::{
    ConfigLayer, LeftoverRoleKey, PairConfigError, PairConfigLayers, read_system_config_readonly,
    read_user_config, resolve_pair_config,
};
use foreman_host_config::providers::{OPENROUTER_PROVIDER_ID, ProviderRegistry, ProvidersError};
use foreman_host_config::roles::{Role, RolesError, RolesFile};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CheckStatus, DoctorCheck, check};

pub(super) fn probe_providers_file(
    path: &Path,
    providers: &Result<ProviderRegistry, ProvidersError>,
) -> DoctorCheck {
    let (status, detail, remediation) = match providers {
        Err(err) => (
            CheckStatus::Fail,
            err.to_string(),
            Some(
                "Correct the reported problem. The file must be a regular root-owned file with mode 0644 in a root-owned directory. See docs/setup.md#providers-file".to_owned(),
            ),
        ),
        Ok(_) if path.symlink_metadata().is_err() => (
            CheckStatus::Pass,
            format!(
                "{} is absent, so only the built-in {OPENROUTER_PROVIDER_ID} provider exists",
                path.display()
            ),
            None,
        ),
        Ok(_) => (
            CheckStatus::Pass,
            format!("{} is trusted and valid", path.display()),
            None,
        ),
    };
    check("roles", "providers_file", status, detail, remediation)
}

/// Checks the role choices that the daemons need, without the QA role unless `visual_qa`, and
/// that `providers`, when readable, defines the provider of each implementer route. Warns about
/// routes without token limits, because the harness then assumes its own.
pub(super) fn probe_roles_file(
    path: &Path,
    roles: &Result<RolesFile, RolesError>,
    providers: Option<&ProviderRegistry>,
    visual_qa: bool,
) -> DoctorCheck {
    use CheckStatus::{Fail, Pass, Warn};
    let (status, detail) = match roles {
        Err(err @ RolesError::Missing { .. }) => (CheckStatus::Warn, err.to_string()),
        Err(err) => (CheckStatus::Fail, err.to_string()),
        Ok(file) => {
            let incomplete: Vec<_> = Role::DAEMON_ROLES
                .into_iter()
                .filter(|&role| visual_qa || role != Role::Qa)
                .filter(|&role| match role {
                    Role::Implementer => !has_valid_implementer(file),
                    _ => file.choice(role).is_err(),
                })
                .map(|role| role.to_string())
                .collect();
            let unknown = unknown_providers(file, providers);
            let failed = !unknown.is_empty();
            let problems: Vec<_> = [
                ("names providers missing from the providers file:", unknown),
                ("needs valid settings for", incomplete),
                ("leaves token limits unset for", unset_token_limits(file)),
            ]
            .into_iter()
            .filter(|(_, items)| !items.is_empty())
            .map(|(problem, items)| format!("{problem} {}", items.join(", ")))
            .collect();
            let path = path.display();
            if problems.is_empty() {
                (Pass, format!("{path} revision {}", file.revision))
            } else {
                let status = if failed { Fail } else { Warn };
                (status, format!("{path} {}", problems.join("; ")))
            }
        }
    };
    let remediation = (status != CheckStatus::Pass)
        .then(|| "Use foreman roles set. See docs/setup.md#roles-file".to_owned());
    check("roles", "roles_file", status, detail, remediation)
}

fn has_valid_implementer(file: &RolesFile) -> bool {
    file.implementer_provider_routes()
        .is_ok_and(|routes| match file.implementer_choices() {
            Ok(_) => true,
            Err(RolesError::Unset { .. }) => !routes.is_empty(),
            Err(_) => false,
        })
}

fn unknown_providers(file: &RolesFile, providers: Option<&ProviderRegistry>) -> Vec<String> {
    let (Some(providers), Ok(routes)) = (providers, file.implementer_provider_routes()) else {
        return Vec::new();
    };
    routes
        .into_iter()
        .filter(|(_, entry)| providers.get(&entry.provider).is_none())
        .map(|(route, entry)| format!("{} (route {route})", entry.provider))
        .collect()
}

fn unset_token_limits(file: &RolesFile) -> Vec<String> {
    file.implementer_provider_routes()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(route, entry)| {
            let limits = [
                "context_window_tokens",
                "auto_compact_window_tokens",
                "max_output_tokens",
            ];
            let entry = json!(entry);
            let unset = limits.into_iter().filter(|name| entry.get(name).is_none());
            let unset: Vec<_> = unset.collect();
            (!unset.is_empty()).then(|| format!("route {route} ({})", unset.join(", ")))
        })
        .collect()
}

/// The `model-env.json` keys that the host's provider routes need, or `None` without such routes.
pub(super) fn routed_credential_keys(
    roles: &Result<RolesFile, RolesError>,
    providers: Option<&ProviderRegistry>,
) -> Option<BTreeSet<String>> {
    let routes = roles.as_ref().ok()?.implementer_provider_routes().ok()?;
    (!routes.is_empty()).then(|| {
        routes
            .values()
            .filter_map(|entry| providers?.get(&entry.provider))
            .map(|provider| provider.credential_key.clone())
            .collect()
    })
}

fn reads_role_keys(check: &DoctorCheck) -> bool {
    check.status != CheckStatus::Skip
        && matches!(
            check.name.as_str(),
            "sidecar_reviewer" | "sidecar_qa_lane" | "sidecar_qa_founder"
        )
}

pub(super) fn probe_leftover_role_keys(
    system_path: &Path,
    user_path: Result<Option<PathBuf>, PairConfigError>,
    system_uid: u32,
    sidecars: &[(DoctorCheck, Option<Value>)],
) -> DoctorCheck {
    let mut keys = BTreeSet::new();
    let mut problems = Vec::new();
    let mut unavailable = Vec::new();
    for (check, ping) in sidecars.iter().filter(|(check, _)| reads_role_keys(check)) {
        let Some(ping) = ping else {
            unavailable.push(check.name.as_str());
            continue;
        };
        match Vec::<LeftoverRoleKey>::deserialize(&ping["leftover_role_keys"]) {
            Ok(leftovers) => keys.extend(leftovers),
            Err(_) => problems.push(format!("{} did not report leftover_role_keys", check.name)),
        }
    }

    let user_path = user_path.unwrap_or_else(|error| {
        problems.push(error.to_string());
        None
    });
    for (path, system) in
        std::iter::once((system_path, true)).chain(user_path.as_deref().map(|path| (path, false)))
    {
        let read = if system {
            read_system_config_readonly(path, system_uid)
        } else {
            read_user_config(path)
        };
        let resolved = read.and_then(|values| {
            let source = path.to_string_lossy();
            let layer = values.as_ref().map(|values| ConfigLayer {
                source: &source,
                values,
            });
            let layers = if system {
                PairConfigLayers {
                    system: layer,
                    ..Default::default()
                }
            } else {
                PairConfigLayers {
                    user: layer,
                    ..Default::default()
                }
            };
            resolve_pair_config(path, layers)
        });
        match resolved {
            Ok(resolved) => keys.extend(resolved.leftover_role_keys),
            Err(error) => problems.push(error.to_string()),
        }
    }

    let (status, remediation) = if keys.is_empty() && problems.is_empty() {
        problems.push("No leftover role keys found".to_owned());
        (CheckStatus::Pass, None)
    } else {
        (
            CheckStatus::Warn,
            Some("Configure roles with foreman roles set. See docs/setup.md#roles-file".to_owned()),
        )
    };
    problems.extend(
        keys.into_iter()
            .map(|key| format!("{}: {}", key.path, key.key)),
    );
    if !unavailable.is_empty() {
        problems.push(format!(
            "Status unavailable from {}",
            unavailable.join(", ")
        ));
    }
    check(
        "roles",
        "leftover_role_keys",
        status,
        problems.join("; "),
        remediation,
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use foreman_host_config::providers::read_providers;
    use foreman_host_config::roles::read_roles;
    use foreman_ipc::current_euid;

    #[test]
    fn leftover_role_probe_combines_files_and_deduplicates_qa_status() {
        let tmp = tempfile::tempdir().unwrap();
        let system = tmp.path().join("system.json");
        let user = tmp.path().join("config.json");
        let qa = tmp.path().join("qa.json");
        let reviewer = tmp.path().join("reviewerd.json");
        let sidecars = [
            ("sidecar_reviewer", json!({"path":reviewer,"key":"effort"})),
            ("sidecar_qa_lane", json!({"path":qa,"key":"vision_model"})),
            (
                "sidecar_qa_founder",
                json!({"path":qa,"key":"vision_model"}),
            ),
        ]
        .map(|(name, key)| {
            (
                check("sidecars", name, CheckStatus::Pass, "", None),
                Some(json!({"leftover_role_keys":[key]})),
            )
        });
        let probe = |sidecars: &[_]| {
            probe_leftover_role_keys(&system, Ok(Some(user.clone())), current_euid(), sidecars)
        };
        assert_eq!(probe(&[]).status, CheckStatus::Pass);

        fs::write(&system, r#"{"designer_effort":null}"#).unwrap();
        fs::write(&user, r#"{"implementer_model":"sonnet"}"#).unwrap();
        let report = probe(&sidecars);
        assert_eq!(report.status, CheckStatus::Warn);
        for (path, key) in [
            (&system, "designer_effort"),
            (&user, "implementer_model"),
            (&reviewer, "effort"),
            (&qa, "vision_model"),
        ] {
            assert_eq!(
                report
                    .detail
                    .matches(&format!("{}: {key}", path.display()))
                    .count(),
                1
            );
        }

        fs::write(&system, "{").unwrap();
        fs::set_permissions(&user, fs::Permissions::from_mode(0o666)).unwrap();
        let report = probe(&[]);
        assert_eq!(report.status, CheckStatus::Warn);
        for path in [&system, &user] {
            assert!(report.detail.contains(path.to_str().unwrap()));
        }
        fs::remove_file(&system).unwrap();
        fs::remove_file(&user).unwrap();

        let report = probe(&[(
            check("sidecars", "sidecar_qa_lane", CheckStatus::Fail, "", None),
            None,
        )]);
        assert_eq!(report.status, CheckStatus::Pass);
        assert!(report.detail.contains("sidecar_qa_lane"));
    }

    #[test]
    fn roles_file_probe_reports_missing_untrusted_invalid_and_incomplete_choices() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("roles.json");
        let probe_with = |visual_qa| {
            let roles = read_roles(&path, current_euid());
            probe_roles_file(&path, &roles, None, visual_qa)
        };
        let probe = || probe_with(true);
        assert_eq!(probe().status, CheckStatus::Warn);

        fs::write(&path, "{").unwrap();
        assert_eq!(probe().status, CheckStatus::Fail);
        let mut file = json!({
            "version":1,"revision":7,"updated_at":"2026-01-01T00:00:00Z",
            "roles":{
                "implementer":{
                    "claude":{"model":"sonnet","effort":"high"},
                    "agy":{"model":"gemini-4-neon","effort":"xhigh"}
                },
                "designer":{"model":"haiku"},
                "reviewer":{"model":"sonnet","effort":"medium"},
                "qa":{"model":"haiku"},
                "verifier":{"model":"unknown"}
            }
        });
        fs::write(&path, file.to_string()).unwrap();
        assert_eq!(probe().status, CheckStatus::Pass);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(probe().status, CheckStatus::Fail);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        file["roles"].as_object_mut().unwrap().remove("designer");
        file["roles"]["reviewer"]["model"] = json!("unknown");
        fs::write(&path, file.to_string()).unwrap();
        let report = probe();
        assert_eq!(report.status, CheckStatus::Warn);
        for role in ["designer", "reviewer"] {
            assert!(report.detail.contains(role));
        }

        file["roles"] = json!({
            "implementer":{"model":"sonnet","effort":"high"},
            "designer":{"model":"haiku"},
            "reviewer":{"model":"sonnet","effort":"medium"}
        });
        fs::write(&path, file.to_string()).unwrap();
        assert_eq!(probe().status, CheckStatus::Warn);
        let backend_only = probe_with(false);
        assert_eq!(
            backend_only.status,
            CheckStatus::Pass,
            "{}",
            backend_only.detail
        );
    }

    #[test]
    fn provider_routes_satisfy_the_implementer_only_with_a_defined_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("roles.json");
        let providers = ProviderRegistry::default();
        let native = json!({"model": "sonnet", "effort": "high"});
        let route = |provider: &str| {
            json!({
                "provider": provider, "model": "glm-5", "context_window_tokens": 200_000,
                "auto_compact_window_tokens": 150_000, "max_output_tokens": 64_000,
            })
        };
        let mut partial = route("openrouter");
        partial.as_object_mut().unwrap().remove("max_output_tokens");
        let invalid = json!({"provider": "openrouter", "model": "a b"});
        let key = "OPENROUTER_API_KEY";
        for (implementer, designer, status, detail, keys) in [
            (
                json!({"claude": native}),
                "haiku",
                CheckStatus::Pass,
                "revision 7",
                None,
            ),
            (
                json!({"claude": native, "open-weights": route("openrouter")}),
                "haiku",
                CheckStatus::Pass,
                "revision 7",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": route("openrouter")}),
                "haiku",
                CheckStatus::Pass,
                "revision 7",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": route("acme"), "spare": route("openrouter")}),
                "haiku",
                CheckStatus::Fail,
                "acme (route open-weights)",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": route("openrouter")}),
                "unknown",
                CheckStatus::Warn,
                "designer",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": {"provider": "openrouter", "model": "glm-5"}}),
                "haiku",
                CheckStatus::Warn,
                "unset for route open-weights (context_window_tokens, auto_compact_window_tokens, max_output_tokens)",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": partial}),
                "unknown",
                CheckStatus::Warn,
                "settings for designer; leaves token limits unset for route open-weights (max_output_tokens)",
                Some(vec![key]),
            ),
            (
                json!({"open-weights": {"provider": "acme", "model": "glm-5"}}),
                "unknown",
                CheckStatus::Fail,
                "acme (route open-weights); needs valid settings for designer; leaves token limits unset for route open-weights (",
                Some(vec![]),
            ),
            (
                json!({"claude": native, "open-weights": invalid}),
                "haiku",
                CheckStatus::Warn,
                "implementer",
                None,
            ),
            (
                json!({"claude": {"model": "unknown"}, "open-weights": route("openrouter")}),
                "haiku",
                CheckStatus::Warn,
                "implementer",
                Some(vec![key]),
            ),
        ] {
            let file = json!({
                "version": 1, "revision": 7, "updated_at": "2026-01-01T00:00:00Z",
                "roles": {
                    "implementer": implementer, "designer": {"model": designer},
                    "reviewer": {"model": "sonnet", "effort": "medium"}, "qa": {"model": "haiku"},
                },
            });
            fs::write(&path, file.to_string()).unwrap();
            let roles = read_roles(&path, current_euid());
            let report = probe_roles_file(&path, &roles, Some(&providers), true);
            assert_eq!(report.status, status, "{}", report.detail);
            assert!(report.detail.contains(detail), "{}", report.detail);
            let found = routed_credential_keys(&roles, Some(&providers));
            let expected = keys.map(|keys| keys.into_iter().map(str::to_owned).collect());
            assert_eq!(found, expected, "{implementer}");
        }
    }

    #[test]
    fn providers_file_probe_fails_only_on_an_untrusted_or_invalid_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("providers.json");
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let uid = current_euid();
        let probe = |path: &Path, uid| probe_providers_file(path, &read_providers(path, uid));
        let absent = probe(&path, uid);
        assert_eq!(absent.status, CheckStatus::Pass);
        assert!(absent.detail.contains("openrouter"), "{}", absent.detail);

        let valid = r#"{"version":1,"providers":{"acme":{"base_url":"https://acme.test","credential_key":"ACME_KEY"}}}"#;
        for (body, mode, path, uid, status) in [
            (valid, 0o644, &path, uid, CheckStatus::Pass),
            (valid, 0o664, &path, uid, CheckStatus::Fail),
            (valid, 0o644, &path, uid.wrapping_add(1), CheckStatus::Fail),
            (valid, 0o644, &link, uid, CheckStatus::Fail),
            ("{", 0o644, &path, uid, CheckStatus::Fail),
        ] {
            fs::write(path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            let report = probe(path, uid);
            assert_eq!(report.status, status, "{}", report.detail);
            assert_eq!(report.remediation.is_some(), status == CheckStatus::Fail);
        }
    }
}
