use std::iter::repeat_n;

use super::rundir_checks::SOCKET;
use super::sidecar_migration::{
    APPLY, DRY_RUN, Host, SERVICES, VERSION, bundled, edited, root_launched,
};
use super::*;

const PREFIXES: [&str; 5] = ["broker", "relay", "reviewer", "qa", "diag"];
const PINGS: [&str; 5] = [
    "broker.ping",
    "relay.ping",
    "reviewer.ping",
    "qa.ping",
    "diag.ping",
];
const DIGEST: &str = "digest 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const FOREVER: usize = 1000;
const RELOAD: [&str; 2] = ["bootout", "bootstrap"];
const UNINSPECTED: &str = "only checked after download";

/// A provisioned host whose next release changes only the bytes of its binaries.
pub(super) fn routine_host(tmp: &TempDir) -> Host {
    let mut host = Host::upgrading_from_root_sidecars(tmp, Some(SOCKET)).with_share(bundled);
    for service in SERVICES {
        host.install(service, &bundled(service));
    }
    host.load_foremand();
    for (installed, name) in [
        (host.env.roles_helper.clone(), "foreman-roles-helper"),
        (host.env.rundir_helper.clone(), "foreman-rundir-helper"),
    ] {
        write_file(&installed, &format!("{DIGEST}\nbuild 1"), 0o755);
        host.ops.native_assets.insert(
            format!("share/foreman/libexec/{name}"),
            format!("{DIGEST}\nbuild 2"),
        );
    }
    let (out, code) = host.upgrade(APPLY);
    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    host.ops.sidecars = FakeSidecars::default();
    forget_calls(&host.ops);
    host
}

pub(super) fn forget_calls(ops: &FakeOps) {
    ops.service_calls.take();
    ops.restart_log.take();
    ops.sleep_calls.take();
    ops.sidecar_timeouts.take();
    ops.digest_queries.take();
}

fn restart_services(host: &Host) -> UpgradeOutput {
    let run = UpgradeRun::prepare(test_rpc(true), default_args(), &host.env, &host.ops).unwrap();
    let changed = services::ManifestChanges {
        mode: services::ServiceMode::Upgrade,
        ..Default::default()
    };
    let mut steps = Vec::new();
    services::restart(&run, &changed, true, &mut steps).unwrap();
    run.output("upgraded", None, steps)
}

fn with_arguments(plist: &str, args: &[&str]) -> String {
    let mut plist = plist::Value::from_reader_xml(plist.as_bytes()).unwrap();
    let args = args.iter().map(|arg| plist::Value::from(*arg)).collect();
    let keys = plist.as_dictionary_mut().unwrap();
    keys.insert("ProgramArguments".to_owned(), plist::Value::Array(args));
    let mut xml = Vec::new();
    plist.to_writer_xml(&mut xml).unwrap();
    String::from_utf8(xml).unwrap()
}

fn unreachable() -> SidecarResult {
    Err(SidecarCallError::Unreachable(
        "connection refused".to_owned(),
    ))
}

fn stale() -> SidecarResult {
    Ok(sidecar_reply(100, "generation-0"))
}

fn script(ops: &FakeOps, op: &'static str, replies: impl IntoIterator<Item = SidecarResult>) {
    let replies = replies.into_iter().collect();
    ops.sidecars.scripted.borrow_mut().insert(op, replies);
}

fn prompts(out: &UpgradeOutput) -> Vec<&str> {
    let prompts = out.sudo_prompts.as_ref().unwrap();
    assert!(prompts.iter().all(|prompt| !prompt.reason.is_empty()));
    prompts.iter().map(|prompt| prompt.step.as_str()).collect()
}

fn sudo_calls(ops: &FakeOps) -> Vec<String> {
    let calls = ops.service_calls.borrow();
    let sudo = calls.iter().filter(|(sudo, _, _)| *sudo);
    sudo.map(|(_, program, args)| format!("{program} {}", args.join(" ")))
        .collect()
}

#[test]
fn a_routine_upgrade_needs_no_sudo_and_confirms_each_sidecar_before_the_next_restart() {
    let tmp = TempDir::new().unwrap();
    let host = routine_host(&tmp);

    let (out, _) = host.upgrade(DRY_RUN);
    assert_eq!(prompts(&out), [""; 0]);
    let json = serde_json::to_value(&out).unwrap();
    assert_eq!(json["sudo_prompts"], json!([]));
    assert_eq!(json["target_assets_inspected"], false);
    let summary = format_human_summary(&out);
    assert!(summary.contains("sudo prompts: none"));
    assert!(summary.contains(UNINSPECTED));
    assert!(host.ops.service_calls.borrow().is_empty());
    assert!(
        !host
            .ops
            .restart_log
            .borrow()
            .iter()
            .any(|op| op.ends_with(".restart"))
    );
    forget_calls(&host.ops);

    let (out, code) = host.upgrade(APPLY);

    assert_eq!(
        (code, out.status),
        (EXIT_OK, "upgraded"),
        "{:#?}",
        out.steps
    );
    assert_eq!(sudo_calls(&host.ops), [""; 0]);
    assert!(host.ops.sudo_installs.borrow().is_empty());
    let mut expected: Vec<_> = PREFIXES
        .iter()
        .flat_map(|prefix| ["ping", "restart", "ping"].map(|verb| format!("{prefix}.{verb}")))
        .collect();
    let foremand = format!("gui/{}", host.env.uid);
    expected.push(format!(
        "bootout {foremand}/com.vulcancodehq.foreman.foremand"
    ));
    expected.push(format!("bootstrap {foremand}"));
    assert_eq!(*host.ops.restart_log.borrow(), expected);
    for service in SERVICES {
        let step = format!("service-{service}");
        assert_eq!(step_status(&out, &step), Some("ok"), "{service}");
    }
    let json = serde_json::to_value(&out).unwrap();
    for dry_run_only in ["sudo_prompts", "target_assets_inspected"] {
        assert!(json.get(dry_run_only).is_none(), "{dry_run_only}");
    }
}

