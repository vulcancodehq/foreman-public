use std::fs;
use std::path::PathBuf;
use std::thread;

use foreman_pane_bridge::backend::{
    BackendError, Created, Found, HcBackend, HerdrBackend, Launch, PaneBackend, Target,
};
use foreman_pane_bridge::model::{AgentId, AgentRole, AgentState, AgentView, OscApp};

use crate::support::{ATTEMPT, Host, REPO};

const OWNER: &str = "00000000000000aa";
const ROLE: AgentRole = AgentRole::Lane;

fn id() -> AgentId {
    format!("lane:{ATTEMPT}").parse().unwrap()
}

fn launch(host: &Host, nonce: &str) -> Launch {
    Launch {
        id: id(),
        repo: REPO.to_owned(),
        role: ROLE,
        nonce: format!("{OWNER}{nonce}"),
        slug: "pros-lane-1".to_owned(),
        socket: host.root.join("a.sock"),
        replaces: None,
    }
}

fn hc(host: &Host) -> HcBackend {
    placed_hc(host, Some("t2b2"), None)
}

fn placed_hc(host: &Host, parent: Option<&str>, space: Option<&str>) -> HcBackend {
    let (program, follower) = (host.root.join("hc"), PathBuf::from("/usr/bin/true"));
    let [parent, space] = [parent, space].map(|given| given.map(str::to_owned));
    let mut backend = HcBackend::new(program, follower, parent, space, OWNER.to_owned());
    backend.pause = |_| thread::yield_now();
    backend
}

/// Where each `hc run` asked for its terminal.
fn placements(host: &mut Host) -> Vec<String> {
    placed(&host.rest_of_calls())
}

fn placed(calls: &[String]) -> Vec<String> {
    let runs = calls.iter().filter(|call| call.starts_with("hc run "));
    runs.map(|run| {
        let words: Vec<_> = run.split(' ').collect();
        let parent = words.windows(2).find(|pair| pair[0] == "--parent");
        assert_ne!(parent.is_some(), words.contains(&"--no-parent"), "{run}");
        let space = words
            .iter()
            .find_map(|word| word.strip_prefix("herdr.space="));
        match (parent, space) {
            (Some(parent), None) => parent[1].to_owned(),
            (None, Some(space)) => format!("space {space}"),
            (None, None) => "nowhere".to_owned(),
            (Some(_), Some(_)) => panic!("a nested terminal has a space: {run}"),
        }
    })
    .collect()
}

fn mirrored_coordinator() -> String {
    format!("foreman_mirror=1\nforeman_id=coord:{REPO}\nforeman_nonce={OWNER}c0\n")
}

/// Two human coordinators, a mirrored one and a space, from the first choice to the last.
fn coordinated_host() -> Host {
    let host = Host::new();
    host.write("no_follower", "");
    let human = format!("foreman_coordinator={REPO}\n");
    host.live_terminal("t1", &human, ",\"created_ms\":10");
    host.live_terminal("t2", &human, ",\"created_ms\":30");
    host.live_terminal("t3", &human, ",\"created_ms\":30");
    host.terminal("t4", &human);
    host.live_terminal("t5", "foreman_coordinator=acme/b\n", ",\"created_ms\":90");
    host.live_terminal("t6", &mirrored_coordinator(), "");
    host.live_terminal("t7", "where=prospector / main\nherdr.space=sp1\n", "");
    host
}

fn herdr(host: &Host, workspace: Option<&str>) -> HerdrBackend {
    let (program, follower) = (host.root.join("herdr"), PathBuf::from("/usr/bin/true"));
    let pane = Some("w1:p1".to_owned());
    HerdrBackend::new(program, follower, pane, workspace.map(str::to_owned))
}

fn opened(created: Created) -> Target {
    match created {
        Created::Opened(target) => target,
        Created::Deferred => panic!("expected an opened pane, got deferred"),
    }
}

fn address(target: &Target) -> &str {
    match target {
        Target::Hc { address } => address,
        Target::Herdr { pane_id, .. } => pane_id,
    }
}

