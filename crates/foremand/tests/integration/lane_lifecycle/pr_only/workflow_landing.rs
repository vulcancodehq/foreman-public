use foreman_protocol::relay::{RELAY_WORKFLOW_LAND_OP, RelayWorkflowLandMode as Mode};
use foreman_protocol::{DisarmAction, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, RearmResult};
use foremand::tracker_ops::handle_disarm;
use foremand::{DaemonCore, ERR_CONFLICT};

use super::*;

type Reply = Result<Value, RpcError>;

const NONE: &str = "no_workflow_changes";
const TIER1: &str = "tier1_eligible";
const HOLD: &str = "founder_hold";
const ARM: Mode = Mode::EnableAutoMerge;
const MERGE: Mode = Mode::MergeNow;

pub(super) fn classified(verdict: &str, params: &Value) -> Value {
    let mut answer = json!({
        "verdict": { "verdict": verdict },
        "head_oid": params["expected_head_oid"].as_str().unwrap().to_ascii_uppercase(),
        "default_branch": "main", "workflow_paths": [],
    });
    if matches!(verdict, HOLD | "unknown") {
        answer["verdict"]["reason"] = json!("injected");
    }
    answer
}

fn landed(params: &Value, merged: bool, armed: bool) -> Reply {
    Ok(json!({
        "mode": params["mode"], "head_oid": params["expected_head_oid"], "pr_node_id": "PR",
        "merged": merged, "auto_merge_enabled": armed,
    }))
}

fn upstream(message: &str) -> Reply {
    Err(RpcError::new("upstream_error", message))
}

/// How the relay answers a request to arm the pull request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Arming {
    Arms,
    Merges,
    CleanStatus,
    Fails,
    /// GitHub armed the pull request, but the answer was lost and the next verdict is a hold.
    ArmsUnseenThenHeld,
    Unconfirmed,
}

struct Script {
    verdict: &'static str,
    arming: Arming,
    github: Option<Arc<MockTrackerClient>>,
}

struct Relay {
    server: MockUnixRpcServer,
    script: Arc<Mutex<Script>>,
}

impl Relay {
    fn start(dir: &Path) -> Self {
        let script = Arc::new(Mutex::new(Script {
            verdict: "unknown",
            arming: Arming::Arms,
            github: None,
        }));
        let state = Arc::clone(&script);
        let server = MockUnixRpcServer::start_at(dir.join("r.sock"), move |op, params| {
            let mut script = state.lock().unwrap();
            match op {
                RELAY_POLICY_OP => enforcing(),
                RELAY_CLASSIFY_WORKFLOW_PR_OP => match script.verdict {
                    "error" => upstream("injected"),
                    "malformed" => Ok(json!({ "verdict": "tier1_eligible" })),
                    "stale" => {
                        let mut answer = classified(TIER1, params);
                        answer["head_oid"] = json!("f".repeat(40));
                        Ok(answer)
                    }
                    verdict => Ok(classified(verdict, params)),
                },
                RELAY_WORKFLOW_LAND_OP => script.land(params),
                other => panic!("unexpected {other}"),
            }
        });
        Self { server, script }
    }

    fn set(&self, verdict: &'static str, arming: Arming) {
        let mut script = self.script.lock().unwrap();
        (script.verdict, script.arming) = (verdict, arming);
    }

    fn calls(&self, wanted: &str) -> Vec<Value> {
        let calls = self.server.captured.lock().unwrap();
        let wanted = calls.iter().filter(|(op, _)| op == wanted);
        wanted.map(|(_, params)| params.clone()).collect()
    }

    fn landings(&self) -> Value {
        let calls = self.calls(RELAY_WORKFLOW_LAND_OP);
        calls.iter().map(|call| call["mode"].clone()).collect()
    }
}

impl Script {
    fn land(&mut self, params: &Value) -> Reply {
        assert_eq!(params["repo"], NAME);
        assert_eq!(params["pr_number"], PR);
        assert_eq!(params["expected_head_oid"], "b".repeat(40));
        let github = self.github.as_ref().unwrap();
        if params["mode"] == json!(Mode::MergeNow) {
            github.update_pull(NAME, PR, |pull| pull["state"] = json!("MERGED"));
            return landed(params, true, false);
        }
        match self.arming {
            Arming::Arms => {
                github.arm_pull(NAME, PR);
                landed(params, false, true)
            }
            Arming::Merges => landed(params, true, false),
            Arming::CleanStatus => {
                upstream("GitHub refused the request: Pull request Pull request is in clean status")
            }
            Arming::Fails => upstream("GitHub refused the request: Head sha was modified"),
            Arming::ArmsUnseenThenHeld => {
                github.arm_pull(NAME, PR);
                self.verdict = HOLD;
                upstream("GitHub returned HTTP 502")
            }
            Arming::Unconfirmed => landed(params, false, false),
        }
    }
}