#[test]
fn a_broker_restart_counts_only_with_a_new_process_and_a_new_generation() {
    let reply = |peer_pid, pid: Value, generation: Value| {
        Ok(SidecarReply {
            peer_pid,
            result: json!({"pid": pid, "generation": generation, "restart_supported": true}),
        })
    };
    let (old, new) = (json!("generation-0"), json!("generation-1"));
    let stale: [(&str, SidecarResult); 9] = [
        ("draining", reply(Some(100), json!(100), old.clone())),
        ("same generation", reply(Some(101), json!(101), old)),
        ("same process", reply(Some(100), json!(100), new.clone())),
        ("same kernel pid", reply(Some(100), json!(101), new.clone())),
        (
            "same reported pid",
            reply(Some(101), json!(100), new.clone()),
        ),
        ("no pid", reply(None, Value::Null, new)),
        ("no generation", reply(Some(101), json!(101), Value::Null)),
        ("throttled", unreachable()),
        (
            "closing",
            Err(SidecarCallError::Failed("end of file".to_owned())),
        ),
    ];
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    let cases = stale.iter().flat_map(|(case, answer)| {
        [(3, true), (FOREVER, false)].map(|(count, recovers)| (case, answer, count, recovers))
    });
    for (case, answer, count, recovers) in cases {
        let case = format!("{case}, {count} times");
        forget_calls(&host.ops);
        host.ops.sidecars = FakeSidecars::default();
        let replies = std::iter::once(self::stale()).chain(repeat_n(answer.clone(), count));
        script(&host.ops, "broker.ping", replies);

        let out = restart_services(&host);

        assert_eq!(sudo_calls(&host.ops), [""; 0], "{case}");
        let log = host.ops.restart_log.borrow();
        let others = log.iter().filter(|call| !call.starts_with("broker."));
        let others = others.count();
        if recovers {
            let confirmed = log.iter().rposition(|call| call == "broker.ping").unwrap();
            assert_eq!(confirmed, 2 + count, "{case}: {log:?}");
            assert_eq!(others, 4 * 3 + 2, "{case}: {log:?}");
        } else {
            let waited: Duration = host.ops.sleep_calls.borrow().iter().sum();
            assert!(waited >= Duration::from_secs(15), "{case}: {waited:?}");
            assert_eq!(others, 0, "{case}: {log:?}");
        }
        for service in SERVICES.into_iter().chain(["foremand"]) {
            let expected = match service {
                _ if recovers => "ok",
                "brokerd" => "failed",
                _ => "skipped",
            };
            let step = format!("service-{service}");
            assert_eq!(step_status(&out, &step), Some(expected), "{case}: {step}");
        }
    }
    for (case, answer) in &stale[..3] {
        for (count, recovers) in [(3, true), (FOREVER, false)] {
            let case = format!("new plist, {case}, {count} times");
            let tmp = TempDir::new().unwrap();
            let mut host = routine_host(&tmp);
            host.release_plist("brokerd", edited(bundled("brokerd")));
            let replies = std::iter::once(self::stale()).chain(repeat_n(answer.clone(), count));
            script(&host.ops, "broker.ping", replies);

            let (out, code) = host.upgrade(APPLY);

            let expected = if recovers {
                EXIT_OK
            } else {
                EXIT_USAGE_OR_ERROR
            };
            assert_eq!(code, expected, "{case}: {:#?}", out.steps);
            let log = host.ops.restart_log.borrow();
            let pings = log.iter().filter(|call| *call == "broker.ping").count();
            assert_eq!(pings, if recovers { 2 + count } else { 1 + 75 }, "{case}");
            assert_eq!(log[0], "broker.ping", "{case}");
            assert_eq!(host.launchctl_calls("brokerd"), RELOAD, "{case}");
            let restarted = log.iter().any(|call| call == "relay.restart");
            assert_eq!(restarted, recovers, "{case}");
            let foremand = !host.launchctl_calls("foremand").is_empty();
            assert_eq!(foremand, recovers, "{case}");
        }
    }
}

