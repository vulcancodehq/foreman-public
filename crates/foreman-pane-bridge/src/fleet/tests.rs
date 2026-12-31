use super::*;
use crate::model::{AgentState, OscApp, canonical_id};

const OWNER: &str = "00000000000000aa";
const HERDR: [BackendKind; 1] = [BackendKind::Herdr];

fn view(state: AgentState, live: bool) -> AgentView {
    let attempt = canonical_id("3f2504e0-4f89-41d3-9a0c-0305e82c3301").unwrap();
    AgentView {
        id: AgentId::lane(attempt),
        repo: "acme/app".to_owned(),
        slug: "fm-app-1-3f2504".to_owned(),
        role: AgentRole::Lane,
        app: OscApp::Foreman,
        title: "app#1".to_owned(),
        state,
        kind: None,
        message: "implementing".to_owned(),
        progress: None,
        live,
    }
}

struct Rig {
    fleet: Fleet,
    views: BTreeMap<AgentId, AgentView>,
    now: i64,
}

impl Rig {
    fn new(backends: &[BackendKind], records: PaneRecords) -> Self {
        let sockets = PathBuf::from("/s");
        Self {
            fleet: Fleet::new(backends.to_vec(), OWNER.to_owned(), sockets, records),
            views: BTreeMap::new(),
            now: 1_000_000,
        }
    }

    fn show(&mut self, view: AgentView) -> Vec<Action> {
        self.views.insert(view.id.clone(), view);
        self.step()
    }

    fn step(&mut self) -> Vec<Action> {
        self.fleet.advance(&self.views, self.now)
    }

    fn done(&mut self, backend: BackendKind, outcome: Outcome) -> Vec<Action> {
        let key = key(backend);
        let is_live = self.views.get(&key.id).is_some_and(|view| view.live);
        let mut actions = self.fleet.on_outcome(&key, outcome, is_live, self.now);
        actions.extend(self.step());
        actions
    }

    fn hub(&mut self, backend: BackendKind, ready: bool) -> Vec<Action> {
        let key = key(backend);
        let nonce = self.nonce(backend);
        let is_live = self.views.get(&key.id).is_some_and(|view| view.live);
        let event = if ready {
            HubEvent::Ready { key, nonce }
        } else {
            HubEvent::Gone { key, nonce }
        };
        let mut actions = self.fleet.on_hub(event, is_live, self.now);
        actions.extend(self.step());
        actions
    }

    fn nonce(&self, backend: BackendKind) -> String {
        self.fleet.panes[&key(backend)].record.nonce.clone()
    }

    /// Brings the pane of the view up to a connected follower.
    fn connect(&mut self, backend: BackendKind) -> Vec<Action> {
        self.done(backend, Outcome::Created(target(backend)));
        self.done(backend, Outcome::Started);
        self.hub(backend, true)
    }
}

fn key(backend: BackendKind) -> PaneKey {
    let id = view(AgentState::Working, true).id;
    PaneKey { backend, id }
}

fn target(backend: BackendKind) -> Target {
    match backend {
        BackendKind::Hc => Target::Hc {
            address: "t7".to_owned(),
        },
        BackendKind::Herdr => Target::Herdr {
            pane_id: "w1:p2".to_owned(),
            terminal_id: "term_1".to_owned(),
        },
    }
}

fn jobs(actions: &[Action]) -> Vec<&Job> {
    let jobs = actions.iter().filter_map(|action| match action {
        Action::Run(_, job) => Some(job),
        _ => None,
    });
    jobs.collect()
}

fn reports_metadata(actions: &[Action]) -> Option<bool> {
    jobs(actions).into_iter().find_map(|job| match job {
        Job::Report { with_metadata, .. } => Some(*with_metadata),
        _ => None,
    })
}