async fn rig(root: &Path, relay: &Relay, pr_only: bool, method: &str) -> Rig {
    let mut cfg = pr_only_cfg(root);
    cfg.disable_auto_merge = pr_only;
    let merge = format!("merge:\n  auto: true\n  method: {method}\n");
    let rig = Rig::start(root, cfg, &CFG_YAML.replace("merge:\n", &merge)).await;
    relay.script.lock().unwrap().github = Some(rig.github.clone());
    rig
}

impl Rig {
    async fn running_lane(&self) -> String {
        let launched = launch_one(self.daemon.socket_path(), 42).await;
        let id = jstr(&launched, "attempt_id");
        self.provenance.record(NAME, PR, &self.head, &id);
        id
    }

    fn finish_ci(&self, passed: bool) {
        let conclusion = if passed { "success" } else { "failure" };
        self.github.state().check_runs = vec![json!({
            "name": "CI", "head_sha": &self.head, "status": "completed", "conclusion": conclusion,
        })];
    }

    async fn finish(self, id: &str) {
        stop_kill(self.daemon.socket_path(), id).await;
        self.daemon.shutdown().await.unwrap();
    }

    fn offline(&self) -> DaemonCore {
        let core = self.daemon.core();
        let offline = DaemonCore::new(
            core.config.clone(),
            core.store.clone(),
            core.broker.clone(),
            core.clock.clone(),
            core.sidecar_endpoints().clone(),
        )
        .unwrap();
        offline.set_repo_catalog(NAME, core.repo_catalog(NAME));
        offline
    }

    async fn rearm(&self, core: &DaemonCore, dry_run: bool) -> RearmResult {
        let params = json!({
            "repo": NAME, "pr": PR, "dry_run": dry_run, "confirm_unlinked": true,
        });
        let params = serde_json::from_value(params).unwrap();
        handle_rearm(core, params).await.unwrap()
    }
}