#[test]
fn a_dependent_that_never_answers_fails_without_holding_back_the_others() {
    type Prepare = fn(&mut Host, &str);
    let unchanged: Prepare = |_, _| {};
    let new_plist: Prepare = |host, service| host.release_plist(service, edited(bundled(service)));
    let edited_plist: Prepare = |host, service| host.install(service, &edited(bundled(service)));
    let cases = [
        (
            "the old process stays",
            unchanged,
            stale(),
            stale(),
            &[][..],
        ),
        (
            "unreachable before and after the fallback",
            unchanged,
            unreachable(),
            unreachable(),
            &RELOAD,
        ),
        (
            "unreachable with local edits that keep the socket",
            edited_plist,
            unreachable(),
            unreachable(),
            &RELOAD,
        ),
        (
            "a new plist and no answer",
            new_plist,
            stale(),
            unreachable(),
            &RELOAD,
        ),
        (
            "a new plist and the old process",
            new_plist,
            stale(),
            stale(),
            &RELOAD,
        ),
    ];
    for (case, prepare, before, after, launchctl) in cases {
        for broken in [
            [("relayd", "relay.ping"), ("qad", "qa.ping")],
            [("reviewerd", "reviewer.ping"), ("diagd", "diag.ping")],
        ] {
            let case = format!("{case}: {broken:?}");
            let tmp = TempDir::new().unwrap();
            let mut host = routine_host(&tmp);
            host.skip_doctor = true;
            for (service, ping) in broken {
                prepare(&mut host, service);
                let replies =
                    std::iter::once(before.clone()).chain(repeat_n(after.clone(), FOREVER));
                script(&host.ops, ping, replies);
            }

            let (out, code) = host.upgrade(APPLY);

            assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
            for service in SERVICES.into_iter().chain(["foremand"]) {
                let is_broken = broken.iter().any(|(name, _)| *name == service);
                let step = step_status(&out, &format!("service-{service}")).unwrap();
                let expected = if is_broken { "failed" } else { "ok" };
                assert_eq!(step, expected, "{case}: {service}");
                if is_broken {
                    assert_eq!(host.launchctl_calls(service), launchctl, "{case}");
                }
            }
        }
    }
}

#[test]
fn a_dependent_plist_that_rolls_back_does_not_hold_back_the_others() {
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    host.release_plist("relayd", edited(bundled("relayd")));
    host.ops.bootstrap_failures.set(4);

    let (out, code) = host.upgrade(APPLY);

    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(step_status(&out, "plist-relayd"), Some("failed"));
    for service in ["brokerd", "reviewerd", "qad", "diagd", "foremand"] {
        let step = format!("service-{service}");
        assert_eq!(step_status(&out, &step), Some("ok"), "{service}");
    }
}

#[test]
fn an_edited_plist_that_never_used_the_default_socket_restarts_without_waiting_for_it() {
    let tmp = TempDir::new().unwrap();
    let host = routine_host(&tmp);
    for (service, prefix) in SERVICES.into_iter().zip(PREFIXES) {
        let moved = format!("/var/run/foreman/custom-{prefix}/");
        let plist = bundled(service).replace(&format!("/var/run/foreman/{prefix}/"), &moved);
        host.install(service, &plist);
    }
    for ping in PINGS {
        script(&host.ops, ping, repeat_n(unreachable(), FOREVER));
    }

    let (out, code) = host.upgrade(APPLY);

    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    for service in SERVICES {
        assert_eq!(host.launchctl_calls(service), RELOAD, "{service}");
    }
    assert!(host.ops.sleep_calls.borrow().is_empty());
}

#[test]
fn a_new_dependent_plist_waits_for_the_restarted_broker() {
    for (new_broker_plist, dependents) in [
        (false, &SERVICES[1..2]),
        (false, &SERVICES[1..]),
        (true, &SERVICES[1..]),
    ] {
        let case = format!("new_broker_plist={new_broker_plist}, {dependents:?}");
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        let reload = |prefix: &str, service: &str| {
            [
                format!("{prefix}.ping"),
                format!("bootout system/com.vulcancodehq.foreman.{service}"),
                "bootstrap system".to_owned(),
                format!("{prefix}.ping"),
            ]
        };
        let mut expected = if new_broker_plist {
            host.release_plist("brokerd", edited(bundled("brokerd")));
            reload("broker", "brokerd").to_vec()
        } else {
            ["ping", "restart", "ping"]
                .map(|verb| format!("broker.{verb}"))
                .to_vec()
        };
        for (service, prefix) in SERVICES.into_iter().zip(PREFIXES) {
            if dependents.contains(&service) {
                host.release_plist(service, edited(bundled(service)));
                expected.extend(reload(prefix, service));
            }
        }

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
        let log = host.ops.restart_log.borrow();
        assert_eq!(log[..expected.len()], expected, "{case}");
        assert!(
            log[expected.len()..]
                .iter()
                .all(|call| !call.starts_with("broker.")),
            "{case}: {log:?}"
        );
        for service in SERVICES.into_iter().chain(["foremand"]) {
            let step = format!("service-{service}");
            let statuses = out.steps.iter().filter(|s| s.step == step);
            let statuses: Vec<_> = statuses.map(|step| step.status).collect();
            assert_eq!(statuses, ["ok"], "{case}: {service}");
        }
    }
}