#[test]
fn hc_replaces_what_an_interrupted_launch_left() {
    let mut host = Host::new();
    host.write("no_follower", "");
    let backend = hc(&host);
    let first = opened(backend.create(&launch(&host, "01")).unwrap());
    host.rest_of_calls();
    let second = opened(backend.create(&launch(&host, "02")).unwrap());
    assert!(!host.has_terminal(address(&first)));
    let calls = host.calls.call("hc rm");
    let kill = format!("hc kill {}", address(&first));
    assert_eq!(calls, [kill, format!("hc rm {}", address(&first))]);

    let check = |nonce: &str| backend.check(&second, &id(), nonce).unwrap();
    assert_eq!(check(&format!("{OWNER}02")), Found::Running);
    assert_eq!(check(&format!("{OWNER}01")), Found::Gone);
}

#[test]
fn hc_nests_under_the_best_live_coordinator() {
    let mut host = coordinated_host();
    let lane = launch(&host, "01");
    let mut coordinator = launch(&host, "02");
    coordinator.id = AgentId::coordinator(REPO).unwrap();
    coordinator.role = AgentRole::Coordinator;

    placed_hc(&host, Some("t9"), Some("sp9"))
        .create(&lane)
        .unwrap();
    assert_eq!(placements(&mut host), ["t9"]);
    for role in [
        AgentRole::Lane,
        AgentRole::Design,
        AgentRole::Review,
        AgentRole::Qa,
    ] {
        let launch = Launch {
            role,
            ..lane.clone()
        };
        placed_hc(&host, None, Some("sp9")).create(&launch).unwrap();
        assert_eq!(placements(&mut host), ["t3"], "{role:?}");
    }
    for human in ["t1", "t2", "t3"] {
        host.write(&format!("terminals/{human}.state"), "finished");
    }
    placed_hc(&host, None, None).create(&lane).unwrap();
    assert_eq!(placements(&mut host), ["t6"]);

    host.write("terminals/t1.state", "live");
    placed_hc(&host, None, None).create(&coordinator).unwrap();
    assert_eq!(placements(&mut host), ["space sp1"]);
    host.write("terminals/t1.state", "finished");
    let mirror = host.owned_terminal_of("coord:");
    placed_hc(&host, None, None).create(&lane).unwrap();
    assert_eq!(placements(&mut host), [mirror.as_str()]);
    host.write(&format!("terminals/{mirror}.state"), "finished");
    assert_eq!(
        placed_hc(&host, None, None).create(&lane).unwrap(),
        Created::Deferred
    );
    assert!(placements(&mut host).is_empty());
    placed_hc(&host, None, Some("sp9")).create(&lane).unwrap();
    assert_eq!(placements(&mut host), ["space sp9"]);

    placed_hc(&host, None, None).sweep(&[]).unwrap();
    assert!(!host.has_terminal(&mirror));
    assert!(
        ["t1", "t2", "t3", "t4", "t5", "t7"]
            .iter()
            .all(|at| host.has_terminal(at))
    );
}

