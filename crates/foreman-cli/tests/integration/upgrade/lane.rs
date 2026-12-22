use super::*;

#[test]
fn upgrade_installs_lane_pair_from_a_lane_readable_release_and_reports_failed_hosts() {
    use HarnessKind::{Agy, Claude, Codex};
    let tmp = TempDir::new().unwrap();
    let mut env = make_env(&tmp, Platform::MacOs);

    env.path_env = "/usr/local/bin:/usr/bin:/bin".to_owned();
    let founder_home = env.home.clone().unwrap();
    let old = lane_pair::release_root(&env.lane_releases_dir, "0.266.5");
    write_release(&old, "old");
    let unrelated = lane_pair::release_root(&env.lane_releases_dir, "0.266.9");
    write_file(&unrelated.join("install.mjs"), "// incomplete\n", 0o644);
    write_file(&unrelated.join("release.json"), "{}\n", 0o644);
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.status = lane_status(&["foreman-lane", "foreman-routed"]);
    ops.lanes.account(
        "foreman-lane",
        &tmp.path().join("lane"),
        &[Claude, Codex, Agy],
    );
    ops.lanes.account(
        "foreman-routed",
        &tmp.path().join("routed"),
        &[Claude, Codex],
    );
    ops.lanes.install("foreman-lane", Claude, &old);
    ops.lanes.install("foreman-lane", Agy, &old);
    ops.lanes.install("foreman-routed", Claude, &old);
    ops.lanes.reply(
        "foreman-lane",
        Codex,
        "marketplace list",
        (1, "sudo: a password is required"),
    );
    ops.lanes.hang = Some(("foreman-routed".to_owned(), Codex));
    ops.lanes.wrapper_replies.insert(
        "foreman-routed".to_owned(),
        Ok(CmdOutput {
            exit_code: EXIT_USAGE_OR_ERROR,
            stdout: String::new(),
            stderr: "~/.local/bin/gh must be a regular file without symlinks\n".to_owned(),
        }),
    );
    let mut args = default_args();
    args.releases_dir = Some(founder_home.join(".local/share/vulcancode/releases"));
    args.skip_services = true;
    args.skip_doctor = true;

    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

    assert_eq!((code, out.status), (EXIT_USAGE_OR_ERROR, "failed"));
    for (name, status) in [
        ("plugin-claude@foreman-lane", "ok"),
        ("plugin-codex@foreman-lane", "failed"),
        ("plugin-agy@foreman-lane", "ok"),
        ("plugin-claude@foreman-routed", "ok"),
        ("plugin-codex@foreman-routed", "failed"),
        ("plugin-agy@foreman-routed", "skipped"),
        ("gh-wrapper@foreman-lane", "ok"),
        ("gh-wrapper@foreman-routed", "failed"),
    ] {
        assert_eq!(
            step_status(&out, name),
            Some(status),
            "{name}: {:#?}",
            out.steps
        );
    }
    for step in out.steps.iter().filter(|s| s.status == "failed") {
        assert!(
            step.detail.contains("; fix: "),
            "{}: {}",
            step.step,
            step.detail
        );
    }
    let detail = |name: &str| &out.steps.iter().find(|s| s.step == name).unwrap().detail;
    for (name, failing) in [
        (
            "plugin-codex@foreman-lane",
            " codex plugin marketplace list --json`",
        ),
        (
            "plugin-codex@foreman-routed",
            " codex plugin list --marketplace vulcancode-local --json`",
        ),
    ] {
        assert!(detail(name).contains(failing), "{name}: {}", detail(name));
        assert!(!detail(name).contains("codex plugin list --json"), "{name}");
    }
    for (user, host) in [
        ("foreman-lane", Claude),
        ("foreman-lane", Agy),
        ("foreman-routed", Claude),
    ] {
        assert!(
            lane_marker(&ops, user, host).contains("foreman-distribution-0.266.6"),
            "{user}/{host:?}"
        );
    }
    let shared = lane_pair::release_root(&env.lane_releases_dir, "0.266.6");
    let mut dir = shared.as_path();
    while dir != env.lane_releases_dir.parent().unwrap() {
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o005, 0o005, "{dir:?}");
        dir = dir.parent().unwrap();
    }
    let commands = lane_commands(&ops);
    let bin = env.current_exe.as_ref().unwrap().display();
    for user in ["foreman-lane", "foreman-routed"] {
        assert!(commands.contains(&format!(
            "{user}: {bin} __foreman-lane-gh-wrapper --foreman-bin {bin}"
        )));
    }
    assert!(
        commands
            .iter()
            .all(|c| !c.contains(founder_home.to_str().unwrap())),
        "{commands:#?}"
    );
    let plan = |user: &str, host: &str| {
        commands
            .iter()
            .find(|c| c.starts_with(&format!("{user}: ")) && c.contains(&format!(" plan {host}")))
            .unwrap()
            .clone()
    };
    assert!(plan("foreman-lane", "claude").ends_with(&format!(
        "{} plan claude --previous {} --json",
        shared.join("install.mjs").display(),
        old.display()
    )));
    assert!(!plan("foreman-lane", "agy").contains("--previous"));
    let codex_lists: Vec<_> = commands
        .iter()
        .filter(|c| c.contains(" codex plugin list"))
        .collect();
    assert!(!codex_lists.is_empty());
    assert!(
        codex_lists
            .iter()
            .all(|c| c.ends_with(" codex plugin list --marketplace vulcancode-local --json")),
        "{codex_lists:#?}"
    );
    let record = lane_record(&env);
    assert_eq!(record.release, "0.266.6");
    assert_eq!(record.accounts, ["foreman-lane", "foreman-routed"]);
    assert!(record.gh_wrapper_checked);
    assert_eq!(
        record.failed,
        [
            "plugin-codex@foreman-lane",
            "plugin-codex@foreman-routed",
            "gh-wrapper@foreman-routed"
        ]
    );
}