#[test]
fn an_upgrade_touches_nothing_that_depends_on_a_broker_that_did_not_restart() {
    type Break = fn(&mut Host);
    let cases: [(&str, Break); 10] = [
        ("the old process stays", |host| {
            script(&host.ops, "broker.ping", repeat_n(stale(), FOREVER));
        }),
        ("restart refused", |host| {
            let refused = SidecarCallError::Failed("forbidden".to_owned());
            script(&host.ops, "broker.restart", [Err(refused)]);
        }),
        ("local edits, the default socket and no answer", |host| {
            host.install("brokerd", &edited(bundled("brokerd")));
            script(&host.ops, "broker.ping", repeat_n(unreachable(), FOREVER));
        }),
        ("fallback reload fails", |host| {
            host.ops.sidecars.legacy = true;
            host.ops.bootstrap_failures.set(4);
        }),
        ("new plist and no answer", |host| {
            host.release_plist("brokerd", edited(bundled("brokerd")));
            let replies = std::iter::once(stale()).chain(repeat_n(unreachable(), FOREVER));
            script(&host.ops, "broker.ping", replies);
        }),
        ("new plist rolled back", |host| {
            host.release_plist("brokerd", edited(bundled("brokerd")));
            host.ops.bootstrap_failures.set(4);
        }),
        ("new plist and no rollback", |host| {
            host.release_plist("brokerd", edited(bundled("brokerd")));
            host.ops.bootstrap_failures.set(8);
        }),
        ("new plist not written", |host| {
            host.release_plist("brokerd", edited(bundled("brokerd")));
            host.ops.service_fail_on = Some(host.manifest("brokerd").display().to_string());
        }),
        ("no service account", |host| {
            host.ops.absent_account = Some("foreman-broker");
        }),
        ("directories not ready", |host| {
            let dir = host.env.rundir_roots.run_dir.join("broker");
            fs::remove_dir_all(&dir).unwrap();
            symlink(&host.env.temp_dir, &dir).unwrap();
        }),
    ];
    for (case, break_broker) in cases {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        for service in ["relayd", "qad"] {
            host.release_plist(service, edited(bundled(service)));
        }
        let before = SERVICES.map(|service| fs::read(host.manifest(service)).unwrap());
        host.skip_doctor = true;
        break_broker(&mut host);

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
        let failed = |step: &&str| step_status(&out, step) == Some("failed");
        assert!(
            ["plist-brokerd", "service-brokerd"].iter().any(failed),
            "{case}: {:#?}",
            out.steps
        );
        for (service, before) in SERVICES.into_iter().zip(before).skip(1) {
            let after = fs::read(host.manifest(service)).unwrap();
            assert_eq!(after, before, "{case}: {service}");
        }
        for service in SERVICES.into_iter().skip(1).chain(["foremand"]) {
            assert!(
                host.launchctl_calls(service).is_empty(),
                "{case}: {service}"
            );
            let step = step_status(&out, &format!("service-{service}"));
            let blocked =
                case == "directories not ready" && ["reviewerd", "diagd"].contains(&service);
            let expected = if blocked { "failed" } else { "skipped" };
            assert_eq!(step, Some(expected), "{case}: {service}");
        }
        let log = host.ops.restart_log.borrow();
        let is_rpc = |call: &&String| call.contains(".ping") || call.contains(".restart");
        assert!(
            log.iter()
                .filter(is_rpc)
                .all(|call| call.starts_with("broker.")),
            "{case}: {log:?}"
        );
    }
}

#[test]
fn a_same_version_run_confirms_a_migrated_broker_before_it_migrates_the_others() {
    let tmp = TempDir::new().unwrap();
    let host =
        Host::upgrading_from_root_sidecars(&tmp, Some(SOCKET)).with_binaries_already_installed();
    for service in SERVICES {
        host.install(service, &root_launched(service));
    }
    host.load_foremand();
    script(&host.ops, "broker.ping", repeat_n(stale(), FOREVER));

    let (out, code) = host.upgrade(APPLY);

    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(step_status(&out, "service-brokerd"), Some("failed"));
    assert_eq!(host.launchctl_calls("brokerd"), ["bootout", "bootstrap"]);
    for service in ["relayd", "reviewerd", "qad", "diagd", "foremand"] {
        assert!(host.launchctl_calls(service).is_empty(), "{service}");
        let step = format!("service-{service}");
        assert_eq!(step_status(&out, &step), Some("skipped"), "{service}");
    }

    host.ops.sidecars.scripted.take();
    let (out, code) = host.upgrade(APPLY);

    assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
    assert_eq!(host.launchctl_calls("brokerd"), ["bootout", "bootstrap"]);
    for service in ["relayd", "reviewerd", "qad", "diagd", "foremand"] {
        assert_eq!(host.launchctl_calls(service), RELOAD, "{service}");
    }
}

#[test]
fn root_launched_sidecars_are_confirmed_on_the_sockets_that_their_plists_name() {
    for rollback in [true, false] {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        for service in SERVICES {
            if rollback {
                host.release_plist(service, root_launched(service));
            } else {
                host.install(service, &edited(root_launched(service)));
            }
        }

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "rollback={rollback}: {:#?}", out.steps);
        for service in SERVICES {
            assert_eq!(host.launchctl_calls(service), RELOAD, "{service}");
        }
        assert!(host.ops.sleep_calls.borrow().is_empty());
    }
}