#[test]
fn rearm_follows_the_workflow_verdict_and_disarm_needs_none() {
    use Arming::{Arms, CleanStatus, Fails, Merges, Unconfirmed};
    let tmp = TempDir::new().unwrap();
    let relay = Relay::start(tmp.path());
    run(async {
        let rig = rig(tmp.path(), &relay, false, "squash").await;
        let offline = rig.offline();
        let id = rig.running_lane().await;
        for (verdict, arming, ci, exit, modes) in [
            (NONE, Arms, true, EXIT_OK, &[][..]),
            (TIER1, Arms, false, EXIT_OK, &[ARM]),
            (TIER1, Merges, true, EXIT_OK, &[ARM]),
            (TIER1, CleanStatus, true, EXIT_OK, &[ARM, MERGE]),
            (TIER1, CleanStatus, false, EXIT_FINDINGS, &[ARM]),
            (TIER1, Fails, true, EXIT_USAGE_OR_ERROR, &[ARM]),
            (TIER1, Unconfirmed, true, EXIT_USAGE_OR_ERROR, &[ARM]),
            (HOLD, Arms, true, EXIT_FINDINGS, &[]),
            ("unknown", Arms, true, EXIT_USAGE_OR_ERROR, &[]),
            ("stale", Arms, true, EXIT_USAGE_OR_ERROR, &[]),
            ("error", Arms, true, EXIT_USAGE_OR_ERROR, &[]),
            ("malformed", Arms, true, EXIT_USAGE_OR_ERROR, &[]),
        ] {
            let case = format!("{verdict} {arming:?} {ci}");
            let landable = matches!(verdict, NONE | TIER1);
            relay.set(verdict, arming);
            rig.finish_ci(ci);
            rig.open_pull(false).await;
            rig.github.update_pull(NAME, PR, |pull| {
                pull["updatedAt"] = json!(format_rfc3339_utc(T0 + 60));
            });
            rig.github.clear();
            relay.server.captured.lock().unwrap().clear();

            let previewed = if landable { EXIT_OK } else { exit };
            let preview = rig.rearm(rig.daemon.core(), true).await;
            assert_eq!(preview.exit_code, previewed, "{case}: {preview:?}");
            assert_eq!(rig.rearm(&offline, true).await, preview, "{case}");
            let op = preview.results[0].planned_op.clone().unwrap_or_default();
            assert_eq!(!op.is_empty(), landable, "{case}");
            let by_relay = op.contains(RELAY_WORKFLOW_LAND_OP);
            assert_eq!(by_relay, verdict == TIER1, "{case}");
            assert_eq!(relay.landings(), json!([]), "{case}");
            assert!(rig.mutations().is_empty(), "{case}");

            let result = rig.rearm(rig.daemon.core(), false).await;
            assert_eq!(result.exit_code, exit, "{case}: {result:?}");
            assert_eq!(relay.landings(), json!(modes), "{case}");
            let by_control_plane = usize::from(verdict == NONE);
            assert_eq!(rig.mutations().len(), by_control_plane, "{case}");

            let stored = rig.daemon.core().store.get_pull(NAME, PR).await;
            let stored = stored.unwrap().unwrap();
            let armed = exit == EXIT_OK && arming == Arms;
            assert_eq!(stored.auto_merge, armed, "{case}");
            assert!(!armed || stored.updated_at == T0 + 60, "{case}");
        }

        relay.set(TIER1, Arms);
        rig.open_pull(false).await;
        rig.github.clear();
        fs::remove_file(&relay.server.socket_path).unwrap();
        let core = rig.daemon.core().as_ref();
        for (core, dry_run) in [(core, true), (core, false), (&offline, true)] {
            let result = rig.rearm(core, dry_run).await;
            assert_eq!(result.exit_code, EXIT_USAGE_OR_ERROR, "{result:?}");
        }
        assert!(rig.mutations().is_empty());

        let mut gated = ready_issue(42, &rig.base, &["src/a.rs"]);
        gated.labels.push("needs: approval".into());
        put_issue(&rig.daemon, gated).await;
        rig.github.arm_pull(NAME, PR);
        let params = json!({ "repo": NAME, "pr": PR, "dry_run": false });
        let params = serde_json::from_value(params).unwrap();
        let disarmed = handle_disarm(rig.daemon.core(), params).await.unwrap();
        assert_eq!(disarmed.results[0].action, DisarmAction::Disarmed);
        assert_eq!(rig.mutations().len(), 1, "disarming needs no relay");
        rig.finish(&id).await;
    });
}

#[test]
fn a_tier1_pull_lands_only_by_squash_and_never_in_pr_only_mode() {
    for (pr_only, method) in [(false, "rebase"), (true, "squash")] {
        let tmp = TempDir::new().unwrap();
        let relay = Relay::start(tmp.path());
        run(async {
            let rig = rig(tmp.path(), &relay, pr_only, method).await;
            relay.set(TIER1, Arming::Arms);
            let id = rig.running_lane().await;
            rig.open_pull(false).await;
            for dry_run in [true, false] {
                let result = rig.rearm(rig.daemon.core(), dry_run).await;
                assert_eq!(result.exit_code, EXIT_FINDINGS, "{result:?}");
            }
            let asked = relay.calls(RELAY_CLASSIFY_WORKFLOW_PR_OP).len();
            assert_eq!(asked, if pr_only { 0 } else { 2 });
            assert_eq!(relay.landings(), json!([]));
            assert!(rig.mutations().is_empty());
            rig.finish(&id).await;
        });
    }
}

