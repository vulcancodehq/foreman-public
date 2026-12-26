use std::path::PathBuf;
use std::thread;

use foreman_pane_bridge::backend::{
    BackendError, Found, HcBackend, HerdrBackend, Launch, PaneBackend, Target,
};
use foreman_pane_bridge::model::{AgentId, AgentRole, AgentState, AgentView};

use crate::support::{ATTEMPT, Host};

const OWNER: &str = "00000000000000aa";
const ROLE: AgentRole = AgentRole::Lane;

fn id() -> AgentId {
    format!("lane:{ATTEMPT}").parse().unwrap()
}

fn launch(host: &Host, nonce: &str) -> Launch {
    Launch {
        id: id(),
        nonce: format!("{OWNER}{nonce}"),
        slug: "fm-pros-1-a1b2c3".to_owned(),
        socket: host.root.join("a.sock"),
    }
}

fn hc(host: &Host) -> HcBackend {
    let (program, follower) = (host.root.join("hc"), PathBuf::from("/usr/bin/true"));
    let mut backend = HcBackend::new(program, follower, Some("t2b2".to_owned()), OWNER.to_owned());
    backend.pause = |_| thread::yield_now();
    backend
}

fn herdr(host: &Host, workspace: Option<&str>) -> HerdrBackend {
    let (program, follower) = (host.root.join("herdr"), PathBuf::from("/usr/bin/true"));
    let pane = Some("w1:p1".to_owned());
    HerdrBackend::new(program, follower, pane, workspace.map(str::to_owned))
}

fn address(target: &Target) -> &str {
    match target {
        Target::Hc { address } => address,
        Target::Herdr { pane_id, .. } => pane_id,
    }
}

#[test]
fn hc_drops_a_taken_name_and_replaces_what_an_interrupted_launch_left() {
    let mut host = Host::new();
    host.write("name_taken", "");
    host.write("no_follower", "");
    let backend = hc(&host);
    let first = backend.create(&launch(&host, "01")).unwrap();
    let calls = host
        .calls
        .call("hc run --bg --no-notify --outlive-parent --parent t2b2 --label");
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert!(calls[0].contains("--name fm-pros-1-a1b2c3"));

    let second = backend.create(&launch(&host, "02")).unwrap();
    assert!(!host.has_terminal(address(&first)));
    let calls = host.calls.call("hc rm");
    let kill = format!("hc kill {}", address(&first));
    assert_eq!(calls, [kill, format!("hc rm {}", address(&first))]);

    let check = |nonce: &str| backend.check(&second, &id(), nonce).unwrap();
    assert_eq!(check(&format!("{OWNER}02")), Found::Running);
    assert_eq!(check(&format!("{OWNER}01")), Found::Gone);
}

#[test]
fn hc_removes_only_an_ended_terminal_with_the_same_labels() {
    let mut host = Host::new();
    let labels = |mirror: &str, nonce: &str| {
        format!(
            "foreman_mirror={mirror}\nforeman_id={}\nforeman_nonce={nonce}\n",
            id()
        )
    };
    let own = format!("{OWNER}01");
    host.terminal("t1", &labels("1", &own));
    host.terminal("t2", &labels("0", &own));
    host.terminal("t3", &labels("1", "ffffffffffffffff01"));
    host.terminal("t4", "name=human\n");
    let backend = hc(&host);
    for at in ["t2", "t3", "t4", "t9"] {
        let address = at.to_owned();
        let target = Target::Hc { address };
        backend.remove(&target, &id(), &own, ROLE).unwrap();
    }
    backend.sweep(&[(id(), own)]).unwrap();
    assert!(
        ["t1", "t2", "t3", "t4"]
            .iter()
            .all(|at| host.has_terminal(at))
    );
    backend.sweep(&[]).unwrap();
    assert_eq!(host.calls.call("hc"), ["hc rm t1"]);
    assert!(["t2", "t3", "t4"].iter().all(|at| host.has_terminal(at)));
}