#[test]
fn hc_moves_a_pane_whose_coordinator_ended_or_was_replaced_and_then_leaves_it() {
    let human = format!("foreman_coordinator={REPO}\n");
    let other = format!(
        "foreman_mirror=1\nforeman_id={}\nforeman_nonce=ffff01\n",
        id()
    );
    let ended = |at: &str| format!("terminals/{at}.state");
    for (name, space, change, expected) in [
        (
            "nothing changed",
            None,
            &(|_: &Host| {}) as &dyn Fn(&Host),
            None,
        ),
        (
            "an older coordinator is live too",
            None,
            &|host| host.live_terminal("t2", &human, ",\"created_ms\":10"),
            None,
        ),
        (
            "ended, with another one",
            None,
            &|host| {
                host.write(&ended("t3"), "finished");
                host.live_terminal("t2", &human, ",\"created_ms\":10");
            },
            Some("t2"),
        ),
        (
            "ended, with a mirrored one",
            Some("sp9"),
            &|host| {
                host.write(&ended("t3"), "finished");
                host.live_terminal("t6", &mirrored_coordinator(), "");
            },
            Some("t6"),
        ),
        (
            "removed, with another one",
            None,
            &|host| {
                fs::remove_file(host.root.join("terminals/t3.labels")).unwrap();
                host.live_terminal("t2", &human, ",\"created_ms\":10");
            },
            Some("t2"),
        ),
        (
            "replaced by a newer one",
            None,
            &|host| host.live_terminal("t4", &human, ",\"created_ms\":40"),
            Some("t4"),
        ),
        (
            "ended, with a chosen space",
            Some("sp9"),
            &|host| host.write(&ended("t3"), "finished"),
            Some("space sp9"),
        ),
        (
            "ended, with no place to go",
            None,
            &|host| host.write(&ended("t3"), "finished"),
            None,
        ),
        (
            "ended, with a coordinator of another repository",
            None,
            &|host| {
                host.write(&ended("t3"), "finished");
                host.live_terminal("t5", "foreman_coordinator=acme/b\n", "");
            },
            None,
        ),
    ] {
        let mut host = Host::new();
        host.write("no_follower", "");
        host.live_terminal("t3", &human, ",\"created_ms\":30");
        host.live_terminal("t8", &other, ",\"parent\":\"t3\"");
        let backend = placed_hc(&host, None, space);
        let look = |target: &Target, nonce: &str| {
            let nonce = format!("{OWNER}{nonce}");
            backend.is_misplaced(target, &id(), &nonce, REPO).unwrap()
        };
        let first = opened(backend.create(&launch(&host, "01")).unwrap());
        assert_eq!(placements(&mut host), ["t3"]);
        change(&host);
        assert_eq!(look(&first, "01"), expected.is_some(), "{name}");
        assert!(!look(&first, "02"), "another nonce: {name}");
        let pinned = placed_hc(&host, Some("t3"), None);
        let nonce = format!("{OWNER}01");
        assert!(!pinned.is_misplaced(&first, &id(), &nonce, REPO).unwrap());

        if let Some(expected) = expected {
            backend.remove(&first, &id(), &nonce, ROLE).unwrap();
            let second = opened(backend.create(&launch(&host, "02")).unwrap());
            assert_eq!(placements(&mut host), [expected], "{name}");
            assert!(!host.has_terminal(address(&first)));
            assert!(!look(&second, "02"), "moved twice: {name}");
        }
        assert!(host.has_terminal("t8"));
    }
}

#[test]
fn hc_keeps_the_replaced_pane_whatever_comes_of_its_replacement() {
    let human = format!("foreman_coordinator={REPO}\n");
    for is_lost in [true, false] {
        let mut host = Host::new();
        host.write("no_follower", "");
        host.live_terminal("t3", &human, "");
        let backend = placed_hc(&host, None, None);
        let first = opened(backend.create(&launch(&host, "01")).unwrap());
        host.live_terminal("t5", "", "");
        let nonce = |n: &str| format!("{OWNER}{n}");
        let leftover = format!(
            "foreman_mirror=1\nforeman_id={}\nforeman_nonce={}\n",
            id(),
            nonce("00")
        );
        host.terminal("t6", &leftover);
        host.write("terminals/t3.state", "finished");
        host.live_terminal("t4", &human, "");
        assert!(
            backend
                .is_misplaced(&first, &id(), &nonce("01"), REPO)
                .unwrap()
        );
        if is_lost {
            host.write("terminals/t4.state", "finished");
        }
        let replacement = Launch {
            replaces: Some(nonce("01")),
            ..launch(&host, "02")
        };
        let created = backend.create(&replacement).unwrap();
        assert_eq!(created == Created::Deferred, is_lost);
        let check = |target: &Target, n: &str| backend.check(target, &id(), &nonce(n)).unwrap();
        assert_eq!(check(&first, "01"), Found::Running);
        assert!(!host.has_terminal("t6") && host.has_terminal("t5"));
        let expected: &[&str] = if is_lost { &["t3"] } else { &["t3", "t4"] };
        assert_eq!(placements(&mut host), expected);
        if let Created::Opened(second) = created {
            backend.remove(&first, &id(), &nonce("01"), ROLE).unwrap();
            assert!(!host.has_terminal(address(&first)));
            assert_eq!(check(&second, "02"), Found::Running);
        }
    }
}