#[test]
fn only_a_plist_that_names_another_socket_excuses_an_unreachable_sidecar() {
    let tmp = TempDir::new().unwrap();
    let host = routine_host(&tmp);
    for (service, ping, flag, key, directory, socket) in [
        (
            "brokerd",
            "broker.ping",
            "--socket",
            "socket_path",
            "broker",
            "broker.sock",
        ),
        (
            "qad",
            "qa.ping",
            "--founder-socket",
            "founder_socket_path",
            "qa",
            "qa-founder.sock",
        ),
    ] {
        let default = format!("/var/run/foreman/{directory}/{socket}");
        let config = |name: &str, body: Value| {
            let path = tmp.path().join(format!("{service}-{name}.json"));
            write_file(&path, &body.to_string(), 0o600);
            path.to_str().unwrap().to_owned()
        };
        let silent = config("silent", json!({"repositories": []}));
        let empty = config("empty", json!({key: ""}));
        let same = config("same", json!({key: default}));
        let other = config("other", json!({key: "/custom/sidecar.sock"}));
        let absent = tmp.path().join("absent.json");
        let absent = absent.to_str().unwrap();
        let cases: [(&[&str], bool); 14] = [
            (&[], true),
            (&[flag, &default], true),
            (&[&format!("{flag}={default}")], true),
            (&[flag, &format!("/private{default}")], true),
            (&[flag, &format!("/var/run/foreman/{socket}")], true),
            (&["--config", &silent], true),
            (&["--config", &empty], true),
            (&["--config", &same], true),
            (&["--config", absent], true),
            (&["--config", &other, flag, &default], true),
            (&["--config", &other], false),
            (&[&format!("--config={other}")], false),
            (&[flag, "/custom/sidecar.sock"], false),
            (&["--config", &same, flag, "/custom/sidecar.sock"], false),
        ];
        for (args, must_answer) in cases {
            forget_calls(&host.ops);
            let program = format!("/usr/local/bin/foreman-{service}");
            let args = [&[program.as_str()], args].concat();
            host.install(service, &with_arguments(&bundled(service), &args));
            script(&host.ops, ping, repeat_n(unreachable(), FOREVER));

            let out = restart_services(&host);

            let expected = if must_answer { "failed" } else { "ok" };
            let step = format!("service-{service}");
            assert_eq!(step_status(&out, &step), Some(expected), "{args:?}");
            assert_eq!(host.launchctl_calls(service), RELOAD, "{args:?}");
            let waited = !host.ops.sleep_calls.borrow().is_empty();
            assert_eq!(waited, must_answer, "{args:?}");
        }
    }
}

fn custom_socket_config(service: &str) -> String {
    let key = if service == "qad" {
        "founder_socket_path"
    } else {
        "socket_path"
    };
    json!({key: "/custom/sidecar.sock"}).to_string()
}

fn padded(body: &str, size: usize) -> String {
    let padding = " ".repeat(size - body.len());
    format!("{body}{padding}")
}

fn configured_plist(service: &str, config: &Path) -> String {
    let program = format!("/usr/local/bin/foreman-{service}");
    let args = [&program, "--config", config.to_str().unwrap()];
    with_arguments(&bundled(service), &args)
}

#[test]
fn a_config_that_the_sidecar_rejects_does_not_excuse_it_from_answering() {
    type Write = fn(&Path, &str);
    let accepted_by_all = &SERVICES[..];
    let accepted_as_private = &SERVICES[..2];
    let accepted_as_system = &SERVICES[2..];
    let cases: [(&str, Write, &[&str]); 11] = [
        (
            "private",
            |path, body| write_file(path, body, 0o600),
            accepted_by_all,
        ),
        (
            "readable by everyone",
            |path, body| write_file(path, body, 0o644),
            accepted_as_system,
        ),
        (
            "over 256 KiB",
            |path, body| write_file(path, &padded(body, 256 * 1024 + 1), 0o600),
            accepted_as_private,
        ),
        (
            "over 1 MiB",
            |path, body| write_file(path, &padded(body, 1024 * 1024 + 1), 0o600),
            &[],
        ),
        ("missing", |_, _| {}, &[]),
        (
            "malformed",
            |path, body| write_file(path, &format!("{body}}}"), 0o600),
            &[],
        ),
        (
            "group-writable",
            |path, body| write_file(path, body, 0o620),
            &[],
        ),
        (
            "world-writable",
            |path, body| write_file(path, body, 0o602),
            &[],
        ),
        (
            "in a world-writable directory",
            |path, body| {
                write_file(path, body, 0o600);
                let mode = fs::Permissions::from_mode(0o777);
                fs::set_permissions(path.parent().unwrap(), mode).unwrap();
            },
            &[],
        ),
        (
            "symlink",
            |path, body| {
                let target = path.with_extension("target");
                write_file(&target, body, 0o600);
                symlink(target, path).unwrap();
            },
            &[],
        ),
        (
            "named pipe",
            |path, _| nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap(),
            &[],
        ),
    ];
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    host.skip_doctor = true;
    for (case, write, accepting) in cases {
        let dir = tmp.path().join(case);
        create_dirs(&dir);
        for service in SERVICES {
            write(
                &dir.join(format!("{service}.json")),
                &custom_socket_config(service),
            );
        }
        for configured in [&SERVICES[..1], &SERVICES[1..]] {
            forget_calls(&host.ops);
            host.ops.sidecars = FakeSidecars::default();
            for (service, ping) in SERVICES.into_iter().zip(PINGS) {
                if configured.contains(&service) {
                    let config = dir.join(format!("{service}.json"));
                    host.install(service, &configured_plist(service, &config));
                    script(&host.ops, ping, repeat_n(unreachable(), FOREVER));
                } else {
                    host.install(service, &bundled(service));
                }
            }

            let (out, code) = host.upgrade(APPLY);

            let excused = |service: &&str| accepting.contains(service);
            let expected = if configured.iter().all(excused) {
                EXIT_OK
            } else {
                EXIT_USAGE_OR_ERROR
            };
            assert_eq!(code, expected, "{case}: {:#?}", out.steps);
            for (service, ping) in SERVICES.into_iter().zip(PINGS) {
                if !configured.contains(&service) {
                    continue;
                }
                let excused = excused(&service);
                let step = step_status(&out, &format!("service-{service}"));
                let expected = if excused { "ok" } else { "failed" };
                assert_eq!(step, Some(expected), "{case}: {service}");
                let log = host.ops.restart_log.borrow();
                let pings = log.iter().filter(|call| *call == ping).count();
                assert_eq!(pings, if excused { 1 } else { 1 + 75 }, "{case}: {service}");
            }
        }
    }
}