#[test]
fn rerun_on_the_installed_version_repairs_lane_pair_without_force() {
    use HarnessKind::Claude;
    for (name, users, existing, expected, account) in [
        (
            "primary behind",
            ["foreman-lane", "foreman-routed"],
            "foreman-lane",
            (EXIT_OK, "up-to-date"),
            ("lane-plugins@foreman-routed", "skipped"),
        ),
        (
            "primary missing",
            ["foreman-gone", "foreman-routed"],
            "foreman-routed",
            (EXIT_USAGE_OR_ERROR, "failed"),
            ("lane-plugins@foreman-gone", "failed"),
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, Platform::MacOs);
        env.current_version = "0.266.6".to_owned();
        let releases = tmp.path().join("releases");
        let installed = lane_pair::release_root(&releases, "0.266.6");
        write_release(&installed, "installed");
        let planted = lane_pair::release_root(&env.lane_releases_dir, "0.266.6");
        write_release(&planted, "planted");
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.status = lane_status(&users);
        ops.lanes
            .account(existing, &tmp.path().join("lane"), &[Claude]);
        ops.lanes.install(existing, Claude, &planted);
        let args = || {
            let mut args = default_args();
            args.releases_dir = Some(releases.clone());
            args
        };

        let (out, code) = execute_upgrade(test_rpc(true), args(), &env, &ops).unwrap();

        assert_eq!((code, out.status), expected, "{name}: {:#?}", out.steps);
        assert_eq!(step_status(&out, account.0), Some(account.1), "{name}");
        let absent_wrapper = account.0.replace("lane-plugins@", "gh-wrapper@");
        assert_eq!(
            step_status(&out, &absent_wrapper),
            Some(account.1),
            "{name}"
        );
        assert_eq!(
            step_status(&out, &format!("gh-wrapper@{existing}")),
            Some("ok"),
            "{name}"
        );
        let record = lane_record(&env);
        assert!(record.gh_wrapper_checked, "{name}");
        assert_eq!(record.accounts, [existing], "{name}");
        assert_eq!(
            record.failed.contains(&absent_wrapper),
            account.1 == "failed",
            "{name}"
        );
        let bin = env.current_exe.as_ref().unwrap().display();
        assert!(lane_commands(&ops).contains(&format!(
            "{existing}: {bin} __foreman-lane-gh-wrapper --foreman-bin {bin}"
        )));
        assert!(
            lane_marker(&ops, existing, Claude).contains("installed"),
            "{name}: the lane gets your verified release, not the planted copy"
        );
        assert_eq!(
            fs::read(planted.join("release.json")).unwrap(),
            fs::read(installed.join("release.json")).unwrap(),
            "{name}"
        );
        let installs = || {
            lane_commands(&ops)
                .iter()
                .filter(|c| c.contains(" plugin install "))
                .count()
        };
        assert_eq!(installs(), 1, "{name}");

        let (out, _) = execute_upgrade(test_rpc(true), args(), &env, &ops).unwrap();
        assert_eq!(out.status, expected.1, "{name}");
        assert_eq!(installs(), 1, "{name}: a current lane is left alone");
        assert!(
            !ops.calls.borrow().iter().any(|c| c == "download"),
            "{name}"
        );
    }
}

