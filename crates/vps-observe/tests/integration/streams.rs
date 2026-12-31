use std::fs;
use std::io::Read as _;
use std::time::Duration;

use serde_json::{Value, json};
use vps_observe::ObserveError;

use crate::support::{
    ATTEMPT, FULL_POLICY, Host, Observer, UNIT_LOGS, lane_logs, second, silent_source,
};

const EVENT: &str = r#"{"seq":4,"repo":"vulcancodehq/prospector","event":{"type":"became_ready","repo":"vulcancodehq/prospector","issue":8,"ts_unix":1}}"#;
const LANE_RECORD: &str = r#"{"v":1,"ts_ms":1,"gen":1,"seq":1,"stream":"stdout","text":"hi"}"#;

fn records(output: &str) -> Vec<Value> {
    assert!(output.is_empty() || output.ends_with('\n'), "{output:?}");
    output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Starts each kind of stream over a silent source and waits for its first record.
fn silent_streams() -> impl Iterator<Item = (&'static str, Host, Observer)> {
    [
        ("journalctl", UNIT_LOGS.to_owned(), "line"),
        ("systemd-run", lane_logs(), LANE_RECORD),
        (
            "systemd-run",
            r#"{"verb":"foreman-events"}"#.to_owned(),
            EVENT,
        ),
    ]
    .into_iter()
    .map(|(tool, request, line)| {
        let host = Host::new();
        host.policy(FULL_POLICY);
        host.tool(tool, &silent_source(line));
        let mut observer = host.start(request.as_bytes());
        observer.read_line();
        (tool, host, observer)
    })
}

fn assert_ended(tool: &str, host: &Host) {
    assert_eq!(host.read("ended"), "ended\n", "{tool}");
    assert_eq!(host.stopped_unit().is_some(), tool == "systemd-run");
}

#[test]
fn a_reader_that_leaves_ends_a_silent_source() {
    for (tool, host, mut observer) in silent_streams() {
        drop(observer.stdout.take());
        let result = observer.thread.join().unwrap();
        assert_eq!(result, Err(ObserveError::Disconnected));
        assert_ended(tool, &host);
    }
}

#[test]
fn a_stop_ends_a_silent_source() {
    for (tool, host, mut observer) in silent_streams() {
        drop(observer.stop.take());
        assert_eq!(observer.finish().0, Err(ObserveError::Terminated));
        assert_ended(tool, &host);
    }
}

#[test]
fn a_revoked_grant_ends_a_silent_transcript() {
    let revocations: [fn(&Host); 3] = [
        |host| fs::remove_file(&host.config.policy_path).unwrap(),
        |host| host.policy("{"),
        |host| {
            host.policy(
                r#"{"version":1,"docker_logs":[],"unit_logs":[],"foreman_log_lane":false}"#,
            );
        },
    ];
    for revoke in revocations {
        for (tool, host, observer) in silent_streams().take(2) {
            revoke(&host);
            assert_eq!(observer.finish().0, Err(ObserveError::PolicyRevoked));
            assert_ended(tool, &host);
        }
    }
}

#[test]
fn a_grant_that_only_another_target_keeps_ends_a_transcript() {
    let host = Host::new();
    let policy = |default: bool, second: bool| {
        host.policy(&format!(
            r#"{{"version":1,"docker_logs":[],"unit_logs":[],"foreman_log_lane":{default},"targets":{{"second":{{"foreman_log_lane":{second}}}}}}}"#
        ));
    };
    host.tool("systemd-run", &silent_source(LANE_RECORD));
    for (request, default, second) in [
        (lane_logs(), false, true),
        (second(&lane_logs()), true, false),
    ] {
        policy(true, true);
        let mut observer = host.start(request.as_bytes());
        observer.read_line();
        policy(default, second);
        assert_eq!(observer.finish().0, Err(ObserveError::PolicyRevoked));
    }
    assert_eq!(host.read("ended"), "ended\nended\n");
}

#[test]
fn a_flooding_transcript_ends_with_a_whole_record_when_revoked() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let line = "x ".repeat(2500);
    host.tool(
        "journalctl",
        &format!("while :; do echo '{line}' || exit; done"),
    );
    let mut observer = host.start(UNIT_LOGS.as_bytes());
    observer.read_line();
    fs::remove_file(&host.config.policy_path).unwrap();
    let (result, output) = observer.finish();
    assert_eq!(result, Err(ObserveError::PolicyRevoked));
    for record in records(&output) {
        assert_eq!(record["text"].as_str().unwrap().len(), 4096);
    }
}