/// The names from `slug` to its suffix `last`, and then none if they were all refused.
fn numbered(slug: &str, last: u32, is_given_up: bool) -> Vec<Option<String>> {
    let suffixed = (2..=last).map(|n| format!("{slug}-{n}"));
    let names = std::iter::once(slug.to_owned()).chain(suffixed);
    names.map(Some).chain(is_given_up.then_some(None)).collect()
}

#[test]
fn hc_numbers_a_taken_name_and_gives_up_after_sixteen() {
    let mut host = Host::new();
    host.write("no_follower", "");
    let [widest, without_suffix, too_long] = [29, 31, 33].map(|len| "a".repeat(len));
    for (slug, replaces, taken, tried) in [
        ("a", None, "", numbered("a", 1, false)),
        ("a", None, "a", numbered("a", 2, false)),
        ("a", Some("01"), "a", numbered("a", 2, false)),
        ("a", None, "a\na-2\na-3", numbered("a", 4, false)),
        (&widest, None, "*", numbered(&widest, 16, true)),
        (
            &without_suffix,
            None,
            "*",
            numbered(&without_suffix, 1, true),
        ),
        (&too_long, None, "", vec![None]),
    ] {
        host.write("names_taken", taken);
        let launch = Launch {
            replaces: replaces.map(|nonce| format!("{OWNER}{nonce}")),
            slug: slug.to_owned(),
            ..launch(&host, "02")
        };
        hc(&host).create(&launch).unwrap();
        let calls = host.rest_of_calls();
        let runs = calls.iter().filter(|call| call.starts_with("hc run "));
        let names: Vec<_> = runs
            .map(|run| {
                let (_, rest) = run.split_once(" --name ")?;
                rest.split(' ').next().map(str::to_owned)
            })
            .collect();
        assert_eq!(names, tried, "{slug} {taken:?}");
    }
}

#[test]
fn hc_leaves_no_failure_when_a_terminal_vanishes_while_it_is_retired() {
    for (verb, code, state, is_retired) in [
        ("kill", "not_found", "live", true),
        ("rm", "not_found", "live", true),
        ("rm", "not_found", "finished", true),
        ("kill", "permission_denied", "live", false),
        ("rm", "permission_denied", "live", false),
        ("rm", "permission_denied", "finished", false),
    ] {
        let host = Host::new();
        let nonce = format!("{OWNER}01");
        let labels = format!(
            "foreman_mirror=1\nforeman_id={}\nforeman_nonce={nonce}\n",
            id()
        );
        host.live_terminal("t1", &labels, "");
        host.write("terminals/t1.state", state);
        host.write(&format!("refuse_{verb}"), code);
        let address = "t1".to_owned();
        let removed = hc(&host).remove(&Target::Hc { address }, &id(), &nonce, ROLE);
        match removed {
            Ok(()) => assert!(is_retired, "{verb} {code}"),
            Err(BackendError::Refused { code: given, .. }) => {
                assert_eq!((given.as_str(), is_retired), (code, false), "{verb}");
            }
            Err(error) => panic!("{error}"),
        }
        assert_eq!(host.has_terminal("t1"), !is_retired);
    }
}

#[test]
fn hc_nests_a_lane_in_any_spelling_under_its_own_coordinator() {
    let labels = |id: &AgentId, nonce: &str| {
        format!("foreman_mirror=1\nforeman_id={id}\nforeman_nonce={nonce}\n")
    };
    let own = format!("{OWNER}c0");
    let shouted = REPO.to_ascii_uppercase();
    let coordinator = AgentId::coordinator(&shouted).unwrap();
    let other = AgentId::coordinator("vulcancodehq/other").unwrap();
    for (labels, expected) in [
        (labels(&coordinator, &own), Some("t1")),
        (labels(&other, &own), None),
        (labels(&coordinator, "ffffffffffffffffc0"), None),
        (
            labels(&coordinator, &own).replace("mirror=1", "mirror=0"),
            None,
        ),
    ] {
        for repo in [REPO, &shouted] {
            let mut host = Host::new();
            host.write("no_follower", "");
            host.live_terminal("t1", &labels, "");
            let lane = Launch {
                repo: repo.to_owned(),
                ..launch(&host, "01")
            };
            let created = placed_hc(&host, None, None).create(&lane).unwrap();
            match expected {
                Some(parent) => {
                    assert!(matches!(created, Created::Opened(_)), "{repo} {labels}");
                    assert_eq!(placements(&mut host), [parent], "{repo} {labels}");
                }
                None => {
                    assert_eq!(created, Created::Deferred, "{repo} {labels}");
                    assert!(placements(&mut host).is_empty(), "{repo} {labels}");
                }
            }
        }
    }
}

