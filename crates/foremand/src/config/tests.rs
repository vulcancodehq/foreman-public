use foreman_ipc::normalize_lexical;
use foreman_protocol::LaneAccount;

use super::*;

#[test]
fn daemon_validates_cpu_pressure_configuration() {
    for (governor, valid) in [
        ("{}", true),
        (
            "{cpu_load_warn_per_core: 1.5, cpu_load_critical_per_core: 2.5}",
            true,
        ),
        (
            "{cpu_load_confirm_polls: 2, cpu_load_recovery_ratio: 0.1}",
            true,
        ),
        (
            "{cpu_load_confirm_polls: 60, cpu_load_recovery_ratio: 0.99}",
            true,
        ),
        ("{cpu_load_warn_per_core: .nan}", false),
        ("{cpu_load_critical_per_core: .nan}", false),
        ("{cpu_load_warn_per_core: 0.0}", false),
        ("{cpu_load_warn_per_core: -1.0}", false),
        ("{cpu_load_critical_per_core: 0.0}", false),
        (
            "{cpu_load_warn_per_core: 2.5, cpu_load_critical_per_core: 2.5}",
            false,
        ),
        (
            "{cpu_load_warn_per_core: 3.0, cpu_load_critical_per_core: 2.5}",
            false,
        ),
        ("{cpu_load_warn_per_core: .inf}", false),
        ("{cpu_load_critical_per_core: .inf}", false),
        ("{cpu_load_confirm_polls: 0}", false),
        ("{cpu_load_confirm_polls: 1}", false),
        ("{cpu_load_confirm_polls: 61}", false),
        ("{cpu_load_recovery_ratio: 0.0}", false),
        ("{cpu_load_recovery_ratio: -0.5}", false),
        ("{cpu_load_recovery_ratio: 1.0}", false),
        ("{cpu_load_recovery_ratio: 1.5}", false),
        ("{cpu_load_recovery_ratio: .nan}", false),
        ("{cpu_load_recovery_ratio: .inf}", false),
    ] {
        let cfg = DaemonConfig::from_yaml_str(&format!("governor: {governor}"));
        if valid {
            assert!(cfg.is_ok(), "{governor}: {cfg:?}");
        } else {
            assert!(
                matches!(cfg, Err(ForemandError::InvalidConfig { .. })),
                "{governor}: {cfg:?}"
            );
        }
    }
}

#[test]
fn build_slot_limit_defaults_to_three_and_accepts_positive_overrides() {
    for (yaml, expected) in [
        ("{}", Some(3)),
        ("governor: {max_lanes: 20}", Some(3)),
        ("governor: {max_builds: 5}", Some(5)),
        ("governor: {max_builds: 0}", None),
    ] {
        let cfg = DaemonConfig::from_yaml_str(yaml);
        match expected {
            Some(limit) => assert_eq!(cfg.unwrap().governor.max_builds, limit, "{yaml}"),
            None => assert!(
                matches!(cfg, Err(ForemandError::InvalidConfig { .. })),
                "{yaml}: {cfg:?}"
            ),
        }
    }
}

#[test]
fn resume_thread_policy_defaults_to_reuse_and_round_trips() {
    use ResumeThreadPolicy::{FreshOnCleanCheckpoint, ReuseCompatible};

    for (yaml, expected) in [
        ("{}", Some(ReuseCompatible)),
        (
            "resume_thread_policy: reuse_compatible",
            Some(ReuseCompatible),
        ),
        (
            "resume_thread_policy: fresh_on_clean_checkpoint",
            Some(FreshOnCleanCheckpoint),
        ),
        ("resume_thread_policy: always_fresh", None),
    ] {
        let policy = DaemonConfig::from_yaml_str(yaml)
            .ok()
            .map(|cfg| cfg.resume_thread_policy);
        assert_eq!(policy, expected, "{yaml}");
    }
    for policy in [ReuseCompatible, FreshOnCleanCheckpoint] {
        let encoded = serde_json::to_string(&policy).unwrap();
        assert_eq!(
            serde_json::from_str::<ResumeThreadPolicy>(&encoded).unwrap(),
            policy
        );
    }
}

