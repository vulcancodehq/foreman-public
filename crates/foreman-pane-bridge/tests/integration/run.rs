use std::fs::{self, File};
use std::process::Command;

use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;

use foreman_pane_bridge::bridge::owner_tag;
use foreman_pane_bridge::store::Scope;
use serde_json::{Value, json};

use crate::support::{ATTEMPT, BRIDGE, Bridge, Host, REPO, lane, send};

const BOTH: [&str; 4] = ["--backend", "hc", "--backend", "herdr"];

fn asks_founder(seq: i64) -> Value {
    json!({"seq": seq, "repo": REPO, "event": {"type": "lane_exited", "repo": REPO,
        "issue": 3576, "attempt_id": ATTEMPT, "exit": {"outcome": "exited", "code": 0},
        "outcome": "ask_user", "notes": "\u{1b}]52;c;QQ==\u{7}", "ts_unix": 1}})
}

fn count(calls: &[String], start: &str) -> usize {
    calls.iter().filter(|call| call.starts_with(start)).count()
}

/// Adds a live interactive coordinator terminal for `REPO`.
fn add_coordinator(host: &Host) {
    host.live_terminal("t9", &format!("foreman_coordinator={REPO}\n"), "");
}

/// Shows the running lane in both multiplexers and returns the calls up to that point.
fn show_lane(host: &mut Host) -> (Bridge, Vec<String>) {
    add_coordinator(host);
    let bridge = host.start(&BOTH);
    host.hc.until("state=working");
    let calls = host
        .calls
        .all_calls(&["hc run", "herdr pane report-metadata"]);
    (bridge, calls)
}