#[test]
fn herdr_reports_only_after_the_follower_is_ready_and_renews_the_metadata() {
    let mut rig = Rig::new(&HERDR, PaneRecords::new());
    let actions = rig.show(view(AgentState::Working, true));
    assert!(matches!(jobs(&actions)[..], [Job::Create(_)]));
    let actions = rig.done(HERDR[0], Outcome::Created(target(HERDR[0])));
    assert!(matches!(jobs(&actions)[..], [Job::Start(..)]));
    assert!(jobs(&rig.done(HERDR[0], Outcome::Started)).is_empty());
    assert!(rig.fleet.release().is_empty());
    assert_eq!(reports_metadata(&rig.hub(HERDR[0], true)), Some(true));
    assert_eq!(rig.fleet.release().len(), 1, "the report is still running");
    assert!(jobs(&rig.done(HERDR[0], Outcome::Reported)).is_empty());

    let actions = rig.show(view(AgentState::Blocked, true));
    assert_eq!(reports_metadata(&actions), Some(false));
    rig.done(HERDR[0], Outcome::Reported);
    rig.now += RENEW_MS - 1;
    assert!(jobs(&rig.step()).is_empty());
    rig.now += 1;
    assert_eq!(reports_metadata(&rig.step()), Some(true));
    let actions = rig.done(HERDR[0], Outcome::Failed);
    assert_eq!(reports_metadata(&actions), Some(true));
    assert!(jobs(&rig.done(HERDR[0], Outcome::Failed)).is_empty());
    rig.now += 2_000;
    assert_eq!(reports_metadata(&rig.step()), Some(true));
}