#[test]
fn validates_loopback_secrets_paths_lexical_parent_and_identities() {
    for raw in ["0.0.0.0:7432", "[::]:7432", "192.168.1.50:7432"] {
        let mut cfg = DaemonConfig::default();
        cfg.webhook.bind_addr = raw.parse().unwrap();
        assert!(matches!(
            cfg.validate(),
            Err(ForemandError::NonLoopbackWebhookBind { .. })
        ));
    }
    let wh = WebhookConfig {
        secret: Some(SecretString::from("secret-val")),
        ..Default::default()
    };
    assert!(!format!("{wh:?}").contains("secret-val") && format!("{wh:?}").contains("[REDACTED]"));
    for yaml in ["webhook:\n  secret: \"\"\n", "webhook:\n  secret: \"  \"\n"] {
        assert!(matches!(
            DaemonConfig::from_yaml_str(yaml),
            Err(ForemandError::InvalidConfig { .. })
        ));
    }
    for yaml in [
        "pending_revocations_path: /tmp/rev.json\n",
        "pr_files_path: /tmp/pr.json\n",
        "main_health_path: /tmp/health.json\n",
        "roles_file_path: /tmp/roles.json\n",
    ] {
        assert!(
            matches!(
                DaemonConfig::from_yaml_str(yaml),
                Err(ForemandError::SerdeYaml(_))
            ),
            "expected YAML to reject {yaml}"
        );
    }
    let configured = DaemonConfig::from_yaml_str("{}").unwrap();
    assert_eq!(configured.roles_file_path, Path::new(ROLES_FILE_PATH));
    assert_eq!(configured.roles_file_owner_uid(), 0);

    let base = DaemonConfig::in_dir(Path::new("/tmp/foreman-test"));
    for bad in [
        DaemonConfig {
            socket_path: PathBuf::from("foremand.sock"),
            ..base.clone()
        },
        DaemonConfig {
            workspaces_root: PathBuf::from("/tmp/foreman-test/trash/sub"),
            ..base.clone()
        },
        DaemonConfig {
            db_path: PathBuf::from("/tmp/foreman-test/workspaces/state.db"),
            ..base.clone()
        },
        DaemonConfig {
            workspaces_root: PathBuf::from("/tmp/foreman-test/git/workspaces"),
            ..base.clone()
        },
        DaemonConfig {
            lane_socket_path: Some(PathBuf::from("/tmp/foreman-test/git/run/lane.sock")),
            ..base.clone()
        },
        DaemonConfig {
            socket_path: PathBuf::from("/tmp/foreman-state/foremand.sock"),
            workspaces_root: PathBuf::from("/tmp/foreman-state/workspaces"),
            ..base
        },
    ] {
        assert!(matches!(
            bad.validate(),
            Err(ForemandError::InvalidConfig { .. })
        ));
    }

    assert_eq!(
        normalize_lexical(Path::new("../a/../b")),
        PathBuf::from("../b")
    );
    assert_eq!(
        normalize_lexical(Path::new("../../x")),
        PathBuf::from("../../x")
    );

    let same_uid = LaneIdentityPolicy::DropUidGid {
        primary: UidGidIdentity {
            uid: 501,
            gid: 20,
            supplementary_gids: Vec::new(),
        },
        routed: UidGidIdentity {
            uid: 502,
            gid: 20,
            supplementary_gids: Vec::new(),
        },
    };
    assert!(matches!(
        same_uid.resolve_privilege_for_founder(LaneAccount::Primary, 501),
        Err(ForemandError::LaneIdentity { .. })
    ));

    assert_eq!(
        foreman_ipc::default_foreman_state_dir_from(
            Some(std::ffi::OsStr::new("relative/xdg")),
            Some(std::ffi::OsStr::new("/home/founder")),
        ),
        PathBuf::from("/home/founder/.local/state/foreman")
    );
    assert_eq!(
        foreman_ipc::default_foreman_state_dir_from(
            Some(std::ffi::OsStr::new("/xdg/state")),
            Some(std::ffi::OsStr::new("/home/founder")),
        ),
        PathBuf::from("/xdg/state/foreman")
    );
}

