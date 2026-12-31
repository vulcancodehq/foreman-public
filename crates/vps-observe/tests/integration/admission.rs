use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use vps_observe::ObserveError;

use crate::support::{FULL_POLICY, Host, UNIT_LOGS, lane_logs, qa_log, review_log, second};

const DOCKER_PS: &str = r#"{"verb":"docker-ps"}"#;
const DOCKER_LOGS: &str = r#"{"verb":"docker-logs","container":"vmalert"}"#;

#[test]
fn any_argument_is_refused_before_the_request_is_read() {
    for args in [&["--version"][..], &["--help"], &[""], &["docker-ps", "x"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_vps-observe"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("vps-observe: arguments:"), "{stderr}");
    }
}

#[test]
fn a_request_has_a_size_limit_and_one_deadline() {
    let mut host = Host::new();
    let padded = format!("{DOCKER_PS:<4096}");
    assert_eq!(host.ask(&padded).0, Ok(()));
    let longer = format!("{DOCKER_PS:<4097}");
    assert_eq!(host.ask(&longer).0, Err(ObserveError::RequestTooLarge));
    assert_eq!(host.ask("").0, Err(ObserveError::InvalidRequest));

    host.config.limits.request_deadline = Duration::from_millis(20);
    let mut stalled = host.connect();
    let stdin = stalled.stdin.take().unwrap();
    std::io::Write::write_all(&mut &stdin, DOCKER_PS.as_bytes()).unwrap();
    assert_eq!(stalled.finish().0, Err(ObserveError::RequestTimeout));
    drop(stdin);
}

#[test]
fn a_client_without_a_request_occupies_one_of_eight_admission_slots() {
    let host = Host::new();
    let held: Vec<_> = (0..7)
        .map(|n| host.hold(&format!("admission-{n}")))
        .collect();
    let mut stalled = host.connect();
    let last = host.config.slot_dir.join("admission-7");
    while fs::metadata(&last).map_or(0, |file| file.len()) == 0 {
        thread::yield_now();
    }
    let refused = host.connect();
    assert_eq!(refused.thread.join().unwrap(), Err(ObserveError::Busy));
    drop(stalled.stop.take());
    assert_eq!(stalled.finish().0, Err(ObserveError::Terminated));
    assert_eq!(host.ask(DOCKER_PS).0, Ok(()));
    drop(held);
}

#[test]
fn streams_isolate_event_and_lane_slots_per_target_and_share_four_tails() {
    let host = Host::new();
    host.policy(&FULL_POLICY.replace("}", r#","targets":{"second":{"foreman_log_lane":true}}}"#));
    let events = r#"{"verb":"foreman-events"}"#;
    let second_events = second(events);
    let lane = lane_logs();
    let second_lane = second(&lane);
    let tails = ["tail-0", "tail-1", "tail-2", "tail-3"];
    let cases: [(&[&str], &[&str], &[&str]); 5] = [
        (
            &["foreman-events-prospector"],
            &[events],
            &[&second_events, &lane, &second_lane, UNIT_LOGS],
        ),
        (
            &["foreman-events-second"],
            &[&second_events],
            &[events, &lane, &second_lane, UNIT_LOGS],
        ),
        (
            &["active-lane-prospector"],
            &[&lane],
            &[&second_lane, events, &second_events, UNIT_LOGS],
        ),
        (
            &["active-lane-second"],
            &[&second_lane],
            &[&lane, events, &second_events, UNIT_LOGS],
        ),
        (
            &tails,
            &[UNIT_LOGS, DOCKER_LOGS],
            &[events, &second_events, &lane, &second_lane],
        ),
    ];
    for (slots, busy, free) in cases {
        let held: Vec<_> = slots.iter().map(|slot| host.hold(slot)).collect();
        for request in busy {
            assert_eq!(host.ask(request).0, Err(ObserveError::Busy), "{request}");
        }
        for request in free {
            assert_eq!(host.ask(request).0, Ok(()), "{request}");
        }
        drop(held);
    }
    let held: Vec<_> = tails[..3].iter().map(|slot| host.hold(slot)).collect();
    assert_eq!(host.ask(UNIT_LOGS).0, Ok(()));
    drop(held);
}

#[test]
fn starts_are_limited_per_slot() {
    static NOW_MS: AtomicU64 = AtomicU64::new(5_000);
    let mut host = Host::new();
    host.config.now_ms = || NOW_MS.load(Ordering::SeqCst);
    host.config.limits.admission_interval = Duration::from_millis(250);
    let start = || host.ask(DOCKER_PS).0;
    for round in 0..2 {
        for _ in 0..8 {
            assert_eq!(start(), Ok(()), "round {round}");
        }
        NOW_MS.fetch_add(249, Ordering::SeqCst);
        assert_eq!(start(), Err(ObserveError::Busy), "round {round}");
        NOW_MS.fetch_add(1, Ordering::SeqCst);
    }
    NOW_MS.store(0, Ordering::SeqCst);
    assert_eq!(start(), Ok(()), "a clock that restarted");
}

#[test]
fn every_defect_of_the_policy_disables_all_transcripts() {
    let host = Host::new();
    let lane = lane_logs();
    let (review, qa) = (review_log(), qa_log());
    let requests = [DOCKER_LOGS, UNIT_LOGS, &lane, &review, &qa];
    let refuse_all = |host: &Host, defect: &str| {
        for request in requests {
            let refused = Err(ObserveError::TranscriptDisabled);
            assert_eq!(host.ask(request).0, refused, "{defect}: {request}");
        }
        assert_eq!(host.ask(DOCKER_PS).0, Ok(()), "{defect}");
    };
    refuse_all(&host, "missing");
    for (from, to) in [
        (r#""version":1"#, r#""version":2"#),
        (r#""version":1,"#, ""),
        (r#""version":1"#, r#""version":1,"version":1"#),
        (r#""version":1"#, r#""version":1,"note":"x""#),
        (r#""foreman_log_lane":true"#, r#""foreman_log_lane":"yes""#),
        (r#""foreman_log_qa":true"#, r#""foreman_log_qa":1"#),
        (r#"["vmalert"]"#, r#"["vmalert","ovh-ci-runner"]"#),
        ("viewer.service", "runner.service"),
        (r#""docker_logs":["vmalert"],"#, ""),
        (
            r#""docker_logs":["vmalert"],"#,
            r#""targets":{"second":{}},"#,
        ),
        (r#""unit_logs":["foreman-tier4-viewer.service"],"#, ""),
        (r#""foreman_log_lane":true,"#, ""),
        ("}", r#","targets":{"second":[true]}}"#),
        ("}", r#","targets":{"third":{}}}"#),
        ("}", r#","targets":{"second":{"docker_logs":[]}}}"#),
        ("}", ""),
        ("}", "} x"),
    ] {
        let broken = FULL_POLICY.replacen(from, to, 1);
        assert_ne!(broken, FULL_POLICY);
        host.policy(&broken);
        refuse_all(&host, &broken);
    }
    host.policy(r#"{"version":1,"docker_logs":["caddy"],"unit_logs":[],"foreman_log_lane":false}"#);
    refuse_all(&host, "other grants");

    host.policy(FULL_POLICY);
    let path = host.config.policy_path.clone();
    let mode = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o664);
    refuse_all(&host, "group-writable");
    mode(0o644);
    let target = host.root.join("etc/target.json");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    refuse_all(&host, "symbolic link");
    assert!(
        host.calls()
            .iter()
            .all(|call| call.starts_with("docker ps"))
    );

    host.policy(FULL_POLICY);
    assert_eq!(host.ask(UNIT_LOGS).0, Ok(()));
}

#[test]
fn an_earlier_policy_stays_valid_and_grants_no_sidecar_transcript() {
    let host = Host::new();
    let refused = Err(ObserveError::TranscriptDisabled);
    let earlier = r#"{"version":1,"docker_logs":[],"unit_logs":[],"foreman_log_lane":true}"#;
    host.policy(earlier);
    assert_eq!(host.ask(&lane_logs()).0, Ok(()));
    let calls = host.calls().len();
    for request in [review_log(), qa_log()] {
        assert_eq!(host.ask(&request).0, refused, "{request}");
    }
    assert_eq!(host.calls().len(), calls);

    let only_review = earlier.replace("true}", r#"false,"foreman_log_review":true}"#);
    host.policy(&only_review);
    host.tool("systemd-run", "exit 1");
    assert_eq!(host.ask(&review_log()).0, Ok(()));
    assert_eq!(host.ask(&qa_log()).0, refused);
    assert_eq!(host.ask(&lane_logs()).0, refused);
}

#[test]
fn every_defect_of_the_inventory_refuses_all_requests() {
    let mut host = Host::new();
    let path = host.config.host_path.clone();
    let refuse_all = |host: &Host, defect: &str| {
        for request in [DOCKER_PS, UNIT_LOGS, &lane_logs(), &second(&lane_logs())] {
            let refused = Err(ObserveError::HostConfigUnavailable);
            assert_eq!(host.ask(request).0, refused, "{defect}: {request}");
        }
    };
    let text = host.read("etc/host.json");
    let taken = text.replace("vmalert", "prospector-monitoring-alert-bridge-1");
    for broken in ["", "{", &taken, &format!("{text} x")] {
        fs::write(&path, broken).unwrap();
        refuse_all(&host, broken);
    }
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
    refuse_all(&host, "group-writable");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    host.config.policy_uid += 1;
    refuse_all(&host, "other owner");
    host.config.policy_uid -= 1;
    let real = host.root.join("etc/real.json");
    fs::rename(&path, &real).unwrap();
    refuse_all(&host, "missing");
    symlink(&real, &path).unwrap();
    refuse_all(&host, "symbolic link");
    assert!(host.calls().is_empty());
}

#[test]
fn a_name_outside_the_inventory_is_an_invalid_request() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    for request in [
        DOCKER_LOGS.replace("vmalert", "ovh-ci-runner"),
        DOCKER_LOGS.replace("vmalert", "alert-bridge"),
        UNIT_LOGS.replace("viewer", "runner"),
        second(&lane_logs()).replace("second", "third"),
        r#"{"verb":"host-health","target":"third"}"#.to_owned(),
    ] {
        let result = host.ask(&request).0;
        assert_eq!(result, Err(ObserveError::InvalidRequest), "{request}");
    }
    assert!(host.calls().is_empty());
}

#[test]
fn a_grant_belongs_to_one_target() {
    let host = Host::new();
    host.tool("systemd-run", "exit 1");
    let refused = Err(ObserveError::TranscriptDisabled);
    let requests = [lane_logs(), review_log(), qa_log()];
    let keys = ["foreman_log_lane", "foreman_log_review", "foreman_log_qa"];
    host.policy(FULL_POLICY);
    for request in &requests {
        assert_ne!(host.ask(request).0, refused, "{request}");
        assert_eq!(host.ask(&second(request)).0, refused, "{request}");
    }
    for key in keys {
        let own = format!(r#","targets":{{"prospector":{{}},"second":{{"{key}":true}}}}}}"#);
        host.policy(&FULL_POLICY.replace('}', &own));
        for (request, wanted) in requests.iter().zip(keys) {
            assert_eq!(host.ask(request).0, refused, "{key}: {request}");
            let is_refused = host.ask(&second(request)).0 == refused;
            assert_eq!(is_refused, key != wanted, "{key}: {request}");
        }
    }
}
