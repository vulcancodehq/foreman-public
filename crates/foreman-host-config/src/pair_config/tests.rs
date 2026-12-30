use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};

use nix::unistd::{chown, getegid};
use tempfile::tempdir;

use super::*;

fn settings(input: &str) -> Map<String, Value> {
    parse_config("test fixture", input.as_bytes()).unwrap()
}

#[test]
fn config_layers_apply_role_keys_only_from_the_launcher() {
    let path = Path::new("/home/user/.config/pair/config.json");
    let system = settings(r#"{"implementer_model":[],"implementer_effort":true,"sweep_model":42}"#);
    let user = settings(
        r#"{"implementer_model":"sonnet","$schema":[],"evidence_repeat":"once-per-pr","auto_merge":"off"}"#,
    );
    let repo = settings(
        r#"{"implementer_model":"gemini-4-neon","triage":{},"split_threshold":false,"auto_merge":"squash"}"#,
    );
    let foreman_yml = settings(
        r#"{"implementer_model":"gpt-6.1-sol","$schema":[],"sweep_effort":42,"auto_merge":"merge"}"#,
    );
    let launcher = settings(
        r#"{"implementer_model":"gpt-6.1-sol","implementer_effort":"high","performance_app_id":42}"#,
    );
    let cli = settings(
        r#"{"implementer_model":"haiku","implementer_effort":null,"auto_merge":"rebase"}"#,
    );
    for (depth, (expected, source, role_keys)) in [
        ("off", "default", 2),
        ("off", "user", 3),
        ("squash", "repo", 4),
        ("merge", "foreman.yml", 5),
        ("merge", "foreman.yml", 5),
        ("rebase", "cli", 7),
    ]
    .into_iter()
    .enumerate()
    {
        let layer =
            |ordinal, source, values| (ordinal <= depth).then_some(ConfigLayer { source, values });
        let resolved = resolve_pair_config(
            path,
            PairConfigLayers {
                system: layer(0, "system", &system),
                user: layer(1, "user", &user),
                repo: layer(2, "repo", &repo),
                foreman_yml: layer(3, "foreman.yml", &foreman_yml),
                launcher: layer(4, "launcher", &launcher),
                cli: layer(5, "cli", &cli),
            },
        )
        .unwrap();
        assert_eq!(resolved.config["auto_merge"], expected);
        assert_eq!(resolved.sources["auto_merge"], source);
        assert_eq!(resolved.leftover_role_keys.len(), role_keys);
        assert!(!resolved.config.contains_key("designer_model"));
        for (key, expected) in [
            ("implementer_model", json!("gpt-6.1-sol")),
            ("implementer_effort", json!("high")),
        ] {
            assert_eq!(resolved.config.get(key), (depth >= 4).then_some(&expected));
            assert_eq!(
                resolved.sources.get(key).map(String::as_str),
                (depth >= 4).then_some("launcher")
            );
        }
        assert_eq!(
            resolved.config["evidence_repeat"],
            if (1..=3).contains(&depth) {
                "once-per-pr"
            } else {
                "every-head"
            }
        );
    }
}

#[test]
fn config_layers_refuse_unknown_settings_and_validate_launcher_choices() {
    let path = Path::new("config.json");
    for system in [r#"{"$schema":"default"}"#, r#"{"max_rounds":3}"#] {
        let values = settings(system);
        assert!(matches!(resolve_pair_config(path, PairConfigLayers {
            system: Some(ConfigLayer { source: "system", values: &values }),
            ..Default::default()
        }), Err(PairConfigError::Invalid { origin, .. }) if origin == "system"));
    }
    for (raw, repo_ok, launcher_ok) in [
        (r#"{"unknown":true}"#, false, false),
        (r#"{"harness":"claude"}"#, false, false),
        (r#"{"implementer_effort":"xhigh"}"#, true, false),
        (r#"{"designer_effort":"high"}"#, true, false),
        (r#"{"evidence_repeat":null}"#, false, false),
        (
            r#"{"implementer_model":"gemini-4-carbon","implementer_effort":"xhigh"}"#,
            true,
            false,
        ),
        (
            r#"{"designer_model":"haiku","designer_effort":"low"}"#,
            true,
            false,
        ),
        (
            r#"{"designer_model":"haiku","reviewer_effort":"high"}"#,
            true,
            true,
        ),
    ] {
        let values = settings(raw);
        let layer = Some(ConfigLayer {
            source: "test",
            values: &values,
        });
        for (layers, accepted) in [
            (
                PairConfigLayers {
                    repo: layer,
                    ..Default::default()
                },
                repo_ok,
            ),
            (
                PairConfigLayers {
                    launcher: layer,
                    ..Default::default()
                },
                launcher_ok,
            ),
        ] {
            assert_eq!(resolve_pair_config(path, layers).is_ok(), accepted, "{raw}");
        }
    }
    assert!(parse_config("repo", b"[]").is_err());
    assert_eq!(parse_config_value("qa_wait_seconds", "60"), Ok(json!(60)));
    assert!(parse_config_value("qa_wait_seconds", "59").is_err());
    assert!(parse_config_value("triage", "off").is_err());
}

#[test]
fn saved_layers_ignore_retired_delegation_keys_and_the_cli_refuses_them() {
    let path = Path::new("config.json");
    for key in [
        "reviewer_runner",
        "reviewer_user",
        "broker_runner",
        "broker_user",
        "qa_runner",
        "qa_user",
    ] {
        for value in [json!("/legacy"), json!(42), Value::Null] {
            let values = Map::from_iter([(key.to_owned(), value)]);
            let layer = Some(ConfigLayer {
                source: "test",
                values: &values,
            });
            let resolved = resolve_pair_config(
                path,
                PairConfigLayers {
                    system: layer,
                    user: layer,
                    repo: layer,
                    foreman_yml: layer,
                    launcher: layer,
                    cli: None,
                },
            )
            .unwrap();
            assert!(!resolved.config.contains_key(key), "{key}");
            assert!(!resolved.sources.contains_key(key), "{key}");
            assert_eq!(resolved.leftover_role_keys, []);
            assert!(
                resolve_pair_config(
                    path,
                    PairConfigLayers {
                        cli: layer,
                        ..Default::default()
                    }
                )
                .is_err(),
                "{key}"
            );
        }
        assert!(validate_config_key(key).is_err(), "{key}");
    }
}

#[test]
fn user_writes_replace_the_inode_and_reject_symlinks_and_traversal() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let path = user_config_path(None, Some(home.as_os_str()))
        .unwrap()
        .unwrap();
    assert_eq!(path, home.join(".config/pair/config.json"));
    let initial = settings(r#"{"max_rounds":4}"#);
    let next = settings(r#"{"max_rounds":7}"#);
    write_user_config_atomic_0600(&path, &initial).unwrap();
    let mut before = File::open(&path).unwrap();
    write_user_config_atomic_0600(&path, &next).unwrap();
    let mut old = String::new();
    before.read_to_string(&mut old).unwrap();
    assert_eq!(settings(&old), initial);
    assert_eq!(read_user_config(&path).unwrap().unwrap(), next);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

    symlink(&path, home.join("link.json")).unwrap();
    symlink(home.join("missing"), home.join("dangling.json")).unwrap();
    symlink(path.parent().unwrap(), home.join("indirect")).unwrap();
    for target in [
        home.join("link.json"),
        home.join("dangling.json"),
        home.join("indirect/config.json"),
        home.join("../config.json"),
        PathBuf::from(SYSTEM_CONFIG_PATH),
    ] {
        assert!(read_user_config(&target).is_err(), "{}", target.display());
        assert!(
            write_user_config_atomic_0600(&target, &initial).is_err(),
            "{}",
            target.display()
        );
    }
    assert_eq!(read_user_config(&path).unwrap().unwrap(), next);
}

#[test]
fn user_reads_require_a_file_writable_only_by_its_owner() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("config.json");
    fs::write(&path, "{}").unwrap();

    for (mode, accepted) in [(0o600, true), (0o644, true), (0o620, false), (0o666, false)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read_user_config(&path).is_ok(), accepted, "mode {mode:o}");
    }
}

#[test]
fn writes_allow_owned_group_writable_ancestors_and_require_a_private_parent() {
    let temp = tempdir().unwrap();
    let ancestor = temp.path().join("xdg");
    let parent = ancestor.join("pair");
    fs::create_dir_all(&parent).unwrap();
    chown(&ancestor, None, Some(getegid())).unwrap();
    let path = parent.join("config.json");
    let config = settings(r#"{"max_rounds":3}"#);
    fs::write(&path, r#"{"max_rounds":3}"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    for (ancestor_mode, parent_mode, accepted) in [
        (0o775, 0o700, true),
        (0o775, 0o775, false),
        (0o777, 0o700, false),
        (0o1777, 0o700, true),
    ] {
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(ancestor_mode)).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(parent_mode)).unwrap();
        assert_eq!(read_user_config(&path).unwrap().as_ref(), Some(&config));
        assert_eq!(
            write_user_config_atomic_0600(&path, &config).is_ok(),
            accepted,
            "ancestor {ancestor_mode:o}, parent {parent_mode:o}"
        );
    }
}

#[test]
fn repo_reads_through_symlinked_ancestors_and_refuses_symlinked_pair_json() {
    let temp = tempdir().unwrap();
    let real_parent = temp.path().join("real");
    let real_repo = real_parent.join("repo");
    fs::create_dir_all(&real_repo).unwrap();
    let alias = temp.path().join("alias");
    symlink(&real_parent, &alias).unwrap();
    let repo = alias.join("repo");
    assert_eq!(read_repo_config(&repo).unwrap(), None);

    let config = real_repo.join(".pair.json");
    fs::write(&config, r#"{"max_rounds":7}"#).unwrap();
    assert_eq!(
        read_repo_config(&repo).unwrap().unwrap(),
        RepoConfig {
            path: repo.join(".pair.json"),
            values: settings(r#"{"max_rounds":7}"#),
        }
    );

    let target = temp.path().join("elsewhere.json");
    fs::rename(&config, &target).unwrap();
    symlink(&target, &config).unwrap();
    assert!(read_repo_config(&repo).is_err());
}
