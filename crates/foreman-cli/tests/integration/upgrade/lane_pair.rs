use std::fs;

use super::*;

#[test]
fn digest_command_skips_files_that_are_not_regular() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("skills")).unwrap();
    fs::write(tmp.path().join("skills/SKILL.md"), "review\n").unwrap();
    nix::unistd::mkfifo(
        &tmp.path().join("plugin.json"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    std::os::unix::fs::symlink("skills/SKILL.md", tmp.path().join("link.md")).unwrap();
    let args = digest_args(tmp.path());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let out =
        crate::doctor::run_command_bounded("/usr/bin/env", &args, LANE_COMMAND_TIMEOUT).unwrap();

    let files: Vec<&str> = out
        .stdout
        .lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(_, file)| file)
        .collect();
    assert_eq!(files, ["./skills/SKILL.md"], "{}", out.stderr);
}

#[test]
fn listing_distinguishes_a_missing_command_from_a_host_that_exits_127() {
    let env = LaneEnv::from_status(&Value::Null);
    for (diagnostic, missing) in [
        ("env: codex: No such file or directory", true),
        ("env: ‘codex’: No such file or directory", true),
        ("codex: dependent tool not found", false),
    ] {
        let result = run_host(
            &|_| {
                Ok(CmdOutput {
                    exit_code: 127,
                    stdout: String::new(),
                    stderr: diagnostic.to_owned(),
                })
            },
            "lane",
            HarnessKind::Codex,
            &env,
            &["plugin", "list", "--json"],
        );
        assert_eq!(
            result.is_ok_and(|listing| listing.is_none()),
            missing,
            "{diagnostic}"
        );
    }
}

#[test]
fn a_nonzero_digest_command_cannot_confirm_the_installed_plugin() {
    let env = LaneEnv::from_status(&Value::Null);
    let home = Path::new("/example");
    let lane = LaneHost {
        user: "lane",
        host: HarnessKind::Agy,
        home,
        env: &env,
    };
    let digest = "f".repeat(64);
    let reference = BTreeMap::from([("SKILL.md".to_owned(), digest.clone())]);
    for (exit, expected) in [
        (0, LanePair::Current),
        (1, LanePair::Stale),
        (-1, LanePair::Stale),
    ] {
        let run = |args: &[String]| {
            if args.first().is_some_and(|arg| arg.starts_with("PATH=")) {
                return Ok(CmdOutput {
                    exit_code: 0,
                    stdout: r#"[{"name":"pair","enabled":true,"path":"/example/pair"}]"#.to_owned(),
                    stderr: String::new(),
                });
            }
            Ok(CmdOutput {
                exit_code: exit,
                stdout: format!("{digest}  ./SKILL.md\n"),
                stderr: String::new(),
            })
        };
        let result = lane_pair(&run, &lane, Some(&reference));
        assert_eq!(result.unwrap(), expected, "{exit}");
    }
}