#[test]
fn another_app_refreshes_a_connected_pane_in_place() {
    let mut rig = Rig::new(&[BackendKind::Hc], PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    rig.connect(BackendKind::Hc);
    let changed = AgentView {
        app: OscApp::Deepseek,
        ..view(AgentState::Working, true)
    };
    let present = Action::Present(key(BackendKind::Hc), StateUpdate::from(&changed));
    assert_eq!(rig.show(changed), [present]);
}

#[test]
fn the_coordinator_is_created_before_what_nests_under_it() {
    let mut rig = Rig::new(&[BackendKind::Hc], PaneRecords::new());
    let lane = view(AgentState::Working, true);
    let uuid = lane.id.as_str().trim_start_matches("lane:").to_owned();
    let others = [
        (lane.id.clone(), AgentRole::Lane),
        (format!("review:{uuid}").parse().unwrap(), AgentRole::Review),
        (format!("qa:{uuid}").parse().unwrap(), AgentRole::Qa),
        (
            AgentId::coordinator("acme/app").unwrap(),
            AgentRole::Coordinator,
        ),
    ];
    for (id, role) in others {
        let view = AgentView {
            id: id.clone(),
            role,
            ..lane.clone()
        };
        rig.views.insert(id, view);
    }
    let actions = rig.step();
    let created = jobs(&actions).into_iter().map(|job| match job {
        Job::Create(launch) => (launch.role, launch.repo.as_str()),
        _ => panic!("{job:?}"),
    });
    let created: Vec<_> = created.collect();
    assert_eq!(created.len(), 4);
    assert_eq!(created[0], (AgentRole::Coordinator, "acme/app"));
    assert!(created.iter().all(|(_, repo)| *repo == "acme/app"));
}

#[test]
fn a_recorded_coordinator_in_another_spelling_is_removed_before_the_new_one() {
    let hc = BackendKind::Hc;
    let mut view = view(AgentState::Idle, true);
    view.role = AgentRole::Coordinator;
    view.id = AgentId::coordinator("ACME/App").unwrap();
    assert_eq!(view.id.as_str(), "coord:acme/app");
    let record = PaneRecord {
        nonce: format!("{OWNER}01"),
        target: Some(target(hc)),
        role: AgentRole::Coordinator,
        is_dismissed: false,
    };
    let old = BTreeMap::from([("coord:ACME/App".parse().unwrap(), record)]);
    let mut rig = Rig::new(&[hc], PaneRecords::from([(hc, old)]));
    let actions = rig.show(view.clone());
    let [Job::Remove(..), Job::Create(launch)] = jobs(&actions)[..] else {
        panic!("{actions:?}");
    };
    assert_eq!(launch.id, view.id);
}

#[test]
fn the_nonce_is_recorded_before_the_pane_is_created() {
    let mut rig = Rig::new(&[BackendKind::Hc], PaneRecords::new());
    let actions = rig.show(view(AgentState::Working, true));
    let [Job::Create(launch)] = jobs(&actions)[..] else {
        panic!("{actions:?}");
    };
    let record = &rig.fleet.records()[&BackendKind::Hc][&launch.id];
    assert_eq!(record.nonce, launch.nonce);
    assert!(launch.nonce.starts_with(OWNER));
    assert_eq!(record.target, None);
}

#[test]
fn a_dead_follower_of_a_running_lane_gets_a_new_pane_with_a_new_nonce() {
    let hc = BackendKind::Hc;
    let mut rig = Rig::new(&[hc], PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    rig.hub(hc, true);
    rig.done(hc, Outcome::Created(target(hc)));
    rig.done(hc, Outcome::Started);
    let nonce = rig.nonce(hc);
    let actions = rig.hub(hc, false);
    assert!(
        matches!(jobs(&actions)[..], [Job::Remove(..)]),
        "{actions:?}"
    );
    let actions = rig.done(hc, Outcome::Removed);
    assert!(matches!(jobs(&actions)[..], [Job::Create(_)]));
    assert_ne!(rig.nonce(hc), nonce);

    rig.done(hc, Outcome::Created(target(hc)));
    rig.done(hc, Outcome::Started);
    rig.now += READY_MS;
    assert!(matches!(jobs(&rig.step())[..], [Job::Remove(..)]));
    assert!(jobs(&rig.done(hc, Outcome::Removed)).is_empty());
    rig.now += 2_000;
    assert!(matches!(jobs(&rig.step())[..], [Job::Create(_)]));
}

const HC: BackendKind = BackendKind::Hc;

fn connected() -> Rig {
    let mut rig = Rig::new(&[HC], PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    rig.connect(HC);
    rig
}

fn begin_move(rig: &mut Rig) -> Launch {
    rig.now += LOCATE_MS;
    let nonce = rig.nonce(HC);
    let actions = rig.step();
    let [Job::Locate(..)] = jobs(&actions)[..] else {
        panic!("{actions:?}");
    };
    let actions = rig.done(HC, Outcome::Located { is_misplaced: true });
    let [Job::Replace(launch)] = jobs(&actions)[..] else {
        panic!("{actions:?}");
    };
    assert_eq!(launch.replaces.as_ref(), Some(&nonce));
    assert!(actions.contains(&Action::Open(key(HC), launch.nonce.clone())));
    assert!(!actions.contains(&Action::Close(key(HC))));
    assert_eq!(rig.nonce(HC), nonce);
    launch.clone()
}

fn moved_target() -> Target {
    Target::Hc {
        address: "t8".to_owned(),
    }
}

fn replaced(launch: &Launch) -> Outcome {
    Outcome::Replaced {
        nonce: launch.nonce.clone(),
        target: Some(moved_target()),
    }
}

fn record_hub(rig: &mut Rig, nonce: &str, is_ready: bool) {
    let (key, nonce) = (key(HC), nonce.to_owned());
    let event = if is_ready {
        HubEvent::Ready { key, nonce }
    } else {
        HubEvent::Gone { key, nonce }
    };
    let is_live = rig.views.values().any(|view| view.live);
    assert!(
        rig.fleet
            .on_hub(event, is_live, rig.now)
            .iter()
            .all(|action| matches!(action, Action::Close(_) | Action::Run(_, Job::Remove(..))))
    );
}

fn record_outcome(rig: &mut Rig, outcome: Outcome) {
    let actions = rig.fleet.on_outcome(&key(HC), outcome, true, rig.now);
    assert!(actions.is_empty(), "{actions:?}");
}

#[test]
fn a_running_hc_pane_looks_for_its_parent_one_look_at_a_time() {
    let mut rig = connected();
    let nonce = rig.nonce(HC);
    let locate = Job::Locate(target(HC), nonce.clone(), "acme/app".to_owned());
    for _ in 0..3 {
        rig.now += LOCATE_MS - 1;
        assert!(jobs(&rig.step()).is_empty());
        rig.now += 1;
        assert_eq!(jobs(&rig.step()), [&locate]);
        rig.now += LOCATE_MS;
        assert!(jobs(&rig.step()).is_empty());
        let kept = rig.done(
            HC,
            Outcome::Located {
                is_misplaced: false,
            },
        );
        assert!(jobs(&kept).is_empty());
        assert_eq!(rig.nonce(HC), nonce);
    }
    rig.now += LOCATE_MS;
    rig.step();
    rig.show(view(AgentState::Blocked, false));
    let ended = rig.done(HC, Outcome::Located { is_misplaced: true });
    assert!(jobs(&ended).is_empty());
    rig.now += LOCATE_MS;
    assert!(jobs(&rig.step()).is_empty());
}

#[test]
fn repeated_moves_replace_the_pane_without_a_delay_and_only_failures_back_off() {
    for is_ready_first in [false, true] {
        let mut rig = connected();
        for _ in 0..5 {
            let launch = begin_move(&mut rig);
            let old = rig.fleet.panes[&key(HC)].record.clone();
            if is_ready_first {
                record_hub(&mut rig, &launch.nonce, true);
                assert!(rig.step().is_empty());
                record_outcome(&mut rig, replaced(&launch));
            } else {
                assert!(rig.done(HC, replaced(&launch)).is_empty());
                record_hub(&mut rig, &launch.nonce, true);
            }
            let actions = rig.step();
            assert_eq!(actions[0], Action::Promote(key(HC), launch.nonce.clone()));
            let retire = Job::Retire(old.target.unwrap(), old.nonce, AgentRole::Lane);
            let retired = jobs(&actions).into_iter().filter(|job| **job == retire);
            assert_eq!(retired.count(), 1, "{actions:?}");
            assert!(jobs(&rig.done(HC, Outcome::Retired)).is_empty());
            let pane = &rig.fleet.panes[&key(HC)];
            assert_eq!(pane.record.nonce, launch.nonce);
            assert_eq!(pane.record.target, Some(moved_target()));
            assert_eq!(pane.attempts, 0);
        }
    }
}

#[test]
fn a_failed_replacement_leaves_the_pane_live_and_backs_off() {
    for has_left in [false, true] {
        let mut rig = connected();
        let record = rig.fleet.records();
        let mut waits = Vec::new();
        for _ in 0..4 {
            let launch = begin_move(&mut rig);
            let failed_at = rig.now;
            if has_left {
                record_hub(&mut rig, &launch.nonce, true);
                record_hub(&mut rig, &launch.nonce, false);
            } else {
                let (nonce, target) = (launch.nonce, None);
                record_outcome(&mut rig, Outcome::Replaced { nonce, target });
            }
            assert_eq!(rig.step(), [Action::Abandon(key(HC))]);
            assert_eq!(rig.fleet.records(), record);
            let Stage::Live {
                relocation: Relocation::Resting { look_at },
                ..
            } = rig.fleet.panes[&key(HC)].stage
            else {
                panic!("the move is over");
            };
            waits.push(look_at - failed_at - LOCATE_MS);
            rig.now = look_at - LOCATE_MS;
        }
        assert_eq!(waits, [0, 2_000, 4_000, 8_000]);
    }
}

#[test]
fn a_replacement_that_never_takes_over_is_retired_until_it_is_gone() {
    for case in ["silent", "ended", "closed", "forgotten", "closed early"] {
        let mut rig = connected();
        let old = rig.nonce(HC);
        let launch = begin_move(&mut rig);
        let mut actions = Vec::new();
        if case != "closed early" {
            assert!(rig.done(HC, replaced(&launch)).is_empty());
        }
        match case {
            "silent" => {
                rig.now += READY_MS;
                actions.extend(rig.step());
            }
            "ended" => actions.extend(rig.show(view(AgentState::Blocked, false))),
            "forgotten" => {
                rig.views.clear();
                actions.extend(rig.step());
            }
            _ => actions.extend(rig.hub(HC, false)),
        }
        if case == "closed early" {
            actions.extend(rig.done(HC, replaced(&launch)));
        }
        let stays = matches!(case, "silent" | "ended");
        assert_eq!(actions.contains(&Action::Abandon(key(HC))), stays, "{case}");
        let removes = |job: &&Job| matches!(job, Job::Remove(_, nonce, _) if *nonce == old);
        assert_eq!(jobs(&actions).iter().any(removes), !stays, "{case}");
        let retire = Job::Retire(moved_target(), launch.nonce.clone(), AgentRole::Lane);
        let retires = |job: &&Job| **job == retire;
        assert_eq!(jobs(&actions).into_iter().filter(retires).count(), 1);
        assert_eq!(rig.nonce(HC), old);
        if case == "forgotten" {
            rig.done(HC, Outcome::Removed);
        }
        let mut again = rig.done(HC, Outcome::RetireFailed);
        rig.now += MAX_BACKOFF_MS;
        again.extend(rig.step());
        assert_eq!(jobs(&again).into_iter().filter(retires).count(), 1);
        rig.done(HC, Outcome::Retired);
        assert_eq!(rig.fleet.panes.is_empty(), case == "forgotten");
    }
}

#[test]
fn a_pane_that_closes_in_the_batch_that_finds_it_misplaced_is_only_recreated() {
    for is_located_first in [true, false] {
        let mut rig = connected();
        let old = rig.nonce(HC);
        rig.now += LOCATE_MS;
        rig.step();
        let located = Outcome::Located { is_misplaced: true };
        if is_located_first {
            record_outcome(&mut rig, located.clone());
        }
        record_hub(&mut rig, &old, false);
        if !is_located_first {
            record_outcome(&mut rig, located);
        }
        assert!(jobs(&rig.step()).is_empty());
        let actions = rig.done(HC, Outcome::Removed);
        let [Job::Create(launch)] = jobs(&actions)[..] else {
            panic!("{actions:?}");
        };
        assert_eq!(launch.replaces, None);
        rig.connect(HC);
        begin_move(&mut rig);
    }
}

#[test]
fn a_lane_that_ends_during_a_move_keeps_its_pane_in_every_order() {
    for order in [
        "ready replaced end",
        "replaced ready end",
        "ready end replaced",
        "replaced end ready",
        "end ready replaced",
        "end replaced ready",
    ] {
        for is_one_batch in [true, false] {
            let mut rig = connected();
            let record = rig.fleet.records();
            let launch = begin_move(&mut rig);
            let mut actions = Vec::new();
            let steps: Vec<_> = order.split(' ').collect();
            let end = steps.iter().position(|step| *step == "end").unwrap();
            for (at, step) in steps.iter().enumerate() {
                match *step {
                    "ready" => record_hub(&mut rig, &launch.nonce, true),
                    "replaced" => record_outcome(&mut rig, replaced(&launch)),
                    _ => {
                        let ended = view(AgentState::Blocked, false);
                        rig.views.insert(ended.id.clone(), ended);
                    }
                }
                let is_decided = at + 1 == end && end == 2;
                if !is_one_batch && !is_decided {
                    actions.extend(rig.step());
                }
            }
            actions.extend(rig.step());
            let count = |wanted: &Action| actions.iter().filter(|a| *a == wanted).count();
            let role = AgentRole::Lane;
            let retire = Job::Retire(moved_target(), launch.nonce.clone(), role);
            assert_eq!(count(&Action::Abandon(key(HC))), 1, "{order}");
            assert_eq!(count(&Action::Run(key(HC), retire)), 1, "{order}");
            assert_eq!(jobs(&actions).len(), 1, "{order}");
            assert!(!actions.contains(&Action::Promote(key(HC), launch.nonce)));
            assert_eq!(rig.fleet.records(), record, "{order}");
        }
    }
}

#[test]
fn coordinators_and_herdr_panes_look_for_no_parent() {
    for (backend, role) in [
        (BackendKind::Hc, AgentRole::Coordinator),
        (BackendKind::Herdr, AgentRole::Lane),
    ] {
        let mut rig = Rig::new(&[backend], PaneRecords::new());
        rig.show(AgentView {
            role,
            ..view(AgentState::Working, true)
        });
        rig.connect(backend);
        rig.now += LOCATE_MS;
        let actions = rig.step();
        let jobs = jobs(&actions);
        assert!(!jobs.iter().any(|job| matches!(job, Job::Locate(..))));
    }
}

#[test]
fn closing_every_pane_of_an_ended_lane_dismisses_it() {
    let both = [BackendKind::Hc, BackendKind::Herdr];
    let mut rig = Rig::new(&both, PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    for backend in both {
        rig.connect(backend);
    }
    let ended = view(AgentState::Blocked, false);
    rig.show(ended.clone());
    let dismissed = Action::Dismissed(ended.id.clone());
    rig.hub(BackendKind::Hc, false);
    assert!(
        !rig.done(BackendKind::Hc, Outcome::Removed)
            .contains(&dismissed)
    );
    rig.now += MAX_BACKOFF_MS;
    assert!(
        !jobs(&rig.step())
            .iter()
            .any(|job| matches!(job, Job::Create(_)))
    );
    rig.hub(BackendKind::Herdr, false);
    assert!(
        rig.done(BackendKind::Herdr, Outcome::Removed)
            .contains(&dismissed)
    );

    let actions = rig.show(view(AgentState::Working, true));
    assert_eq!(jobs(&actions).len(), 2, "a resumed lane is shown again");
}

#[test]
fn panes_of_an_earlier_run_are_adopted_replaced_or_removed() {
    for (backend, found, expected) in [
        (BackendKind::Hc, Found::Running, "wait"),
        (BackendKind::Hc, Found::Gone, "remove"),
        (BackendKind::Herdr, Found::Gone, "remove"),
    ] {
        let mut rig = Rig::new(&[backend], PaneRecords::new());
        rig.show(view(AgentState::Working, true));
        rig.connect(backend);
        let nonce = rig.nonce(backend);
        let mut again = Rig::new(&[backend], rig.fleet.records());
        let actions = again.show(view(AgentState::Error, false));
        assert!(actions.contains(&Action::Sweep(
            backend,
            vec![(key(backend).id, nonce.clone())]
        )));
        assert!(matches!(jobs(&actions)[..], [Job::Check(..)]));
        let actions = again.done(backend, Outcome::Checked(found));
        let next = match jobs(&actions)[..] {
            [] => "wait",
            [Job::Remove(..)] => "remove",
            _ => "other",
        };
        assert_eq!(next, expected, "{found:?}");
        assert_eq!(again.nonce(backend), nonce);

        let mut expired = Rig::new(&[backend], rig.fleet.records());
        assert!(matches!(jobs(&expired.step())[..], [Job::Remove(..)]));
        let actions = expired.done(backend, Outcome::Failed);
        assert!(matches!(jobs(&actions)[..], [Job::Remove(..)]));
        assert_eq!(expired.fleet.records()[&backend].len(), 1);
        expired.done(backend, Outcome::Removed);
        assert!(expired.fleet.records().is_empty());
    }
}

#[test]
fn a_herdr_pane_from_an_earlier_run_is_replaced_or_forgotten() {
    let herdr = BackendKind::Herdr;
    let mut rig = Rig::new(&HERDR, PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    rig.connect(herdr);
    let nonce = rig.nonce(herdr);

    let mut again = Rig::new(&HERDR, rig.fleet.records());
    again.show(view(AgentState::Blocked, false));
    again.done(herdr, Outcome::Checked(Found::Gone));
    let actions = again.done(herdr, Outcome::Removed);
    assert!(
        matches!(jobs(&actions)[..], [Job::Create(_)]),
        "{actions:?}"
    );
    assert_ne!(again.nonce(herdr), nonce);
    assert_eq!(again.fleet.records()[&herdr][&key(herdr).id].target, None);
}

#[test]
fn the_follower_of_herdr_is_told_to_end_after_the_release() {
    let herdr = BackendKind::Herdr;
    let mut rig = Rig::new(&HERDR, PaneRecords::new());
    rig.show(view(AgentState::Working, true));
    rig.connect(herdr);
    let close = Action::Close(key(herdr));
    rig.views.clear();
    let actions = rig.step();
    assert!(matches!(jobs(&actions)[..], [Job::Remove(..)]));
    assert!(!actions.contains(&close));
    assert!(rig.done(herdr, Outcome::Removed).contains(&close));
    assert!(rig.fleet.records().is_empty());
}

#[test]
fn a_follower_that_never_connects_leaves_few_herdr_panes() {
    let herdr = BackendKind::Herdr;
    for starts in [true, false] {
        let mut rig = Rig::new(&HERDR, PaneRecords::new());
        rig.show(view(AgentState::Working, true));
        let mut created = 1;
        for _ in 0..10 {
            rig.done(herdr, Outcome::Created(target(herdr)));
            if starts {
                rig.done(herdr, Outcome::Started);
                rig.now += READY_MS;
                rig.step();
            } else {
                rig.done(herdr, Outcome::Failed);
            }
            let mut actions = rig.done(herdr, Outcome::Removed);
            rig.now += MAX_BACKOFF_MS;
            actions.extend(rig.step());
            created += u32::from(matches!(jobs(&actions)[..], [Job::Create(_)]));
        }
        assert_eq!(created, MAX_UNCONNECTED, "{starts}");
    }
}

#[test]
fn only_an_unclear_creation_of_herdr_counts_as_an_open_pane() {
    let (hc, herdr) = (BackendKind::Hc, BackendKind::Herdr);
    for (backend, outcome, expected) in [
        (herdr, Outcome::MaybeCreated, MAX_UNCONNECTED),
        (herdr, Outcome::Failed, 11),
        (hc, Outcome::MaybeCreated, 11),
        (hc, Outcome::Failed, 11),
    ] {
        let mut rig = Rig::new(&[backend], PaneRecords::new());
        rig.show(view(AgentState::Working, true));
        let mut created = 1;
        for _ in 0..10 {
            let mut actions = rig.done(backend, outcome.clone());
            rig.now += MAX_BACKOFF_MS;
            actions.extend(rig.step());
            created += u32::from(matches!(jobs(&actions)[..], [Job::Create(_)]));
        }
        assert_eq!(created, expected, "{backend:?} {outcome:?}");
    }
}

#[test]
fn a_deferred_pane_retries_while_live_and_dismisses_once_ended() {
    let hc = BackendKind::Hc;
    let mut rig = Rig::new(&[hc], PaneRecords::new());
    let live = view(AgentState::Working, true);
    rig.show(live.clone());

    let actions = rig.done(hc, Outcome::Deferred);
    assert!(actions.contains(&Action::Close(key(hc))));
    assert!(jobs(&actions).is_empty());

    rig.now += DEFER_MS - 1;
    assert!(jobs(&rig.step()).is_empty());
    rig.now += 1;
    assert!(matches!(jobs(&rig.step())[..], [Job::Create(_)]));

    for _ in 0..5 {
        rig.done(hc, Outcome::Deferred);
        rig.now += DEFER_MS;
        assert!(
            matches!(jobs(&rig.step())[..], [Job::Create(_)]),
            "deferral retries at a steady interval without exponential backoff"
        );
    }

    let ended = view(AgentState::Done, false);
    rig.views.insert(ended.id.clone(), ended.clone());
    let actions = rig.done(hc, Outcome::Deferred);
    assert!(actions.contains(&Action::Close(key(hc))));
    assert!(actions.contains(&Action::Dismissed(ended.id.clone())));
    rig.now += MAX_BACKOFF_MS;
    assert!(jobs(&rig.step()).is_empty());

    let mut between = Rig::new(&[hc], PaneRecords::new());
    between.show(live.clone());
    between.done(hc, Outcome::Deferred);
    between.now += 1;
    let on_end = between.show(ended.clone());
    assert!(on_end.contains(&Action::Dismissed(ended.id.clone())));
    between.now += DEFER_MS;
    assert!(jobs(&between.step()).is_empty());

    let both = [BackendKind::Hc, BackendKind::Herdr];
    let mut dual = Rig::new(&both, PaneRecords::new());
    dual.show(live);
    dual.connect(BackendKind::Herdr);
    dual.done(hc, Outcome::Deferred);
    dual.now += 1;
    let on_end = dual.show(ended.clone());
    assert!(!on_end.contains(&Action::Dismissed(ended.id)));
    dual.now += DEFER_MS;
    assert!(
        !jobs(&dual.step())
            .iter()
            .any(|job| matches!(job, Job::Create(_)))
    );
}