#[test]
fn a_config_excuses_a_sidecar_only_with_the_owner_that_the_sidecar_expects() {
    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    let (owner, other) = (current_euid(), current_euid() + 1);
    let renamed = "renamed-account";
    let write = |service: &str| {
        let config = tmp.path().join(format!("{service}.json"));
        write_file(&config, &custom_socket_config(service), 0o600);
        configured_plist(service, &config)
    };
    let mut check = |service: &str, plist: &str, account, system, absent, excused: bool| {
        host.ops.rundir.as_mut().unwrap().owner.uid = account;
        host.ops.system_uid = system;
        host.ops.absent_account = absent;
        host.ops.sidecars = FakeSidecars::default();
        for (name, ping) in SERVICES.into_iter().zip(PINGS) {
            if name == service {
                host.install(name, plist);
                script(&host.ops, ping, repeat_n(unreachable(), FOREVER));
            } else {
                host.install(name, &bundled(name));
            }
        }

        let out = restart_services(&host);

        let step = step_status(&out, &format!("service-{service}"));
        let expected = if excused { "ok" } else { "failed" };
        let case = format!("{service}: account={account}, system={system}, absent={absent:?}");
        assert_eq!(step, Some(expected), "{case}");
    };
    for service in SERVICES {
        let plist = write(service);
        let is_private = SERVICES[..2].contains(&service);
        let accepts_root = service == "relayd" && owner == 0;
        check(service, &plist, owner, other, None, is_private);
        check(
            service,
            &plist,
            other,
            owner,
            None,
            !is_private || accepts_root,
        );
        check(service, &plist, other, other, None, accepts_root);
    }
    let plist = write("brokerd").replace("foreman-broker<", &format!("{renamed}<"));
    check(
        "brokerd",
        &plist,
        owner,
        other,
        Some("foreman-broker"),
        true,
    );
    check("brokerd", &plist, owner, other, Some(renamed), false);
}

#[test]
fn the_wait_for_a_successor_ends_after_75_seconds_however_slow_the_calls_are() {
    for (call_time, calls, last_timeout) in [
        (Duration::ZERO, 75, Duration::from_secs(1)),
        (Duration::from_millis(400), 54, Duration::from_millis(800)),
        (Duration::from_millis(2500), 22, Duration::from_millis(1500)),
        (Duration::from_secs(3), 19, Duration::from_secs(3)),
        (Duration::from_secs(60), 19, Duration::from_secs(3)),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        host.ops.sidecars.call_time = call_time;
        script(&host.ops, "relay.ping", repeat_n(stale(), FOREVER));

        let (out, _) = host.upgrade(APPLY);

        assert_eq!(step_status(&out, "service-relayd"), Some("failed"));
        let timeouts = host.ops.sidecar_timeouts.borrow();
        let polls: Vec<_> = timeouts
            .iter()
            .filter(|(op, _)| op == "relay.ping")
            .skip(1)
            .map(|(_, timeout)| *timeout)
            .collect();
        assert_eq!(polls.len(), calls, "{call_time:?}");
        assert_eq!(polls.last(), Some(&last_timeout), "{call_time:?}");
        let calling: Duration = polls.iter().map(|timeout| call_time.min(*timeout)).sum();
        let sleeping: Duration = host.ops.sleep_calls.borrow().iter().sum();
        assert_eq!(calling + sleeping, Duration::from_secs(75), "{call_time:?}");
    }
}

