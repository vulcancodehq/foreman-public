use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use foreman_host_config::pair_config::{
    ConfigLayer, LeftoverRoleKey, PairConfigError, PairConfigLayers, read_system_config_readonly,
    read_user_config, resolve_pair_config,
};
use foreman_host_config::roles::{Role, RolesError, read_roles};
use serde::Deserialize;
use serde_json::Value;

use super::{CheckStatus, DoctorCheck, check};

/// Checks the role choices that the daemons need, without the QA role unless `visual_qa`.
pub(super) fn probe_roles_file(path: &Path, owner_uid: u32, visual_qa: bool) -> DoctorCheck {
    let (status, detail) = match read_roles(path, owner_uid) {
        Err(err @ RolesError::Missing { .. }) => (CheckStatus::Warn, err.to_string()),
        Err(err) => (CheckStatus::Fail, err.to_string()),
        Ok(file) => {
            let incomplete: Vec<_> = Role::DAEMON_ROLES
                .into_iter()
                .filter(|&role| visual_qa || role != Role::Qa)
                .filter(|&role| match role {
                    Role::Implementer => file.implementer_choices().is_err(),
                    _ => file.choice(role).is_err(),
                })
                .map(Role::as_str)
                .collect();
            if incomplete.is_empty() {
                (
                    CheckStatus::Pass,
                    format!("{} revision {}", path.display(), file.revision),
                )
            } else {
                (
                    CheckStatus::Warn,
                    format!(
                        "{} needs valid settings for {}",
                        path.display(),
                        incomplete.join(", ")
                    ),
                )
            }
        }
    };
    let remediation = (status != CheckStatus::Pass)
        .then(|| "See the roles file setup in docs/setup.md#roles-file".to_owned());
    check("roles", "roles_file", status, detail, remediation)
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

    use foreman_ipc::current_euid;
    use serde_json::json;

    use super::*;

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
        let probe = || probe_roles_file(&path, current_euid(), true);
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
        let backend_only = probe_roles_file(&path, current_euid(), false);
        assert_eq!(
            backend_only.status,
            CheckStatus::Pass,
            "{}",
            backend_only.detail
        );
    }
}