#[test]
fn same_version_repairs_the_distribution_and_lane_pair_using_only_distribution_assets() {
    for corrupt in [false, true] {
        let tmp = TempDir::new().unwrap();
        let env = make_env(&tmp, Platform::MacOs);
        let version = &env.current_version;
        let releases = tmp.path().join("releases");
        let dist = lane_pair::release_root(&releases, version);
        if corrupt {
            write_release(&dist, "corrupt");
            write_file(&dist.join("release.json"), "invalid json", 0o644);
        }
        let mut ops = FakeOps::new_happy(version, "aarch64-apple-darwin");
        ops.release_result
            .borrow_mut()
            .as_mut()
            .unwrap()
            .assets
            .retain(|asset| asset.name.starts_with("foreman-distribution-"));
        ops.status = lane_status(&["foreman-lane"]);
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane-home"),
            &[HarnessKind::Claude],
        );
        let args = UpgradeArgs {
            releases_dir: Some(releases),
            ..default_args()
        };

        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

        assert_eq!(
            (code, out.status),
            (EXIT_OK, "up-to-date"),
            "corrupt={corrupt}"
        );
        let tar = format!("foreman-distribution-{version}.tar.gz");
        assert_eq!(
            *ops.downloaded_assets.borrow(),
            [tar.clone(), format!("{tar}.sha256")]
        );
        for step in [
            "verify-checksums",
            "verify-archives",
            "distribution-extract",
            "distribution-verify",
            "link-skills",
            "plugin-claude",
            "plugin-claude@foreman-lane",
            "doctor",
        ] {
            assert_eq!(
                step_status(&out, step),
                Some("ok"),
                "{step}: corrupt={corrupt}"
            );
        }
        assert!(
            lane_marker(&ops, "foreman-lane", HarnessKind::Claude)
                .contains(&format!("foreman-distribution-{version}"))
        );
        assert_eq!(lane_record(&env).release, *version);
    }
}

#[test]
fn lane_release_is_not_shared_through_a_directory_others_can_change() {
    for (name, untrusted) in [("writable by others", false), ("symlink", true)] {
        let tmp = TempDir::new().unwrap();
        let env = make_env(&tmp, Platform::MacOs);
        let elsewhere = tmp.path().join("elsewhere");
        create_dirs(&elsewhere);
        create_dirs(env.lane_releases_dir.parent().unwrap());
        if untrusted {
            symlink(&elsewhere, &env.lane_releases_dir).unwrap();
        } else {
            fs::create_dir(&env.lane_releases_dir).unwrap();
            fs::set_permissions(&env.lane_releases_dir, fs::Permissions::from_mode(0o777)).unwrap();
        }
        let old = tmp.path().join("old");
        write_release(&old, "old");
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.status = lane_status(&["foreman-lane"]);
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane"),
            &[HarnessKind::Claude],
        );
        ops.lanes.install("foreman-lane", HarnessKind::Claude, &old);
        let mut args = default_args();
        args.releases_dir = Some(tmp.path().join("releases"));
        args.skip_services = true;
        args.skip_doctor = true;

        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{name}");
        let step = out.steps.iter().find(|s| s.step == "lane-plugins").unwrap();
        assert_eq!(step.status, "failed", "{name}");
        assert!(step.detail.contains("; fix: "), "{name}: {}", step.detail);
        assert!(
            lane_commands(&ops)
                .iter()
                .all(|command| command.contains(" __foreman-lane-gh-wrapper ")),
            "{name}"
        );
        assert_eq!(
            step_status(&out, "gh-wrapper@foreman-lane"),
            Some("ok"),
            "{name}"
        );
        assert_eq!(lane_record(&env).failed, ["lane-plugins"], "{name}");
    }
}