#[test]
fn hc_falls_back_only_from_a_parent_that_it_found_itself() {
    for (is_name_taken, space, lost, expected, deferred) in [
        (false, None, "t3\n", &["t3", "t6"][..], false),
        (false, None, "t3\nt6\n", &["t3", "t6"], true),
        (
            false,
            Some("sp9"),
            "t3\nt6\n",
            &["t3", "t6", "space sp9"],
            false,
        ),
        (true, None, "t3\n", &["t3", "t6", "t6"], false),
    ] {
        let mut host = coordinated_host();
        host.write("lost_parents", lost);
        if is_name_taken {
            host.write("names_taken", "pros-lane-1");
        }
        let created = placed_hc(&host, None, space)
            .create(&launch(&host, "01"))
            .unwrap();
        assert_eq!(created == Created::Deferred, deferred);
        assert_eq!(placements(&mut host), expected);

        let error = placed_hc(&host, Some("t3"), None).create(&launch(&host, "02"));
        let Err(BackendError::Refused { code, .. }) = error else {
            panic!("{error:?}");
        };
        assert_eq!(code, "not_found");
        assert_eq!(placements(&mut host), ["t3"]);
    }
}

#[test]
fn hc_finds_the_space_of_the_repository_or_the_only_one() {
    let here = |place: &str, space: &str| (format!("where={place}\nherdr.space={space}\n"), "");
    let cwd = |space: &str| {
        let facts = ",\"cwd\":\"/x/Prospector\"";
        (format!("herdr.space={space}\n"), facts)
    };
    let mirror = (format!("foreman_mirror=1\n{}", cwd("sp1").0), cwd("sp1").1);
    for (terminals, expected) in [
        (
            vec![here("foreman / a", "sp1"), here("Prospector / b", "sp2")],
            "space sp2",
        ),
        (vec![here("foreman / a", "sp1"), cwd("sp2")], "space sp2"),
        (vec![cwd("sp1"), here("prospector/b", "sp2")], "space sp2"),
        (
            vec![here("prospector / a", "sp1"), here("prospector", "sp2")],
            "space sp2",
        ),
        (
            vec![here("prospector / a", "sp2"), here("prospector b", "sp1")],
            "nowhere",
        ),
        (
            vec![here("prospector", "sp1"), here("Prospector", "sp2")],
            "nowhere",
        ),
        (vec![cwd("sp1"), cwd("sp2")], "nowhere"),
        (
            vec![
                here("prospector", "sp1"),
                here("prospector", "sp2"),
                here("prospector / a", "sp3"),
            ],
            "nowhere",
        ),
        (
            vec![
                here("prospector / a", "sp1"),
                here("prospector / b", "sp1"),
                here("foreman", "sp2"),
            ],
            "space sp1",
        ),
        (
            vec![
                here("prospector / a", "sp1"),
                here("prospector / a", "sp2"),
                here("prospector", "sp2"),
            ],
            "space sp2",
        ),
        (
            vec![here("vps-observer", "sp1"), here("vps-observer", "sp1")],
            "space sp1",
        ),
        (
            vec![
                here("foreman / a", "sp1"),
                here("prospector-web / b", "sp2"),
            ],
            "nowhere",
        ),
        (vec![mirror, here("foreman / a", "sp2")], "nowhere"),
        (vec![here("prospector", "sp 1")], "nowhere"),
        (vec![], "nowhere"),
    ] {
        let mut host = Host::new();
        host.write("no_follower", "");
        for (at, (labels, facts)) in (1..).zip(&terminals) {
            host.live_terminal(&format!("t{at}"), labels, facts);
        }
        host.terminal("t9", &here("prospector", "sp9").0);
        let mut coordinator = launch(&host, "01");
        coordinator.id = AgentId::coordinator(REPO).unwrap();
        coordinator.role = AgentRole::Coordinator;
        placed_hc(&host, None, None).create(&coordinator).unwrap();
        assert_eq!(placements(&mut host), [expected], "{terminals:?}");
    }
}