#[test]
fn herdr_maps_states_and_touches_only_the_pane_with_its_terminal() {
    let mut host = Host::new();
    let backend = herdr(&host, None);
    let launch = launch(&host, "01");
    let target = backend.create(&launch).unwrap();
    assert_eq!(
        host.calls.call("h"),
        ["herdr pane split --direction down --no-focus --pane w1:p1"]
    );
    herdr(&host, Some("w1")).create(&launch).unwrap();
    let tab = "herdr tab create --no-focus --workspace w1";
    assert_eq!(host.calls.call("h"), [tab]);

    let mut last = 0;
    for (state, reported) in [
        (AgentState::Working, "--state working --message m"),
        (AgentState::Idle, "--state idle --message m"),
        (AgentState::Blocked, "--state blocked --message m"),
        (AgentState::Error, "--state blocked --message ERROR: m"),
        (AgentState::Done, "--state idle --message done: m"),
    ] {
        let view = AgentView {
            id: id(),
            slug: String::new(),
            role: ROLE,
            title: "app#1".to_owned(),
            state,
            kind: None,
            message: "m".to_owned(),
            progress: None,
            live: true,
        };
        backend.report(&target, &view, true).unwrap();
        for start in [
            format!("herdr pane report-agent w1:p2 --source foreman-pane-bridge --agent lane {reported}"),
            "herdr pane report-metadata w1:p2 --source foreman-pane-bridge --agent lane --title app#1 \
             --display-agent foreman lane --ttl-ms 3600000"
                .to_owned(),
        ] {
            let call = host.calls.call("h").remove(0);
            let rest = call.strip_prefix(&format!("{start} --seq "));
            let sequence: u64 = rest
                .unwrap_or_else(|| panic!("{call}"))
                .parse()
                .unwrap();
            assert!(sequence > last);
            last = sequence;
        }
    }

    assert_eq!(
        backend.check(&target, &id(), "").unwrap(),
        Found::Gone,
        "the follower of an earlier run is gone"
    );
    host.write("herdr_terminal", "term_2");
    backend.remove(&target, &id(), "", ROLE).unwrap();
    assert!(backend.start(&target, &launch).is_err());
    host.write("herdr_terminal", "term_1");
    backend.remove(&target, &id(), "", ROLE).unwrap();
    backend.start(&target, &launch).unwrap();
    let calls = host
        .calls
        .call("herdr pane run w1:p2 exec /usr/bin/true follower ");
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert!(calls[0].starts_with("herdr pane release-agent w1:p2 --source foreman-pane-bridge"));
    host.calls.call("herdr.screen exit 0");
    assert!(!host.has_pane("w1:p2"));
    backend.remove(&target, &id(), "", ROLE).unwrap();
    assert_eq!(host.rest_of_calls(), ["end"]);
}

#[test]
fn herdr_types_no_path_that_a_shell_would_split() {
    let host = Host::new();
    let backend = herdr(&host, None);
    let mut launch = launch(&host, "01");
    let target = backend.create(&launch).unwrap();
    for path in ["/tmp/a b", "/tmp/$(id)", "/tmp/a;b", "/tmp/~"] {
        launch.socket = path.into();
        let refused = [
            backend.create(&launch).err(),
            backend.start(&target, &launch).err(),
        ];
        for refused in refused {
            assert!(
                matches!(refused, Some(BackendError::UnsafePath(_))),
                "{path}"
            );
        }
    }
}

#[test]
fn herdr_failures_tell_whether_a_pane_may_be_open() {
    let host = Host::new();
    for (answer, is_ambiguous) in [
        ("echo garbage; exit 0", true),
        (
            "echo '{\"result\":{\"pane\":{\"pane_id\":\"w1:p2\"}}}'; exit 0",
            true,
        ),
        ("echo 'Error: EmptyResponse' >&2; exit 1", true),
        ("kill -9 $$", true),
        ("fail endpoint_timeout", true),
        ("fail invalid_response", true),
        ("fail server_not_running", false),
    ] {
        host.write("herdr_answer", answer);
        for workspace in [None, Some("w1")] {
            let error = herdr(&host, workspace).create(&launch(&host, "01"));
            assert_eq!(error.unwrap_err().is_ambiguous(), is_ambiguous, "{answer}");
        }
    }
    let mut missing = herdr(&host, None);
    missing.program = host.root.join("missing");
    let error = missing.create(&launch(&host, "01")).unwrap_err();
    assert!(!error.is_ambiguous(), "{error}");
}