#[test]
fn a_release_others_can_change_never_runs_and_lane_dirs_never_block_a_founder_upgrade() {
    type Setup = fn(&Path, &mut UpgradeEnv) -> PathBuf;
    let rows: [(&str, &str, &[&str], Setup, bool); 11] = [
        (
            "a link out of the lane tree",
            "0.266.6",
            &["foreman-lane"],
            |tmp, env| {
                let elsewhere = tmp.join("elsewhere");
                write_release(&lane_pair::release_root(&elsewhere, "0.266.6"), "outside");
                create_dirs(&env.lane_releases_dir);
                symlink(&elsewhere, env.lane_releases_dir.join("nested")).unwrap();
                env.lane_releases_dir.join("nested")
            },
            false,
        ),
        (
            "a version directory others can write",
            "0.266.5",
            &["foreman-lane"],
            |tmp, _| {
                let releases = tmp.join("releases");
                write_release(&lane_pair::release_root(&releases, "0.266.6"), "planted");
                fs::set_permissions(releases.join("0.266.6"), fs::Permissions::from_mode(0o777))
                    .unwrap();
                releases
            },
            false,
        ),
        (
            "an ancestor others can write",
            "0.266.5",
            &["foreman-lane"],
            |tmp, _| {
                fs::create_dir(tmp.join("open")).unwrap();
                fs::set_permissions(tmp.join("open"), fs::Permissions::from_mode(0o777)).unwrap();
                tmp.join("open/releases")
            },
            false,
        ),
        (
            "an absent lane tree under a directory others can write",
            "0.266.5",
            &["foreman-lane"],
            |tmp, env| {
                fs::create_dir(tmp.join("shared")).unwrap();
                fs::set_permissions(tmp.join("shared"), fs::Permissions::from_mode(0o777)).unwrap();
                env.lane_releases_dir.clone()
            },
            false,
        ),
        (
            "a distribution directory others can write",
            "0.266.5",
            &["foreman-lane"],
            |tmp, _| {
                let releases = tmp.join("releases");
                let dist = lane_pair::release_root(&releases, "0.266.6");
                write_release(&dist, "planted");
                fs::set_permissions(&dist, fs::Permissions::from_mode(0o777)).unwrap();
                releases
            },
            false,
        ),
        (
            "an install.mjs others can write",
            "0.266.6",
            &["foreman-lane"],
            |tmp, _| {
                let releases = tmp.join("releases");
                let dist = lane_pair::release_root(&releases, "0.266.6");
                write_release(&dist, "planted");
                fs::set_permissions(dist.join("install.mjs"), fs::Permissions::from_mode(0o666))
                    .unwrap();
                releases
            },
            false,
        ),
        (
            "a symlinked install.mjs",
            "0.266.6",
            &["foreman-lane"],
            |tmp, _| {
                let releases = tmp.join("releases");
                let dist = lane_pair::release_root(&releases, "0.266.6");
                write_release(&dist, "planted");
                fs::write(tmp.join("other.mjs"), "// another account's\n").unwrap();
                fs::remove_file(dist.join("install.mjs")).unwrap();
                symlink(tmp.join("other.mjs"), dist.join("install.mjs")).unwrap();
                releases
            },
            false,
        ),
        (
            "a symlinked target version on a host without lanes",
            "0.266.6",
            &[],
            |tmp, _| {
                let releases = tmp.join("releases");
                let elsewhere = tmp.join("elsewhere");
                create_dirs(&releases);
                create_dirs(&elsewhere);
                symlink(elsewhere, releases.join("0.266.6")).unwrap();
                releases
            },
            false,
        ),
        (
            "a private version directory behind a link",
            "0.266.5",
            &["foreman-lane"],
            |tmp, _| {
                let private = tmp.join("private/releases");
                write_release(&lane_pair::release_root(&private, "0.266.6"), "private");
                fs::set_permissions(private.join("0.266.6"), fs::Permissions::from_mode(0o700))
                    .unwrap();
                symlink(&private, tmp.join("link")).unwrap();
                tmp.join("link")
            },
            false,
        ),
        (
            "a previous distribution others can write",
            "0.266.5",
            &["foreman-lane"],
            |tmp, _| {
                let releases = tmp.join("releases");
                write_release(&lane_pair::release_root(&releases, "0.266.6"), "target");
                let previous = lane_pair::release_root(&releases, "0.266.4");
                write_release(&previous, "previous");
                fs::set_permissions(&previous, fs::Permissions::from_mode(0o777)).unwrap();
                releases
            },
            false,
        ),
        (
            "no lane accounts and an unusable lane tree path",
            "0.266.6",
            &[],
            |tmp, env| {
                fs::write(tmp.join("not-a-dir"), "").unwrap();
                env.lane_releases_dir = tmp.join("not-a-dir/releases");
                tmp.join("releases")
            },
            true,
        ),
    ];
    for (name, current, users, setup, proceeds) in rows {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, Platform::MacOs);
        env.current_version = current.to_owned();
        let old = tmp.path().join("old");
        write_release(&old, "old");
        let releases = setup(tmp.path(), &mut env);
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.status = lane_status(users);
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane"),
            &[HarnessKind::Claude],
        );
        ops.lanes.install("foreman-lane", HarnessKind::Claude, &old);
        let mut args = default_args();
        args.releases_dir = Some(releases);
        args.skip_services = true;
        args.skip_doctor = true;
        let before = files_under(tmp.path());

        let code = match execute_upgrade(test_rpc(true), args, &env, &ops) {
            Ok((_, code)) => code,
            Err(_) => EXIT_USAGE_OR_ERROR,
        };

        if proceeds {
            assert_eq!(code, EXIT_OK, "{name}");
            continue;
        }
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{name}");
        assert!(ops.downloaded_assets.borrow().is_empty(), "{name}");
        assert!(
            ops.node_calls.borrow().is_empty(),
            "{name}: no installer ran"
        );
        assert!(lane_commands(&ops).is_empty(), "{name}");

        let after = files_under(tmp.path());
        let state =
            resolve_foreman_state_dir_from(None, env.home.as_deref().map(Path::as_os_str)).unwrap();
        for (path, entry) in &before {
            assert_eq!(after.get(path), Some(entry), "{name}: {path:?} changed");
        }
        for path in after.keys().filter(|p| !before.contains_key(*p)) {
            assert!(
                state.starts_with(path) || path.starts_with(&state),
                "{name}: {path:?} was created"
            );
        }
    }
}

