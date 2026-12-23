use super::sidecar_migration::{APPLY, DRY_RUN, VERSION};
use super::sidecar_restart::{forget_calls, routine_host};
use super::*;

const SAME: &str = "digest 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Clone, Copy, Debug)]
enum Fault {
    None,
    Mode(u32),
    HardLink,
    Acl,
}

impl Fault {
    fn apply(self, helper: &Path) {
        match self {
            Self::None => {}
            Self::Mode(mode) => {
                fs::set_permissions(helper, fs::Permissions::from_mode(mode)).unwrap();
            }
            Self::HardLink => fs::hard_link(helper, helper.with_extension("other-link")).unwrap(),
            Self::Acl => {
                let mut chmod = Command::new("/bin/chmod");
                let status = chmod
                    .args(["+a", "everyone allow write"])
                    .arg(helper)
                    .status();
                assert!(status.unwrap().success());
            }
        }
    }
}

#[test]
fn a_helper_is_replaced_unless_a_trusted_copy_reports_the_release_digest() {
    let hex = SAME.strip_prefix("digest ").unwrap();
    let mut cases = vec![
        (SAME.to_owned(), Fault::None, false),
        (
            format!("digest {}", hex.replace('0', "1")),
            Fault::None,
            true,
        ),
        ("legacy helper".to_owned(), Fault::None, true),
        (format!("failing {hex}"), Fault::None, true),
        (format!("digest {}", hex.to_uppercase()), Fault::None, true),
        (format!("digest {hex}0"), Fault::None, true),
        (format!("digest {hex} trailing"), Fault::None, true),
        ("digest ".to_owned() + &"z".repeat(64), Fault::None, true),
        (SAME.to_owned(), Fault::Mode(0o775), true),
        (SAME.to_owned(), Fault::Mode(0o757), true),
        (SAME.to_owned(), Fault::Mode(0o700), true),
        (SAME.to_owned(), Fault::Mode(0o4755), true),
        (SAME.to_owned(), Fault::HardLink, true),
    ];
    if cfg!(target_os = "macos") {
        cases.push((SAME.to_owned(), Fault::Acl, true));
    }
    let tmp = TempDir::new().unwrap();
    let host = routine_host(&tmp);
    let helpers = [&host.env.roles_helper, &host.env.rundir_helper];
    let steps = ["roles-helper", "rundir-helper"];
    for (contents, fault, replaced) in &cases {
        let case = format!("{contents:?} {fault:?}");
        forget_calls(&host.ops);
        let installed = format!("{contents}\nbuild 1");
        for helper in helpers {
            fs::remove_file(helper).unwrap();
            write_file(helper, &installed, 0o755);
            fault.apply(helper);
        }
        let ran_untrusted = || {
            let queries = host.ops.digest_queries.borrow();
            !matches!(fault, Fault::None)
                && queries
                    .iter()
                    .any(|(path, ran)| helpers.contains(&path) && *ran == installed)
        };

        let (out, _) = host.upgrade(DRY_RUN);
        let prompts = out.sudo_prompts.unwrap();
        let prompted: Vec<_> = prompts.iter().map(|prompt| prompt.step.as_str()).collect();
        let foreseeable = *replaced && !contents.starts_with("digest 1");
        let expected = if foreseeable { &steps[..] } else { &[] };
        assert_eq!(prompted, expected, "{case}");
        assert!(!ran_untrusted(), "{case}");

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
        assert!(!ran_untrusted(), "{case}");
        let sudo = host.ops.service_calls.borrow().iter().any(|call| call.0);
        assert_eq!(sudo, *replaced, "{case}");
        for (step, helper) in steps.into_iter().zip(helpers) {
            assert_eq!(step_status(&out, step), Some("ok"), "{case}: {step}");
            let current = fs::read_to_string(helper).unwrap();
            let release = format!("{SAME}\nbuild 2");
            assert_eq!(current == release, *replaced, "{case}: {step}");
            let _ = fs::remove_file(helper.with_extension("other-link"));
        }
    }
}