#[test]
fn an_approval_parks_a_lane_only_on_a_landable_workflow_verdict() {
    use Arming::{Arms, ArmsUnseenThenHeld, CleanStatus};
    for (verdict, armed, arming, parks, owed, modes) in [
        (NONE, false, Arms, true, false, &[][..]),
        (NONE, true, Arms, true, false, &[]),
        (TIER1, false, Arms, true, false, &[ARM]),
        (TIER1, false, CleanStatus, true, false, &[ARM, MERGE]),
        (TIER1, true, Arms, true, false, &[]),
        (TIER1, false, ArmsUnseenThenHeld, false, false, &[ARM]),
        (HOLD, false, Arms, false, false, &[]),
        (HOLD, true, Arms, false, false, &[]),
        ("unknown", false, Arms, false, true, &[]),
        ("unknown", true, Arms, false, true, &[]),
        ("error", true, Arms, false, true, &[]),
    ] {
        let case = format!("{verdict} armed={armed} {arming:?}");
        let tmp = TempDir::new().unwrap();
        let relay = Relay::start(tmp.path());
        run(async {
            let rig = rig(tmp.path(), &relay, false, "squash").await;
            relay.set(verdict, arming);
            let id = rig.running_lane().await;
            rig.finish_ci(true);
            rig.open_pull(false).await;
            if armed {
                rig.github.arm_pull(NAME, PR);
            }
            rig.check("approval", "Pair review", "success").await;

            let state = get_lane(&rig.daemon, &id).await.state;
            let expected = [LaneState::Running, LaneState::ParkedArmed][usize::from(parks)];
            assert_eq!(state, expected, "{case}");
            assert_eq!(relay.landings(), json!(modes), "{case}");
            let by_control_plane = usize::from(verdict == NONE && !armed);
            assert_eq!(rig.mutations().len(), by_control_plane, "{case}");
            let left = rig.daemon.core().store.owed_follow_ups(NAME).await.unwrap();
            assert_eq!(!left.is_empty(), owed, "{case}: {left:?}");
            rig.finish(&id).await;
        });
    }
}

#[test]
fn a_requested_park_needs_a_landable_verdict_on_the_live_head_unless_merged() {
    const MERGED: &str = "merged";
    for (last, by_lane) in [NONE, TIER1, MERGED]
        .into_iter()
        .flat_map(|last| [(last, false), (last, true)])
    {
        let case = format!("{last} by_lane={by_lane}");
        let tmp = TempDir::new().unwrap();
        let relay = Relay::start(tmp.path());
        run(async {
            let rig = rig(tmp.path(), &relay, false, "squash").await;
            let id = rig.running_lane().await;
            let token = {
                let specs = rig.runtime.captured_specs.lock().unwrap();
                specs[0].capability_token.clone().unwrap()
            };
            let lane_sock = rig.daemon.lane_socket_path().unwrap();
            let (sock, park) = if by_lane {
                (lane_sock, json!({ "capability": token, "pr_number": PR }))
            } else {
                let park = json!({ "attempt_id": id, "pr_number": PR });
                (rig.daemon.socket_path(), park)
            };
            rig.open_pull(false).await;
            rig.github.arm_pull(NAME, PR);
            let live_head = "c".repeat(40);
            rig.github.update_pull(NAME, PR, |pull| {
                pull["headRefOid"] = json!(live_head);
            });
            let running = get_lane(&rig.daemon, &id).await;
            assert_eq!(running.state, LaneState::Running, "{case}");

            let refused = async |verdict: &str| {
                let answer = rpc(sock, "lane.park_armed", park.clone()).await;
                let code = answer.error().map(|error| error.code.as_str());
                assert_eq!(code, Some(ERR_CONFLICT), "{case} {verdict}: {answer:?}");
                assert_eq!(get_lane(&rig.daemon, &id).await, running, "{case}");
                rpc_ok(lane_sock, "status", json!({ "capability": token })).await;
            };
            let verdicts = [HOLD, "unknown", "stale", "error", "malformed"];
            for verdict in verdicts {
                relay.set(verdict, Arming::Arms);
                refused(verdict).await;
            }
            let asked = relay.calls(RELAY_CLASSIFY_WORKFLOW_PR_OP);
            assert_eq!(asked.len(), verdicts.len(), "{case}");
            for params in asked {
                assert_eq!(params["expected_head_oid"], json!(live_head), "{case}");
            }

            let expected = if last == MERGED {
                fs::remove_file(&relay.server.socket_path).unwrap();
                refused("unreachable").await;
                rig.github.update_pull(NAME, PR, |pull| {
                    pull["state"] = json!("MERGED");
                });
                LaneState::Merged
            } else {
                relay.set(last, Arming::Arms);
                LaneState::ParkedArmed
            };
            rpc_ok(sock, "lane.park_armed", park.clone()).await;
            assert_eq!(get_lane(&rig.daemon, &id).await.state, expected, "{case}");
            assert_eq!(relay.landings(), json!([]), "{case}");
            assert!(rig.mutations().is_empty(), "{case}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}