/// Mode and contents of every entry under `dir`, without following links.
fn files_under(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let body = if meta.is_file() {
                fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            if meta.is_dir() {
                dirs.push(path.clone());
            }
            out.insert(path, (meta.mode(), body));
        }
    }
    out
}

#[test]
fn lane_hosts_run_from_the_path_and_executables_foremand_launches_them_with() {
    use HarnessKind::{Agy, Claude, Codex};
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let old = lane_pair::release_root(&env.lane_releases_dir, "0.266.5");
    write_release(&old, "old");
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.status = RefCell::new(Ok(Some(json!({
        "lanes": [],
        "lane_users": ["foreman-lane"],
        "lane_path": "/opt/lane/bin:/usr/bin:/bin",
        "harness_commands": {"codex": "/opt/tools/bin/codex"},
    }))));
    ops.lanes.bin = [
        (Claude, "/opt/lane/bin/claude".to_owned()),
        (Codex, "/opt/tools/bin/codex".to_owned()),
    ]
    .into();
    ops.lanes.account(
        "foreman-lane",
        &tmp.path().join("lane"),
        &[Claude, Codex, Agy],
    );
    ops.lanes.install("foreman-lane", Claude, &old);
    ops.lanes.install("foreman-lane", Codex, &old);
    let mut args = default_args();
    args.releases_dir = Some(tmp.path().join("releases"));
    args.skip_services = true;
    args.skip_doctor = true;

    let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    for (name, status) in [
        ("plugin-claude@foreman-lane", "ok"),
        ("plugin-codex@foreman-lane", "ok"),
        ("plugin-agy@foreman-lane", "skipped"),
    ] {
        assert_eq!(step_status(&out, name), Some(status), "{name}");
    }
    for host in [Claude, Codex] {
        assert!(
            lane_marker(&ops, "foreman-lane", host).contains("foreman-distribution-0.266.6"),
            "{host:?}"
        );
    }
}

#[test]
fn printed_commands_reach_the_shell_as_the_same_words() {
    let args: Vec<String> = [
        "plain-1.2:/x=y@z%+,_",
        "a;b",
        "x|y&z",
        "(c)",
        "*?[",
        "~",
        "#",
        "it's",
        "a b",
        "$(echo injected)",
        "`id`",
        "\\",
        "",
    ]
    .map(str::to_owned)
    .to_vec();
    let out = Command::new("/bin/sh")
        .args(["-c", &format!("printf '%s\\n' {}", quote_posix_argv(&args))])
        .output()
        .unwrap();
    let printed = String::from_utf8(out.stdout).unwrap();
    assert_eq!(printed.lines().collect::<Vec<_>>(), args, "{printed}");
}