#[test]
fn lane_cache_root_is_optional_and_disjoint_from_other_storage() {
    for yaml in ["{}", "caches_root: null"] {
        assert!(
            DaemonConfig::from_yaml_str(yaml)
                .unwrap()
                .caches_root
                .is_none()
        );
    }
    let root = "/Users/Shared/foreman/caches";
    for (identity, single_account) in [
        ("", false),
        (
            "\nlane_identity: {mode: restricted_users, primary_user: lane, routed_user: lane}",
            true,
        ),
        (
            "\nlane_identity: {mode: restricted_users, primary_user: lane, routed_user: Lane}",
            true,
        ),
        (
            "\nlane_identity: {mode: drop_uid_gid, primary: {uid: 502, gid: 20}, routed: {uid: 502, gid: 21}}",
            true,
        ),
        (
            "\nlane_identity: {mode: drop_uid_gid, primary: {uid: 502, gid: 20}, routed: {uid: 503, gid: 20}}",
            false,
        ),
        (
            "\nlane_identity: {mode: unsafe_current_user_for_tests}",
            false,
        ),
    ] {
        let cfg = DaemonConfig::from_yaml_str(&format!("caches_root: {root}{identity}")).unwrap();
        assert_eq!(cfg.caches_root.as_deref(), Some(Path::new(root)));
        assert_eq!(
            cfg.lane_identity.single_account(),
            single_account,
            "{identity}"
        );
    }
    for yaml in [
        "caches_root: relative/caches",
        "caches_root: /",
        "caches_root: /var/caches/../workspaces",
        "caches_root: /var/caches:extra",
        "caches_root: /srv/foreman\nworkspaces_root: /srv/foreman/workspaces",
        "caches_root: /srv/code/caches\nbases_root: /srv/code",
    ] {
        assert!(
            matches!(
                DaemonConfig::from_yaml_str(yaml),
                Err(ForemandError::InvalidConfig { .. })
            ),
            "{yaml}"
        );
    }
}

#[test]
fn lane_capability_ttl_defaults_and_validates_yaml() {
    assert_eq!(DaemonConfig::default().lane_capability_ttl_secs, 14_400);
    for (yaml, expected) in [
        ("max_rpc_connections: 32\n", 14_400),
        ("lane_capability_ttl_secs: 60\n", 60),
        ("lane_capability_ttl_secs: 7200\n", 7_200),
        ("lane_capability_ttl_secs: 86400\n", 86_400),
    ] {
        let config = DaemonConfig::from_yaml_str(yaml).unwrap();
        assert_eq!(config.lane_capability_ttl_secs, expected, "{yaml}");
    }
    for ttl in [0, -1, 59, 86_401] {
        let yaml = format!("lane_capability_ttl_secs: {ttl}\n");
        assert!(
            matches!(
                DaemonConfig::from_yaml_str(&yaml),
                Err(ForemandError::InvalidConfig { .. })
            ),
            "expected YAML to reject {yaml}"
        );
    }
}

#[test]
fn ensure_directories_keeps_lane_code_roots_founder_only_under_restricted_users() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::TempDir::new().unwrap();
    let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
    for (name, policy, code_mode) in [
        ("restricted", LaneIdentityPolicy::default(), 0o700),
        (
            "unsafe",
            LaneIdentityPolicy::UnsafeCurrentUserForTests,
            0o755,
        ),
    ] {
        let root = tmp.path().join(name);
        let mut cfg = DaemonConfig::in_dir(&root);
        cfg.lane_identity = policy;
        cfg.bases_root = root.join("bases-root");

        fs::create_dir_all(&cfg.mirrors_root).unwrap();
        fs::set_permissions(&cfg.mirrors_root, fs::Permissions::from_mode(0o755)).unwrap();
        cfg.ensure_directories().unwrap();
        assert_eq!(
            (mode(&cfg.mirrors_root), mode(&cfg.bases_root)),
            (code_mode, code_mode),
            "{name}"
        );
        assert_eq!(
            (mode(&cfg.workspaces_root), mode(&cfg.trash_root)),
            (0o755, 0o755),
            "{name}"
        );
    }
}