/// Lists a live terminal of another machine that carries every label the bridge looks for.
fn add_remote_terminal(host: &Host, id: &AgentId) {
    host.write("remote_rows", "{\"address\":\"ovh-vps4/t10\"}");
    fs::create_dir(host.root.join("terminals/ovh-vps4")).unwrap();
    let labels = format!(
        "foreman_coordinator={REPO}\nwhere=prospector\nherdr.space=sp7\n\
         foreman_mirror=1\nforeman_id={id}\nforeman_nonce={OWNER}c1\n"
    );
    host.live_terminal("ovh-vps4/t10", &labels, "");
}

#[test]
fn hc_never_reads_or_removes_a_terminal_of_another_machine() {
    let coordinator = AgentId::coordinator(REPO).unwrap();
    for is_unreachable in [true, false] {
        for remote in [id(), coordinator.clone()] {
            for (role, has_coordinator, space, expected) in [
                (AgentRole::Lane, true, Some("sp9"), Some("t6")),
                (AgentRole::Lane, false, Some("sp9"), Some("space sp9")),
                (AgentRole::Lane, false, None, None),
                (AgentRole::Coordinator, false, None, Some("nowhere")),
            ] {
                let mut host = Host::new();
                host.write("no_follower", "");
                add_remote_terminal(&host, &remote);
                if is_unreachable {
                    host.write("unreachable", "");
                }
                if has_coordinator {
                    host.live_terminal("t6", &mirrored_coordinator(), "");
                }
                let backend = placed_hc(&host, None, space);
                let mut req = launch(&host, "01");
                req.role = role;
                if role == AgentRole::Coordinator {
                    req.id = coordinator.clone();
                }
                let created = backend.create(&req).unwrap();
                if expected.is_some() {
                    let prefix = if role == AgentRole::Coordinator {
                        "coord:"
                    } else {
                        "lane:"
                    };
                    let left = host.owned_terminal_of(prefix);
                    host.write(&format!("terminals/{left}.state"), "finished");
                    backend
                        .sweep(&[(coordinator.clone(), format!("{OWNER}c0"))])
                        .unwrap();
                    assert!(!host.has_terminal(&left));
                } else {
                    assert_eq!(created, Created::Deferred);
                }
                assert!(host.has_terminal("ovh-vps4/t10"));
                let calls = host.rest_of_calls();
                assert!(
                    !calls.iter().any(|call| call.contains("ovh-vps4")),
                    "{calls:#?}"
                );
                let expected: Vec<_> = expected.into_iter().collect();
                assert_eq!(placed(&calls), expected);
            }
        }
    }
}

#[test]
fn a_given_space_is_not_looked_up() {
    let mut host = Host::new();
    host.write("no_follower", "");
    host.write("note_ls", "");
    let backend = placed_hc(&host, None, Some("sp9"));
    backend.create(&launch(&host, "01")).unwrap();
    let calls = host.rest_of_calls();
    assert!(
        calls
            .iter()
            .any(|call| call.contains("--no-parent --label herdr.space=sp9 "))
    );
    assert!(!calls.contains(&"hc ls --json".to_owned()), "{calls:#?}");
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
    let target = opened(backend.create(&launch).unwrap());
    assert_eq!(
        host.calls.call("h"),
        ["herdr pane split --direction down --no-focus --pane w1:p1"]
    );
    opened(herdr(&host, Some("w1")).create(&launch).unwrap());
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
            repo: REPO.to_owned(),
            slug: String::new(),
            role: ROLE,
            app: OscApp::Claude,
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
    let target = opened(backend.create(&launch).unwrap());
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