#[test]
fn a_failed_lane_probe_quotes_its_command_and_the_fix_for_its_cause() {
    use HarnessKind::Claude;
    const LIST: &str = " claude plugin list --json`";
    const MARKETPLACES: &str = " claude plugin marketplace list --json`";

    type Setup = fn(&mut FakeLanes, &Path);
    let rows: [(&str, Setup, &str, &str); 9] = [
        (
            "exits non-zero",
            |l, _| {
                l.reply(
                    "foreman-lane",
                    Claude,
                    "plugin list",
                    (1, "sudo: a password is required"),
                )
            },
            LIST,
            "run",
        ),
        (
            "times out",
            |l, _| l.hang = Some(("foreman-lane".to_owned(), Claude)),
            LIST,
            "run",
        ),
        (
            "prints invalid JSON",
            |l, _| l.reply("foreman-lane", Claude, "plugin list", (0, "Plugins: pair")),
            LIST,
            "output",
        ),
        (
            "prints no list",
            |l, _| l.reply("foreman-lane", Claude, "plugin list", (0, "{}")),
            LIST,
            "output",
        ),
        (
            "lists two Pair plugins",
            |l, _| {
                let pair = |dir| json!({"id": "pair@vulcancode-local", "enabled": true, "installPath": dir});
                let list = json!([pair("/a/pair"), pair("/b/pair")]).to_string();
                l.reply("foreman-lane", Claude, "plugin list", (0, &list));
            },
            LIST,
            "output",
        ),
        (
            "registers two marketplace roots",
            |l, _| {
                let root = |dir| json!({"name": "vulcancode-local", "installLocation": dir});
                let list = json!([root("/a/claude"), root("/b/claude")]).to_string();
                l.reply("foreman-lane", Claude, "marketplace list", (0, &list));
            },
            MARKETPLACES,
            "marketplace",
        ),
        (
            "registers a release outside the lane releases",
            |_, _| {},
            MARKETPLACES,
            "marketplace",
        ),
        (
            "registers a release others can write",
            |l, lane_releases| {
                let previous = lane_pair::release_root(lane_releases, "0.266.5");
                write_release(&previous, "previous");
                fs::set_permissions(&previous, fs::Permissions::from_mode(0o777)).unwrap();
                l.install("foreman-lane", Claude, &previous);
            },
            "foreman-distribution-0.266.5",
            "trust",
        ),
        (
            "registers a release that is gone",
            |l, lane_releases| {
                let previous = lane_pair::release_root(lane_releases, "0.266.5");
                write_release(&previous, "previous");
                l.install("foreman-lane", Claude, &previous);
                fs::remove_dir_all(&previous).unwrap();
            },
            "release 0.266.5",
            "marketplace",
        ),
    ];
    for (name, setup, command, cause) in rows {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, Platform::MacOs);
        env.current_version = "0.266.6".to_owned();
        let releases = tmp.path().join("releases");
        write_release(&lane_pair::release_root(&releases, "0.266.6"), "installed");
        let old = tmp.path().join("old");
        write_release(&old, "old");
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        ops.status = lane_status(&["foreman-lane"]);
        ops.lanes
            .account("foreman-lane", &tmp.path().join("lane"), &[Claude]);
        ops.lanes.install("foreman-lane", Claude, &old);
        setup(&mut ops.lanes, &env.lane_releases_dir);
        let mut args = default_args();
        args.releases_dir = Some(releases);
        args.skip_services = true;
        args.skip_doctor = true;

        let (out, _) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

        let step = out
            .steps
            .iter()
            .find(|s| s.step == "plugin-claude@foreman-lane")
            .unwrap();
        assert_eq!(step.status, "failed", "{name}");
        let (problem, fix) = step
            .detail
            .split_once("; fix: ")
            .unwrap_or_else(|| panic!("{name}: {}", step.detail));
        assert!(problem.contains(command), "{name}: {problem}");
        assert_eq!(fix.contains("sudoers"), cause == "run", "{name}: {fix}");
        let plans = lane_commands(&ops);
        assert!(
            !plans.iter().any(|c| c.contains(" plan ")),
            "{name}: {plans:#?}"
        );
        assert_eq!(
            fix.contains("vulcancode-local"),
            cause == "marketplace",
            "{name}: {fix}"
        );
    }
}