#[test]
fn from_file_enforces_trusted_regular_non_writable_bounded_yaml() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempfile::TempDir::new().unwrap();
    let valid_yaml = "max_rpc_connections: 32\n";
    let cfg_path = tmp.path().join("foremand.yml");
    fs::write(&cfg_path, valid_yaml).unwrap();
    for mode in [0o600u32, 0o644] {
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(mode)).unwrap();
        let loaded = DaemonConfig::from_file(&cfg_path).unwrap();
        assert_eq!(loaded.max_rpc_connections, 32);
    }

    let grp_path = tmp.path().join("group-writable.yml");
    fs::write(&grp_path, valid_yaml).unwrap();
    fs::set_permissions(&grp_path, fs::Permissions::from_mode(0o620)).unwrap();
    assert!(matches!(
        DaemonConfig::from_file(&grp_path),
        Err(ForemandError::InvalidConfig { .. })
    ));

    let sym_path = tmp.path().join("link.yml");
    symlink(&cfg_path, &sym_path).unwrap();
    assert!(matches!(
        DaemonConfig::from_file(&sym_path),
        Err(ForemandError::InvalidConfig { .. })
    ));

    let fifo_path = tmp.path().join("cfg.fifo");
    nix::unistd::mkfifo(
        &fifo_path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    assert!(matches!(
        DaemonConfig::from_file(&fifo_path),
        Err(ForemandError::InvalidConfig { .. })
    ));

    let big_path = tmp.path().join("oversized.yml");
    let mut big = vec![b'#'; 1024 * 1024 + 1];
    big.push(b'\n');
    fs::write(&big_path, big).unwrap();
    fs::set_permissions(&big_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        DaemonConfig::from_file(&big_path),
        Err(ForemandError::InvalidConfig { .. })
    ));
}

#[test]
fn validate_production_policy_rejects_test_only_bypasses_and_accepts_isolated_modes() {
    use LaneIdentityPolicy as Id;
    use WorkspaceProvisioningMode as Ws;
    let drop_id = Id::DropUidGid {
        primary: UidGidIdentity {
            uid: 502,
            gid: 20,
            supplementary_gids: vec![],
        },
        routed: UidGidIdentity {
            uid: 503,
            gid: 20,
            supplementary_gids: vec![],
        },
    };
    for (id, ws, ok) in [
        (Id::default(), Ws::GitCow, true),
        (drop_id.clone(), Ws::GitCow, true),
        (Id::UnsafeCurrentUserForTests, Ws::GitCow, false),
        (Id::default(), Ws::EmptyDirForTests, false),
        (drop_id, Ws::EmptyDirForTests, false),
        (Id::UnsafeCurrentUserForTests, Ws::EmptyDirForTests, false),
    ] {
        let mut cfg = DaemonConfig::in_dir(Path::new("/tmp/foreman-prod-policy"));
        cfg.lane_identity = id;
        cfg.workspace_provisioning = ws;
        let res = cfg.validate_production_policy();
        assert_eq!(res.is_ok(), ok, "{res:?}");
        assert!(ok || matches!(res, Err(ForemandError::InvalidConfig { .. })));
    }
}

#[test]
fn multi_host_isolation_config_parses_and_validates() {
    let yaml = "\
disable_auto_merge: true
disable_visual_qa: true
disable_pr_check: true
visual_qa_scope: owned_lanes
default_exclude_labels:
  Acme/App: [perf-regression, Perf-Regression]
pr_only_protect_labels: [perf-regression]
";
    let cfg = DaemonConfig::from_yaml_str(yaml).unwrap();
    assert!(cfg.pr_check.is_disabled());
    assert_eq!(cfg.visual_qa_scope, VisualQaScope::OwnedLanes);
    assert_eq!(
        cfg.default_exclude_labels_for("acme/app"),
        vec!["perf-regression".to_owned()]
    );
    assert_eq!(
        cfg.pr_only_protect_labels_for("acme/app"),
        vec!["perf-regression".to_owned()]
    );

    let per_repo = DaemonConfig::from_yaml_str(
        "pr_only_protect_labels:\n  vulcancodehq/prospector: [perf-regression]\n",
    )
    .unwrap();
    assert_eq!(
        per_repo.pr_only_protect_labels_for("vulcancodehq/prospector"),
        vec!["perf-regression".to_owned()]
    );
    assert!(per_repo.pr_only_protect_labels_for("acme/other").is_empty());

    for invalid in [
        "default_exclude_labels:\n  not-a-repo: [perf-regression]\n",
        "default_exclude_labels:\n  acme/app: ['   ']\n",
        "default_exclude_labels:\n  acme/app: [a]\n  Acme/App: [b]\n",
        "pr_only_protect_labels: ['']\n",
    ] {
        assert!(
            matches!(
                DaemonConfig::from_yaml_str(invalid),
                Err(ForemandError::InvalidConfig { .. })
            ),
            "expected invalid config for:\n{invalid}"
        );
    }
}