#[test]
fn a_refused_call_fails_loudly_instead_of_falling_back_to_sudo() {
    for op in ["broker.ping", "broker.restart", "relay.restart"] {
        let tmp = TempDir::new().unwrap();
        let host = routine_host(&tmp);
        let refuse = || {
            let refused = Err(SidecarCallError::Failed("forbidden".to_owned()));
            host.ops
                .sidecars
                .scripted
                .replace(BTreeMap::from([(op, VecDeque::from([refused]))]));
        };
        let service = format!("service-{}d", op.split('.').next().unwrap());
        refuse();
        let (out, _) = host.upgrade(DRY_RUN);
        assert_eq!(prompts(&out), [""; 0], "{op}");
        let previewed = if op.ends_with("ping") {
            "failed"
        } else {
            "planned"
        };
        assert_eq!(step_status(&out, &service), Some(previewed), "{op}");

        refuse();
        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{op}");
        assert_eq!(step_status(&out, &service), Some("failed"), "{op}");
        assert_eq!(sudo_calls(&host.ops), [""; 0], "{op}");
    }
}

#[test]
fn launchctl_restarts_what_cannot_restart_itself_and_the_dry_run_says_so() {
    type Prepare = fn(&mut Host);
    let services = SERVICES.map(|service| format!("service-{service}"));
    let cases: [(&str, Prepare); 3] = [
        ("legacy release", |host| host.ops.sidecars.legacy = true),
        ("unreachable", |host| host.ops.sidecars.unreachable = true),
        ("no UserName", |host| {
            for service in SERVICES {
                let plist = bundled(service);
                let (before, rest) = plist.split_once("    <key>UserName</key>\n").unwrap();
                let (_, after) = rest.split_once('\n').unwrap();
                host.install(service, &format!("{before}{after}"));
            }
        }),
    ];
    for (case, prepare) in cases {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        prepare(&mut host);

        let (out, _) = host.upgrade(DRY_RUN);
        assert_eq!(prompts(&out), services, "{case}");
        let summary = format_human_summary(&out);
        assert!(!summary.contains("sudo prompts: none"), "{case}");
        assert!(summary.contains(UNINSPECTED), "{case}");
        for prompt in out.sudo_prompts.as_ref().unwrap() {
            let line = format!("{}: {}", prompt.step, prompt.reason);
            assert!(summary.contains(&line), "{case}: {summary}");
        }
        assert!(host.ops.service_calls.borrow().is_empty(), "{case}");

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
        for service in SERVICES {
            assert_eq!(
                host.launchctl_calls(service),
                ["bootout", "bootstrap"],
                "{case}"
            );
        }
        assert_eq!(sudo_calls(&host.ops).len(), 2 * SERVICES.len(), "{case}");
        let log = host.ops.restart_log.borrow();
        assert!(
            !log.iter().any(|call| call.ends_with(".restart")),
            "{case}: {log:?}"
        );
    }

    for answer in [
        SidecarCallError::UnknownOp,
        SidecarCallError::Unreachable("connection refused".to_owned()),
    ] {
        let tmp = TempDir::new().unwrap();
        let host = routine_host(&tmp);
        let script = VecDeque::from([Err(answer)]);
        host.ops
            .sidecars
            .scripted
            .replace(BTreeMap::from([("qa.restart", script)]));
        let (out, code) = host.upgrade(APPLY);
        assert_eq!(code, EXIT_OK, "{:#?}", out.steps);
        assert_eq!(host.launchctl_calls("qad"), ["bootout", "bootstrap"]);
        assert_eq!(sudo_calls(&host.ops).len(), 2);
    }
}

#[test]
fn a_broker_reloaded_with_sudo_must_also_come_back_before_its_dependents_restart() {
    type Prepare = fn(&mut Host);
    let cases: [(&str, Prepare); 3] = [
        ("legacy release", |host| host.ops.sidecars.legacy = true),
        ("unreachable", |host| host.ops.sidecars.unreachable = true),
        ("new plist", |host| {
            host.install("brokerd", &root_launched("brokerd"))
        }),
    ];
    for (case, prepare) in cases {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        prepare(&mut host);
        let down = || {
            Err(SidecarCallError::Unreachable(
                "connection refused".to_owned(),
            ))
        };
        let first = if host.ops.sidecars.legacy {
            Ok(SidecarReply {
                peer_pid: Some(100),
                result: json!({"generation": "generation-0"}),
            })
        } else {
            down()
        };
        let script = std::iter::once(first)
            .chain(repeat_n(down(), FOREVER))
            .collect();
        host.ops
            .sidecars
            .scripted
            .replace(BTreeMap::from([("broker.ping", script)]));

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{case}");
        assert_eq!(
            step_status(&out, "service-brokerd"),
            Some("failed"),
            "{case}"
        );
        assert_eq!(
            host.launchctl_calls("brokerd"),
            ["bootout", "bootstrap"],
            "{case}"
        );
        for service in ["relayd", "reviewerd", "qad", "diagd", "foremand"] {
            assert!(
                host.launchctl_calls(service).is_empty(),
                "{case}: {service}"
            );
            let step = format!("service-{service}");
            assert_eq!(
                step_status(&out, &step),
                Some("skipped"),
                "{case}: {service}"
            );
        }
    }
}