#[test]
fn a_symlinked_helper_is_neither_run_nor_replaced() {
    let tmp = TempDir::new().unwrap();
    let host = routine_host(&tmp);
    let target = tmp.path().join("elsewhere");
    write_file(&target, SAME, 0o755);
    fs::remove_file(&host.env.roles_helper).unwrap();
    symlink(&target, &host.env.roles_helper).unwrap();

    for mode in [DRY_RUN, APPLY] {
        let (out, _) = host.upgrade(mode);
        assert_eq!(step_status(&out, "roles-helper"), Some("failed"));
    }
    assert!(host.ops.service_calls.borrow().iter().all(|call| !call.0));
    let queries = host.ops.digest_queries.borrow();
    assert!(
        queries
            .iter()
            .all(|(path, _)| *path != host.env.roles_helper)
    );
}

#[test]
fn a_same_version_dry_run_prompts_exactly_when_the_repair_replaces_a_helper() {
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    host.env.current_version = VERSION.to_owned();
    let share = host
        .prefix
        .join("share/foreman/libexec/foreman-roles-helper");
    for (installed, release, replaced) in [
        (SAME, Some(SAME), false),
        (SAME, Some("digest-changed"), true),
        ("legacy build 1", Some(SAME), true),
        (SAME, Some("legacy build 1"), true),
        ("legacy build 2", Some("legacy build 1"), true),
        ("legacy build 1", Some("legacy build 1"), false),
        ("legacy build 1", None, false),
    ] {
        let case = format!("{installed}, {release:?}");
        write_file(&host.env.roles_helper, installed, 0o755);
        fs::remove_file(&share).unwrap_or_default();
        if let Some(release) = release {
            write_file(&share, release, 0o755);
        }
        forget_calls(&host.ops);

        let (out, _) = host.upgrade(DRY_RUN);
        assert_eq!(out.target_assets_inspected, Some(true), "{case}");
        let prompts = out.sudo_prompts.unwrap();
        let steps: Vec<_> = prompts.iter().map(|prompt| prompt.step.as_str()).collect();
        let expected = if replaced { &["roles-helper"][..] } else { &[] };
        assert_eq!(steps, expected, "{case}");

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
        assert_eq!(out.target_assets_inspected, None, "{case}");
        let sudo = host.ops.service_calls.borrow().iter().any(|call| call.0);
        assert_eq!(sudo, replaced, "{case}");
    }
}

#[test]
fn a_forced_dry_run_does_not_take_the_local_release_for_the_download() {
    let names = ["roles-helper", "rundir-helper"];
    for (installed, prompted) in [("legacy build 1", &names[..]), (SAME, &[])] {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        host.env.current_version = VERSION.to_owned();
        host.force = true;
        for helper in [&host.env.roles_helper, &host.env.rundir_helper] {
            write_file(helper, installed, 0o755);
        }
        for name in names {
            let share = format!("share/foreman/libexec/foreman-{name}");
            fs::remove_file(host.prefix.join(share)).unwrap();
        }

        let (out, _) = host.upgrade(DRY_RUN);
        assert_eq!(out.target_assets_inspected, Some(false), "{installed}");
        let prompts = out.sudo_prompts.unwrap();
        let steps: Vec<_> = prompts.iter().map(|prompt| prompt.step.as_str()).collect();
        assert_eq!(steps, prompted, "{installed}");

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{installed}: {:#?}", out.steps);
        let sudo = host.ops.service_calls.borrow().iter().any(|call| call.0);
        assert_eq!(sudo, !prompted.is_empty(), "{installed}");
    }
}

#[test]
fn a_rollback_to_a_release_without_digests_installs_its_exact_helpers_once() {
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    for name in ["foreman-roles-helper", "foreman-rundir-helper"] {
        host.ops.native_assets.insert(
            format!("share/foreman/libexec/{name}"),
            "legacy 0.319.0".to_owned(),
        );
    }
    for replaced in [true, false] {
        host.ops.service_calls.take();
        let (out, code) = host.upgrade(APPLY);
        assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
        assert_eq!(
            host.ops.service_calls.borrow().iter().any(|call| call.0),
            replaced
        );
        for helper in [&host.env.roles_helper, &host.env.rundir_helper] {
            assert_eq!(fs::read_to_string(helper).unwrap(), "legacy 0.319.0");
        }
    }
}