#[test]
fn the_version_names_the_program() {
    let output = Command::new(BRIDGE).arg("--version").output().unwrap();
    let version = concat!("foreman-pane-bridge ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), version);
}

#[test]
fn one_reader_feeds_both_multiplexers() {
    let mut host = Host::new();
    let long = format!("{}\u{1b}]7501;state=error\u{7}", "é".repeat(20_000));
    let record = |seq: u32, text: &str| json!({"v": 1, "gen": 1, "seq": seq, "ts_ms": 1, "stream": "stdout", "text": text});
    let start = json!({"v": 1, "gen": 1, "seq": 1, "ts_ms": 1, "stream": "meta",
        "event": "generation_start", "harness": "claude", "model": "deepseek/deepseek-v4.1"});
    let log = format!(
        "{start}\n{}\n{}\n",
        record(2, &long),
        record(3, "\u{1b}[2Jlast")
    );
    host.write("log.jsonl", &log);
    let (bridge, mut calls) = show_lane(&mut host);
    let shown = format!("{}\n", "é".repeat(2048));
    for screen in [&mut host.hc, &mut host.herdr] {
        let text = screen.until("␛[2Jlast\n");
        assert!(text.contains(&shown), "{} bytes", text.len());
        assert!(!text.contains("state=error"));
    }

    let mut feed = host.feed();
    host.snapshot(11, &json!([]));
    send(&mut feed, &asks_founder(11));
    let status = host.hc.until("kind=question");
    assert!(status.contains("\u{1b}]7501;state=blocked:app=deepseek:"));
    calls.extend(host.calls.call("herdr pane report-agent"));
    let report = calls.last().unwrap();
    let expected = "--state blocked --message needs founder decision --seq ";
    assert!(report.contains(expected), "{report}");
    assert!(
        report.starts_with("herdr pane report-agent w1:p2 "),
        "{report}"
    );

    assert_eq!(count(&calls, "foreman logs lane"), 1, "{calls:#?}");
    assert_eq!(count(&calls, "foreman events --since 10 --json"), 1);
    let run = calls
        .iter()
        .find(|call| call.starts_with("hc run"))
        .unwrap();
    let expected = "hc run --bg --no-notify --outlive-parent --parent t9 \
        --name pros-lane-3576 --label foreman_mirror=1 --label foreman_id=lane:";
    assert!(run.starts_with(expected), "{run}");
    let split = calls
        .iter()
        .position(|call| call == "herdr pane split --direction down --no-focus");
    let typed = calls
        .iter()
        .position(|call| call.starts_with("herdr pane run w1:p2 exec /"));
    assert!(split.unwrap() < typed.unwrap());

    bridge.stop();
    host.calls.all_calls(&[
        "hc.screen exit 0",
        "herdr.screen exit 0",
        "herdr pane release-agent",
    ]);
    assert!(host.hc.until("state=clear\u{1b}\\").contains("7501"));
}

#[test]
fn a_restart_shows_retained_lanes_again_and_touches_only_its_own_panes() {
    let mut host = Host::new();
    let foreign = format!("foreman_mirror=1\nforeman_id=lane:{ATTEMPT}\nforeman_nonce=ffff\n");
    host.terminal("t1", "where=mine\n");
    host.terminal("t2", &foreign);
    let (bridge, _) = show_lane(&mut host);
    host.snapshot(11, &json!([]));
    let mut feed = host.feed();
    send(&mut feed, &asks_founder(11));
    host.hc.until("kind=question");
    host.calls.call("herdr pane report-agent");
    let old = host.owned_terminal();
    bridge.stop();
    host.calls
        .all_calls(&["hc.screen exit 0", "herdr.screen exit 0"]);
    host.write("panes/w1:p2", "");

    let bridge = host.start(&BOTH);
    host.hc.until("kind=question");
    let calls = host.calls.call("herdr pane report-metadata");
    assert!(!host.has_terminal(&old));
    assert_eq!(count(&calls, "herdr pane split"), 1, "{calls:#?}");
    assert_eq!(count(&calls, "herdr pane run w1:p3"), 1, "{calls:#?}");
    assert_eq!(count(&calls, "herdr pane run w1:p2"), 0, "{calls:#?}");
    assert!(host.has_pane("w1:p2"));
    bridge.stop();

    let old = host.owned_terminal();
    host.calls.call("hc.screen exit 0");
    fs::write(host.state_dir().join("state.json"), "{").unwrap();
    let bridge = host.start(&["--backend", "hc"]);
    let removed = host.calls.call("hc rm");
    assert_eq!(removed.last().unwrap(), &format!("hc rm {old}"));
    bridge.stop();
    assert!(host.has_terminal("t1") && host.has_terminal("t2"));
}

#[test]
fn a_lost_event_stream_resumes_after_the_last_applied_event() {
    let mut host = Host::new();
    add_coordinator(&host);
    let bridge = host.start(&["--backend", "hc"]);
    host.hc.until("state=working");
    let mut feed = host.feed();
    let ready = json!({"seq": 12, "repo": REPO, "event": {"type": "from_the_future"}});
    send(&mut feed, &ready);
    host.snapshot(13, &json!([lane()]));
    drop(feed);
    host.calls.call("foreman events --since 12 --json");
    let mut feed = host.feed();
    send(&mut feed, &asks_founder(13));
    host.hc.until("kind=question");
    bridge.stop();
}

#[test]
fn the_vps_source_sends_one_request_on_stdin_and_accepts_a_refusal() {
    let mut host = Host::new();
    let health = json!({"loop_heartbeat_at": 1, "daemon_sync_age": 5,
        "oldest_undelivered_alert_age": null, "draining": false, "emergency_stopped": true,
        "wakes_today": 3, "open_judges": 0, "open_lanes": 1, "undelivered_alerts": 0,
        "uncertain_alerts": 0, "oldest_undelivered_at": null});
    host.write("health.json", &health.to_string());
    let shouted = REPO.to_ascii_uppercase();
    let bridge = host.start(&["--source", "vps-observe", "--repo", &shouted]);
    let shown = host
        .hc
        .until("transcript disabled by host policy\u{1b}[0m\n");
    let shown = if shown.contains("state=error") {
        shown
    } else {
        host.hc.until("state=error")
    };
    assert!(shown.contains("app=foreman") || shown.ends_with("state=error"));
    assert!(shown.contains("\u{1b}]2;prospector (vulcancodehq)\u{1b}\\"));
    let row = json!({"seq": 11, "repo": REPO, "event_type": "lane_exited",
        "attempt_id": ATTEMPT, "issue": 3576, "attempt": null, "pr_number": 9,
        "outcome": "hand_back", "cause": "founder_step", "route": null, "reason": null});
    let mut feed = host.feed();
    send(&mut feed, &row);
    host.hc.until("kind=question");
    bridge.stop();

    let calls = host.calls.call("hc.screen exit 0");
    let runs: Vec<_> = calls.iter().filter(|c| c.starts_with("hc run")).collect();
    let coordinator = host.owned_terminal_of("coord:");
    assert!(
        runs[0].contains(" --no-parent --name pros-coord "),
        "{runs:#?}"
    );
    let nested = format!(" --parent {coordinator} --name pros-lane-3576 ");
    assert!(runs[1].contains(&nested), "{runs:#?}");
    let helper = "sudo -n /usr/local/libexec/vps-observe";
    for request in [
        r#"{"verb":"foreman-status"}"#.to_owned(),
        r#"{"since":10,"verb":"foreman-events"}"#.to_owned(),
        format!(r#"{{"attempt_id":"{ATTEMPT}","verb":"foreman-log-lane"}}"#),
        r#"{"verb":"coord-health"}"#.to_owned(),
    ] {
        let call = format!("{helper} {request}");
        assert_eq!(count(&calls, &call), 1, "{call} in {calls:#?}");
    }
}

#[test]
fn a_named_target_is_in_every_request_and_marks_the_state_and_the_panes() {
    let mut host = Host::new();
    let repo = "vulcancodehq/foreman";
    let mut lane = lane();
    lane["repo"] = json!(repo);
    let status = json!({"event_cursor": 10, "repos": [{"repo": repo}], "lanes": [lane],
        "open_notices": []});
    host.write("status.json", &status.to_string());
    let lanes = json!({"repo": repo, "all": false, "lanes": [lane]});
    host.write("lanes.json", &lanes.to_string());
    let sidecars = json!({"repo": repo, "reviews": [], "assessments": []});
    host.write("sidecars.json", &sidecars.to_string());
    host.live_terminal("t9", &format!("foreman_coordinator={repo}\n"), "");
    let target = "foreman-e2e";
    let args = [
        "--source",
        "vps-observe",
        "--repo",
        repo,
        "--target",
        target,
    ];
    let bridge = host.start(&args);
    host.hc
        .until("transcript disabled by host policy\u{1b}[0m\n");
    let feed = host.feed();
    let state = fs::read_to_string(host.state_dir().join("state.json")).unwrap();
    let state: Value = serde_json::from_str(&state).unwrap();
    let scope: Scope = serde_json::from_value(state["scope"].clone()).unwrap();
    assert_eq!(scope.machine, "vps-observe:foreman-e2e");
    let labels = format!("terminals/{}.labels", host.owned_terminal_of("lane:"));
    let labels = fs::read_to_string(host.root.join(labels)).unwrap();
    let owner = owner_tag(&host.state_dir(), &scope);
    assert!(labels.contains(&owner), "{owner} in {labels}");
    bridge.stop();
    drop(feed);

    let calls = host.rest_of_calls();
    let requests: Vec<Value> = calls
        .iter()
        .filter_map(|call| call.strip_prefix("sudo -n /usr/local/libexec/vps-observe "))
        .map(|request| serde_json::from_str(request).unwrap())
        .collect();
    for verb in ["foreman-status", "foreman-events", "foreman-log-lane"] {
        assert!(requests.iter().any(|r| r["verb"] == verb), "{requests:#?}");
    }
    assert!(
        requests.iter().all(|r| r["target"] == target),
        "{requests:#?}"
    );
}

#[test]
fn a_target_without_the_helper_is_a_usage_failure() {
    let state = tempfile::tempdir().unwrap();
    let output = Command::new(BRIDGE)
        .args(["run", "--source", "local", "--target", "x", "--state-dir"])
        .arg(state.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(fs::read_dir(state.path()).unwrap().next().is_none());
}

const HERDR: [&str; 2] = ["--backend", "herdr"];

#[test]
fn an_expired_herdr_pane_of_an_earlier_run_is_left_open() {
    let mut host = Host::new();
    let bridge = host.start(&HERDR);
    host.calls.call("herdr pane report-metadata");
    bridge.stop();
    let calls = host.calls.call("herdr.screen exit 0");
    assert_eq!(count(&calls, "herdr pane release-agent"), 1, "{calls:#?}");
    host.write("panes/w1:p2", "");

    let path = host.state_dir().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let id = format!("lane:{ATTEMPT}");
    assert_eq!(state["panes"]["herdr"][&id]["target"]["pane_id"], "w1:p2");
    state["ledger"]["entries"][&id]["retained_at"] = json!(1);
    fs::write(&path, state.to_string()).unwrap();
    host.snapshot(10, &json!([]));
    let bridge = host.start(&HERDR);
    let mut calls = host.calls.call("herdr pane release-agent");
    bridge.stop();
    calls.extend(host.rest_of_calls());
    for call in ["herdr pane run", "herdr pane split"] {
        assert_eq!(count(&calls, call), 0, "{calls:#?}");
    }
    assert!(host.has_pane("w1:p2"));
}

/// Makes the lane of a running bridge expire while keeping its event stream open.
fn expire_lane(host: &Host) -> File {
    let mut feed = host.feed();
    let mut ended = lane();
    ended["state"] = json!("exited");
    ended["ended_at"] = json!(1);
    host.snapshot(11, &json!([ended]));
    let resumed = json!({"seq": 11, "repo": REPO, "event": {"type": "lane_resumed", "repo": REPO,
        "issue": 3576, "attempt_id": ATTEMPT, "reason": "conflict", "ts_unix": 1}});
    send(&mut feed, &resumed);
    feed
}

#[test]
fn an_expired_herdr_pane_goes_away_with_its_follower() {
    let mut host = Host::new();
    let bridge = host.start(&HERDR);
    host.calls.call("herdr pane report-metadata");
    let feed = expire_lane(&host);
    let calls = host.calls.call("herdr.screen exit 0");
    assert_eq!(count(&calls, "herdr pane release-agent"), 1, "{calls:#?}");
    assert!(!host.has_pane("w1:p2"));
    bridge.stop();
    drop(feed);
}

#[test]
fn a_follower_that_ends_during_the_release_changes_nothing() {
    let mut host = Host::new();
    let gate = host.root.join("gate");
    mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let bridge = host.start(&HERDR);
    host.calls.call("herdr pane report-metadata");
    let feed = expire_lane(&host);
    host.calls.call("herdr pane release-agent");
    kill(host.herdr_follower(), Signal::SIGINT).unwrap();
    host.calls.call("herdr.screen exit 0");
    host.write("panes/w1:p2", "");
    fs::write(&gate, "go\n").unwrap();
    bridge.stop();
    drop(feed);
    assert_eq!(host.rest_of_calls(), ["end"]);
    assert!(host.has_pane("w1:p2"));
}

#[test]
fn a_running_lane_gets_a_new_herdr_pane_if_its_follower_ends() {
    let mut host = Host::new();
    let bridge = host.start(&HERDR);
    host.calls.call("herdr pane report-metadata");
    kill(host.herdr_follower(), Signal::SIGINT).unwrap();
    host.calls.call("herdr pane run w1:p3 exec /");
    assert!(!host.has_pane("w1:p2"));
    bridge.stop();
}

#[test]
fn another_repository_shows_and_follows_nothing_of_the_first() {
    let mut host = Host::new();
    add_coordinator(&host);
    let start = |host: &Host, repo| host.start(&["--backend", "hc", "--repo", repo]);
    let bridge = start(&host, REPO);
    host.hc.until("state=working");
    host.snapshot(11, &json!([]));
    let mut feed = host.feed();
    send(&mut feed, &asks_founder(11));
    host.hc.until("kind=question");
    bridge.stop();
    drop(feed);

    let bridge = start(&host, REPO);
    host.hc.until("kind=question");
    bridge.stop();
    host.rest_of_calls();

    let bridge = start(&host, "acme/b");
    drop(host.feed());
    bridge.stop();
    let calls = host.rest_of_calls();
    for call in ["hc run", "foreman logs"] {
        assert_eq!(count(&calls, call), 0, "{calls:#?}");
    }
}

#[test]
fn unparented_lanes_do_not_join_a_herdr_space_without_a_coordinator() {
    let mut host = Host::new();
    host.live_terminal("t1", "where=prospector / main\nherdr.space=sp1\n", "");
    let bridge = host.start(&["--backend", "hc"]);
    let _feed = host.feed();
    let mut calls = host.calls.call("foreman logs lane");
    bridge.stop();
    calls.extend(host.rest_of_calls());
    assert_eq!(count(&calls, "hc run"), 0, "{calls:#?}");
}