#[test]
fn a_failed_lane_install_prints_a_remedy_the_shell_reads_back_verbatim() {
    let tmp = TempDir::new().unwrap();
    let mut env = make_env(&tmp, Platform::MacOs);
    env.lane_releases_dir = tmp.path().join("shared $(echo injected) 'q';x/releases");
    let old = lane_pair::release_root(&env.lane_releases_dir, "0.266.5");
    write_release(&old, "old");
    let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.status = lane_status(&["foreman-lane"]);
    ops.lanes.account(
        "foreman-lane",
        &tmp.path().join("lane"),
        &[HarnessKind::Claude],
    );
    ops.lanes.install("foreman-lane", HarnessKind::Claude, &old);
    ops.lanes.reply(
        "foreman-lane",
        HarnessKind::Claude,
        "plugin install",
        (1, "sudo: a password is required"),
    );
    let mut args = default_args();
    args.releases_dir = Some(tmp.path().join("releases"));
    args.skip_services = true;
    args.skip_doctor = true;

    let (out, _) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

    let detail = &out
        .steps
        .iter()
        .find(|s| s.step == "plugin-claude@foreman-lane")
        .unwrap()
        .detail;
    let command = detail
        .split_once("from / run `")
        .and_then(|(_, rest)| rest.split_once('`'))
        .unwrap_or_else(|| panic!("{detail}"))
        .0;
    let words = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("for word in {command}; do printf '%s\\n' \"$word\"; done"),
        ])
        .output()
        .unwrap();
    let words = String::from_utf8(words.stdout).unwrap();
    let words: Vec<&str> = words.lines().collect();
    let previous = words.iter().position(|w| *w == "--previous").unwrap();
    assert_eq!(words[previous + 1], old.to_str().unwrap(), "{words:?}");
    assert!(!words.contains(&"injected"), "{words:?}");
    assert_eq!(words[..2], ["/usr/bin/sudo", "-n"]);
}