#[test]
fn a_reader_that_stops_reading_ends_the_source() {
    let mut host = Host::new();
    host.policy(FULL_POLICY);
    host.config.limits.write_stall = Duration::from_millis(20);
    host.config.limits.kill_grace = Duration::from_millis(20);
    host.tool(
        "systemd-run",
        &format!("trap '' TERM PIPE; while :; do echo '{EVENT}'; done 2>/dev/null"),
    );
    let mut observer = host.start(br#"{"verb":"foreman-events"}"#);
    let mut stdout = observer.stdout.take().unwrap();
    let result = observer.thread.join().unwrap();
    assert_eq!(result, Err(ObserveError::WriteTimeout));
    assert!(host.stopped_unit().is_some());
    let mut accepted = Vec::new();
    stdout.read_to_end(&mut accepted).unwrap();
    assert!(!accepted.is_empty());
}

#[test]
fn an_unstarted_unit_is_stopped_again_after_an_interruption() {
    let mut host = Host::new();
    host.config.limits.kill_grace = Duration::from_millis(20);
    host.tool("systemctl", "exit 5");
    host.tool("systemd-run", &format!("echo '{EVENT}'; exec sleep 600"));
    let mut observer = host.start(br#"{"verb":"foreman-events"}"#);
    observer.read_line();
    drop(observer.stdout.take());
    assert_eq!(
        observer.thread.join().unwrap(),
        Err(ObserveError::Disconnected)
    );
    let calls = host.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1], calls[2]);
}

#[test]
fn guest_streams_run_pinned_commands_in_a_bounded_unit() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let lane = format!("logs lane {ATTEMPT} --repo vulcancodehq/prospector --json --follow");
    let mut units = Vec::new();
    for (request, command) in [
        (lane_logs(), lane.as_str()),
        (
            r#"{"verb":"foreman-events","since":41}"#.to_owned(),
            "events --since 41 --json",
        ),
        (
            r#"{"verb":"foreman-events"}"#.to_owned(),
            "events --since 0 --json",
        ),
    ] {
        assert_eq!(host.ask(&request).0, Ok(()));
        let unit = host.stopped_unit().expect("a stop after a normal end");
        let calls = host.calls();
        let started = &calls[calls.len() - 2];
        assert_eq!(
            started,
            &format!(
                "systemd-run -M prospector-foreman --quiet --uid=foreman-founder \
                 --gid=foreman-founder --unit={unit} --pipe --wait --collect \
                 -p KillMode=control-group -p MemoryMax=128M -p TasksMax=16 \
                 -p RuntimeMaxSec=3600 --setenv=HOME=/home/foreman-founder \
                 --setenv=FOREMAN_SOCKET=/home/foreman-founder/.local/state/foreman/control/foremand.sock -- \
                 /usr/local/bin/foreman {command}"
            )
        );
        assert!(unit.starts_with("vps-obs-") && !units.contains(&unit));
        units.push(unit);
    }
}

#[test]
fn transcripts_scrub_both_pipes_and_events_drop_stderr() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let hostile = r"printf '\033]52;c;QQ==\007 ghp_abcdefghijklmnopqrstuvwxyz\n' >&2";
    let scrubbed = "␛]52;c;QQ==␇ [REDACTED]";
    host.tool(
        "docker",
        &format!(
            r#"case $1 in
ps) echo '{{"ID":"00aa","Names":"prospector-monitoring-vmalert-1","State":"exited"}}'
    echo '{{"ID":"00cc","Names":"prospector-monitoring-alert-bridge-1"}}'
    echo '{{"ID":"00bb","Names":"vmalert","State":"running"}}' ;;
logs) {hostile} ;;
esac"#
        ),
    );
    let request = r#"{"verb":"docker-logs","container":"vmalert","tail":7}"#;
    let (result, output) = host.ask(request);
    assert_eq!(result, Ok(()));
    let stderr = |stream: &str| json!({"stream": stream, "text": scrubbed, "event": null});
    assert_eq!(records(&output), [stderr("stderr")]);
    assert_eq!(
        host.calls().last().unwrap(),
        "docker logs --follow --timestamps --tail 7 -- 00bb"
    );
    host.policy(&FULL_POLICY.replace("vmalert", "prospector-alert-bridge"));
    let bridge = host.ask(&request.replace("vmalert", "prospector-alert-bridge"));
    assert_eq!(bridge.0, Ok(()));
    assert!(host.calls().last().unwrap().ends_with(" -- 00cc"));

    host.tool("journalctl", hostile);
    assert_eq!(records(&host.ask(UNIT_LOGS).1), [stderr("stderr")]);
    assert_eq!(
        host.calls().last().unwrap(),
        "journalctl --no-pager --output=short-iso --follow -n 100 -u foreman-tier4-viewer.service"
    );

    host.tool("systemd-run", &format!("{hostile}; echo '{LANE_RECORD}'"));
    let mut shown = records(&host.ask(&lane_logs()).1);
    shown.sort_by_key(|record| record["seq"].is_u64());
    assert_eq!(shown[0], stderr("command"));
    assert_eq!(shown[1]["text"], "hi");

    let foreign = EVENT.replace("vulcancodehq/prospector", "acme/app");
    host.tool(
        "systemd-run",
        &format!("{hostile}; echo '{foreign}'; echo '{{'; echo '{EVENT}'; printf '%s' '{EVENT}'"),
    );
    let (_, output) = host.ask(r#"{"verb":"foreman-events"}"#);
    let seqs: Vec<_> = records(&output)
        .iter()
        .map(|event| event["seq"].clone())
        .collect();
    assert_eq!(seqs, [4]);
}

#[test]
fn a_transcript_of_an_absent_container_is_not_found() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let request = r#"{"verb":"docker-logs","container":"vmalert"}"#;
    assert_eq!(host.ask(request).0, Err(ObserveError::NotFound));
    assert_eq!(host.calls().len(), 1);
}
