use std::time::Duration;

use serde_json::{Value, json};
use vps_observe::ObserveError;

use crate::support::{
    ATTEMPT, FULL_POLICY, Host, lane_logs, qa_log, review_log, second, shell_quote, write_all,
};

const REPO: &str = "vulcancodehq/prospector";

fn print(value: &Value) -> String {
    // Avoid /bin/sh heredocs: macOS /bin/sh writes heredoc temp files in /tmp, which Seatbelt denies.
    format!(
        "echo raw-stderr >&2\nprintf '%s\\n' {}\n",
        shell_quote(&value.to_string())
    )
}

#[test]
fn docker_ps_shows_allowlisted_containers_without_commands_or_labels() {
    let host = Host::new();
    let row = |id: &str, name: &str| {
        json!({"ID": id, "Names": name, "Image": "reg.example/team/vmalert:v1", "State": "running",
            "Status": "Up 3 hours (healthy)", "CreatedAt": "2026-12-26 10:00:00 +0000 UTC",
            "Command": "SECRET", "Labels": "SECRET", "Mounts": "SECRET"})
    };
    let rows = [
        row("00aa", "vmalert"),
        row("00bb", "ovh-vps4-run.1"),
        row("00cc", "postgres"),
        json!({"ID": "zz", "Names": "caddy"}),
        json!({"ID": "00dd", "Names": "caddy", "State": "\u{1b}[2J", "Status": "\u{1b}]7501"}),
    ];
    let body: String = rows.iter().map(print).collect();
    host.tool("docker", &format!("{body}echo not json"));
    let shown = |id: &str, name: &str, group: &str| {
        json!({"id": id, "name": name, "image": "vmalert:v1", "state": "running",
            "status_summary": "Up 3 hours (healthy)",
            "created_at": "2026-12-26 10:00:00 +0000 UTC", "group": group})
    };
    assert_eq!(
        host.answer(r#"{"verb":"docker-ps"}"#),
        json!({"containers": [
            shown("00aa", "vmalert", "monitoring"),
            shown("00bb", "ovh-vps4-run.1", "ci"),
            {"id": "00dd", "name": "caddy", "image": null, "state": null,
                "status_summary": null, "created_at": null, "group": "monitoring"},
        ]})
    );
    assert_eq!(host.calls(), ["docker ps --all --format {{json .}}"]);
}

#[test]
fn unit_status_reads_named_properties_in_any_order() {
    let host = Host::new();
    host.tool(
        "systemctl",
        "for unit; do :; done
printf '%s\\n' NRestarts=2 'ActiveEnterTimestamp=Sat 2026-12-26 10:00:00 UTC' MainPID=77
printf '%s\\n' \"Id=$unit\" LoadState=loaded SubState=running ActiveState=active",
    );
    let answer = host.answer(r#"{"verb":"unit-status"}"#);
    let units = answer["units"].as_array().unwrap();
    assert_eq!(units.len(), 6);
    assert_eq!(
        units[4],
        json!({"unit": "systemd-nspawn@prospector-foreman.service", "load_state": "loaded",
            "active_state": "active", "sub_state": "running", "main_pid": 77,
            "active_enter_timestamp": "Sat 2026-12-26 10:00:00 UTC", "n_restarts": 2})
    );
    host.tool("systemctl", "echo Id=ssh.service");
    let (result, output) = host.ask(r#"{"verb":"unit-status"}"#);
    assert_eq!(
        (result, output.as_str()),
        (Err(ObserveError::SourceInvalid), "")
    );
}

#[test]
fn host_health_is_numeric_and_needs_proc() {
    let host = Host::new();
    let request = r#"{"verb":"host-health"}"#;
    assert_eq!(host.ask(request).0, Err(ObserveError::UnsupportedHost));
    write_all(
        &host.root,
        &[
            (
                "proc/stat",
                "cpu  1 2 3 4 5 6 7 8 0 0\ncpu0 1 1 1 1 1\ncpu1 0 1 2 3 4\nintr 9\n",
            ),
            (
                "proc/meminfo",
                "MemTotal:  100 kB\nMemFree: 1 kB\nMemAvailable: 60 kB\nSwapTotal: 8 kB\nSwapFree: 7 kB\n",
            ),
            ("proc/loadavg", "0.50 1.25 2.00 1/200 4242\n"),
            ("proc/uptime", "12.5 40.0\n"),
        ],
    );
    let answer = host.answer(request);
    assert_eq!(answer["guest"], Value::Null);
    write_all(
        &host.root,
        &[
            ("cgroup/memory.current", "4096\n"),
            ("cgroup/memory.max", "max\n"),
            ("cgroup/cpu.stat", "usage_usec 77\nuser_usec 1\n"),
            ("cgroup/pids.current", "5\n"),
            ("second/memory.current", "1\n"),
            ("second/cpu.stat", "usage_usec 2\n"),
            ("second/pids.current", "3\n"),
        ],
    );
    let mut answer = host.answer(request);
    let disk = answer.as_object_mut().unwrap().remove("disk").unwrap();
    assert!(disk["total_bytes"].as_u64() >= disk["available_bytes"].as_u64());
    assert_eq!(
        answer,
        json!({
            "cpu": {"count": 2, "user": 1, "nice": 2, "system": 3, "idle": 4, "iowait": 5},
            "memory": {"total_kib": 100, "available_kib": 60, "swap_total_kib": 8, "swap_free_kib": 7},
            "load": [0.5, 1.25, 2.0],
            "uptime_secs": 12.5,
            "guest": {"memory_current_bytes": 4096, "memory_max_bytes": null,
                "cpu_usage_usec": 77, "pids_current": 5},
        })
    );
    let guest = &host.answer(&second(request))["guest"];
    assert_eq!(
        guest,
        &json!({
            "memory_current_bytes": 1,
            "memory_max_bytes": null,
            "cpu_usage_usec": 2,
            "pids_current": 3,
        })
    );
    assert!(host.calls().is_empty());
}

#[test]
fn coord_health_keeps_the_reported_counters_only() {
    let host = Host::new();
    let known = json!({"loop_heartbeat_at": 9, "daemon_sync_age": null,
        "oldest_undelivered_alert_age": 4, "draining": false, "emergency_stopped": true,
        "wakes_today": 1, "open_judges": 0, "open_lanes": 1, "undelivered_alerts": 2,
        "uncertain_alerts": 0, "oldest_undelivered_at": 5});
    let mut health = known.clone();
    health["last_error"] = json!("SECRET");
    host.tool("systemd-run", &print(&health));
    let request = r#"{"verb":"coord-health"}"#;
    assert_eq!(host.answer(request), known);
    assert!(host.stopped_unit().is_some());
    let started = &host.calls()[0];
    assert!(started.contains("-p RuntimeMaxSec=30 "), "{started}");
    assert!(
        started.ends_with(
            " -- /usr/bin/head -c 65536 -- \
             /home/foreman-founder/.local/state/foreman-coordinatord/health.json"
        ),
        "{started}"
    );
    health["active_judge"] = json!({"role": "wake", "issue": 7, "prompt": "SECRET"});
    host.tool("systemd-run", &print(&health));
    let answer = host.answer(request);
    assert_eq!(answer["active_judge"], json!({"role": "wake", "issue": 7}));
}

fn lane(repo: &str) -> Value {
    json!({"attempt_id": ATTEMPT, "repo": repo, "issue": 3, "attempt_num": 2, "state": "running",
        "skill": "SECRET", "route": "default", "account": "primary", "pid": 4, "thread_id": "SECRET",
        "workspace_path": "/SECRET", "pr_number": 9, "exit_cause": "exited(0): SECRET prose",
        "started_at": 100, "ended_at": null})
}

#[test]
fn foreman_status_drops_prose_paths_and_other_repositories() {
    let host = Host::new();
    let skilled = |skill: &str| {
        let mut lane = lane(REPO);
        lane["skill"] = json!(skill);
        lane
    };
    let mut unnamed_lane = lane(REPO);
    unnamed_lane["repo"] = Value::Null;
    let status = json!({
        "repos": [{"repo": REPO, "checkout_path": "/SECRET", "last_sync_at": 50},
            {"repo": "acme/app", "last_sync_at": 1}, {"last_sync_at": 2}],
        "lanes": [lane(REPO), skilled("pair:design"), skilled("pair:implement"), skilled(" "),
            lane("acme/app"), unnamed_lane],
        "open_notices": [{"repo": REPO, "message": "SECRET"},
            {"repo": "VulcanCodeHQ/Prospector", "message": "SECRET"},
            {"repo": "acme/app", "message": "SECRET"},
            {"repo": "vulcancodehq/prospector-2", "message": "SECRET"},
            {"repo": null, "message": "SECRET"}, {"repo": [REPO]}, {"message": "SECRET"}, REPO],
        "sidecars": [{"name": "broker", "socket_path": "/SECRET", "status": "reachable"},
            {"name": "relay", "status": "unreachable", "reason": "SECRET"}],
        "governor": {"pressure": {"level": "warn", "free_ratio": 0.1}},
        "event_cursor": 12, "workspaces_dir": "/SECRET",
    });
    host.tool("systemd-run", &print(&status));
    let shown = |skill: Option<&str>| {
        json!({"attempt_id": ATTEMPT, "repo": REPO, "issue": 3, "attempt_num": 2,
            "state": "running", "skill": skill, "route": "default", "account": "primary",
            "pr_number": 9, "started_at": 100})
    };
    assert_eq!(
        host.answer(r#"{"verb":"foreman-status"}"#),
        json!({
            "event_cursor": 12,
            "repos": [{"repo": REPO, "last_sync_at": 50}],
            "lanes": [shown(Some("custom")), shown(Some("pair:design")),
                shown(Some("pair:implement")), shown(None)],
            "open_notices": 2,
            "pressure": "warn",
            "sidecars": [{"name": "broker", "status": "reachable"},
                {"name": "relay", "status": "unreachable"}],
        })
    );
    assert!(host.calls()[0].ends_with(" -- /usr/local/bin/foreman status --json"));
}

#[test]
fn foreman_lanes_are_pinned_to_one_repository() {
    let host = Host::new();
    let mut row = lane(REPO);
    row["started_at"] = json!("2026-12-26T10:00:00Z");
    let mut unnamed = row.clone();
    unnamed.as_object_mut().unwrap().remove("repo");
    let answer = json!({"repo": REPO, "all": false, "lanes": [row, lane("acme/app"), unnamed]});
    host.tool("systemd-run", &print(&answer));
    let request = r#"{"verb":"foreman-lanes"}"#;
    assert_eq!(
        host.answer(request),
        json!({"repo": REPO, "lanes": [{"attempt_id": ATTEMPT, "repo": REPO, "issue": 3,
            "attempt_num": 2, "state": "running", "skill": "custom", "route": "default", "account": "primary",
            "pr_number": 9, "exit_cause": "exited(0)", "started_at": "2026-12-26T10:00:00Z",
            "ended_at": null}]})
    );
    let pinned = " -- /usr/local/bin/foreman lanes vulcancodehq/prospector --json";
    assert!(host.calls()[0].ends_with(pinned));
    host.tool(
        "systemd-run",
        &print(&json!({"repo": "acme/app", "lanes": []})),
    );
    assert_eq!(host.ask(request).0, Err(ObserveError::SourceInvalid));
}

#[test]
fn a_failed_source_shows_nothing() {
    let mut host = Host::new();
    let request = r#"{"verb":"foreman-status"}"#;
    for (body, error) in [
        (
            "echo '{}'; echo SECRET >&2; exit 2",
            ObserveError::SourceFailed,
        ),
        ("echo SECRET", ObserveError::SourceInvalid),
        ("exec cat /dev/zero", ObserveError::SourceInvalid),
        ("exec sleep 600", ObserveError::SourceTimeout),
    ] {
        if error == ObserveError::SourceTimeout {
            host.config.limits.summary_deadline = Duration::from_millis(100);
        }
        host.tool("systemd-run", body);
        let (result, output) = host.ask(request);
        assert_eq!((result, output.as_str()), (Err(error), ""), "{body}");
        assert!(host.stopped_unit().is_some(), "{body}");
    }
}

#[test]
fn a_named_target_selects_the_guest_and_the_repository() {
    let host = Host::new();
    let own = r#"{"foreman_log_lane":true,"foreman_log_review":true,"foreman_log_qa":true}"#;
    host.policy(&FULL_POLICY.replace('}', &format!(r#","targets":{{"second":{own}}}}}"#)));
    let owner = json!({"job_id": ATTEMPT, "assessment_id": ATTEMPT, "repo": "acme/app"});
    let every_answer = json!({"repo": "acme/app", "lanes": [lane(REPO), lane("acme/app")],
        "event_cursor": 1, "seq": 1, "event": {"type": "paused", "repo": "acme/app"},
        "kind": "review_job", "job_id": ATTEMPT, "job_kind": "review", "round": 1, "pr": 9,
        "state": "running", "job": owner, "assessment": owner, "status": "eof", "records": [],
        "loop_heartbeat_at": 9, "draining": false, "emergency_stopped": false, "wakes_today": 0,
        "open_judges": 0, "open_lanes": 0, "undelivered_alerts": 0, "uncertain_alerts": 0});
    host.tool("systemd-run", &print(&every_answer));
    let (lane, review, qa) = (lane_logs(), review_log(), qa_log());
    for (request, command, rows) in [
        (r#"{"verb":"foreman-status"}"#, "status --json", 1),
        (r#"{"verb":"foreman-lanes"}"#, "lanes acme/app --json", 2),
        (
            r#"{"verb":"foreman-sidecars"}"#,
            "--repo acme/app --last 50",
            2,
        ),
        (r#"{"verb":"foreman-events"}"#, "events --since 0 --json", 1),
        (r#"{"verb":"coord-health"}"#, "health.json", 0),
        (&lane, "--repo acme/app --json --follow", 0),
        (&review, "--repo acme/app --json", 0),
        (&qa, "--repo acme/app --json", 0),
    ] {
        let (result, output) = host.ask(&second(request));
        assert_eq!(result, Ok(()), "{request}");
        assert_eq!(output.matches(r#""repo":"acme/app""#).count(), rows);
        assert!(!output.contains(REPO), "{output}");
        let calls = host.calls();
        let (started, stopped) = (&calls[calls.len() - 2], &calls[calls.len() - 1]);
        assert!(started.starts_with("systemd-run -M second-guest ") && started.ends_with(command));
        assert!(stopped.starts_with("systemctl -M second-guest stop vps-obs-"));
    }
}