#[test]
fn check_and_dry_run_show_lane_steps_without_changing_them() {
    let lane = Some(json!({"lanes": [], "lane_users": ["foreman-lane"]}));
    let none = Some(json!({"lanes": [], "lane_users": []}));
    for (name, check, status, current, expected) in [
        (
            "check behind",
            true,
            lane.clone(),
            false,
            Some(("plugin-claude@foreman-lane", "behind")),
        ),
        (
            "check current",
            true,
            lane.clone(),
            true,
            Some(("plugin-claude@foreman-lane", "ok")),
        ),
        (
            "dry-run behind",
            false,
            lane.clone(),
            false,
            Some(("plugin-claude@foreman-lane", "planned")),
        ),
        (
            "dry-run current wrapper in a custom prefix",
            false,
            lane.clone(),
            true,
            Some(("plugin-claude@foreman-lane", "planned")),
        ),
        (
            "dry-run no host",
            false,
            lane,
            false,
            Some(("plugin-codex@foreman-lane", "skipped")),
        ),
        ("no lane accounts", false, none, false, None),
        (
            "foremand down",
            true,
            None,
            false,
            Some(("lane-plugins", "skipped")),
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut env = make_env(&tmp, Platform::MacOs);
        if current && !check {
            env.current_exe = Some(tmp.path().join("custom=prefix/bin/foreman"));
        }
        let agent = user_service_manifest_path(env.platform, env.home.as_deref()).unwrap();
        write_file(&agent, "<plist/>", 0o644);
        let releases = tmp.path().join("releases");
        let installed = lane_pair::release_root(&releases, "0.266.5");
        write_release(&installed, "installed");
        let old = tmp.path().join("old");
        write_release(&old, "old");
        let mut ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
        *ops.status.borrow_mut() = Ok(status);
        ops.lanes.account(
            "foreman-lane",
            &tmp.path().join("lane"),
            &[HarnessKind::Claude],
        );
        if !current {
            ops.lanes.wrapper_replies.insert(
                "foreman-lane".to_owned(),
                Ok(CmdOutput {
                    exit_code: EXIT_FINDINGS,
                    stdout: String::new(),
                    stderr: "~/.local/bin/gh is missing\n".to_owned(),
                }),
            );
        }
        ops.lanes.install(
            "foreman-lane",
            HarnessKind::Claude,
            if current { &installed } else { &old },
        );
        let before = lane_marker(&ops, "foreman-lane", HarnessKind::Claude);
        let mut args = default_args();
        args.mode.check = check;
        args.mode.dry_run = !check;
        args.releases_dir = Some(releases);

        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();

        assert_eq!(code, EXIT_OK, "{name}");
        if expected.is_some_and(|(step, _)| step.starts_with("plugin-")) {
            let step = out
                .steps
                .iter()
                .find(|step| step.step == "gh-wrapper@foreman-lane")
                .unwrap();
            assert_eq!(
                step.status,
                if current {
                    "ok"
                } else if check {
                    "behind"
                } else {
                    "planned"
                },
                "{name}"
            );
            if !current {
                assert!(step.detail.contains("~/.local/bin/gh is missing"), "{name}");
            }
            let bin = env.current_exe.as_ref().unwrap();
            let program = if current && !check {
                format!("-C {} ./foreman", bin.parent().unwrap().display())
            } else {
                bin.display().to_string()
            };
            assert!(
                lane_commands(&ops).contains(&format!(
                    "foreman-lane: {program} __foreman-lane-gh-wrapper --check --foreman-bin {}",
                    bin.display()
                )),
                "{name}"
            );
        }
        let lane_steps: Vec<_> = out
            .steps
            .iter()
            .filter(|s| s.step.contains('@') || s.step == "lane-plugins")
            .map(|s| (s.step.as_str(), s.status))
            .collect();
        match expected {
            Some(step) => assert!(lane_steps.contains(&step), "{name}: {lane_steps:?}"),
            None => assert!(lane_steps.is_empty(), "{name}: {lane_steps:?}"),
        }
        if !check && let Some((step, _)) = expected {
            let index = |name| out.steps.iter().position(|s| s.step == name).unwrap();
            assert!(index("service-foremand") < index(step));
            assert!(index(step) < index("doctor"));
        }
        assert_eq!(
            lane_marker(&ops, "foreman-lane", HarnessKind::Claude),
            before,
            "{name}"
        );
        assert!(
            lane_commands(&ops)
                .iter()
                .all(|c| !c.contains(" plan ") && !c.contains(" install ")),
            "{name}"
        );
        assert!(!env.lane_releases_dir.exists(), "{name}");
    }
}

#[test]
fn installed_foreman_without_the_wrapper_helper_is_stale_only_in_read_only_modes() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let releases = tmp.path().join("releases");
    write_release(
        &lane_pair::release_root(&releases, &env.current_version),
        "installed",
    );
    let mut ops = FakeOps::new_happy(&env.current_version, "aarch64-apple-darwin");
    ops.status = lane_status(&["foreman-lane"]);
    ops.lanes
        .account("foreman-lane", &tmp.path().join("lane"), &[]);
    ops.lanes.wrapper_replies.insert(
        "foreman-lane".to_owned(),
        Ok(CmdOutput {
            exit_code: EXIT_USAGE_OR_ERROR,
            stdout: String::new(),
            stderr: "error: unrecognized subcommand '__foreman-lane-gh-wrapper'\n\nUsage: foreman [OPTIONS] [COMMAND]\n".to_owned(),
        }),
    );

    for (check, dry_run, status, exit) in [
        (true, false, "behind", EXIT_OK),
        (false, true, "planned", EXIT_OK),
        (false, false, "failed", EXIT_USAGE_OR_ERROR),
    ] {
        let args = UpgradeArgs {
            mode: UpgradeModeFlags { check, dry_run },
            releases_dir: Some(releases.clone()),
            skip_services: true,
            skip_doctor: true,
            ..default_args()
        };
        let (out, code) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
        let step = out
            .steps
            .iter()
            .find(|step| step.step == "gh-wrapper@foreman-lane")
            .unwrap();
        assert_eq!(
            (code, step.status),
            (exit, status),
            "{}: {}",
            out.mode,
            step.detail
        );
        if check || dry_run {
            assert!(
                step.detail
                    .contains(env.current_exe.as_ref().unwrap().to_str().unwrap())
            );
            assert!(step.detail.contains("foreman upgrade"));
        } else {
            assert_eq!(lane_record(&env).failed, ["gh-wrapper@foreman-lane"]);
        }
    }
}