#[test]
fn the_dry_run_names_every_other_step_that_needs_sudo() {
    type Prepare = fn(&mut Host);
    let cases: [(&str, Prepare, &[&str]); 8] = [
        (
            "protected prefix",
            |host| host.ops.prefix_writable = false,
            &["install-binaries"],
        ),
        (
            "root-launched plist",
            |host| host.install("relayd", &root_launched("relayd")),
            &["plist-relayd"],
        ),
        (
            "edited plists",
            |host| {
                for service in SERVICES {
                    host.install(service, &edited(bundled(service)));
                }
            },
            &[],
        ),
        (
            "missing boot job",
            |host| fs::remove_file(rundir::plist_path(&host.env.system_launchd_dir)).unwrap(),
            &["rundir"],
        ),
        (
            "missing directory",
            |host| fs::remove_dir(host.env.rundir_roots.log_dir.join("qad")).unwrap(),
            &["rundir"],
        ),
        (
            "missing helper",
            |host| fs::remove_file(&host.env.rundir_helper).unwrap(),
            &["rundir-helper"],
        ),
        (
            "leftover socket",
            |host| host.leave_dead_flat_socket("broker.sock"),
            &["legacy-sockets"],
        ),
        (
            "unloaded sidecars",
            |host| {
                host.ops.sidecars.unreachable = true;
                host.ops.loaded_services = Some(HashSet::new());
            },
            &[],
        ),
    ];
    for (case, prepare, expected) in cases {
        let tmp = TempDir::new().unwrap();
        let mut host = routine_host(&tmp);
        prepare(&mut host);
        let (out, _) = host.upgrade(DRY_RUN);
        assert_eq!(prompts(&out), expected, "{case}");
        assert!(host.ops.service_calls.borrow().is_empty(), "{case}");

        let (out, code) = host.upgrade(APPLY);

        assert_eq!(code, EXIT_OK, "{case}: {:#?}", out.steps);
        let asked =
            !sudo_calls(&host.ops).is_empty() || !host.ops.sudo_installs.borrow().is_empty();
        assert_eq!(asked, !expected.is_empty(), "{case}");
    }

    let tmp = TempDir::new().unwrap();
    let mut host = routine_host(&tmp);
    host.ops.sidecars.legacy = true;
    host.env.current_version = VERSION.to_owned();
    write_release(
        &lane_pair::release_root(&tmp.path().join("releases"), VERSION),
        "current",
    );
    let (out, _) = host.upgrade(DRY_RUN);
    assert_eq!(
        prompts(&out),
        [""; 0],
        "a same-version run restarts no sidecar"
    );
    assert_eq!(out.target_assets_inspected, Some(true));
    assert!(!format_human_summary(&out).contains(UNINSPECTED));

    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::Linux);
    for unit in ["foreman-relayd.service", "foreman-diagd.service"] {
        write_file(&env.system_systemd_dir.join(unit), "[Unit]\n", 0o644);
    }
    let mut ops = FakeOps::new_happy(VERSION, "x86_64-unknown-linux-gnu");
    ops.loaded_services = Some(HashSet::from(["foreman-relayd.service".to_owned()]));
    let args = UpgradeArgs {
        mode: DRY_RUN,
        ..default_args()
    };
    let (out, _) = execute_upgrade(test_rpc(true), args, &env, &ops).unwrap();
    assert_eq!(prompts(&out), ["service-relayd"]);
}

#[test]
fn real_sidecar_calls_report_the_peer_and_tell_unknown_from_refused_and_unreachable() {
    let tmp = TempDir::new().unwrap();
    let socket = tmp.path().join("relay.sock");
    let call = || {
        let timeout = Duration::from_secs(3);
        RealUpgradeOps.call_sidecar(SocketEndpoint::Relay, &socket, "relay.restart", timeout)
    };
    assert!(matches!(call(), Err(SidecarCallError::Unreachable(_))));

    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        for error in [None, Some("unknown_op"), Some("forbidden")] {
            let (mut stream, _) = listener.accept().unwrap();
            let frame = read_frame_sync(&mut stream, MAX_CONTROL_FRAME_BYTES)
                .unwrap()
                .unwrap();
            let request: RpcRequest = serde_json::from_slice(&frame).unwrap();
            assert_eq!(request.op(), Some("relay.restart"));
            assert_eq!(request.params, json!({}));
            let response = match error {
                None => RpcResponse::ok(request.id, json!({"ok": true, "pid": 7})),
                Some(code) => {
                    RpcResponse::err(request.id, foreman_protocol::RpcError::new(code, "no"))
                }
            };
            let encoded = serde_json::to_vec(&response).unwrap();
            write_frame_sync(&mut stream, &encoded, MAX_CONTROL_FRAME_BYTES).unwrap();
        }
    });
    let reply = call().unwrap();
    assert_eq!(reply.result["pid"], 7);
    if cfg!(target_os = "macos") {
        assert_eq!(reply.peer_pid, Some(std::process::id()));
    }
    assert!(matches!(call(), Err(SidecarCallError::UnknownOp)));
    assert!(matches!(call(), Err(SidecarCallError::Failed(_))));
    server.join().unwrap();
    assert!(matches!(call(), Err(SidecarCallError::Unreachable(_))));
}
