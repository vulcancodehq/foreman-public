use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use foreman_contract::schema::{
    validate_command_result, validate_watch_event, validate_watch_event_envelope,
};
use foreman_git::{GitHttpAuth, RepoSlug};
use foreman_protocol::{
    BrokerPingGeneration, BrokerPingStatus, CapClaims, CapabilityAudience, CapabilitySecret,
    ERR_OUTSIDE_GOAL, IssueRelationKind, LaneAccount, LaneExitOutcome, LaneResumeReason, LaneState,
    MergeableLocal, NoticeKind, PressureLevel, WatchEvent, sha256_hex, sign_capability,
};
use foreman_runtime::{
    BoxFuture, DirectPipeTransport, LaneRuntime, LocalPosixRuntime, PortAllocator, PortPoolConfig,
    PrivilegeStrategy, ProcessIdentity, RuntimeError, RuntimeResult, SessionDescriptor,
    SessionExecution, SessionRequest, SessionRole, SessionTransport, SignalAuthority, SpawnSpec,
    SpawnedLane, StaticPressureProbe, StopAction, SudoSignalAuthority,
};
use foreman_store::test_support::{
    make_issue, make_pull as store_pull, make_relation, make_repo, starting_lane,
};
use foreman_store::tracker::PullEffects;
use foreman_store::{
    IssueRecord, LaneRecord, LaneTransition, NoticeRecord, PortLeaseRecord, PrFilesUpdate,
    PullRecord, RepoRecord, Store, StoredCommitCheck, StoredMainHealthCommit, format_rfc3339_utc,
};
use foreman_test_support::{
    AtomicClock, FifoRendezvous, FixedClock, MockUnixRpcServer, TestGitRepo, create_fifo,
    git as run_git, rpc_call as rpc, rpc_ok, wait_until_async,
};
use foremand::config::VisualQaMode;
use foremand::test_support::{
    InMemoryReviewerProvenance, MockPull, MockTrackerClient, REVIEWER_APP_ID, WhClient,
    seed_repo_catalog,
};
use foremand::workspace_access::{CredentialMode, LauncherRequest};
use foremand::{
    BrokerClient, BrokerPingResult, Clock, CommandOutput, CommandRunner, ControlPlaneTokenProvider,
    DaemonConfig, ERR_CONCURRENCY_LIMIT, ERR_CONFLICT, ERR_FORBIDDEN, ERR_INVALID_PARAMS,
    ForemandBuilder, ForemandDaemon, ForemandError, ForemandResult, InMemoryBrokerClient,
    LaneIdentityPolicy, MintLaneCapRequest, MintedLaneCapability, MirrorAuthProvider,
    OsCommandRunner, OsRestrictedWorkspaceDeleter, OsWorkspaceAccessPreparer, RelationCompleteness,
    SidecarEndpoints, WorkspaceAccessPreparer, WorkspaceProvisioningMode,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot, watch};
use uuid::Uuid;

use crate::harness::{ApproveMergePlan, names_account_path};

mod observability;
mod pr_only;
mod workflow_grants;

const CFG_YAML: &str = "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 3\nhotspots:\n  - src/hot/*\nserial_resources:\n  - name: db-migrate\n    paths: [migrations/*]\n";
const CFG_ONE: &str = "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 1\nhotspots:\n  - src/hot/*\nserial_resources:\n  - name: db-migrate\n    paths: [migrations/*]\n";
const BODY: &str = "## Goal\nShip\n\n## Done when\n- [ ] Ok\n\n## Out of scope\nNone\n\n## Choices made\nDefault\n";
const T0: i64 = 1_700_000_000;

#[derive(Default)]
struct RecordingTransport(Mutex<Vec<SessionDescriptor>>);

impl SessionTransport for RecordingTransport {
    fn start<'a>(
        &'a self,
        descriptor: SessionDescriptor,
        request: SessionRequest<'a>,
    ) -> BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
        Box::pin(async move {
            assert!(matches!(request, SessionRequest::Lane { .. }));
            let execution = DirectPipeTransport.start(descriptor, request).await?;
            self.0.lock().unwrap().push(execution.0.descriptor.clone());
            Ok(execution)
        })
    }
}

struct CallGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct GateControl {
    entered: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl CallGate {
    fn new() -> (Self, GateControl) {
        let (entered, wait) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        (
            Self {
                entered,
                release: proceed,
            },
            GateControl {
                entered: wait,
                release,
            },
        )
    }

    async fn wait(self) {
        let _ = self.entered.send(());
        let _ = self.release.await;
    }
}

#[derive(Default)]
struct RecordingBroker {
    signing_secret: Option<CapabilitySecret>,
    mint_gates: Mutex<HashMap<u64, CallGate>>,
    revoke_gates: Mutex<HashMap<Uuid, CallGate>>,
    fail_mint: AtomicBool,
    block_revoke: AtomicBool,
    stall_revokes: AtomicBool,
    revoke_entered: Notify,
    revoke_release: Notify,
    revoke_finished: Notify,
    revoked: Mutex<Vec<Uuid>>,
    events: Mutex<Vec<String>>,
}
impl RecordingBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn signed(secret: CapabilitySecret) -> Arc<Self> {
        Arc::new(Self {
            signing_secret: Some(secret),
            ..Self::default()
        })
    }
    fn gate_mint(&self, issue: u64) -> GateControl {
        let (gate, control) = CallGate::new();
        self.mint_gates.lock().unwrap().insert(issue, gate);
        control
    }

    fn gate_revoke(&self, id: Uuid) -> GateControl {
        let (gate, control) = CallGate::new();
        self.revoke_gates.lock().unwrap().insert(id, gate);
        control
    }

    fn is_revoked(&self, id: Uuid) -> bool {
        self.revoked.lock().unwrap().contains(&id)
    }
}
impl BrokerClient for RecordingBroker {
    fn mint_capability(
        &self,
        r: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>> {
        Box::pin(async move {
            let gate = self.mint_gates.lock().unwrap().remove(&r.issue);
            if let Some(gate) = gate {
                gate.wait().await;
            }
            if self.fail_mint.load(Ordering::SeqCst) {
                return Err(ForemandError::BrokerUnavailable("injected".into()));
            }
            let cap_id = Uuid::new_v4();
            let claims = CapClaims {
                cap_id,
                aud: r.aud,
                repo: r.repo,
                issue: r.issue,
                attempt_id: r.attempt_id,
                account: r.account,
                exp_unix: 1_800_000_000,
                workflow_grants: r.workflow_grants,
            };
            let token = match &self.signing_secret {
                Some(secret) => sign_capability(secret, &claims).unwrap(),
                None => format!("test-cap-{cap_id}"),
            };
            Ok(MintedLaneCapability {
                cap_id,
                token: SecretString::from(token),
                claims,
            })
        })
    }
    fn revoke_capability(&self, id: Uuid, _: Option<i64>) -> BoxFuture<'_, ForemandResult<bool>> {
        Box::pin(async move {
            let gate = self.revoke_gates.lock().unwrap().remove(&id);
            if let Some(gate) = gate {
                gate.wait().await;
            }
            if self.stall_revokes.load(Ordering::SeqCst) {
                self.revoke_entered.notify_one();
                std::future::pending::<()>().await;
            }
            if self.block_revoke.swap(false, Ordering::SeqCst) {
                self.revoke_entered.notify_one();
                self.revoke_release.notified().await;
            }
            self.events.lock().unwrap().push(format!("revoke:{id}"));
            let mut g = self.revoked.lock().unwrap();
            if !g.contains(&id) {
                g.push(id);
            }
            drop(g);
            self.revoke_finished.notify_waiters();
            Ok(true)
        })
    }
    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>> {
        Box::pin(async {
            Ok(BrokerPingResult {
                ping: BrokerPingStatus {
                    status: "ok".to_owned(),
                    generation: BrokerPingGeneration::Number(1.into()),
                    role: "founder".to_owned(),
                    workflow_claims_supported: true,
                },
                telemetry: Default::default(),
            })
        })
    }
    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<Value>> {
        Box::pin(async { Ok(json!({ "buckets": [] })) })
    }
}

struct GatedPosixRuntime {
    stop_gates: Mutex<HashMap<ProcessIdentity, CallGate>>,
    inner: LocalPosixRuntime,
    lane_sim: Option<Arc<LaneSim>>,
    gate: Mutex<bool>,
    spawn_entered: Notify,
    spawn_release: Notify,
    fail_stop_once: Mutex<HashSet<ProcessIdentity>>,
    stop_calls: Mutex<Vec<u32>>,
    captured_specs: Mutex<Vec<SpawnSpec>>,
    stop_notify: Notify,
    authorities: Mutex<HashSet<ProcessIdentity>>,
    synthetic: Mutex<HashMap<ProcessIdentity, Option<oneshot::Receiver<LaneExitOutcome>>>>,
    broker: Option<Arc<RecordingBroker>>,
    fail_after_spawn: AtomicBool,
    next_exit: Mutex<Option<watch::Receiver<bool>>>,
    next_exit_succeeds: AtomicBool,
    exit_gates: Mutex<HashMap<ProcessIdentity, watch::Receiver<bool>>>,
    fail_watch: AtomicBool,
}

#[cfg(target_os = "macos")]
fn seatbelt_is_nested() -> bool {
    static NESTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NESTED.get_or_init(|| {
        let probe = std::process::Command::new(foreman_runtime::SANDBOX_EXEC_BIN_PATH)
            .env_clear()
            .args([
                "-p",
                "(version 1)(allow default)(deny file-write* (literal \"/\"))",
                "/usr/bin/true",
            ])
            .output()
            .unwrap();
        if !probe.status.success()
            && probe.stderr == b"sandbox-exec: sandbox_apply: Operation not permitted\n"
        {
            eprintln!("Running lane fixtures under the enclosing Seatbelt sandbox");
            return true;
        }
        assert!(probe.status.success(), "{probe:?}");
        false
    })
}

impl GatedPosixRuntime {
    fn gate_stop(&self, identity: ProcessIdentity) -> GateControl {
        let (gate, control) = CallGate::new();
        self.stop_gates.lock().unwrap().insert(identity, gate);
        control
    }

    fn gate_next_exit(&self) -> watch::Sender<bool> {
        let (release, gate) = watch::channel(false);
        *self.next_exit.lock().unwrap() = Some(gate);
        release
    }

    fn gate_next_successful_exit(&self) -> watch::Sender<bool> {
        self.next_exit_succeeds.store(true, Ordering::SeqCst);
        self.gate_next_exit()
    }

    fn new(base_port: u16, max_slots: u16, broker: Option<Arc<RecordingBroker>>) -> Arc<Self> {
        Arc::new(Self {
            stop_gates: Mutex::default(),
            lane_sim: None,
            inner: LocalPosixRuntime::new(PortPoolConfig {
                base_port,
                stride: 16,
                max_slots,
            })
            .unwrap(),
            gate: Mutex::default(),
            spawn_entered: Notify::new(),
            spawn_release: Notify::new(),
            fail_stop_once: Mutex::default(),
            stop_calls: Mutex::default(),
            captured_specs: Mutex::default(),
            stop_notify: Notify::new(),
            authorities: Mutex::default(),
            synthetic: Mutex::default(),
            broker,
            fail_after_spawn: AtomicBool::new(false),
            next_exit: Mutex::default(),
            next_exit_succeeds: AtomicBool::new(false),
            exit_gates: Mutex::default(),
            fail_watch: AtomicBool::new(false),
        })
    }

    #[cfg(target_os = "macos")]
    fn fixture_spawn_spec(&self, mut spec: SpawnSpec) -> RuntimeResult<SpawnSpec> {
        if let Some(policy) = &spec.sandbox
            && seatbelt_is_nested()
        {
            // macOS only permits the outer Seatbelt sandbox to install its profile.
            foreman_runtime::render_seatbelt_profile(policy)?;
            let ports = self.inner.port_allocator().allocate()?;
            spec.env_allowlist = foreman_runtime::build_clean_env(&spec, &ports);
            spec.sandbox = None;
        }
        Ok(spec)
    }
}
impl LaneRuntime for GatedPosixRuntime {
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
        Box::pin(async move {
            self.captured_specs.lock().unwrap().push(spec.clone());
            #[cfg(target_os = "macos")]
            let spec = self.fixture_spawn_spec(spec)?;
            let gate = self.next_exit.lock().unwrap().take();
            if let Some(mut gate) = gate {
                let fifo = spec.workspace_path.join(Uuid::new_v4().to_string());
                create_fifo(&fifo).unwrap();
                let mut args = vec![fifo.display().to_string()];
                if !self.next_exit_succeeds.swap(false, Ordering::SeqCst) {
                    args.push(fifo.join("missing").display().to_string());
                }
                let mut child = self
                    .inner
                    .spawn(SpawnSpec {
                        program: "/bin/cat".into(),
                        args,
                        stdin_bytes: None,
                        ..spec
                    })
                    .await?;
                let writer = loop {
                    match fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&fifo)
                    {
                        Ok(file) => break file,
                        Err(err) if err.raw_os_error() == Some(libc::ENXIO) => tokio::select! {
                            exit = &mut child.exit_rx => panic!("child exited before FIFO opened: {exit:?}"),
                            () = tokio::time::sleep(Duration::from_millis(1)) => {}
                        },
                        Err(err) => return Err(err.into()),
                    }
                };
                self.exit_gates
                    .lock()
                    .unwrap()
                    .insert(child.identity, gate.clone());
                tokio::spawn(async move {
                    let _ = gate.changed().await;
                    drop(writer);
                });
                return Ok(child);
            }
            if self.fail_after_spawn.load(Ordering::SeqCst) {
                let source = RuntimeError::SupervisorUnavailable {
                    reason: "injected".into(),
                };
                return Err(RuntimeError::after_spawn(0, source));
            }
            if std::mem::replace(&mut *self.gate.lock().unwrap(), false) {
                self.spawn_entered.notify_one();
                self.spawn_release.notified().await;
            }
            if let Some(sim) = &self.lane_sim {
                assert!(matches!(spec.privilege, PrivilegeStrategy::SudoOnce { .. }));
                sim.set_mode(0o700);
                let result = self
                    .inner
                    .spawn(SpawnSpec {
                        privilege: PrivilegeStrategy::CurrentUser,
                        ..spec
                    })
                    .await;
                sim.set_mode(0o000);
                return result;
            }
            self.inner.spawn(spec).await
        })
    }
    fn stop(
        &self,
        id: ProcessIdentity,
        act: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
        Box::pin(async move {
            self.stop_calls.lock().unwrap().push(id.pid);
            if let Some(ref b) = self.broker {
                b.events.lock().unwrap().push(format!("stop:{}", id.pid));
            }
            let gate = self.stop_gates.lock().unwrap().remove(&id);
            if let Some(gate) = gate {
                gate.wait().await;
                return Ok(LaneExitOutcome::Unknown);
            }
            if self
                .exit_gates
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|gate| !*gate.borrow())
                || self.fail_stop_once.lock().unwrap().remove(&id)
            {
                self.stop_notify.notify_waiters();
                let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected");
                return Err(RuntimeError::SignalFailed {
                    pid: id.pid,
                    pgid: id.pgid,
                    signal: libc::SIGKILL,
                    source,
                });
            }
            if let Some(None) = self.synthetic.lock().unwrap().remove(&id) {
                self.stop_notify.notify_waiters();
                return Err(RuntimeError::ProcessNotFound { pid: id.pid });
            }
            let res = self.inner.stop(id, act).await;
            self.stop_notify.notify_waiters();
            res
        })
    }
    fn watch_existing(
        &self,
        id: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>> {
        Box::pin(async move {
            assert!(
                self.authorities.lock().unwrap().contains(&id),
                "register_signal_authority before watch_existing"
            );
            if self.fail_watch.load(Ordering::SeqCst) {
                return Err(RuntimeError::Io(std::io::Error::other("injected")));
            }
            let syn = self.synthetic.lock().unwrap().remove(&id);
            match syn {
                Some(Some(rx)) => Ok(rx),
                Some(None) => Err(RuntimeError::ProcessNotFound { pid: id.pid }),
                None => self.inner.watch_existing(id).await,
            }
        })
    }
    fn register_signal_authority(
        &self,
        id: ProcessIdentity,
        auth: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        self.authorities.lock().unwrap().insert(id);
        self.inner.register_signal_authority(id, auth)
    }
    fn port_allocator(&self) -> &PortAllocator {
        self.inner.port_allocator()
    }
}
fn test_cfg(root: &Path, prov: WorkspaceProvisioningMode) -> DaemonConfig {
    let mut cfg = DaemonConfig::in_dir(root);
    write_roles_file(
        &cfg.roles_file_path,
        json!({
            "implementer":{"model":"gpt-6.3-astra","effort":"high"},
            "designer":{"model":"fable","effort":"medium"}
        }),
    );
    cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    cfg.workspace_provisioning = prov;
    cfg.default_stop_grace = Duration::from_secs(2);
    cfg.default_lane_program = Some(PathBuf::from("/bin/sh"));
    cfg.default_lane_args = vec!["-c".into(), "exec sleep 300".into()];
    cfg
}
fn builder(
    d: &Path,
    cfg: DaemonConfig,
    broker: Arc<RecordingBroker>,
    rt: Arc<GatedPosixRuntime>,
    ts: i64,
) -> ForemandBuilder {
    let ep = SidecarEndpoints {
        broker: d.join("b.sock"),
        relay: d.join("r.sock"),
        reviewer: d.join("rv.sock"),
        qa_lane: d.join("ql.sock"),
        qa_founder: d.join("qf.sock"),
        diag: d.join("d.sock"),
    };
    let runs_relay = ep.relay.exists();
    let builder = ForemandBuilder::new(cfg)
        .with_broker(broker as Arc<dyn BrokerClient>)
        .with_clock(Arc::new(FixedClock::new(ts)))
        .with_sidecar_endpoints(ep)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .with_runtime(rt as Arc<dyn LaneRuntime>)
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )));
    if runs_relay {
        builder
    } else {
        builder.assume_no_workflow_changes()
    }
}
async fn start_env_with_provenance(
    d: &Path,
    git: bool,
    port: u16,
) -> (
    ForemandDaemon,
    Arc<RecordingBroker>,
    Arc<GatedPosixRuntime>,
    Arc<InMemoryReviewerProvenance>,
) {
    let prov = if git {
        WorkspaceProvisioningMode::GitCow
    } else {
        WorkspaceProvisioningMode::EmptyDirForTests
    };
    let (b, rt) = (
        RecordingBroker::new(),
        GatedPosixRuntime::new(port, 8, None),
    );
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let h = builder(d, test_cfg(d, prov), Arc::clone(&b), Arc::clone(&rt), T0)
        .with_reviewer_provenance(provenance.clone())
        .start()
        .await
        .unwrap();
    (h, b, rt, provenance)
}

async fn start_env(
    d: &Path,
    git: bool,
    port: u16,
) -> (ForemandDaemon, Arc<RecordingBroker>, Arc<GatedPosixRuntime>) {
    let (h, b, rt, _) = start_env_with_provenance(d, git, port).await;
    (h, b, rt)
}
fn sv(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| (*s).to_owned()).collect()
}
fn ready_issue_with(
    num: u64,
    base: &str,
    (touches, reads): (&[&str], &[&str]),
    resources: &[&str],
    not_before: Option<&str>,
) -> IssueRecord {
    let mut yaml = String::new();
    if let Some(nb) = not_before {
        yaml.push_str(&format!("not_before: {nb}\n"));
    }
    yaml.push_str(&format!(
        "lane:\n  base: {base}\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [{}]\n",
        touches.join(", ")
    ));
    if !reads.is_empty() {
        yaml.push_str(&format!("  reads: [{}]\n", reads.join(", ")));
    }
    if !resources.is_empty() {
        yaml.push_str(&format!("  resources: [{}]\n", resources.join(", ")));
    }
    IssueRecord {
        body: format!("{BODY}\n## Foreman\n```yaml\n{yaml}```\n"),
        issue_type: Some("Task".into()),
        labels: sv(&["area: core", "priority: p1", "spec: ready"]),
        milestone: Some("v1".into()),
        foreman_block_json: None,
        updated_at: T0,
        ..make_issue("acme/app", num, "open")
    }
}
fn ready_issue(num: u64, base: &str, touches: &[&str]) -> IssueRecord {
    ready_issue_with(num, base, (touches, &[]), &[], None)
}
fn make_pull(
    number: u64,
    state: &str,
    sha: &str,
    issues: Vec<u64>,
    m: MergeableLocal,
) -> PullRecord {
    PullRecord {
        state: state.into(),
        closing_issues: issues,
        auto_merge: true,
        mergeable_local: m,
        conflicting_files: (m == MergeableLocal::Conflicting).then(|| sv(&["src/a.rs"])),
        updated_at: T0 + 10,
        ..store_pull("acme/app", number, sha, sha)
    }
}
fn lane_row(id: &str, issue: u64, state: LaneState, cap: Uuid) -> LaneRecord {
    LaneRecord {
        state,
        route: "default".into(),
        workspace_path: None,
        port_base: None,
        capability_id: Some(cap.to_string()),
        started_at: T0,
        ..starting_lane(id, "acme/app", issue, 1)
    }
}
async fn launch_one(sock: &Path, issue: u64) -> Value {
    let req = json!({ "repo": "acme/app", "issues": [issue] });
    rpc_ok(sock, "launch", req).await["launched"][0].clone()
}
async fn launch_err(sock: &Path, issues: &[u64]) {
    let r = rpc(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": issues }),
    )
    .await;
    assert_eq!(r.error().map(|e| e.code.as_str()), Some(ERR_CONFLICT));
}
async fn resume_err(sock: &Path, id: &str, reason: &str) {
    let r = rpc(
        sock,
        "resume",
        json!({ "attempt_id": id, "reason": reason }),
    )
    .await;
    assert_eq!(r.error().map(|e| e.code.as_str()), Some(ERR_CONFLICT));
}
async fn park_ok(sock: &Path, id: &str, pr: u64) -> Value {
    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": id, "pr_number": pr }),
    )
    .await
}
async fn stop_kill(sock: &Path, id: &str) -> Value {
    rpc_ok(sock, "stop", json!({ "attempt_id": id, "action": "kill" })).await
}
async fn put_issue(h: &ForemandDaemon, i: IssueRecord) {
    h.core().store.upsert_issue(i).await.unwrap();
}
async fn put_pull(h: &ForemandDaemon, p: PullRecord) {
    h.core().store.upsert_pull(p).await.unwrap();
}
async fn get_lane(h: &ForemandDaemon, id: &str) -> LaneRecord {
    h.core().store.get_lane(id).await.unwrap().unwrap()
}
async fn lane_watch_events(h: &ForemandDaemon) -> Vec<WatchEvent> {
    h.core()
        .store
        .query_events_since(Some("acme/app"), 0, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|record| {
            let event: Value = serde_json::from_str(&record.payload_json).unwrap();
            validate_watch_event(&event).unwrap();
            validate_watch_event_envelope(
                &json!({"seq": record.seq, "repo": record.repo, "event": event}),
            )
            .unwrap();
            serde_json::from_value(event).unwrap()
        })
        .collect()
}
async fn tracked(h: &ForemandDaemon) -> HashSet<String> {
    h.try_lifecycle().unwrap().tracked_attempt_ids().await
}
async fn departing(h: &ForemandDaemon, id: &str) -> usize {
    h.try_lifecycle()
        .unwrap()
        .departing_generation_count(id)
        .await
}
fn jstr(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap().to_owned()
}
fn juuid(v: &Value, k: &str) -> Uuid {
    Uuid::parse_str(v[k].as_str().unwrap()).unwrap()
}
async fn register_repo(sock: &Path, checkout: Option<&str>, sha: &str, cfg: &str) {
    let mut o = json!({ "repo": "acme/app", "default_branch": "main", "default_sha": sha, "config_yaml": cfg });
    if let Some(c) = checkout {
        o["checkout_path"] = json!(c);
    }
    rpc_ok(sock, "repo.register", o).await;
}
async fn set_main_ci(h: &ForemandDaemon, sha: &str, state: &str) {
    let c = StoredCommitCheck {
        name: "CI".into(),
        state: state.into(),
        ..StoredCommitCheck::default()
    };
    h.core()
        .store
        .replace_main_health_commits(
            "acme/app",
            vec![StoredMainHealthCommit {
                oid: sha.into(),
                checks: vec![c],
            }],
        )
        .await
        .unwrap();
}
fn create_bare_origin() -> (TestGitRepo, String) {
    let repo = TestGitRepo::empty();
    let sha = repo.commit_file("README.md", b"hello foreman\n", "init");
    repo.push_ref("main");
    run_git(&repo.bare_dir, &["update-server-info"]);
    (repo, sha)
}
async fn wait_for_event<F: FnMut(&WatchEvent) -> bool>(
    rx: &mut tokio::sync::broadcast::Receiver<foremand::PersistedWatchEvent>,
    mut pred: F,
) -> WatchEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = rx.recv().await.expect("event bus open");
            if pred(&ev.event) {
                return ev.event;
            }
        }
    })
    .await
    .expect("timed out waiting for WatchEvent")
}
async fn wait_until<F: FnMut() -> Fut, Fut: std::future::Future<Output = bool>>(
    mut f: F,
    msg: &str,
) {
    wait_until_async(Duration::from_secs(5), || {
        let fut = f();
        async move { fut.await.then_some(()) }
    })
    .await
    .expect(msg);
}
async fn spawn_fifo_survivor_lane(
    sock: &Path,
    dir: &Path,
    tag: &str,
) -> (String, u32, FifoRendezvous, i32) {
    let pid_fifo = FifoRendezvous::open(dir.join(format!("{tag}.pid.fifo"))).unwrap();
    let gate_fifo = FifoRendezvous::open(dir.join(format!("{tag}.fifo"))).unwrap();
    let script = format!(
        "sleep 300 & printf '%s\\n' \"$!\" > '{}'; read _ < '{}'; exit 0",
        pid_fifo.path().display(),
        gate_fifo.path().display()
    );
    let req =
        json!({ "repo": "acme/app", "issues": [1], "command": "/bin/sh", "args": ["-c", script] });
    let l0 = rpc_ok(sock, "launch", req).await["launched"][0].clone();
    let child_pid: i32 = pid_fifo
        .read_line_async(Duration::from_secs(5))
        .await
        .expect("pid written over FIFO")
        .trim()
        .parse()
        .unwrap();
    (
        jstr(&l0, "attempt_id"),
        l0["pid"].as_u64().unwrap() as u32,
        gate_fifo,
        child_pid,
    )
}

struct MirrorPreparationGate(Mutex<Option<CallGate>>);

impl MirrorAuthProvider for MirrorPreparationGate {
    fn http_auth_for(
        &self,
        _: &RepoSlug,
        _: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        Box::pin(async {
            let gate = self.0.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait().await;
            }
            Ok(None)
        })
    }
}

#[tokio::test]
async fn launch_revalidates_admission_after_mirror_preparation() {
    enum PreparationChange {
        Hold,
        MoveDefault,
        RequireVisualQa,
        Cancel,
    }
    for change in [
        PreparationChange::Hold,
        PreparationChange::RequireVisualQa,
        PreparationChange::MoveDefault,
        PreparationChange::Cancel,
    ] {
        let dir = TempDir::new().unwrap();
        let (origin, sha) = create_bare_origin();
        let (gate, GateControl { entered, release }) = CallGate::new();
        let mut cfg = test_cfg(dir.path(), WorkspaceProvisioningMode::GitCow);
        cfg.visual_qa = VisualQaMode::Disabled;
        let h = builder(
            dir.path(),
            cfg,
            RecordingBroker::new(),
            GatedPosixRuntime::new(50_000, 2, None),
            T0,
        )
        .with_mirror_auth(Arc::new(MirrorPreparationGate(Mutex::new(Some(gate)))))
        .start()
        .await
        .unwrap();
        register_repo(h.socket_path(), Some(origin.origin_url()), &sha, CFG_YAML).await;
        let mut issue = ready_issue(10, &sha, &["src/a.rs"]);
        put_issue(&h, issue.clone()).await;
        let request = serde_json::from_value(json!({"repo": "acme/app", "issues": [10]})).unwrap();
        let mut launch = Box::pin(h.try_lifecycle().unwrap().launch_batch(request));
        tokio::select! {
            result = entered => result.unwrap(),
            result = &mut launch => panic!("launch completed before mirror preparation: {result:?}"),
        }
        match change {
            PreparationChange::Cancel => {
                drop(launch);
                assert!(release.is_closed());
            }
            PreparationChange::RequireVisualQa => {
                let required = CFG_YAML.replace("[CI]", "[CI, Visual QA]");
                let update = h.core().update_repo_config("acme/app", &required, &sha);
                update.await.unwrap();
                release.send(()).unwrap();
                assert!(matches!(
                    launch.await,
                    Err(ForemandError::InvalidConfig { .. })
                ));
            }
            change => {
                if matches!(change, PreparationChange::Hold) {
                    issue.labels.push("foreman: hold".into());
                    put_issue(&h, issue).await;
                } else {
                    let advanced = origin.commit_file("src/new.rs", b"", "advance default branch");
                    origin.push_ref("main");
                    register_repo(
                        h.socket_path(),
                        Some(origin.origin_url()),
                        &advanced,
                        CFG_YAML,
                    )
                    .await;
                    put_issue(&h, ready_issue(10, &advanced, &["src/a.rs"])).await;
                }
                release.send(()).unwrap();
                assert!(matches!(launch.await, Err(ForemandError::Conflict(_))));
            }
        }
        assert!(
            h.core()
                .store
                .list_lanes_for_repo("acme/app")
                .await
                .unwrap()
                .is_empty()
        );
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn launch_git_cow_full_lifecycle_park_resume_verify_and_reconcile_tracked() {
    let tmp = TempDir::new().unwrap();
    let (origin, sha) = create_bare_origin();
    let broker = RecordingBroker::new();
    let transport = Arc::new(RecordingTransport::default());
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::GitCow),
        broker.clone(),
        GatedPosixRuntime::new(50_000, 8, None),
        T0,
    )
    .with_session_transport(transport.clone())
    .start()
    .await
    .unwrap();
    let sock = h.socket_path();
    let mut events = h.core().subscribe_events();
    register_repo(sock, Some(origin.origin_url()), &sha, CFG_YAML).await;
    put_issue(&h, ready_issue(10, &sha, &["src/a.rs"])).await;
    let l0 = launch_one(sock, 10).await;
    let (aid, cap1, ws) = (
        jstr(&l0, "attempt_id"),
        juuid(&l0, "capability_id"),
        PathBuf::from(jstr(&l0, "workspace_path")),
    );
    assert!(ws.join("README.md").is_file() && l0["port_base"].as_u64().is_some());
    assert_eq!(run_git(&ws, &["rev-parse", "HEAD"]), sha);
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneStarted { issue: 10, .. })
    })
    .await;
    assert_eq!(
        rpc_ok(sock, "reconcile", json!({ "repo": "acme/app" })).await["actions"],
        json!([])
    );
    assert_eq!(
        park_ok(sock, &aid, 42).await["state"],
        json!("parked_armed")
    );
    assert!(broker.is_revoked(cap1));
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneParkedArmed { pr_number: 42, .. })
    })
    .await;
    put_pull(
        &h,
        make_pull(42, "open", &sha, vec![10], MergeableLocal::Conflicting),
    )
    .await;
    h.core()
        .store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 42,
            head_sha: &sha,
            files: sv(&["src/a.rs"]),
            updated_at: T0,
        })
        .await
        .unwrap();
    let res = rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid, "reason": "conflict" }),
    )
    .await;
    validate_command_result("resume", &res).unwrap();
    let cap2 = juuid(&res, "capability_id");
    assert!(cap1 != cap2 && res["new_state"] == json!("running"));
    let sessions = transport.0.lock().unwrap().clone();
    assert_eq!(sessions.len(), 2);
    for session in &sessions {
        assert_eq!(
            (
                session.role,
                session.repo.as_str(),
                session.target_id.as_str()
            ),
            (SessionRole::Implementer, "acme/app", aid.as_str())
        );
        assert!(Uuid::parse_str(&session.session_id).is_ok());
        assert!(!session.attachable);
    }
    assert_ne!(sessions[0].session_id, sessions[1].session_id);
    wait_for_event(&mut events, |e| {
        matches!(
            e,
            WatchEvent::LaneResumed {
                reason: LaneResumeReason::Conflict,
                ..
            }
        )
    })
    .await;
    put_pull(
        &h,
        make_pull(42, "merged", &sha, vec![10], MergeableLocal::Clean),
    )
    .await;
    let v = rpc_ok(sock, "verify", json!({ "repo": "acme/app" })).await["verified"][0].clone();
    assert_eq!(
        (
            &v["new_state"],
            &v["workspace_reclaimed"],
            &v["capability_revoked"]
        ),
        (&json!("merged"), &json!(true), &json!(true))
    );
    assert!(broker.is_revoked(cap2) && !ws.exists());
    h.try_lifecycle().unwrap().drain_reclaimer().await.unwrap();
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::PrMerged { pr_number: 42, .. })
    })
    .await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn git_cow_launch_ignores_an_inherited_git_repository_and_its_hooks() {
    const ORIGIN: &str = "FOREMAN_TEST_INHERITED_GIT_ORIGIN";
    const LAUNCHED: &str = "launched";
    if let Some(origin) = std::env::var_os(ORIGIN) {
        let origin = PathBuf::from(origin);
        let sha = run_git(&origin, &["rev-parse", "main"]);
        let tmp = TempDir::new().unwrap();
        let (h, _, _) = start_env(tmp.path(), true, 50_000).await;
        register_repo(h.socket_path(), origin.to_str(), &sha, CFG_YAML).await;
        put_issue(&h, ready_issue(10, &sha, &["src/a.rs"])).await;
        let lane = launch_one(h.socket_path(), 10).await;
        let workspace = PathBuf::from(jstr(&lane, "workspace_path"));
        assert_eq!(run_git(&workspace, &["rev-parse", "HEAD"]), sha);
        assert_eq!(run_git(&workspace, &["status", "--porcelain"]), "");
        h.shutdown().await.unwrap();
        fs::write(origin.with_file_name(LAUNCHED), "").unwrap();
        return;
    }

    let (origin, _) = create_bare_origin();
    let external = TestGitRepo::empty();
    external.commit_file("external.txt", b"external\n", "external");
    let git_dir = external.work_dir.join(".git");
    let hook_ran = external.root().join("hook-ran");
    external.write_exec_file(
        ".git/hooks/reference-transaction",
        format!("#!/bin/sh\n: > '{}'\n", hook_ran.display()).as_bytes(),
    );
    let template = external.root().join("template");
    fs::create_dir(&template).unwrap();
    std::os::unix::fs::symlink(git_dir.join("hooks"), template.join("hooks")).unwrap();
    let state = || {
        (
            external.git(&["for-each-ref"]),
            ["HEAD", "config", "index"].map(|file| fs::read(git_dir.join(file)).unwrap()),
        )
    };
    let before = state();
    let name = module_path!().split_once("::").unwrap().1;
    let mut failures = Vec::new();
    for inherited in [
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &external.work_dir)][..],
        &[("GIT_TEMPLATE_DIR", &template)],
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{name}::git_cow_launch_ignores_an_inherited_git_repository_and_its_hooks"
                ),
            ])
            .env(ORIGIN, &origin.bare_dir)
            .envs(inherited.iter().copied())
            .output()
            .unwrap();
        let variable = inherited[0].0;
        let launched = fs::remove_file(origin.root().join(LAUNCHED)).is_ok();
        if !output.status.success() || !launched {
            let stdout = String::from_utf8_lossy(&output.stdout);
            failures.push(format!("{variable}: launch failed: {stdout}"));
        }
        if hook_ran.exists() {
            failures.push(format!("{variable}: an inherited hook ran"));
        }
        if state() != before {
            failures.push(format!("{variable}: the external repository changed"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn watch_tick_reports_attempt_age_once_with_recent_duration_and_pr_evidence() {
    let tmp = TempDir::new().unwrap();
    let clock = AtomicClock::arc(T0);
    let sha = "a".repeat(40);
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
        RecordingBroker::new(),
        GatedPosixRuntime::new(50_300, 8, None),
        T0,
    )
    .with_clock(clock.clone())
    .start()
    .await
    .unwrap();
    let config = CFG_YAML.replace(
        "  max_running: 3",
        "  max_running: 3\n  stalled_alert_minutes: 10\n  overdue_p90_multiple: 3",
    );
    register_repo(h.socket_path(), None, &sha, &config).await;
    let store = &h.core().store;
    for (issue, state, start, end) in [
        (1, LaneState::Running, T0, None),
        (2, LaneState::Running, T0, None),
        (3, LaneState::Exited, T0 - 800, Some(T0 - 740)),
        (4, LaneState::Merged, T0 - 900, Some(T0 - 780)),
        (5, LaneState::Exited, T0 - 1_000, Some(T0 - 820)),
        (6, LaneState::Exited, T0 - 31 * 86_400, Some(T0 - 3_600)),
        (8, LaneState::Exited, T0 - 600, Some(T0 - 600)),
    ] {
        let id = Uuid::new_v4().to_string();
        store
            .insert_lane(LaneRecord {
                state,
                started_at: start,
                ended_at: end,
                ..starting_lane(&id, "acme/app", issue, 1)
            })
            .await
            .unwrap();
    }
    put_pull(
        &h,
        make_pull(42, "open", &sha, vec![2], MergeableLocal::Clean),
    )
    .await;
    clock.advance(10 * 60 - 1);
    h.trigger_watch_tick().await.unwrap();
    assert!(lane_watch_events(&h).await.is_empty());
    clock.advance(1);
    h.trigger_watch_tick().await.unwrap();
    assert!(
        matches!(lane_watch_events(&h).await.as_slice(), [WatchEvent::LaneStalled {
        issue: 1, attempt: 1, minutes: 10, limit: 10, ts_unix, ..
    }] if *ts_unix == clock.get())
    );

    store
        .insert_lane(LaneRecord {
            state: LaneState::Exited,
            started_at: T0 - 700,
            ended_at: Some(T0 - 460),
            ..starting_lane(&Uuid::new_v4().to_string(), "acme/app", 7, 1)
        })
        .await
        .unwrap();
    clock.advance(2 * 60);
    for _ in 0..2 {
        h.trigger_watch_tick().await.unwrap();
    }
    let events = lane_watch_events(&h).await;
    assert_eq!(events.len(), 3);
    for (issue, pr) in [(1, None), (2, Some(42))] {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WatchEvent::LaneOverdue {
            issue: n, attempt: 1, minutes: 12, bound_minutes: 12.0, p90_minutes: 4.0,
            samples: 4, multiple: 3.0, pr: linked, command_running: None, ts_unix, ..
        } if *n == issue && *linked == pr && *ts_unix == clock.get()))
        );
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_launch_requires_founder_opt_in_and_holds_on_review_drift() {
    let tmp = TempDir::new().unwrap();
    let sha = "a".repeat(40);
    let (h, broker, _) = start_env(tmp.path(), false, 50_500).await;
    let sock = h.socket_path();
    register_repo(sock, None, &sha, CFG_YAML).await;
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    for (issue, blocker) in [(1, 9), (2, 9), (3, 10), (4, 10)] {
        put_issue(&h, ready_issue(issue, &sha, &[&format!("src/{issue}.rs")])).await;
        h.core()
            .store
            .upsert_issue_relation(
                "acme/app",
                make_relation(issue, blocker, IssueRelationKind::BlockedBy),
            )
            .await
            .unwrap();
    }
    for blocker in [9, 10] {
        put_issue(&h, make_issue("acme/app", blocker, "open")).await;
    }
    for (issue, blocker, dry_run) in [(1, 9, false), (2, 9, true), (3, 10, false), (4, 10, false)] {
        let queued = rpc_ok(sock, "launch.queue", json!({
            "repo": "acme/app", "issue": issue, "blocker": blocker, "reviewed_running": [], "reviewed_open_prs": [], "dry_run": dry_run
        })).await;
        assert_eq!(queued["queued"], true);
    }
    h.trigger_watch_tick().await.unwrap();
    assert!(lane_watch_events(&h).await.is_empty());

    put_issue(&h, make_issue("acme/app", 9, "closed")).await;
    let GateControl { entered, release } = broker.gate_mint(1);
    let mut tick = Box::pin(h.trigger_watch_tick());
    tokio::select! {
        result = &mut tick => panic!("queued launch skipped capability minting: {result:?}"),
        reached = entered => reached.unwrap(),
    }
    tokio::time::pause();
    let cancel = tokio::time::timeout(
        Duration::from_secs(2),
        rpc_ok(
            sock,
            "launch.queue_cancel",
            json!({"repo": "acme/app", "issue": 4}),
        ),
    )
    .await;
    tokio::time::resume();
    release.send(()).unwrap();
    tick.await.unwrap();
    assert_eq!(
        cancel.expect("unrelated cancellation waits on queued launch")["cancelled"],
        true
    );
    let lanes = h
        .core()
        .store
        .list_active_lanes(Some("acme/app"))
        .await
        .unwrap();
    assert_eq!(lanes.iter().map(|lane| lane.issue).collect::<Vec<_>>(), [1]);
    put_issue(&h, make_issue("acme/app", 10, "closed")).await;
    assert_eq!(
        rpc_ok(
            sock,
            "launch",
            json!({"repo": "acme/app", "issues": [3], "dry_run": true})
        )
        .await["launched"][0]["issue"],
        3
    );
    for _ in 0..2 {
        h.trigger_watch_tick().await.unwrap();
    }
    let queue_events: Vec<_> = lane_watch_events(&h)
        .await
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                WatchEvent::QueuedLaunchFired { .. } | WatchEvent::QueuedLaunchHeld { .. }
            )
        })
        .collect();
    assert!(
        matches!(queue_events.as_slice(), [
        WatchEvent::QueuedLaunchFired { issue: 1, blocker: 9, status, pid: Some(pid), .. },
        WatchEvent::QueuedLaunchHeld { issue: 3, blocker: 10, reason, .. },
    ] if status == "running" && Some(*pid) == lanes[0].pid && !reason.is_empty()),
        "{queue_events:?}"
    );
    for issue in [1, 3] {
        let response = rpc_ok(
            sock,
            "launch.queue_cancel",
            json!({"repo": "acme/app", "issue": issue}),
        )
        .await;
        assert_eq!(response["cancelled"], false, "issue #{issue}");
    }
    stop_kill(sock, &lanes[0].attempt_id).await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_launch_retries_when_host_pressure_clears() {
    let tmp = TempDir::new().unwrap();
    let pressure = Arc::new(StaticPressureProbe::with_level(PressureLevel::Warn));
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
        RecordingBroker::new(),
        GatedPosixRuntime::new(50_520, 2, None),
        T0,
    )
    .with_pressure_probe(pressure.clone())
    .start()
    .await
    .unwrap();
    let sock = h.socket_path();
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    put_issue(&h, make_issue("acme/app", 9, "open")).await;
    h.core()
        .store
        .upsert_issue_relation(
            "acme/app",
            make_relation(1, 9, IssueRelationKind::BlockedBy),
        )
        .await
        .unwrap();
    rpc_ok(sock, "launch.queue", json!({
        "repo": "acme/app", "issue": 1, "blocker": 9, "reviewed_running": [], "reviewed_open_prs": []
    })).await;
    put_issue(&h, make_issue("acme/app", 9, "closed")).await;
    for level in [
        PressureLevel::Warn,
        PressureLevel::Critical,
        PressureLevel::Normal,
    ] {
        pressure.set_level(level);
        h.core().governor.poll_pressure(h.core()).await.unwrap();
        h.trigger_watch_tick().await.unwrap();
    }

    let lanes = h
        .core()
        .store
        .list_active_lanes(Some("acme/app"))
        .await
        .unwrap();
    assert!(
        matches!(lanes.as_slice(), [lane] if lane.issue == 1 && lane.state == LaneState::Running)
    );
    h.trigger_watch_tick().await.unwrap();
    let events = lane_watch_events(&h).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                WatchEvent::QueuedLaunchFired {
                    issue: 1,
                    blocker: 9,
                    ..
                }
            ))
            .count(),
        1
    );
    stop_kill(sock, &lanes[0].attempt_id).await;
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_launch_can_be_replaced_and_cancelled_during_an_open_blocker_probe() {
    #[derive(Default)]
    struct ProbeClock(Mutex<Option<(oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>>);

    impl Clock for ProbeClock {
        fn now_unix(&self) -> i64 {
            T0
        }

        fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
            let gate = self.0.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.recv();
            }
            FixedClock::new(T0).now_utc()
        }
    }

    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(ProbeClock::default());
    let h = Arc::new(
        builder(
            tmp.path(),
            test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
            RecordingBroker::new(),
            GatedPosixRuntime::new(50_540, 2, None),
            T0,
        )
        .with_clock(clock.clone())
        .start()
        .await
        .unwrap(),
    );
    let sock = h.socket_path();
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    put_issue(&h, make_issue("acme/app", 9, "open")).await;
    h.core()
        .store
        .upsert_issue_relation(
            "acme/app",
            make_relation(1, 9, IssueRelationKind::BlockedBy),
        )
        .await
        .unwrap();
    let request = json!({
        "repo": "acme/app", "issue": 1, "blocker": 9, "reviewed_running": [], "reviewed_open_prs": []
    });
    rpc_ok(sock, "launch.queue", request.clone()).await;
    let (observed, entered) = oneshot::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    *clock.0.lock().unwrap() = Some((observed, proceed));
    let tick = tokio::spawn({
        let h = Arc::clone(&h);
        async move { h.trigger_watch_tick().await }
    });
    entered.await.unwrap();
    let replaced = rpc(sock, "launch.queue", request).await;
    let cancelled = rpc(
        sock,
        "launch.queue_cancel",
        json!({"repo": "acme/app", "issue": 1}),
    )
    .await;
    release.send(()).unwrap();
    tick.await.unwrap().unwrap();
    assert_eq!(
        replaced.result().map(|value| &value["replaced"]),
        Some(&json!(true))
    );
    assert_eq!(
        cancelled.result().map(|value| &value["cancelled"]),
        Some(&json!(true))
    );
    let h = Arc::into_inner(h).unwrap();
    put_issue(&h, make_issue("acme/app", 9, "closed")).await;
    h.trigger_watch_tick().await.unwrap();
    assert!(
        h.core()
            .store
            .list_active_lanes(None)
            .await
            .unwrap()
            .is_empty()
    );
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn admission_enforces_contract_rules_atomically_on_launch_and_resume() {
    let tmp = TempDir::new().unwrap();
    let (base, stale) = ("a".repeat(40), "b".repeat(40));
    let github = MockTrackerClient::with_armed_pulls();
    for old in [&stale, &stale[..7]] {
        let diverged = json!({ "status": "diverged", "files": [], "total_commits": 1 });
        github
            .state()
            .compare_responses
            .insert(format!("{old}...{base}"), diverged);
    }
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let rt = GatedPosixRuntime::new(50_200, 8, None);
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .with_tracker_write(github)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    register_repo(sock, None, &base, CFG_YAML).await;
    seed_repo_catalog(h.core(), "acme/app", "main", Some(CFG_YAML));
    let mut control = ready_issue(99, &base, &[]);
    control.body = BODY.into();
    control.labels = sv(&["area: core"]);
    control.milestone = None;
    let mut paused_epic = IssueRecord {
        number: 50,
        issue_type: Some("Epic".into()),
        milestone: Some("v1".into()),
        ..control.clone()
    };
    paused_epic.labels = sv(&["area: core", "priority: p1", "foreman: paused"]);
    let mut draft = ready_issue(6, &base, &["src/draft.rs"]);
    draft.labels = sv(&["area: core", "priority: p1", "spec: draft"]);
    for i in [
        control.clone(),
        paused_epic,
        draft,
        ready_issue(7, &stale, &["src/stale.rs"]),
    ] {
        put_issue(&h, i).await;
    }
    let issues = [
        (1, "src/a.rs"),
        (2, "src/b.rs"),
        (3, "src/a.rs"),
        (4, "src/hot/x.rs"),
        (5, "src/hot/y.rs"),
        (8, "src/p.rs"),
        (9, "migrations/001.sql"),
        (10, "migrations/002.sql"),
    ];
    for (n, f) in issues {
        put_issue(&h, ready_issue(n, &base, &[f])).await;
    }
    h.core()
        .store
        .upsert_issue_relation(
            "acme/app",
            make_relation(50, 8, IssueRelationKind::SubIssue),
        )
        .await
        .unwrap();
    let dry = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [1, 2], "dry_run": true }),
    )
    .await;
    assert_eq!(dry["launched"].as_array().unwrap().len(), 2);
    put_issue(&h, ready_issue(16, &base[..7], &["src/short.rs"])).await;
    put_issue(&h, ready_issue(17, &stale[..7], &["src/short_stale.rs"])).await;
    let dry_short = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [16], "dry_run": true }),
    )
    .await;
    assert_eq!(dry_short["launched"].as_array().unwrap().len(), 1);
    for batch in [&[1, 3][..], &[4, 5], &[9, 10], &[6], &[7], &[17], &[8]] {
        launch_err(sock, batch).await;
    }
    put_issue(&h, ready_issue(14, &base, &["src/lim.rs"])).await;
    for attempt_num in 1..=3 {
        let mut r = lane_row(
            &Uuid::new_v4().to_string(),
            14,
            LaneState::Exited,
            Uuid::new_v4(),
        );
        r.attempt_num = attempt_num;
        h.core().store.insert_lane(r).await.unwrap();
        if attempt_num == 1 {
            continue;
        }
        let result = rpc_ok(
            sock,
            "plan",
            json!({"repo": "acme/app", "goal": {"version": 1, "select": {"issue": 14}}}),
        )
        .await;
        let plan = &result["plan"];
        foreman_contract::schema::validate_command_result("plan", plan).unwrap();
        let ready = &plan["ready"][0];
        assert!(ready.get("budget").is_none(), "{ready}");
        let launch = rpc(
            sock,
            "launch",
            json!({"repo": "acme/app", "issues": [14], "dry_run": true}),
        )
        .await;
        assert_eq!(launch.is_ok(), attempt_num == 2, "{launch:?}");
        assert_eq!(ready["admitted"], launch.is_ok(), "{plan}");
        if attempt_num == 2 {
            assert_eq!(plan["batch"], json!([14]));
        } else {
            assert_eq!(launch.error().unwrap().code, ERR_CONFLICT);
            assert_eq!(plan["batch"], json!([]));
            assert!(
                ready["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|reason| reason.contains("attempt limit reached")),
                "{ready}"
            );
        }
    }
    launch_err(sock, &[14]).await;

    register_repo(sock, None, &base, CFG_ONE).await;
    seed_repo_catalog(h.core(), "acme/app", "main", Some(CFG_ONE));
    launch_err(sock, &[1, 2]).await;

    let mut paused_ctrl = control.clone();
    paused_ctrl.labels.push("foreman: paused".into());
    put_issue(&h, paused_ctrl.clone()).await;
    launch_err(sock, &[1]).await;
    put_issue(&h, control.clone()).await;
    put_pull(
        &h,
        make_pull(77, "open", &base, vec![], MergeableLocal::Clean),
    )
    .await;
    launch_err(sock, &[1]).await;
    h.core()
        .store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 77,
            head_sha: &base,
            files: sv(&["src/other.rs"]),
            updated_at: T0,
        })
        .await
        .unwrap();
    for state in ["CANCELLED", "FAILURE"] {
        set_main_ci(&h, &base, state).await;
        rpc_ok(
            sock,
            "launch",
            json!({ "repo": "acme/app", "issues": [1], "dry_run": true }),
        )
        .await;
    }
    let mut p0 = ready_issue(11, &base, &["src/fix.rs"]);
    p0.issue_type = Some("Bug".into());
    p0.labels = sv(&["area: core", "priority: p0", "spec: ready"]);
    put_issue(&h, p0.clone()).await;
    rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [11], "dry_run": true }),
    )
    .await;
    launch_err(sock, &[1]).await;
    let blocked_by = make_relation(11, 18, IssueRelationKind::BlockedBy);
    put_issue(&h, ready_issue(18, &base, &["src/blocker.rs"])).await;
    h.core()
        .store
        .upsert_issue_relation("acme/app", blocked_by)
        .await
        .unwrap();
    rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [18], "dry_run": true }),
    )
    .await;
    launch_err(sock, &[1]).await;
    p0.labels.push("foreman: hold".into());
    put_issue(&h, p0.clone()).await;
    rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [1], "dry_run": true }),
    )
    .await;
    let (r1, r2) = tokio::join!(
        rpc(sock, "launch", json!({ "repo": "acme/app", "issues": [1] })),
        rpc(sock, "launch", json!({ "repo": "acme/app", "issues": [2] })),
    );
    let oks = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let confs = usize::from(r1.error().map(|e| e.code.as_str()) == Some(ERR_CONFLICT))
        + usize::from(r2.error().map(|e| e.code.as_str()) == Some(ERR_CONFLICT));
    assert_eq!((oks, confs), (1, 1));
    let win_aid = jstr(
        &(if r1.is_ok() { &r1 } else { &r2 }).result().unwrap()["launched"][0],
        "attempt_id",
    );
    let win_issue = get_lane(&h, &win_aid).await.issue;
    let lose_issue = if win_issue == 1 { 2 } else { 1 };
    park_ok(sock, &win_aid, 88).await;
    let lose_aid = jstr(&launch_one(sock, lose_issue).await, "attempt_id");
    resume_err(sock, &win_aid, "conflict").await;
    stop_kill(sock, &lose_aid).await;
    put_issue(&h, paused_ctrl).await;
    resume_err(sock, &win_aid, "manual").await;
    put_issue(&h, control).await;
    let resume = json!({ "attempt_id": win_aid, "reason": "check_failed", "dry_run": true });
    rpc_ok(sock, "resume", resume.clone()).await;
    p0.labels.retain(|label| label != "foreman: hold");
    put_issue(&h, p0.clone()).await;
    resume_err(sock, &win_aid, "check_failed").await;
    p0.labels.push("foreman: hold".into());
    put_issue(&h, p0).await;
    rpc_ok(sock, "resume", resume.clone()).await;

    let win_file = if win_issue == 1 {
        "src/a.rs"
    } else {
        "src/b.rs"
    };
    for (extra_label, nb) in [
        (Some("foreman: hold"), None),
        (Some("needs: decision"), None),
        (None, Some("2099-01-01")),
    ] {
        let mut gated = ready_issue_with(win_issue, &base, (&[win_file], &[]), &[], nb);
        if let Some(lbl) = extra_label {
            gated.labels.push(lbl.into());
        }
        put_issue(&h, gated).await;
        resume_err(sock, &win_aid, "manual").await;
    }
    let mut anchor = ready_issue(win_issue, &base, &[win_file]);
    anchor
        .body
        .push_str("\n<!-- foreman: observations issue -->\n");
    put_issue(&h, anchor).await;
    rpc_ok(sock, "resume", resume).await;
    let cfg_anchor = format!("{CFG_ONE}observations_issue: {win_issue}\n");
    register_repo(sock, None, &base, &cfg_anchor).await;
    seed_repo_catalog(h.core(), "acme/app", "main", Some(&cfg_anchor));
    resume_err(sock, &win_aid, "manual").await;
    seed_repo_catalog(h.core(), "acme/app", "main", Some(CFG_ONE));
    put_issue(&h, ready_issue(win_issue, &base, &[win_file])).await;

    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(
        &h,
        ready_issue_with(
            15,
            &base,
            (&["src/parked_r.rs"], &[win_file]),
            &["db-migrate"],
            None,
        ),
    )
    .await;
    let p_aid = jstr(&launch_one(sock, 15).await, "attempt_id");
    park_ok(sock, &p_aid, 150).await;
    resume_err(sock, &win_aid, "conflict").await;
    stop_kill(sock, &p_aid).await;

    let ov_issue = if win_issue == 1 {
        3
    } else {
        put_issue(&h, ready_issue(12, &base, &["src/b.rs"])).await;
        12
    };
    let ov_aid = jstr(&launch_one(sock, ov_issue).await, "attempt_id");
    resume_err(sock, &win_aid, "conflict").await;
    for aid in [ov_aid, win_aid] {
        stop_kill(sock, &aid).await;
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn stop_and_resume_serialize_on_attempt_lock_and_preserve_departing_port_leases() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let mut fifo = FifoRendezvous::open(tmp.path().join("gen1.fifo")).unwrap();
    let (h, broker, rt) = start_env(tmp.path(), false, 50_400).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let cmd = format!("read _ < '{}'; exit 0", fifo.path().display());
    let g1 = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [1], "command": "/bin/sh", "args": ["-c", cmd] }),
    )
    .await["launched"][0]
        .clone();
    let (aid, port1, cap1) = (
        jstr(&g1, "attempt_id"),
        g1["port_base"].as_u64().unwrap() as u16,
        juuid(&g1, "capability_id"),
    );
    park_ok(sock, &aid, 55).await;
    assert_eq!(departing(&h, &aid).await, 1);
    let g2 = rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid, "reason": "conflict" }),
    )
    .await;
    let (port2, cap2, g2_pid) = (
        g2["port_base"].as_u64().unwrap() as u16,
        juuid(&g2, "capability_id"),
        g2["pid"].as_u64().unwrap() as u32,
    );
    assert!(port1 != port2 && departing(&h, &aid).await == 1);
    fifo.signal().unwrap();
    wait_until(
        || async { departing(&h, &aid).await == 0 },
        "departing Gen 1 cleared",
    )
    .await;
    assert!(!broker.is_revoked(cap2) && get_lane(&h, &aid).await.state == LaneState::Running);
    let leases = h.core().store.list_port_leases().await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].port_base, port2);
    park_ok(sock, &aid, 55).await;
    assert_eq!(h.core().store.list_port_leases().await.unwrap(), leases);
    assert_eq!(rt.port_allocator().allocated_count(), 1);
    *rt.gate.lock().unwrap() = true;
    let (sr, ar) = (sock.to_path_buf(), aid.clone());
    let res_fut = tokio::spawn(async move {
        rpc_ok(
            &sr,
            "resume",
            json!({ "attempt_id": ar, "reason": "check_failed" }),
        )
        .await
    });
    rt.spawn_entered.notified().await;
    let (ss, a_s) = (sock.to_path_buf(), aid.clone());
    let stop_fut = tokio::spawn(async move { stop_kill(&ss, &a_s).await });
    wait_until(
        || async { h.try_lifecycle().unwrap().attempt_lock_waiters(&aid) >= 2 },
        "stop contending on attempt_lock",
    )
    .await;
    rt.spawn_release.notify_one();
    let g3 = res_fut.await.unwrap();
    let (g3_pid, cap3) = (
        g3["pid"].as_u64().unwrap() as u32,
        juuid(&g3, "capability_id"),
    );
    assert_eq!(stop_fut.await.unwrap()["new_state"], json!("exited"));
    assert!(broker.is_revoked(cap1) && broker.is_revoked(cap2) && broker.is_revoked(cap3));
    let stopped: HashSet<u32> = rt.stop_calls.lock().unwrap().iter().copied().collect();
    assert!(stopped.contains(&g2_pid) && stopped.contains(&g3_pid));
    assert!(departing(&h, &aid).await == 0 && tracked(&h).await.is_empty());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn stop_reports_retirement_while_draining_a_departing_lane() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, broker, rt) = start_env(tmp.path(), false, 50_500).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let aid = jstr(&launch_one(sock, 1).await, "attempt_id");
    park_ok(sock, &aid, 55).await;
    let store = &h.core().store;
    let lease = store.list_port_leases().await.unwrap().pop().unwrap();

    broker.block_revoke.store(true, Ordering::SeqCst);
    let stopped = {
        let mut stop = std::pin::pin!(stop_kill(sock, &aid));
        tokio::select! {
            _ = broker.revoke_entered.notified() => {}
            result = &mut stop => panic!("stop completed before revocation: {result:?}"),
        }
        store
            .transition_lane(&aid, LaneTransition::Retired { ended_at: T0 + 1 })
            .await
            .unwrap();
        store.upsert_port_lease(lease).await.unwrap();
        broker.revoke_release.notify_one();

        stop.await
    };
    assert_eq!(stopped["previous_state"], "parked_armed");
    assert_eq!(stopped["new_state"], "retired");
    assert_eq!(departing(&h, &aid).await, 0);
    assert_eq!(rt.port_allocator().allocated_count(), 0);
    assert!(store.list_port_leases().await.unwrap().is_empty());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn exit_releases_the_generation_when_the_lane_row_cannot_be_read() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, broker, rt) = start_env(tmp.path(), false, 50_550).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let exit_gate = rt.gate_next_exit();
    let aid = jstr(&launch_one(sock, 1).await, "attempt_id");
    let store = &h.core().store;
    store
        .write_tx(|tx| {
            tx.execute_batch("UPDATE lanes SET thread_id = X'00'")?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.get_lane(&aid).await.is_err());

    broker.block_revoke.store(true, Ordering::SeqCst);
    exit_gate.send(true).unwrap();
    broker.revoke_entered.notified().await;
    let tracked_at_revocation = tracked(&h).await;
    store
        .write_tx(|tx| {
            tx.execute_batch("UPDATE lanes SET thread_id = NULL")?;
            Ok(())
        })
        .await
        .unwrap();
    broker.revoke_release.notify_one();

    rpc_ok(sock, "stop", json!({"attempt_id": aid, "dry_run": true})).await;
    assert!(!tracked_at_revocation.contains(&aid));
    assert_eq!(rt.port_allocator().allocated_count(), 0);
    assert!(store.list_port_leases().await.unwrap().is_empty());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_recovery_handles_live_dead_pidless_and_unattached_starting_and_resuming_rows() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.ensure_directories().unwrap();
    let live_id = ProcessIdentity {
        pid: 88001,
        pgid: 88001,
        start_time_ns: 999_001,
    };
    let dead_id = ProcessIdentity {
        pid: 88002,
        pgid: 88002,
        start_time_ns: 999_002,
    };
    let unattached: [ProcessIdentity; 3] = std::array::from_fn(|i| ProcessIdentity {
        pid: 88003 + i as u32,
        pgid: 88003 + i as u32,
        start_time_ns: 999_003 + i as u64,
    });
    let caps: [Uuid; 9] = std::array::from_fn(|_| Uuid::new_v4());
    let ids: [String; 9] = std::array::from_fn(|_| Uuid::new_v4().to_string());
    let canon_ws = fs::canonicalize(&cfg.workspaces_root).unwrap();
    let watched_ws = canon_ws.join("acme/app/i9");
    let (start_ws, res_ws) = (canon_ws.join("acme/app/i3"), canon_ws.join("acme/app/i4"));
    for d in [&start_ws, &res_ws, &watched_ws] {
        fs::create_dir_all(d).unwrap();
    }
    {
        let store = Store::open(&cfg.db_path).unwrap();
        let repo = RepoRecord {
            default_sha: Some("a".repeat(40)),
            config_yaml: Some(CFG_YAML.into()),
            ..make_repo("acme/app")
        };
        store.upsert_repo(repo).await.unwrap();
        let mut rows = [
            lane_row(&ids[0], 1, LaneState::Running, caps[0]),
            lane_row(&ids[1], 2, LaneState::Running, caps[1]),
            lane_row(&ids[2], 3, LaneState::Starting, caps[2]),
            lane_row(&ids[3], 4, LaneState::Resuming, caps[3]),
            lane_row(&ids[4], 5, LaneState::Resuming, caps[4]),
            lane_row(&ids[5], 6, LaneState::Starting, caps[5]),
            lane_row(&ids[6], 7, LaneState::Starting, caps[6]),
            lane_row(&ids[7], 8, LaneState::Resuming, caps[7]),
            lane_row(&ids[8], 9, LaneState::Starting, caps[8]),
        ];
        rows[0].pid = Some(live_id.pid);
        rows[0].start_time_ns = Some(live_id.start_time_ns as i64);
        rows[0].port_base = Some(50_600);
        rows[1].pid = Some(dead_id.pid);
        rows[1].start_time_ns = Some(dead_id.start_time_ns as i64);
        rows[1].port_base = Some(50_616);
        rows[2].workspace_path = Some(start_ws.to_string_lossy().into_owned());
        rows[3].pr_number = Some(44);
        rows[3].workspace_path = Some(res_ws.to_string_lossy().into_owned());
        for (row, id) in rows[5..].iter_mut().zip([None, Some(0), Some(1), Some(2)]) {
            row.spawn_attempted = true;
            if let Some(i) = id {
                row.pid = Some(unattached[i].pid);
                row.start_time_ns = Some(unattached[i].start_time_ns as i64);
            }
        }
        rows[7].pr_number = Some(47);
        rows[8].workspace_path = Some(watched_ws.display().to_string());
        rows[8].port_base = Some(50_632);
        for row in rows {
            store.insert_lane(row).await.unwrap();
        }
        store.shutdown().await.unwrap();
    }
    let (broker, rt) = (
        RecordingBroker::new(),
        GatedPosixRuntime::new(50_600, 4, None),
    );
    let (_tx, rx) = oneshot::channel();
    rt.synthetic.lock().unwrap().insert(live_id, Some(rx));
    rt.synthetic.lock().unwrap().insert(dead_id, None);
    for id in &unattached[..2] {
        rt.synthetic.lock().unwrap().insert(*id, None);
    }
    rt.fail_stop_once.lock().unwrap().extend(&unattached[1..]);
    let (unattached_exit, unattached_rx) = oneshot::channel();
    rt.synthetic
        .lock()
        .unwrap()
        .insert(unattached[2], Some(unattached_rx));
    let h = builder(
        tmp.path(),
        cfg,
        Arc::clone(&broker),
        Arc::clone(&rt),
        T0 + 100,
    )
    .start()
    .await
    .unwrap();
    assert!(rt.authorities.lock().unwrap().contains(&live_id));
    assert!(tracked(&h).await.contains(&ids[0]) && !broker.is_revoked(caps[0]));
    assert_ne!(rt.port_allocator().allocate().unwrap().base_port(), 50_600);
    for (idx, exp_st, exp_pr, exp_pid) in [
        (1, LaneState::Exited, None, None),
        (2, LaneState::Retired, None, None),
        (3, LaneState::ParkedArmed, Some(44), None),
        (4, LaneState::Exited, None, None),
        (5, LaneState::Exited, None, None),
        (6, LaneState::Exited, None, None),
        (7, LaneState::ParkedArmed, Some(47), None),
        (8, LaneState::Starting, None, Some(unattached[2].pid)),
    ] {
        let row = get_lane(&h, &ids[idx]).await;
        assert_eq!(
            (row.state, row.pr_number, row.pid),
            (exp_st, exp_pr, exp_pid),
            "row {idx}"
        );
        assert_eq!(row.retired_without_process(), idx == 2, "row {idx}");
        if exp_st == LaneState::ParkedArmed {
            assert_eq!(row.ended_at, Some(T0 + 100));
        }
        assert!(broker.is_revoked(caps[idx]), "row {idx}");
    }
    let stopped = rt.stop_calls.lock().unwrap().clone();
    assert!(unattached.iter().all(|id| stopped.contains(&id.pid)));
    assert_eq!(
        tracked(&h).await,
        HashSet::from([ids[0].clone(), ids[8].clone()])
    );
    assert!(rt.port_allocator().snapshot_allocated_slots().contains(&2));
    assert!(watched_ws.exists());
    let mut events = h.core().subscribe_events();
    rt.synthetic.lock().unwrap().insert(unattached[2], None);
    unattached_exit.send(LaneExitOutcome::Unknown).unwrap();
    while !matches!(events.recv().await.unwrap().event,
        WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == ids[8])
    {}
    assert_eq!(get_lane(&h, &ids[8]).await.state, LaneState::Exited);
    assert!(!watched_ws.exists());
    assert!(!start_ws.exists() && res_ws.exists());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn leader_exit_cleans_up_pgid_survivors_or_retains_stop_target_on_failure() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let clock = AtomicClock::arc(T0);
    let rt = GatedPosixRuntime::new(50_800, 8, None);
    let provenance = Arc::new(InMemoryReviewerProvenance::new());
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
        RecordingBroker::new(),
        rt.clone(),
        T0,
    )
    .with_clock(clock.clone())
    .with_reviewer_provenance(provenance.clone())
    .start()
    .await
    .unwrap();
    let sock = h.socket_path();
    let config = CFG_YAML.replace(
        "  max_running: 3",
        "  max_running: 3\n  stalled_alert_minutes: 1",
    );
    register_repo(sock, None, &base, &config).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let (aid1, pid1, mut fifo1, child1) = spawn_fifo_survivor_lane(sock, tmp.path(), "surv1").await;
    clock.advance(60);
    h.trigger_watch_tick().await.unwrap();
    assert!(
        lane_watch_events(&h)
            .await
            .iter()
            .all(|event| !matches!(event, WatchEvent::LaneStalled { .. }))
    );
    let start_ns = get_lane(&h, &aid1).await.start_time_ns.unwrap() as u64;
    rt.fail_stop_once.lock().unwrap().insert(ProcessIdentity {
        pid: pid1,
        pgid: pid1,
        start_time_ns: start_ns,
    });
    let stop_wait = rt.stop_notify.notified();
    tokio::pin!(stop_wait);
    stop_wait.as_mut().enable();
    fifo1.signal().unwrap();
    tokio::time::timeout(Duration::from_secs(5), stop_wait)
        .await
        .expect("watcher called stop");
    assert!(
        tracked(&h).await.contains(&aid1) && get_lane(&h, &aid1).await.state == LaneState::Running
    );
    assert_eq!(stop_kill(sock, &aid1).await["new_state"], json!("exited"));
    wait_until(
        || async { (unsafe { libc::kill(child1, 0) }) != 0 },
        "child1 killed",
    )
    .await;
    let mut events = h.core().subscribe_events();
    let (aid2, _, mut fifo2, child2) = spawn_fifo_survivor_lane(sock, tmp.path(), "surv2").await;
    let pull78 = make_pull(78, "OPEN", &base, vec![1], MergeableLocal::Clean);
    provenance.record("acme/app", 78, &pull78.head_sha, &aid2);
    put_pull(&h, pull78).await;
    fifo2.signal().unwrap();
    let exit = wait_for_event(&mut events, |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid2)).await;
    assert!(
        matches!(&exit, WatchEvent::LaneExited { pr: Some(78), outcome: Some(outcome), exit: LaneExitOutcome::Exited { code: 0 }, .. }
        if outcome == "exited_with_pr")
    );
    validate_watch_event(&serde_json::to_value(exit).unwrap()).unwrap();
    assert!(get_lane(&h, &aid2).await.state == LaneState::Exited && tracked(&h).await.is_empty());
    wait_until(
        || async { (unsafe { libc::kill(child2, 0) }) != 0 },
        "child2 auto-killed",
    )
    .await;
    h.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn term_stop_settles_a_lane_whose_process_group_is_an_unreaped_zombie() {
    use std::os::unix::process::CommandExt as _;

    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, _, rt) = start_env(tmp.path(), false, 53_900).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let mut child = std::process::Command::new("/bin/cat")
        .process_group(0)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let identity = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: foreman_runtime::process_start_time_ns(pid).unwrap(),
    };
    let id = Uuid::new_v4().to_string();
    let row = lane_row(&id, 1, LaneState::Running, Uuid::new_v4());
    let base_port = rt.port_allocator().config().base_port;
    persist_test_lane_process(&h, row, identity, 0, base_port).await;
    drop(child.stdin.take());
    while foreman_runtime::process_live_start_time_ns(pid).is_ok() {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), None),
        Err(nix::errno::Errno::EPERM)
    );

    let stopped = rpc_ok(sock, "stop", json!({ "attempt_id": id, "action": "term" })).await;

    assert_eq!(stopped["new_state"], json!("exited"));
    assert_eq!(get_lane(&h, &id).await.state, LaneState::Exited);
    assert!(h.core().store.list_port_leases().await.unwrap().is_empty());
    child.wait().unwrap();
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_exit_ignores_historical_merges_and_prefers_an_open_pull() {
    let tmp = TempDir::new().unwrap();
    let (h, _, runtime, provenance) = start_env_with_provenance(tmp.path(), false, 50_820).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    let mut events = h.core().subscribe_events();
    for (issue, old_pr, next, outcome) in [
        (1, 91, None, "failed"),
        (3, 93, Some((82, "merged")), "completed"),
        (2, 92, Some((81, "open")), "exited_with_pr"),
    ] {
        put_issue(&h, ready_issue(issue, &base, &[&format!("src/{issue}.rs")])).await;
        let mut old = make_pull(old_pr, "merged", &base, vec![issue], MergeableLocal::Clean);
        old.updated_at = T0 - 1;
        put_pull(&h, old).await;
        let release = runtime.gate_next_exit();
        let id = jstr(&launch_one(sock, issue).await, "attempt_id");
        if let Some((pr, state)) = next {
            if state == "open" {
                let mut merged = make_pull(94, "merged", &base, vec![issue], MergeableLocal::Clean);
                merged.updated_at = T0;
                put_pull(&h, merged).await;
                let open_head =
                    make_pull(pr, "open", &base, vec![issue], MergeableLocal::Clean).head_sha;
                provenance.record("acme/app", pr, &open_head, &id);
            }
            for state in ["open", state] {
                record_pull(&h, pr, issue, "main", (state, T0)).await;
            }
        }
        release.send(true).unwrap();
        let event = wait_for_event(&mut events, |event| {
            matches!(event, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == id)
        }).await;
        assert!(
            matches!(
                event,
                WatchEvent::LaneExited { pr, outcome: Some(ref actual), exit: LaneExitOutcome::Exited { code }, .. }
                    if pr == next.map(|(pr, _)| pr) && actual == outcome && code != 0
            ),
            "{event:?}"
        );
        assert_eq!(get_lane(&h, &id).await.pr_number, next.map(|(pr, _)| pr));
    }
    h.shutdown().await.unwrap();
}

/// What Foreman stored about one pull request: number offset, base branch, and each state with
/// GitHub's time for it.
type PullHistory = (u64, &'static str, &'static [(&'static str, i64)]);

struct ExitCase {
    name: &'static str,
    pulls: &'static [PullHistory],
    issue_closed: bool,
    bound: bool,
    state: LaneState,
    pr: Option<u64>,
}

impl ExitCase {
    const MERGED: &[(&str, i64)] = &[("open", T0), ("merged", T0)];

    fn all() -> Vec<Self> {
        let open_issue = |name, pulls, state, pr| Self {
            name,
            pulls,
            issue_closed: false,
            bound: false,
            state,
            pr,
        };
        let (merged, exited) = (LaneState::Merged, LaneState::Exited);
        let unseen: &[PullHistory] = &[(0, "main", &[("merged", T0)])];
        let release: &[PullHistory] = &[(0, "release/1", Self::MERGED)];
        vec![
            open_issue("default", &[(0, "main", Self::MERGED)], merged, Some(0)),
            open_issue("release", release, exited, None),
            open_issue("never seen open", unseen, exited, None),
            open_issue(
                "edited after launch",
                &[(
                    0,
                    "main",
                    &[("open", T0 - 2), ("merged", T0 - 1), ("merged", T0 + 5)],
                )],
                exited,
                None,
            ),
            open_issue(
                "default behind a release merge",
                &[(0, "main", Self::MERGED), (1, "release/1", Self::MERGED)],
                merged,
                Some(0),
            ),
            open_issue(
                "default behind an open pull",
                &[(0, "main", Self::MERGED), (1, "main", &[("open", T0)])],
                merged,
                Some(0),
            ),
            open_issue("open", &[(0, "main", &[("open", T0)])], exited, Some(0)),
            Self {
                issue_closed: true,
                ..open_issue("closed issue", unseen, merged, Some(0))
            },
            Self {
                bound: true,
                ..open_issue("already bound", release, merged, Some(0))
            },
        ]
    }

    async fn store(
        &self,
        h: &ForemandDaemon,
        provenance: &InMemoryReviewerProvenance,
        id: &str,
        issue: u64,
    ) {
        let first = issue * 10;
        let base = "a".repeat(40);
        if self.bound {
            let store = &h.core().store;
            assert!(store.bind_armed_lane_pr(id, first).await.unwrap());
        }
        for (offset, base_ref, states) in self.pulls {
            let pr = first + offset;
            if states.last().is_some_and(|(state, _)| *state == "open") {
                let head =
                    make_pull(pr, "open", &base, vec![issue], MergeableLocal::Clean).head_sha;
                provenance.record("acme/app", pr, &head, id);
            }
            for (state, at) in *states {
                record_pull(h, pr, issue, base_ref, (state, *at)).await;
            }
        }
        if self.issue_closed {
            put_issue(h, make_issue("acme/app", issue, "closed")).await;
        }
    }

    async fn assert_settled(&self, h: &ForemandDaemon, id: &str, issue: u64) -> LaneRecord {
        let lane = get_lane(h, id).await;
        let expected = (self.state, self.pr.map(|offset| issue * 10 + offset));
        assert_eq!((lane.state, lane.pr_number), expected, "{}", self.name);
        let workspace = Path::new(lane.workspace_path.as_deref().unwrap());
        let kept = self.state == LaneState::Exited;
        assert_eq!(workspace.exists(), kept, "{}", self.name);
        lane
    }
}

async fn record_pull(
    h: &ForemandDaemon,
    pr: u64,
    issue: u64,
    base_ref: &str,
    (state, updated_at): (&str, i64),
) {
    let base = "a".repeat(40);
    let mut pull = make_pull(pr, state, &base, vec![issue], MergeableLocal::Clean);
    pull.updated_at = updated_at;
    let head = pull.head_sha.clone();
    let effects = PullEffects {
        base_ref: Some(base_ref.to_owned()),
        ..PullEffects::default()
    };
    let store = &h.core().store;
    store
        .upsert_pull_with_effects(pull, effects, T0)
        .await
        .unwrap();
    if state == "open" {
        let files = PrFilesUpdate {
            repo: "acme/app",
            pr_number: pr,
            head_sha: &head,
            files: vec![format!("pulls/{pr}.rs")],
            updated_at,
        };
        store.set_pr_files(files).await.unwrap();
    }
}

#[tokio::test]
async fn an_exit_or_stop_records_only_a_merge_that_settles_the_lane() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, runtime, provenance) =
        start_env_with_provenance(tmp.path(), false, 53_100).await;
    let sock = h.socket_path();
    let store = &h.core().store;
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    let mut lanes = 0;
    let cases = ExitCase::all().into_iter().map(|case| (case, false));
    let cases = cases.chain(ExitCase::all().into_iter().map(|case| (case, true)));
    for ((case, stopped), issue) in cases.zip(1..) {
        put_issue(&h, ready_issue(issue, &base, &[&format!("src/{issue}.rs")])).await;
        let mut events = h.core().subscribe_events();
        let release = (!stopped).then(|| runtime.gate_next_successful_exit());
        let launched = launch_one(sock, issue).await;
        let id = jstr(&launched, "attempt_id");
        case.store(&h, &provenance, &id, issue).await;
        if let Some(release) = release {
            release.send(true).unwrap();
            wait_for_event(&mut events, |event| {
                matches!(event, WatchEvent::LaneExited { attempt_id, .. }
                    if attempt_id.to_string() == id)
            })
            .await;
            let lifecycle = h.try_lifecycle().unwrap();
            wait_until(
                || async { lifecycle.attempt_lock_waiters(&id) == 0 },
                "the exit releases the attempt",
            )
            .await;
        } else {
            let stopped = stop_kill(sock, &id).await;
            assert_eq!(stopped["new_state"], json!(case.state), "{}", case.name);
        }
        let lane = case.assert_settled(&h, &id, issue).await;
        assert!(lane.exit_cause.is_some());
        assert!(broker.is_revoked(juuid(&launched, "capability_id")));
        assert_eq!(store.port_slot_for_attempt(&id).await.unwrap(), None);
        rpc_ok(sock, "verify", json!({"repo": "acme/app"})).await;
        case.assert_settled(&h, &id, issue).await;
        for (offset, base_ref, states) in case.pulls {
            if let [("open", _)] = states {
                let closed = ("closed", T0);
                record_pull(&h, issue * 10 + offset, issue, base_ref, closed).await;
            }
        }
        lanes += 1;
    }
    let exits = lane_watch_events(&h).await;
    let exits = exits.iter().filter(|e| e.kind_str() == "lane_exited");
    assert_eq!(exits.count(), lanes);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_records_only_a_merge_that_settles_the_lane() {
    let tmp = TempDir::new().unwrap();
    let (h, _, provenance) = start_pr_binding_daemon(tmp.path()).await;
    let workspaces = h.try_lifecycle().unwrap().workspaces_root().to_path_buf();
    let mut lanes = Vec::new();
    for (case, issue) in ExitCase::all().into_iter().zip(1..) {
        put_issue(&h, make_issue("acme/app", issue, "open")).await;
        let id = Uuid::new_v4().to_string();
        let workspace = workspaces.join(format!("issue-{issue}"));
        fs::create_dir_all(&workspace).unwrap();
        let lane = LaneRecord {
            workspace_path: Some(workspace.to_string_lossy().into_owned()),
            ..lane_row(&id, issue, LaneState::Running, Uuid::new_v4())
        };
        h.core().store.insert_lane(lane).await.unwrap();
        case.store(&h, &provenance, &id, issue).await;
        lanes.push((case, id, issue));
    }
    h.shutdown().await.unwrap();

    let (h, _, _) = start_pr_binding_daemon_with_provenance(tmp.path(), provenance).await;
    for (case, id, issue) in &lanes {
        case.assert_settled(&h, id, *issue).await;
    }
    rpc_ok(h.socket_path(), "verify", json!({"repo": "acme/app"})).await;
    for (case, id, issue) in &lanes {
        case.assert_settled(&h, id, *issue).await;
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_exit_settles_a_merge_that_rearm_bound_during_its_revocation() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, runtime) = start_env(tmp.path(), false, 53_300).await;
    let sock = h.socket_path();
    let store = &h.core().store;
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &base, &["src/a.rs"])).await;
    let mut events = h.core().subscribe_events();
    let exit = runtime.gate_next_successful_exit();
    let launched = launch_one(sock, 1).await;
    let id = jstr(&launched, "attempt_id");
    let GateControl { entered, release } = broker.gate_revoke(juuid(&launched, "capability_id"));
    exit.send(true).unwrap();
    entered.await.unwrap();
    assert!(store.bind_armed_lane_pr(&id, 51).await.unwrap());
    record_pull(&h, 51, 1, "main", ("merged", T0)).await;
    assert!(store.merged_pulls("acme/app").await.unwrap().is_empty());
    release.send(()).unwrap();

    let event = wait_for_event(&mut events, |event| event.kind_str() == "lane_exited").await;
    assert!(
        matches!(&event, WatchEvent::LaneExited { pr: Some(51), outcome: Some(outcome), .. }
            if outcome == "completed"),
        "{event:?}"
    );
    wait_until(
        || async { get_lane(&h, &id).await.state == LaneState::Merged },
        "the bound merge settles the lane",
    )
    .await;
    assert_eq!(get_lane(&h, &id).await.pr_number, Some(51));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn graceful_shutdown_preserves_live_capabilities_and_explicit_stop_terminates_before_revoking()
 {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let broker = RecordingBroker::new();
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    assert!(!cfg.stop_running_lanes_on_shutdown);
    let rt1 = GatedPosixRuntime::new(51_000, 4, Some(Arc::clone(&broker)));
    let h1 = builder(tmp.path(), cfg.clone(), Arc::clone(&broker), rt1, T0)
        .start()
        .await
        .unwrap();
    register_repo(h1.socket_path(), None, &base, CFG_YAML).await;
    put_issue(&h1, ready_issue(1, &base, &["src/a.rs"])).await;
    put_issue(&h1, ready_issue(2, &base, &["src/b.rs"])).await;
    let l0 = launch_one(h1.socket_path(), 1).await;
    let (aid, pid, cap) = (
        jstr(&l0, "attempt_id"),
        l0["pid"].as_u64().unwrap() as i32,
        juuid(&l0, "capability_id"),
    );
    let l_parked = launch_one(h1.socket_path(), 2).await;
    let parked_aid = jstr(&l_parked, "attempt_id");
    park_ok(h1.socket_path(), &parked_aid, 202).await;
    h1.shutdown().await.unwrap();
    assert!(!broker.is_revoked(cap) && unsafe { libc::kill(pid, 0) } == 0);
    let mut cfg_stop = cfg;
    cfg_stop.stop_running_lanes_on_shutdown = true;
    let rt2 = GatedPosixRuntime::new(51_000, 4, Some(Arc::clone(&broker)));
    let h2 = builder(tmp.path(), cfg_stop, Arc::clone(&broker), rt2, T0 + 50)
        .start()
        .await
        .unwrap();
    assert!(tracked(&h2).await.contains(&aid));
    h2.shutdown().await.unwrap();
    assert!(broker.is_revoked(cap));
    let log = broker.events.lock().unwrap().clone();
    let stop_pos = log
        .iter()
        .position(|e| e == &format!("stop:{pid}"))
        .unwrap();
    let rev_pos = log
        .iter()
        .position(|e| e == &format!("revoke:{cap}"))
        .unwrap();
    assert!(
        stop_pos < rev_pos,
        "must terminate before revoking: {log:?}"
    );
    let store = Store::open(tmp.path().join("control/state.db")).unwrap();
    assert_eq!(
        store.get_lane(&aid).await.unwrap().unwrap().state,
        LaneState::Exited
    );
    assert_eq!(
        store.get_lane(&parked_aid).await.unwrap().unwrap().state,
        LaneState::ParkedArmed
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn partial_shutdown_revokes_only_the_stopped_running_generation() {
    for live_survives in [false, true] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.stop_running_lanes_on_shutdown = true;
        let broker = RecordingBroker::new();
        let rt = GatedPosixRuntime::new(51_100, 2, Some(broker.clone()));
        let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        register_repo(sock, None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;

        let departing_gate = rt.gate_next_exit();
        let older = launch_one(sock, 42).await;
        let id = jstr(&older, "attempt_id");
        park_ok(sock, &id, 52).await;
        let live_gate = rt.gate_next_exit();
        let resumed = rpc_ok(sock, "resume", json!({"attempt_id":id, "reason":"manual"})).await;
        let cap = juuid(&resumed, "capability_id");
        let running = get_lane(&h, &id).await;
        assert_eq!(running.state, LaneState::Running);
        assert!(!broker.is_revoked(cap));
        broker.events.lock().unwrap().clear();
        let survivor = {
            let mut gates = rt.exit_gates.lock().unwrap();
            gates.retain(|child, _| (Some(child.pid) == running.pid) == live_survives);
            *gates.keys().next().unwrap()
        };
        let mut exit = rt.inner.watch_existing(survivor).await.unwrap();
        h.shutdown().await.unwrap();
        assert!(matches!(
            exit.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop((departing_gate, live_gate));
        exit.await.unwrap();

        let store = Store::open(&cfg.db_path).unwrap();
        let row = store.get_lane(&id).await.unwrap().unwrap();
        let leases = store.list_port_leases().await.unwrap();
        store.shutdown().await.unwrap();
        if live_survives {
            assert_eq!(row, running);
            assert_eq!(leases.len(), 1);
            assert_eq!(Some(leases[0].port_base), running.port_base);
        } else {
            assert_eq!((row.state, row.pid), (LaneState::Exited, None));
            assert!(leases.is_empty());
        }
        assert_eq!(broker.is_revoked(cap), !live_survives);
        let events = broker.events.lock().unwrap();
        let position =
            |expected: String| events.iter().position(|event| event == &expected).unwrap();
        let survivor_stop = position(format!("stop:{}", survivor.pid));
        if !live_survives {
            let live_stop = position(format!("stop:{}", running.pid.unwrap()));
            let revoked = position(format!("revoke:{cap}"));
            assert!(live_stop < revoked && revoked < survivor_stop);
        }
        assert!(!events.contains(&format!("revoke:{}", juuid(&older, "capability_id"))));
    }
}

async fn persist_test_lane_process(
    h: &ForemandDaemon,
    mut row: LaneRecord,
    identity: ProcessIdentity,
    slot: u16,
    base_port: u16,
) -> LaneRecord {
    row.pid = Some(identity.pid);
    row.start_time_ns = Some(identity.start_time_ns as i64);
    row.port_base = Some(base_port);
    let store = &h.core().store;
    store.insert_lane(row.clone()).await.unwrap();
    store
        .upsert_port_lease(foreman_store::PortLeaseRecord {
            slot,
            attempt_id: row.attempt_id.clone(),
            port_base: base_port,
            port_count: 16,
            leased_at: foreman_store::format_rfc3339_utc(T0),
        })
        .await
        .unwrap();
    row
}

async fn reattach_test_lane(
    h: &ForemandDaemon,
    rt: &GatedPosixRuntime,
    slot: u16,
) -> (
    LaneRecord,
    ProcessIdentity,
    oneshot::Sender<LaneExitOutcome>,
) {
    let identity = ProcessIdentity {
        pid: 88_020 + u32::from(slot),
        pgid: 88_020 + u32::from(slot),
        start_time_ns: 999_020 + u64::from(slot),
    };
    let config = rt.port_allocator().config();
    let row = lane_row(
        &Uuid::new_v4().to_string(),
        42 + u64::from(slot),
        LaneState::Running,
        Uuid::new_v4(),
    );
    let row = persist_test_lane_process(
        h,
        row,
        identity,
        slot,
        config.base_port + slot * config.stride,
    )
    .await;
    let (exited, exit) = oneshot::channel();
    rt.synthetic.lock().unwrap().insert(identity, Some(exit));
    assert_eq!(
        h.try_lifecycle()
            .unwrap()
            .recover_persisted_lanes()
            .await
            .unwrap(),
        1
    );
    (row, identity, exited)
}

#[tokio::test]
async fn shutdown_stops_active_lanes_concurrently_with_one_deadline() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.default_stop_grace = Duration::from_secs(10);
    cfg.stop_running_lanes_on_shutdown = true;
    let broker = RecordingBroker::new();
    let rt = GatedPosixRuntime::new(51_200, 2, None);
    let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
        .start()
        .await
        .unwrap();
    register_repo(h.socket_path(), None, &"a".repeat(40), CFG_YAML).await;
    let (first, first_process, _first_exit) = reattach_test_lane(&h, &rt, 0).await;
    let (second, second_process, _second_exit) = reattach_test_lane(&h, &rt, 1).await;
    let GateControl {
        entered: first_entered,
        release: mut first_release,
    } = rt.gate_stop(first_process);
    let GateControl {
        entered: second_entered,
        release: mut second_release,
    } = rt.gate_stop(second_process);
    let mut shutdown = tokio::spawn(h.shutdown());
    let stopping = async { tokio::try_join!(first_entered, second_entered).unwrap() };
    tokio::select! {
        result = &mut shutdown => panic!("shutdown finished before both stops began: {result:?}"),
        _ = first_release.closed() => panic!("first stop ended before both stops began"),
        _ = second_release.closed() => panic!("second stop ended before both stops began"),
        _ = stopping => {}
    }
    assert!(!first_release.is_closed() && !second_release.is_closed());
    tokio::time::pause();
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first_release.closed(), second_release.closed());
    })
    .await
    .unwrap();
    tokio::time::resume();
    shutdown.await.unwrap().unwrap();

    let store = Store::open(&cfg.db_path).unwrap();
    for row in [first, second] {
        assert_eq!(store.get_lane(&row.attempt_id).await.unwrap().unwrap(), row);
        assert!(
            !broker.is_revoked(Uuid::parse_str(row.capability_id.as_deref().unwrap()).unwrap())
        );
    }
    assert_eq!(store.list_port_leases().await.unwrap().len(), 2);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_drains_in_progress_exit_cleanup_until_its_deadline() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, rt) = start_env(tmp.path(), false, 51_250).await;
    register_repo(h.socket_path(), None, &"a".repeat(40), CFG_YAML).await;
    let (row, identity, exited) = reattach_test_lane(&h, &rt, 0).await;
    let cap = Uuid::parse_str(row.capability_id.as_deref().unwrap()).unwrap();
    let cleanup = rt.gate_stop(identity);
    let GateControl {
        entered: revoking,
        mut release,
    } = broker.gate_revoke(cap);
    exited.send(LaneExitOutcome::Exited { code: 0 }).unwrap();
    cleanup.entered.await.unwrap();

    let lifecycle = Arc::clone(h.try_lifecycle().unwrap());
    let mut shutdown = Box::pin(async move { lifecycle.shutdown().await });
    tokio::select! {
        biased;
        result = &mut shutdown => panic!("shutdown finished before PGID cleanup: {result:?}"),
        () = std::future::ready(()) => {}
    }
    cleanup.release.send(()).unwrap();
    tokio::select! {
        result = &mut shutdown => panic!("shutdown skipped exit settlement: {result:?}"),
        result = revoking => result.unwrap(),
    }

    tokio::time::pause();
    let shutdown = tokio::spawn(shutdown);
    tokio::time::timeout(Duration::from_millis(10_001), release.closed())
        .await
        .unwrap();
    tokio::time::resume();
    shutdown.await.unwrap().unwrap();
    assert_eq!(get_lane(&h, &row.attempt_id).await, row);
    assert!(!broker.is_revoked(cap));
    assert_eq!(h.core().store.list_port_leases().await.unwrap().len(), 1);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn mirror_auth_is_host_scoped_https_only_and_rpc_rejects_invalid_wire_params() {
    let tmp = TempDir::new().unwrap();
    let (origin, sha) = create_bare_origin();
    let (h, _, _) = start_env(tmp.path(), true, 51_200).await;
    let sock = h.socket_path();

    for bad_url in [
        "http://github.com/acme/app.git",
        "http://127.0.0.1:8080/repo.git",
        "https://user:pass@github.com/acme/app.git",
        "https://127.0.0.1/acme/app.git",
        "https://10.0.0.1/acme/app.git",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/acme/app.git",
        "https://localhost/acme/app.git",
        "https://github.com\"/acme/app.git",
        "https://github.com\\evil/acme/app.git",
    ] {
        let r = rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "checkout_path": bad_url, "default_sha": sha, "config_yaml": CFG_YAML }),
        )
        .await;
        assert_eq!(
            r.error().map(|e| e.code.as_str()),
            Some(ERR_INVALID_PARAMS),
            "expected rejection for {bad_url}"
        );
    }
    register_repo(
        sock,
        Some("https://github.com/acme/app.git"),
        &sha,
        CFG_YAML,
    )
    .await;

    let slug = RepoSlug::parse("acme/app").unwrap();
    let provider = ControlPlaneTokenProvider::static_token(SecretString::from("ghp_secret_test"));
    for (url, expect_some) in [
        ("https://github.com/acme/app.git", true),
        ("https://GITHUB.COM/acme/app.git", true),
        ("http://github.com/acme/app.git", false),
        ("https://evil.example/acme/app.git", false),
        ("https://user@github.com/acme/app.git", false),
        ("https://127.0.0.1/acme/app.git", false),
    ] {
        assert_eq!(
            provider.http_auth_for(&slug, url).await.unwrap().is_some(),
            expect_some,
            "mirror auth mismatch for {url}"
        );
    }
    assert!(!format!("{provider:?}").contains("ghp_secret_test"));

    for (op, params) in [
        (
            "lane.park_armed",
            json!({ "attempt_id": "a", "pr_number": 1, "extra_field": true }),
        ),
        (
            "resume",
            json!({ "attempt_id": "a", "reason": "manual", "extra_field": 1 }),
        ),
        ("stop", json!({ "attempt_id": "a", "bogus": "x" })),
        (
            "stop",
            json!({ "attempt_id": "a", "repo": "acme/app", "issue": 1 }),
        ),
        ("stop", json!({ "attempt_id": "a", "grace_ms": 3_600_001 })),
        (
            "launch",
            json!({ "repo": "acme/app", "issues": [1], "route": "   " }),
        ),
    ] {
        let r = rpc(sock, op, params.clone()).await;
        assert_eq!(
            r.error().map(|e| e.code.as_str()),
            Some(ERR_INVALID_PARAMS),
            "{op}({params}) should fail with INVALID_PARAMS, got {r:?}"
        );
    }

    register_repo(sock, Some(origin.origin_url()), &sha, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &sha, &["src/a.rs"])).await;
    let l0 = launch_one(sock, 1).await;
    let cfg_txt = fs::read_to_string(tmp.path().join("git/mirrors/acme/app.git/config")).unwrap();
    assert!(!cfg_txt.contains("Authorization"));
    stop_kill(sock, &jstr(&l0, "attempt_id")).await;
    h.shutdown().await.unwrap();
}

struct LaneSim {
    calls: Mutex<Vec<(String, Vec<String>, String)>>,
    hidden: Mutex<Vec<PathBuf>>,
}
fn set_modes(dirs: &[PathBuf], mode: u32) {
    for dir in dirs {
        let _ = fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(mode));
    }
}
impl LaneSim {
    fn set_mode(&self, mode: u32) {
        set_modes(&self.hidden.lock().unwrap(), mode);
    }
    fn exec(
        &self,
        prog: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> ForemandResult<CommandOutput> {
        let input = stdin.map(String::from_utf8_lossy).unwrap_or_default();
        self.calls
            .lock()
            .unwrap()
            .push((prog.to_owned(), args.to_vec(), input.into_owned()));
        if prog != foreman_runtime::SUDO_BIN_PATH {
            return OsCommandRunner::default().run("/usr/bin/true", &[]);
        }
        let tail = &args[args.iter().position(|a| a == "--").unwrap() + 1..];
        let hidden = self.hidden.lock().unwrap();
        set_modes(&hidden, 0o700);
        let out = match stdin {
            Some(input) => OsCommandRunner::default().run_with_stdin(&tail[0], &tail[1..], input),
            None => OsCommandRunner::default().run(&tail[0], &tail[1..]),
        };
        set_modes(&hidden, 0o000);
        out
    }
}
impl Drop for LaneSim {
    fn drop(&mut self) {
        self.set_mode(0o700);
    }
}
impl CommandRunner for LaneSim {
    fn run(&self, prog: &str, args: &[String]) -> ForemandResult<CommandOutput> {
        self.exec(prog, args, None)
    }
    fn run_with_stdin(
        &self,
        prog: &str,
        args: &[String],
        stdin: &[u8],
    ) -> ForemandResult<CommandOutput> {
        self.exec(prog, args, Some(stdin))
    }
}

#[tokio::test]
async fn restricted_resume_checks_and_creates_workspaces_as_the_lane_user() {
    use WorkspaceProvisioningMode::{EmptyDirForTests, GitCow};
    use std::os::unix::fs::PermissionsExt;

    for (mode, exists) in [(GitCow, true), (GitCow, false), (EmptyDirForTests, false)] {
        let tmp = TempDir::new().unwrap();
        let sim = Arc::new(LaneSim {
            calls: Mutex::default(),
            hidden: Mutex::default(),
        });
        let mut cfg = test_cfg(tmp.path(), mode);
        cfg.lane_identity = LaneIdentityPolicy::RestrictedUsers {
            primary_user: "nobody".into(),
            routed_user: "nobody".into(),
            signal_authority: SudoSignalAuthority::default(),
            wrapper_path: None,
        };
        let mut rt = GatedPosixRuntime::new(51_400, 4, None);
        Arc::get_mut(&mut rt).unwrap().lane_sim = Some(sim.clone());
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
            .with_workspace_access(Arc::new(OsWorkspaceAccessPreparer::with_runner_for_tests(
                sim.clone(),
                None,
            )))
            .with_workspace_deleter(Arc::new(OsRestrictedWorkspaceDeleter::with_runner(
                sim.clone(),
            )))
            .start()
            .await
            .unwrap();
        h.try_lifecycle().unwrap().drain_reclaimer().await.unwrap();
        let sock = h.socket_path();
        let sha = "a".repeat(40);
        register_repo(sock, None, &sha, CFG_YAML).await;
        put_issue(&h, ready_issue(11, &sha, &["src/a.rs"])).await;
        let id = Uuid::new_v4().to_string();
        let root = h.try_lifecycle().unwrap().workspaces_root().join("primary");
        let ws = root.join(format!("acme/app/issue-11-{id}"));
        fs::create_dir(&root).unwrap();
        if exists {
            fs::create_dir_all(ws.join(".git")).unwrap();
        }
        let mut lane = lane_row(&id, 11, LaneState::Exited, Uuid::new_v4());
        lane.workspace_path = Some(ws.display().to_string());
        h.core().store.insert_lane(lane).await.unwrap();
        sim.hidden.lock().unwrap().push(root);
        sim.set_mode(0o000);
        let result = rpc(
            sock,
            "resume",
            json!({"attempt_id": id, "reason": "manual"}),
        )
        .await;
        sim.set_mode(0o700);
        if mode == GitCow && !exists {
            assert!(
                result.error().unwrap().message.contains("no longer exists"),
                "{result:?}"
            );
            assert!(!ws.exists());
        } else {
            assert!(result.error().is_none(), "{result:?}");
            assert_eq!(get_lane(&h, &id).await.state, LaneState::Running);
            stop_kill(sock, &id).await;
            h.try_lifecycle().unwrap().drain_reclaimer().await.unwrap();
            sim.set_mode(0o700);
            if exists {
                assert!(ws.join(".git").is_dir());
            } else {
                assert_eq!(
                    fs::metadata(&ws).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        h.shutdown().await.unwrap();
    }
}

type EditRequest = fn(&mut Value);
type EditReply = fn(&Value, &mut CommandOutput);

#[derive(Default)]
struct LaneCommands {
    ops: Mutex<Vec<String>>,
    edit_request: Mutex<Option<EditRequest>>,
    edit_reply: Mutex<Option<EditReply>>,
}
impl LaneCommands {
    fn exec(
        &self,
        prog: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> ForemandResult<CommandOutput> {
        if prog != foreman_runtime::SUDO_BIN_PATH {
            return OsCommandRunner::default().run("/usr/bin/true", &[]);
        }
        let op = args[args.iter().position(|arg| arg == "workspace-op").unwrap() + 1].clone();
        let (prog, args) = (&args[4], &args[5..]);
        let Some(stdin) = stdin.filter(|_| op.starts_with("prepare-")) else {
            self.ops.lock().unwrap().push(op);
            return match stdin {
                Some(stdin) => OsCommandRunner::default().run_with_stdin(prog, args, stdin),
                None => OsCommandRunner::default().run(prog, args),
            };
        };
        self.ops.lock().unwrap().push(op);
        let mut request = serde_json::from_slice(stdin)?;
        if let Some(edit) = *self.edit_request.lock().unwrap() {
            edit(&mut request);
        }
        let stdin = serde_json::to_vec(&request)?;
        let mut out = OsCommandRunner::default().run_with_stdin(prog, args, &stdin)?;
        if let Some(edit) = *self.edit_reply.lock().unwrap() {
            edit(&request, &mut out);
        }
        Ok(out)
    }
    fn take_ops(&self) -> Vec<String> {
        std::mem::take(&mut *self.ops.lock().unwrap())
    }
}
impl CommandRunner for LaneCommands {
    fn run(&self, prog: &str, args: &[String]) -> ForemandResult<CommandOutput> {
        self.exec(prog, args, None)
    }
    fn run_with_stdin(
        &self,
        prog: &str,
        args: &[String],
        stdin: &[u8],
    ) -> ForemandResult<CommandOutput> {
        self.exec(prog, args, Some(stdin))
    }
}

struct RestrictedDaemon {
    h: ForemandDaemon,
    lanes: Arc<LaneCommands>,
    rt: Arc<GatedPosixRuntime>,
    broker: Arc<RecordingBroker>,
    account_root: PathBuf,
    _origin: Arc<(TestGitRepo, String)>,
}
impl RestrictedDaemon {
    async fn start(dir: &Path, port: u16) -> Self {
        Self::start_with_origin(dir, port, Arc::new(create_bare_origin())).await
    }

    async fn start_with_origin(dir: &Path, port: u16, origin: Arc<(TestGitRepo, String)>) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let (repo, sha) = &*origin;
        let mut cfg = test_cfg(dir, WorkspaceProvisioningMode::GitCow);
        cfg.default_lane_program = None;
        cfg.default_lane_args.clear();
        cfg.lane_identity = LaneIdentityPolicy::RestrictedUsers {
            primary_user: "nobody".into(),
            routed_user: "nobody".into(),
            signal_authority: SudoSignalAuthority::default(),
            wrapper_path: None,
        };
        let script = dir.join("fake-claude");
        fs::write(&script, "#!/bin/sh\nexec sleep 300\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        cfg.harness_commands
            .insert(foreman_protocol::HarnessKind::Claude, script);
        write_roles_file(
            &cfg.roles_file_path,
            json!({"implementer":{"model":"sonnet","effort":"high"}}),
        );
        let lanes = Arc::new(LaneCommands::default());
        let mut rt = GatedPosixRuntime::new(port, 4, None);
        Arc::get_mut(&mut rt).unwrap().lane_sim = Some(Arc::new(LaneSim {
            calls: Mutex::default(),
            hidden: Mutex::default(),
        }));
        let access = OsWorkspaceAccessPreparer::with_runner_for_tests(lanes.clone(), None)
            .with_lane_home_for_tests(dir.canonicalize().unwrap());
        let broker = RecordingBroker::new();
        let h = builder(dir, cfg, broker.clone(), rt.clone(), T0)
            .with_workspace_access(Arc::new(access))
            .with_workspace_deleter(Arc::new(OsRestrictedWorkspaceDeleter::with_runner(
                lanes.clone(),
            )))
            .start()
            .await
            .unwrap();
        let account_root = h.try_lifecycle().unwrap().workspaces_root().join("primary");
        fs::create_dir(&account_root).unwrap();
        fs::set_permissions(&account_root, fs::Permissions::from_mode(0o700)).unwrap();
        register_repo(h.socket_path(), Some(repo.origin_url()), sha, CFG_YAML).await;
        for issue in 1..=3 {
            put_issue(&h, ready_issue(issue, sha, &[&format!("src/{issue}.rs")])).await;
        }
        let this = Self {
            h,
            lanes,
            rt,
            broker,
            account_root,
            _origin: origin,
        };
        this.settle().await;
        this
    }

    async fn settle(&self) {
        let lifecycle = self.h.try_lifecycle().unwrap();
        lifecycle.drain_reclaimer().await.unwrap();
        self.lanes.take_ops();
        self.rt.captured_specs.lock().unwrap().clear();
    }

    async fn call(&self, op: &str, params: Value) -> Result<Value, String> {
        let response = rpc(self.h.socket_path(), op, params.clone()).await;
        match response.error() {
            Some(error) => Err(error.message.clone()),
            None => Ok(response.result().unwrap().clone()),
        }
    }

    async fn launch(&self, issues: &[u64]) -> Result<Value, String> {
        let request = json!({"repo": "acme/app", "issues": issues, "route": "claude"});
        self.call("launch", request).await
    }

    async fn resume(&self, id: &str) -> Result<Value, String> {
        self.call("resume", json!({"attempt_id": id, "reason": "manual"}))
            .await
    }

    fn sudo_calls(&self) -> (Vec<String>, usize) {
        let specs = self.rt.captured_specs.lock().unwrap();
        let spawns = specs
            .iter()
            .filter(|spec| matches!(spec.privilege, PrivilegeStrategy::SudoOnce { .. }))
            .count();
        (self.lanes.take_ops(), spawns)
    }

    async fn leftovers(&self) -> Vec<PathBuf> {
        let lifecycle = self.h.try_lifecycle().unwrap();
        lifecycle.drain_reclaimer().await.unwrap();
        ["", "acme/app", ".trash"]
            .into_iter()
            .flat_map(|dir| {
                fs::read_dir(self.account_root.join(dir))
                    .into_iter()
                    .flatten()
            })
            .map(|entry| entry.unwrap().path())
            .filter(|path| !path.ends_with("acme") && !path.ends_with(".trash"))
            .collect()
    }

    async fn lane_of(&self, issue: u64) -> LaneRecord {
        let lanes = self.h.core().store.list_lanes_for_repo("acme/app").await;
        lanes
            .unwrap()
            .into_iter()
            .rfind(|lane| lane.issue == issue)
            .unwrap()
    }
}

#[tokio::test]
async fn restricted_starts_use_one_sudo_to_prepare_an_account_and_one_to_spawn_each_lane() {
    for (issues, op) in [(&[1][..], "prepare-launch"), (&[1, 2, 3], "prepare-batch")] {
        let tmp = TempDir::new().unwrap();
        let daemon = RestrictedDaemon::start(tmp.path(), 52_700).await;
        let launched = daemon.launch(issues).await.unwrap();
        assert_eq!(daemon.sudo_calls(), (vec![op.to_owned()], issues.len()));
        for spec in daemon.rt.captured_specs.lock().unwrap().iter() {
            let tmpdir = Path::new(&spec.env_allowlist["TMPDIR"]);
            assert_eq!(tmpdir.parent(), Some(daemon.account_root.as_path()));
            assert!(tmpdir.join("pair-launcher.json").is_file());
            assert!(spec.workspace_path.join("README.md").is_file());
        }

        let id = jstr(&launched["launched"][0], "attempt_id");
        stop_kill(daemon.h.socket_path(), &id).await;
        daemon.settle().await;
        daemon.resume(&id).await.unwrap();
        assert_eq!(daemon.sudo_calls(), (vec!["prepare-resume".to_owned()], 1));
        daemon.h.shutdown().await.unwrap();
    }
}

fn require_route_key(files: &mut Value) {
    files["launcher"]["credential_keys"] = json!(["OPENROUTER_API_KEY"]);
    files["launcher"]["credential_mode"] = json!("required");
}

fn truncate_reply(_: &Value, out: &mut CommandOutput) {
    out.stdout.truncate(out.stdout.len() / 2);
}

fn fail_exit(_: &Value, out: &mut CommandOutput) {
    out.success = false;
    out.exit_code = Some(2);
}

fn batch_lane(batch: &mut Value, issue: u64) -> &mut Value {
    let workspace = format!("/issue-{issue}-");
    let mut lanes = batch.as_array_mut().unwrap().iter_mut();
    lanes
        .find(|entry| {
            let path = entry["lane"]["workspace"].as_str().unwrap();
            path.contains(&workspace)
        })
        .unwrap()
}

fn append_reply(out: &mut CommandOutput, id: &Value, lane: Value) {
    let mut replies: Vec<Value> = serde_json::from_str(&out.stdout).unwrap();
    replies.push(json!({"id": id, "lane": lane}));
    out.stdout = json!(replies).to_string();
}

fn repeat_issue_1(request: &Value, out: &mut CommandOutput, kind: &str) {
    let id = batch_lane(&mut request.clone(), 1)["id"].clone();
    let failed = json!({"status": "failed", "stage": "workspace", "kind": kind, "message": "late"});
    append_reply(out, &id, failed);
}

fn repeat_issue_2(request: &Value, out: &mut CommandOutput) {
    let id = batch_lane(&mut request.clone(), 2)["id"].clone();
    let replies: Vec<Value> = serde_json::from_str(&out.stdout).unwrap();
    let reply = replies.iter().find(|reply| reply["id"] == id).unwrap();
    append_reply(out, &id, reply["lane"].clone());
}

fn occupy_issue_2(batch: &mut Value) {
    let workspace = PathBuf::from(jstr(&batch_lane(batch, 2)["lane"], "workspace"));
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("keep"), b"earlier work").unwrap();
}

#[tokio::test]
async fn a_restricted_batch_failure_leaves_no_lane_files_and_reports_the_failed_lanes() {
    const PROVISION: &str = "workspace_provision_failed";
    #[derive(Default)]
    struct Fault {
        request: Option<EditRequest>,
        reply: Option<EditReply>,
        mark_spawn: bool,
        occupied: bool,
    }
    let bad_request = |edit| Fault {
        request: Some(edit),
        ..Fault::default()
    };
    let bad_reply = |edit| Fault {
        reply: Some(edit),
        ..Fault::default()
    };
    let occupied = |edit| Fault {
        occupied: true,
        reply: Some(edit),
        ..bad_request(occupy_issue_2)
    };
    let mark_spawn = Fault {
        mark_spawn: true,
        ..Fault::default()
    };
    let missing_key: EditRequest =
        |batch| require_route_key(&mut batch_lane(batch, 2)["lane"]["files"]);
    let repeat_other: EditReply = |request, out| repeat_issue_1(request, out, "other");
    let repeat_occupied: EditReply = |request, out| repeat_issue_1(request, out, "already_exists");
    let unexpected_lane: EditReply = |_, out| {
        let ready = json!({"status": "ready", "tmpdir": null, "launcher_path": null});
        append_reply(out, &json!(Uuid::new_v4()), ready);
    };
    let whole_reply_twice: EditReply = |_, out| out.stdout = out.stdout.repeat(2);
    let cases: [(Fault, &str, &[u64], &[u64]); 11] = [
        (bad_request(missing_key), "spawn_failed", &[2], &[1, 3]),
        (mark_spawn, "spawn_failed", &[1, 2, 3], &[]),
        (bad_reply(truncate_reply), PROVISION, &[1, 2, 3], &[]),
        (bad_reply(fail_exit), PROVISION, &[1, 2, 3], &[]),
        (bad_reply(unexpected_lane), PROVISION, &[1, 2, 3], &[]),
        (bad_reply(repeat_other), PROVISION, &[1], &[2, 3]),
        (bad_reply(repeat_occupied), PROVISION, &[1], &[2, 3]),
        (occupied(fail_exit), PROVISION, &[1, 2, 3], &[]),
        (occupied(repeat_occupied), PROVISION, &[1, 2], &[3]),
        (occupied(whole_reply_twice), PROVISION, &[1, 2, 3], &[]),
        (occupied(repeat_issue_2), PROVISION, &[2], &[1, 3]),
    ];
    let origin = Arc::new(create_bare_origin());
    for (fault, stage, failed, started) in cases {
        let tmp = TempDir::new().unwrap();
        let daemon = RestrictedDaemon::start_with_origin(tmp.path(), 52_720, origin.clone()).await;
        *daemon.lanes.edit_request.lock().unwrap() = fault.request;
        *daemon.lanes.edit_reply.lock().unwrap() = fault.reply;
        if fault.mark_spawn {
            set_store_fault(&daemon.h, true, StartFault::MarkSpawn).await;
        }
        let mut events = daemon.h.core().subscribe_events();
        let error = daemon.launch(&[1, 2, 3]).await.unwrap_err();
        let mut ran = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let WatchEvent::LaneStarted { issue, .. } = event.event {
                ran.push(issue);
            }
        }
        ran.sort_unstable();
        assert_eq!(ran, started, "{error}");
        assert_eq!(daemon.sudo_calls().1, started.len(), "{error}");
        for issue in 1..=3 {
            let lane = daemon.lane_of(issue).await;
            let cause = lane.exit_cause.as_deref().unwrap_or_default();
            assert_eq!(
                error.contains(&format!("issue #{issue} ")),
                failed.contains(&issue)
            );
            assert_eq!(
                lane.retired_without_process(),
                failed.contains(&issue),
                "{cause}"
            );
            assert_eq!(cause.starts_with(stage), failed.contains(&issue), "{cause}");
            if started.contains(&issue) {
                assert_eq!((lane.state, lane.pid), (LaneState::Exited, None));
            }
        }
        let mut left = daemon.leftovers().await;
        if fault.occupied {
            let occupied = left.pop().unwrap();
            assert_eq!(fs::read(occupied.join("keep")).unwrap(), b"earlier work");
        }
        assert_eq!(left, Vec::<PathBuf>::new(), "{error}");
        assert!(tracked(&daemon.h).await.is_empty());
        daemon.h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_failed_restricted_resume_keeps_the_workspace_and_reclaims_its_new_tmpdir() {
    let tmp = TempDir::new().unwrap();
    let daemon = RestrictedDaemon::start(tmp.path(), 52_740).await;
    let launched = daemon.launch(&[1]).await.unwrap();
    let id = jstr(&launched["launched"][0], "attempt_id");
    let workspace = PathBuf::from(jstr(&launched["launched"][0], "workspace_path"));
    fs::write(workspace.join("draft"), b"lane work").unwrap();
    stop_kill(daemon.h.socket_path(), &id).await;
    daemon.settle().await;

    for tag in [
        "resume_spawn_failed",
        "workspace_prepare_failed",
        "capability_mint_failed",
    ] {
        match tag {
            "resume_spawn_failed" => {
                *daemon.lanes.edit_request.lock().unwrap() =
                    Some(|request| require_route_key(&mut request["files"]));
            }
            "workspace_prepare_failed" => {
                *daemon.lanes.edit_reply.lock().unwrap() = Some(truncate_reply);
            }
            _ => daemon.broker.fail_mint.store(true, Ordering::SeqCst),
        }
        let error = daemon.resume(&id).await.unwrap_err();
        *daemon.lanes.edit_request.lock().unwrap() = None;
        *daemon.lanes.edit_reply.lock().unwrap() = None;
        let lane = get_lane(&daemon.h, &id).await;
        let cause = lane.exit_cause.unwrap();
        assert_eq!(lane.state, LaneState::Exited);
        assert!(cause.starts_with(tag), "{tag}: {cause} ({error})");
        let left = daemon.leftovers().await;
        assert_eq!(left, std::slice::from_ref(&workspace), "{tag}");
        assert_eq!(fs::read(workspace.join("draft")).unwrap(), b"lane work");
        assert!(daemon.rt.captured_specs.lock().unwrap().is_empty());
    }
    daemon.broker.fail_mint.store(false, Ordering::SeqCst);
    daemon.resume(&id).await.unwrap();
    daemon.h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restricted_lane_stopped_before_spawn_reclaims_its_prepared_files() {
    let tmp = TempDir::new().unwrap();
    let daemon = RestrictedDaemon::start(tmp.path(), 52_760).await;
    let GateControl { entered, release } = daemon.broker.gate_mint(1);
    let (launched, ()) = tokio::join!(daemon.launch(&[1]), async {
        entered.await.unwrap();
        let stop = json!({"repo": "acme/app", "issue": 1, "action": "kill"});
        daemon.call("stop", stop).await.unwrap();
        release.send(()).unwrap();
    });
    assert!(launched.is_err());
    assert_eq!(daemon.sudo_calls().1, 0);
    assert!(daemon.lane_of(1).await.retired_without_process());
    assert_eq!(daemon.leftovers().await, Vec::<PathBuf>::new());
    daemon.h.shutdown().await.unwrap();
}

const PR_BINDING_WEBHOOK_SECRET: &str = "lane-pr-binding-test";

async fn start_pr_binding_daemon(
    root: &Path,
) -> (
    ForemandDaemon,
    Arc<RecordingBroker>,
    Arc<InMemoryReviewerProvenance>,
) {
    start_pr_binding_daemon_with_provenance(root, Arc::new(InMemoryReviewerProvenance::new())).await
}

async fn start_pr_binding_daemon_with_provenance(
    root: &Path,
    provenance: Arc<InMemoryReviewerProvenance>,
) -> (
    ForemandDaemon,
    Arc<RecordingBroker>,
    Arc<InMemoryReviewerProvenance>,
) {
    let broker = RecordingBroker::new();
    let mut cfg = test_cfg(root, WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.webhook.secret = Some(SecretString::from(PR_BINDING_WEBHOOK_SECRET));
    let h = builder(
        root,
        cfg,
        broker.clone(),
        GatedPosixRuntime::new(51_400, 4, None),
        T0,
    )
    .with_reviewer_provenance(provenance.clone())
    .start()
    .await
    .unwrap();
    register_repo(h.socket_path(), None, &"a".repeat(40), CFG_YAML).await;
    (h, broker, provenance)
}

async fn ingest_linked_pull(h: &ForemandDaemon, action: &str, pr: u64, issue: u64) {
    let webhook = WhClient::new(h.webhook_addr().unwrap(), Some(PR_BINDING_WEBHOOK_SECRET));
    let payload = json!({
        "action": action,
        "repository": { "full_name": "acme/app" },
        "pull_request": {
            "number": pr, "state": "open", "body": format!("Closes #{issue}"),
            "updated_at": format_rfc3339_utc(T0 + 20),
            "head": { "sha": "b".repeat(40), "ref": format!("fix/{issue}-synthetic") },
            "base": { "sha": "a".repeat(40), "ref": "release/1" }
        }
    });
    webhook
        .ok("pull_request", &format!("{action}-{pr}"), payload)
        .await;
}

#[tokio::test]
async fn pull_ingest_binds_a_lane_when_its_concurrent_exit_has_no_pr() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, provenance) = start_pr_binding_daemon(tmp.path()).await;
    let store = &h.core().store;
    let id = Uuid::new_v4().to_string();
    let cap = Uuid::new_v4();
    provenance.record("acme/app", 51, &"b".repeat(40), &id);
    store
        .insert_lane(lane_row(&id, 41, LaneState::Running, cap))
        .await
        .unwrap();

    {
        let GateControl { entered, release } = broker.gate_revoke(cap);
        let mut stop = std::pin::pin!(stop_kill(h.socket_path(), &id));
        tokio::select! {
            entered = entered => entered.unwrap(),
            result = &mut stop => panic!("stop settled before revocation: {result}"),
        }

        let lifecycle = h.try_lifecycle().unwrap();
        let mut ingest = std::pin::pin!(ingest_linked_pull(&h, "opened", 51, 41));
        let delivered = tokio::select! {
            () = &mut ingest => true,
            () = async {
                while lifecycle.attempt_lock_waiters(&id) < 2 {
                    tokio::task::yield_now().await;
                }
            } => false,
        };
        store
            .transition_lane(
                &id,
                LaneTransition::Exited {
                    exit_cause: None,
                    ended_at: T0,
                    pr_number: None,
                },
            )
            .await
            .unwrap();
        release.send(()).unwrap();
        assert_eq!(stop.await["new_state"], "exited");
        if !delivered {
            ingest.await;
        }
    }

    assert_eq!(get_lane(&h, &id).await.pr_number, Some(51));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_merge_delivered_during_an_exit_settles_the_lane_once() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, _provenance) = start_pr_binding_daemon(tmp.path()).await;
    let store = &h.core().store;
    let id = Uuid::new_v4().to_string();
    let cap = Uuid::new_v4();
    put_issue(&h, make_issue("acme/app", 41, "open")).await;
    store
        .insert_lane(lane_row(&id, 41, LaneState::Running, cap))
        .await
        .unwrap();
    let webhook = WhClient::new(h.webhook_addr().unwrap(), Some(PR_BINDING_WEBHOOK_SECRET));
    let pull = |action: &str, merged: bool| {
        json!({
            "action": action,
            "repository": { "full_name": "acme/app" },
            "pull_request": {
                "number": 51, "state": if merged { "closed" } else { "open" }, "merged": merged,
                "body": "Closes #41", "updated_at": format_rfc3339_utc(T0 + 20),
                "head": { "sha": "b".repeat(40), "ref": "fix/41-synthetic" },
                "base": { "sha": "a".repeat(40), "ref": "main" }
            }
        })
    };
    webhook
        .ok("pull_request", "opened", pull("opened", false))
        .await;

    let GateControl { entered, release } = broker.gate_revoke(cap);
    let lifecycle = h.try_lifecycle().unwrap();
    let (stopped, delivered, ()) = tokio::join!(
        stop_kill(h.socket_path(), &id),
        async {
            entered.await.unwrap();
            webhook
                .ok("pull_request", "merged", pull("closed", true))
                .await
        },
        async {
            wait_until(
                || async { lifecycle.attempt_lock_waiters(&id) >= 2 },
                "the merge waits for the exit",
            )
            .await;
            release.send(()).unwrap();
        }
    );
    assert_eq!(stopped["new_state"], "merged");
    assert_eq!(delivered["detail"]["merged"], true);
    let lane = get_lane(&h, &id).await;
    assert_eq!((lane.state, lane.pr_number), (LaneState::Merged, Some(51)));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn verify_preserves_a_lane_newly_bound_to_a_reopened_pull() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, provenance) = start_pr_binding_daemon(tmp.path()).await;
    let store = &h.core().store;
    let base = "a".repeat(40);
    let cap = Uuid::new_v4();
    let blocking = Uuid::new_v4().to_string();
    let id = Uuid::new_v4().to_string();
    provenance.record("acme/app", 52, &"b".repeat(40), &id);
    let ws = h
        .try_lifecycle()
        .unwrap()
        .workspaces_root()
        .join("issue-42");
    fs::create_dir_all(&ws).unwrap();
    store
        .insert_lane(LaneRecord {
            pr_number: Some(51),
            ..lane_row(&blocking, 41, LaneState::ParkedArmed, cap)
        })
        .await
        .unwrap();
    store
        .insert_lane(LaneRecord {
            workspace_path: Some(ws.to_string_lossy().into_owned()),
            ..lane_row(&id, 42, LaneState::Exited, Uuid::new_v4())
        })
        .await
        .unwrap();
    put_issue(&h, make_issue("acme/app", 42, "open")).await;
    put_pull(
        &h,
        make_pull(51, "merged", &base, vec![41], MergeableLocal::Clean),
    )
    .await;
    put_pull(
        &h,
        make_pull(52, "closed", &base, vec![42], MergeableLocal::Clean),
    )
    .await;

    let verified = {
        let GateControl { entered, release } = broker.gate_revoke(cap);
        let mut verify = std::pin::pin!(rpc_ok(
            h.socket_path(),
            "verify",
            json!({"repo": "acme/app"})
        ));
        tokio::select! {
            entered = entered => entered.unwrap(),
            result = &mut verify => panic!("verify finished before revocation: {result}"),
        }
        ingest_linked_pull(&h, "reopened", 52, 42).await;
        assert_eq!(get_lane(&h, &id).await.pr_number, Some(52));
        release.send(()).unwrap();
        verify.await
    };
    assert_eq!(verified["verified"].as_array().unwrap().len(), 1);
    let lane = get_lane(&h, &id).await;
    assert_eq!((lane.state, lane.pr_number), (LaneState::Exited, Some(52)));
    assert!(ws.exists());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn verify_reconciles_unbound_lanes_on_closed_issues() {
    let tmp = TempDir::new().unwrap();
    let (h, _, _) = start_env(tmp.path(), false, 51_400).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    let lifecycle = h.try_lifecycle().unwrap();
    let store = &h.core().store;
    let mut cases = Vec::new();
    for (issue, issue_state, state, pr, expected_state, expected_pr) in [
        (
            21,
            "closed",
            LaneState::Exited,
            None,
            LaneState::Merged,
            Some(210),
        ),
        (
            22,
            "closed",
            LaneState::Exited,
            None,
            LaneState::Retired,
            None,
        ),
        (
            23,
            "closed",
            LaneState::Exited,
            None,
            LaneState::Exited,
            None,
        ),
        (24, "open", LaneState::Exited, None, LaneState::Exited, None),
        (
            25,
            "closed",
            LaneState::Running,
            None,
            LaneState::Merged,
            Some(250),
        ),
        (
            26,
            "closed",
            LaneState::Starting,
            None,
            LaneState::Starting,
            None,
        ),
        (
            27,
            "closed",
            LaneState::Exited,
            Some(270),
            LaneState::Exited,
            Some(270),
        ),
    ] {
        put_issue(&h, make_issue("acme/app", issue, issue_state)).await;
        let id = Uuid::new_v4().to_string();
        let ws = lifecycle.workspaces_root().join(format!("issue-{issue}"));
        fs::create_dir_all(&ws).unwrap();
        let mut lane = lane_row(&id, issue, state, Uuid::new_v4());
        lane.pr_number = pr;
        lane.workspace_path = Some(ws.to_string_lossy().into_owned());
        store.insert_lane(lane).await.unwrap();
        cases.push((issue, id, ws, state, pr, expected_state, expected_pr));
    }
    for (issue, pr, state, updated_at) in [
        (21, 209, "merged", T0 + 1),
        (21, 210, "merged", T0),
        (21, 211, "merged", T0 - 1),
        (23, 230, "open", T0),
        (23, 231, "merged", T0 - 1),
        (24, 240, "merged", T0),
        (25, 250, "merged", T0),
        (26, 260, "merged", T0),
        (27, 270, "open", T0),
        (27, 271, "merged", T0),
    ] {
        let mut pull = make_pull(pr, state, &base, vec![issue], MergeableLocal::Clean);
        pull.updated_at = updated_at;
        put_pull(&h, pull).await;
    }
    let merged_attempt = &cases[0].1;
    store
        .upsert_port_lease(PortLeaseRecord {
            slot: 0,
            attempt_id: merged_attempt.clone(),
            port_base: 51_400,
            port_count: 4,
            leased_at: foreman_store::format_rfc3339_utc(T0),
        })
        .await
        .unwrap();
    for issue in [21, 22] {
        let result = rpc_ok(
            sock,
            "plan",
            json!({
                "repo": "acme/app", "goal": {"version": 1, "select": {"issue": issue}},
            }),
        )
        .await;
        assert_eq!(
            result["plan"]["goal"]["remaining"][0]["state"],
            "verification"
        );
    }
    let expected = vec![
        (21, json!("merged"), json!(210), json!(true)),
        (22, json!("retired"), Value::Null, json!(true)),
        (25, json!("merged"), json!(250), json!(true)),
    ];
    for dry_run in [true, false] {
        let result = rpc_ok(
            sock,
            "verify",
            json!({"repo": "acme/app", "dry_run": dry_run}),
        )
        .await;
        validate_command_result("verify", &result).unwrap();
        let mut verified: Vec<_> = result["verified"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lane| {
                (
                    lane["issue"].as_u64().unwrap(),
                    lane["new_state"].clone(),
                    lane["pr_number"].clone(),
                    lane["workspace_reclaimed"].clone(),
                )
            })
            .collect();
        verified.sort_by_key(|lane| lane.0);
        assert_eq!(verified, expected, "dry_run={dry_run}");
        for (issue, id, ws, state, pr, expected_state, expected_pr) in &cases {
            let lane = get_lane(&h, id).await;
            let expected = if dry_run {
                (*state, *pr)
            } else {
                (*expected_state, *expected_pr)
            };
            assert_eq!((lane.state, lane.pr_number), expected, "issue {issue}");
            assert_eq!(
                ws.exists(),
                dry_run || state == expected_state,
                "issue {issue}"
            );
        }
        assert_eq!(
            store.port_slot_for_attempt(merged_attempt).await.unwrap(),
            dry_run.then_some(0)
        );
    }
    for (issue, verified) in [(21, json!(true)), (22, Value::Null)] {
        let result = rpc_ok(
            sock,
            "plan",
            json!({
                "repo": "acme/app", "goal": {"version": 1, "select": {"issue": issue}},
            }),
        )
        .await;
        let goal = &result["plan"]["goal"];
        assert_eq!(goal["remaining"], json!([]));
        assert_eq!(goal["completed"][0]["state"], "closed");
        assert_eq!(goal["completed"][0]["verified"], verified);
    }
    put_pull(
        &h,
        make_pull(230, "closed", &base, vec![23], MergeableLocal::Clean),
    )
    .await;
    let result = rpc_ok(sock, "verify", json!({"repo": "acme/app"})).await;
    assert_eq!(result["verified"].as_array().unwrap().len(), 1);
    assert_eq!(result["verified"][0]["issue"], 23);
    assert_eq!(result["verified"][0]["new_state"], "retired");
    assert!(!cases[2].2.exists());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn verify_reclaims_restricted_user_workspaces_the_founder_cannot_see() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let r = Arc::new(LaneSim {
        calls: Mutex::default(),
        hidden: Mutex::default(),
    });
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let suffix = Uuid::new_v4().simple().to_string();
    let primary = format!("primary-{}", &suffix[..12]);
    let routed = format!("routed-{}", &suffix[..12]);
    cfg.lane_identity = LaneIdentityPolicy::RestrictedUsers {
        primary_user: primary.clone(),
        routed_user: routed.clone(),
        signal_authority: SudoSignalAuthority::default(),
        wrapper_path: None,
    };
    let acc =
        OsWorkspaceAccessPreparer::with_runner_for_tests(r.clone() as Arc<dyn CommandRunner>, None);
    let del = OsRestrictedWorkspaceDeleter::with_runner(r.clone() as Arc<dyn CommandRunner>);
    let rt = GatedPosixRuntime::new(51_400, 4, None);
    let b = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0);
    let h = b
        .with_workspace_access(Arc::new(acc))
        .with_workspace_deleter(Arc::new(del))
        .start()
        .await
        .unwrap();
    h.try_lifecycle().unwrap().grant_lane_code_access().await;
    let cfg = &h.core().config;
    for user in [&primary, &routed] {
        for code in [
            cfg.mirrors_root.join("mirrors"),
            cfg.bases_root.join("bases"),
        ] {
            assert!(r.calls.lock().unwrap().iter().any(|(p, a, _)| {
                p != foreman_runtime::SUDO_BIN_PATH
                    && a.iter().any(|x| x.contains(user.as_str()))
                    && a.last().map(PathBuf::from) == Some(code.clone())
            }));
        }
    }
    let lc = h.try_lifecycle().unwrap();
    lc.drain_reclaimer().await.unwrap();
    r.calls.lock().unwrap().clear();
    register_repo(h.socket_path(), None, &base, CFG_YAML).await;
    let mut lanes = Vec::new();
    for (issue, account, state, pr, expected, other_account) in [
        (
            21,
            LaneAccount::Routed,
            LaneState::ParkedArmed,
            Some(210),
            "merged",
            LaneAccount::Primary,
        ),
        (
            22,
            LaneAccount::Primary,
            LaneState::Retired,
            None,
            "retired",
            LaneAccount::Primary,
        ),
    ] {
        let acc_dir = match account {
            LaneAccount::Primary => "primary",
            LaneAccount::Routed => "routed",
        };
        let account_root = lc.workspaces_root().join(acc_dir);
        let ws = account_root.join(format!("acme/app/issue-{issue}-attempt"));
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/artifact.txt"), "lane-owned").unwrap();
        fs::set_permissions(
            ws.join("src"),
            std::os::unix::fs::PermissionsExt::from_mode(0o500),
        )
        .unwrap();
        let attempt = Uuid::new_v4();
        let aid = attempt.to_string();
        let orphan = ws.with_file_name(format!(".tmp-{aid}-orphan"));
        let short_orphan = account_root.join(format!(".{}42", &aid[..6]));
        r.hidden.lock().unwrap().push(account_root);
        fs::create_dir_all(orphan.join("cache")).unwrap();
        fs::create_dir(&short_orphan).unwrap();
        let mut row = lane_row(&aid, issue, state, Uuid::new_v4());
        row.account = account;
        row.pr_number = pr;
        row.workspace_path = Some(ws.to_string_lossy().into_owned());
        h.core().store.insert_lane(row).await.unwrap();
        let other_id = Uuid::from_u128(attempt.as_u128() ^ 1).to_string();
        let mut other = lane_row(&other_id, issue + 1000, LaneState::Starting, Uuid::new_v4());
        other.account = other_account;
        h.core().store.insert_lane(other).await.unwrap();
        lanes.push((
            aid,
            ws,
            orphan,
            short_orphan,
            expected,
            account == other_account,
        ));
    }
    let mut history = Vec::new();
    for issue in 100..400 {
        let aid = Uuid::new_v4().to_string();
        let ws = lc
            .workspaces_root()
            .join(format!("primary/acme/app/issue-{issue}-{aid}"));
        let mut row = lane_row(&aid, issue, LaneState::Retired, Uuid::new_v4());
        row.workspace_path = Some(ws.to_string_lossy().into_owned());
        h.core().store.insert_lane(row).await.unwrap();
        history.push(ws);
    }
    r.set_mode(0o000);
    put_pull(
        &h,
        make_pull(210, "merged", &base, vec![21], MergeableLocal::Clean),
    )
    .await;
    let res = rpc_ok(h.socket_path(), "verify", json!({ "repo": "acme/app" })).await;
    lc.drain_reclaimer().await.unwrap();
    r.set_mode(0o700);
    for (aid, ws, orphan, short_orphan, expected, collision) in &lanes {
        let v = res["verified"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["attempt_id"] == json!(aid))
            .unwrap_or_else(|| panic!("{aid} verified: {res}"));
        assert_eq!(
            (&v["new_state"], &v["workspace_reclaimed"]),
            (&json!(expected), &json!(true)),
            "{v}"
        );
        assert!(fs::symlink_metadata(ws).is_err(), "{}", ws.display());
        assert!(
            fs::symlink_metadata(orphan).is_err(),
            "{}",
            orphan.display()
        );
        assert_eq!(
            short_orphan.is_dir(),
            *collision,
            "{}",
            short_orphan.display()
        );
        let stage = ws.ancestors().nth(3).unwrap().join(".trash");
        assert_eq!(fs::read_dir(&stage).unwrap().count(), 0);
    }
    assert_eq!(
        fs::read_dir(&h.core().config.trash_root).unwrap().count(),
        0
    );
    let checks: Vec<String> = r
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, input)| input.clone())
        .filter(|input| !input.is_empty())
        .collect();
    assert_eq!(checks.len(), 2, "{checks:?}");
    let primary_check = checks
        .iter()
        .find(|c| names_account_path(lc.workspaces_root(), "primary", c))
        .expect("primary check");
    for ws in &history {
        assert!(primary_check.lines().any(|l| Path::new(l) == ws));
    }
    for (prog, args, input) in r.calls.lock().unwrap().iter() {
        let is_routed = args
            .iter()
            .chain([input])
            .any(|text| names_account_path(lc.workspaces_root(), "routed", text));
        let user = if is_routed { &routed } else { &primary };
        assert_eq!(
            (prog.as_str(), &args[..5]),
            (
                foreman_runtime::SUDO_BIN_PATH,
                &["-n", "-u", user, "--", "/usr/bin/env"].map(String::from)[..]
            )
        );
    }
    h.shutdown().await.unwrap();

    let fast = OsCommandRunner::with_timeout(Duration::from_secs(5));
    let out = fast
        .run("/bin/sh", &["-c".into(), "env >&2; exit 0".into()])
        .unwrap();
    assert!(out.success && !out.stderr.contains("HOME=") && out.stderr.contains("LC_ALL=C"));
    let short = OsCommandRunner::with_timeout(Duration::from_millis(50));
    let err = short.run("/bin/sh", &["-c".into(), "exec sleep 30".into()]);
    assert!(matches!(err, Err(ForemandError::WorkspaceProvision { .. })));
}

struct StopAtProvision(Mutex<Vec<(String, Vec<String>)>>);
impl StopAtProvision {
    fn is_provision(program: &str, args: &[String]) -> bool {
        program == foreman_runtime::SUDO_BIN_PATH
            && args
                .windows(2)
                .any(|pair| pair == ["workspace-op", "prepare-launch"])
    }
}

impl CommandRunner for StopAtProvision {
    fn run(&self, prog: &str, args: &[String]) -> ForemandResult<CommandOutput> {
        self.0
            .lock()
            .unwrap()
            .push((prog.to_owned(), args.to_vec()));
        let stop = Self::is_provision(prog, args);
        Ok(CommandOutput {
            success: !stop,
            exit_code: Some(i32::from(stop)),
            stdout: String::new(),
            stderr: if stop {
                "stopped".into()
            } else {
                String::new()
            },
        })
    }
    fn run_with_stdin(
        &self,
        prog: &str,
        args: &[String],
        _: &[u8],
    ) -> ForemandResult<CommandOutput> {
        self.run(prog, args)
    }
}

#[tokio::test]
async fn git_cow_restricted_launch_grants_lane_code_access_before_provisioning() {
    let tmp = TempDir::new().unwrap();
    let (origin, sha) = create_bare_origin();
    let r = Arc::new(StopAtProvision(Mutex::default()));
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::GitCow);
    // macOS and Linux provide `nobody` as a system account for UID lookup.
    cfg.lane_identity = LaneIdentityPolicy::RestrictedUsers {
        primary_user: "nobody".into(),
        routed_user: "nobody".into(),
        signal_authority: SudoSignalAuthority::default(),
        wrapper_path: None,
    };
    let acc =
        OsWorkspaceAccessPreparer::with_runner_for_tests(r.clone() as Arc<dyn CommandRunner>, None);
    let del = OsRestrictedWorkspaceDeleter::with_runner(r.clone() as Arc<dyn CommandRunner>);
    let rt = GatedPosixRuntime::new(51_700, 4, None);
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .with_workspace_access(Arc::new(acc))
        .with_workspace_deleter(Arc::new(del))
        .start()
        .await
        .unwrap();
    let account_root = h.try_lifecycle().unwrap().workspaces_root().join("primary");
    fs::create_dir(&account_root).unwrap();
    fs::set_permissions(
        &account_root,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let sock = h.socket_path();
    register_repo(sock, Some(origin.origin_url()), &sha, CFG_YAML).await;
    put_issue(&h, ready_issue(11, &sha, &["src/a.rs"])).await;
    let _ = rpc(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [11] }),
    )
    .await;

    let calls = r.0.lock().unwrap().clone();
    let first_provision = calls
        .iter()
        .position(|(program, args)| StopAtProvision::is_provision(program, args))
        .expect("provisioning ran as the lane user");
    let cfg = &h.core().config;
    for code in [
        cfg.mirrors_root.join("mirrors"),
        cfg.bases_root.join("bases"),
    ] {
        let granted = calls.iter().position(|(p, a)| {
            p != foreman_runtime::SUDO_BIN_PATH
                && a.iter().any(|x| x.contains("nobody"))
                && a.iter().any(|x| Path::new(x) == code)
        });
        assert!(
            granted.is_some_and(|i| i < first_provision),
            "{} granted before provisioning: {calls:?}",
            code.display()
        );
    }
    h.shutdown().await.unwrap();
}

struct FailableProvisioning {
    fail: AtomicBool,
    inner: OsWorkspaceAccessPreparer,
}
impl WorkspaceAccessPreparer for FailableProvisioning {
    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(ForemandError::WorkspaceProvision {
                reason: "injected".into(),
            });
        }
        self.inner.prepare_workspace_access(ws, root, privilege)
    }
}

/// Stands in for the primary and routed lane accounts. Each has a home holding its model
/// credential file, which the real `foremand lane-exec` reads as the current user.
struct LaneCredentials {
    primary: PathBuf,
    routed: PathBuf,
    /// Stands for a credential file that a launch refuses.
    refuse: AtomicBool,
    inner: OsWorkspaceAccessPreparer,
}
impl LaneCredentials {
    fn new(dir: &Path, primary: Option<&str>, routed: Option<&str>) -> Arc<Self> {
        let homes = [dir.join("primary-home"), dir.join("routed-home")];
        for home in &homes {
            fs::create_dir_all(home.join(".config/foreman-lanes")).unwrap();
        }
        let [primary_home, routed_home] = homes.map(|home| home.canonicalize().unwrap());
        let this = Arc::new(Self {
            primary: primary_home,
            routed: routed_home,
            refuse: AtomicBool::new(false),
            inner: OsWorkspaceAccessPreparer::default(),
        });
        this.set(&this.primary, primary);
        this.set(&this.routed, routed);
        this
    }
    /// Writes `json` as the model credential file in `home`, or removes the file.
    fn set(&self, home: &Path, json: Option<&str>) {
        use std::os::unix::fs::PermissionsExt;
        let path = home.join(".config/foreman-lanes/model-env.json");
        let _ = fs::remove_file(&path);
        if let Some(json) = json {
            fs::write(&path, json).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}
impl WorkspaceAccessPreparer for LaneCredentials {
    fn write_launcher_file(
        &self,
        dir: &Path,
        launcher: &LauncherRequest,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(ForemandError::WorkspaceProvision {
                reason: "unsafe credential file".into(),
            });
        }
        let home = match launcher.credential_mode {
            CredentialMode::Required => &self.routed,
            CredentialMode::Optional => &self.primary,
        };
        let (path, _) = self
            .inner
            .write_launcher_file(dir, launcher, root, privilege)?;
        Ok((path, Some(home.clone())))
    }
    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()> {
        self.inner.prepare_workspace_access(ws, root, privilege)
    }
}

#[tokio::test]
async fn claude_lanes_receive_their_login_and_a_missing_one_is_not_charged_to_the_issue() {
    use foreman_protocol::HarnessKind;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let script = tmp.path().join("fake-claude");
    let gate = tmp.path().join("gate.fifo");
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
if [ -p '{gate}' ]; then read _ < '{gate}'; fi
echo '{{"type":"system","subtype":"init","session_id":"s-1"}}'
if [ -z "${{CLAUDE_CODE_OAUTH_TOKEN:-}}" ]; then
  echo '{{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}}'
  exit 1
fi
[ "$CLAUDE_CODE_OAUTH_TOKEN" = lane-token ] && [ -z "${{OPENROUTER_API_KEY:-}}" ] || exit 9
"#,
            gate = gate.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.harness_commands.insert(HarnessKind::Claude, script);
    write_roles_file(
        &cfg.roles_file_path,
        json!({"implementer":{"model":"sonnet","effort":"high"}}),
    );
    let credentials = LaneCredentials::new(tmp.path(), None, None);
    let rt = GatedPosixRuntime::new(52_600, 4, None);
    let h = builder(
        tmp.path(),
        cfg.clone(),
        RecordingBroker::new(),
        rt.clone(),
        T0,
    )
    .with_workspace_access(credentials.clone())
    .start()
    .await
    .unwrap();
    let sock = h.socket_path();
    let sha = "a".repeat(40);
    register_repo(sock, None, &sha, CFG_YAML).await;
    put_issue(&h, ready_issue(1, &sha, &["src/a.rs"])).await;
    let mut events = h.core().subscribe_events();
    async fn exited(
        events: &mut tokio::sync::broadcast::Receiver<foremand::PersistedWatchEvent>,
        id: &str,
    ) {
        wait_for_event(events, |e| {
            matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == id)
        })
        .await;
    }
    async fn launch(sock: &Path) -> String {
        let launched = rpc_ok(
            sock,
            "launch",
            json!({"repo": "acme/app", "issues": [1], "route": "claude"}),
        )
        .await;
        jstr(&launched["launched"][0], "attempt_id")
    }
    let (mut causes, mut attempts) = (Vec::new(), Vec::<String>::new());
    for attempt in 0..5 {
        if attempt == 4 {
            credentials.refuse.store(true, Ordering::SeqCst);
            let resume = json!({"attempt_id": attempts[3], "reason": "manual"});
            assert!(rpc(sock, "resume", resume).await.error().is_some());
            causes.push(get_lane(&h, &attempts[3]).await.exit_cause.unwrap());
            credentials.refuse.store(false, Ordering::SeqCst);
            let mixed =
                r#"{"CLAUDE_CODE_OAUTH_TOKEN":"lane-token","OPENROUTER_API_KEY":"route-key"}"#;
            credentials.set(&credentials.primary, Some(mixed));
        }
        let id = launch(sock).await;
        exited(&mut events, &id).await;
        causes.push(get_lane(&h, &id).await.exit_cause.unwrap());
        attempts.push(id);
    }
    assert_eq!(causes[..4], vec!["not_logged_in: exited(1)"; 4]);
    assert!(
        causes[4].starts_with("not_logged_in: resume_spawn_failed"),
        "{}",
        causes[4]
    );
    assert_eq!(causes[5], "exited(0)");
    assert!(!format!("{:?}", rt.captured_specs.lock().unwrap()).contains("lane-token"));
    credentials.set(&credentials.primary, None);
    let id = &attempts[4];
    rpc_ok(
        sock,
        "resume",
        json!({"attempt_id": id, "reason": "manual"}),
    )
    .await;
    exited(&mut events, id).await;
    let cause = get_lane(&h, id).await.exit_cause.unwrap();
    assert_eq!(cause, "exited(1): not_logged_in");

    let mut gate_fifo = FifoRendezvous::open(&gate).unwrap();
    let id = launch(sock).await;
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let store = h.core().store.clone();
    let blocked = tokio::spawn(async move {
        store
            .write_conn(move |_| {
                let _ = entered_tx.send(());
                let _ = released.recv();
                Ok(())
            })
            .await
    });
    entered.await.unwrap();
    gate_fifo.signal().unwrap();
    wait_until(
        || async { !tracked(&h).await.contains(&id) },
        "exit watcher passed its grace period",
    )
    .await;
    release.send(()).unwrap();
    blocked.await.unwrap().unwrap();
    exited(&mut events, &id).await;
    drop(gate_fifo);
    fs::remove_file(&gate).unwrap();
    let cause = get_lane(&h, &id).await.exit_cause.unwrap();
    assert_eq!(cause, "not_logged_in: exited(1)");

    let resuming = LaneTransition::Resuming {
        pid: None,
        start_time_ns: None,
        thread_id: None,
    };
    for id in &attempts[..2] {
        h.core()
            .store
            .transition_lane(id, resuming.clone())
            .await
            .unwrap();
    }
    h.core()
        .store
        .mark_lane_spawn_attempted(&attempts[1])
        .await
        .unwrap();
    h.shutdown().await.unwrap();
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0 + 1)
        .with_workspace_access(credentials)
        .start()
        .await
        .unwrap();
    let mut causes = Vec::new();
    for id in &attempts[..2] {
        causes.push(get_lane(&h, id).await.exit_cause.unwrap());
    }
    assert_eq!(
        causes,
        [
            "not_logged_in: daemon_restart_before_running",
            "daemon_restart_before_running"
        ]
    );
    h.shutdown().await.unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum StartFault {
    Provision,
    MarkSpawn,
    Spawn,
    RuntimeAfterSpawn,
    PersistAfterSpawn,
}

async fn set_store_fault(h: &ForemandDaemon, on: bool, fault: StartFault) {
    let sql = match (on, fault) {
        (true, StartFault::MarkSpawn) => {
            "CREATE TRIGGER fail_mark_spawn BEFORE UPDATE OF spawn_attempted ON lanes
             BEGIN SELECT RAISE(ABORT, 'injected'); END;"
        }
        (false, StartFault::MarkSpawn) => "DROP TRIGGER fail_mark_spawn;",
        (true, _) => {
            "CREATE TRIGGER fail_port_lease BEFORE INSERT ON port_leases
             BEGIN SELECT RAISE(ABORT, 'injected'); END;"
        }
        (false, _) => "DROP TRIGGER fail_port_lease;",
    };
    h.core()
        .store
        .write_tx(move |tx| {
            tx.execute_batch(sql)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelled_resume_keeps_the_survivor_through_shutdown_and_restart() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.default_lane_program = None;
    let rt = GatedPosixRuntime::new(52_900, 1, None);
    let release = rt.gate_next_exit();
    let broker = RecordingBroker::new();
    let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
        .start()
        .await
        .unwrap();
    register_repo(h.socket_path(), None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
    let id = Uuid::new_v4().to_string();
    let mut row = lane_row(&id, 42, LaneState::ParkedArmed, Uuid::new_v4());
    row.route = "codex".into();
    row.pr_number = Some(52);
    row.workspace_path = Some(
        h.try_lifecycle()
            .unwrap()
            .workspaces_root()
            .join("primary/acme/app/i42")
            .display()
            .to_string(),
    );
    h.core().store.insert_lane(row).await.unwrap();
    set_store_fault(&h, true, StartFault::PersistAfterSpawn).await;
    broker.block_revoke.store(true, Ordering::SeqCst);
    let request = foremand::ResumeLaneRequest {
        selector: foremand::LaneSelector::AttemptId(id.clone()),
        reason: LaneResumeReason::Manual,
        command: None,
        args: None,
        env: Default::default(),
        dry_run: false,
        goal: None,
        resume_note: None,
    };
    tokio::select! {
        _ = broker.revoke_entered.notified() => {}
        result = h.try_lifecycle().unwrap().resume_lane(request) =>
            panic!("resume finished before revocation: {result:?}"),
    }
    let spec = rt.captured_specs.lock().unwrap()[0].clone();
    let child = *rt.exit_gates.lock().unwrap().keys().next().unwrap();
    let td = Path::new(&spec.env_allowlist["TMPDIR"]);
    assert!(rt.port_allocator().allocate().is_err());
    assert!(td.is_dir() && spec.workspace_path.is_dir());
    set_store_fault(&h, false, StartFault::PersistAfterSpawn).await;
    let shutdown = h.shutdown();
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        result = &mut shutdown => panic!("shutdown finished during revocation: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    broker.revoke_release.notify_one();
    shutdown.await.unwrap();

    let h = builder(tmp.path(), cfg, broker, rt.clone(), T0 + 1)
        .start()
        .await
        .unwrap();
    let row = get_lane(&h, &id).await;
    assert_eq!(
        (row.state, row.pid, row.start_time_ns, row.port_base),
        (
            LaneState::Resuming,
            Some(child.pid),
            Some(child.start_time_ns as i64),
            Some(52_900)
        )
    );
    assert!(tracked(&h).await.contains(&id));
    assert!(rt.port_allocator().allocate().is_err());
    assert!(td.is_dir() && spec.workspace_path.is_dir());
    let mut events = h.core().subscribe_events();
    release.send(true).unwrap();
    while !matches!(events.recv().await.unwrap().event, WatchEvent::LaneParkedArmed { attempt_id, .. } if attempt_id == spec.attempt_id)
    {
    }
    assert!(!td.exists() && spec.workspace_path.is_dir());
    assert!(rt.port_allocator().allocate().is_ok());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_preserves_departing_parked_port_lease() {
    for resume in [false, true] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        assert!(!cfg.stop_running_lanes_on_shutdown);
        let rt = GatedPosixRuntime::new(52_900, if resume { 2 } else { 1 }, None);
        let release = rt.gate_next_exit();
        let broker = RecordingBroker::new();
        let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        register_repo(h.socket_path(), None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        let id = jstr(&launch_one(h.socket_path(), 42).await, "attempt_id");
        park_ok(h.socket_path(), &id, 52).await;
        let parked = get_lane(&h, &id).await;
        assert_eq!((parked.state, parked.pid), (LaneState::ParkedArmed, None));
        let replacement = if resume {
            let release = rt.gate_next_exit();
            rpc_ok(
                h.socket_path(),
                "resume",
                json!({"attempt_id": id, "reason": "manual"}),
            )
            .await;
            let specs = rt.captured_specs.lock().unwrap();
            Some((
                release,
                PathBuf::from(&specs.last().unwrap().env_allowlist["TMPDIR"]),
            ))
        } else {
            None
        };
        let row = get_lane(&h, &id).await;
        let leases = h.core().store.list_port_leases().await.unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].slot, u16::from(resume));
        h.shutdown().await.unwrap();

        let startup_stop = rt.stop_notify.notified();
        let h = builder(tmp.path(), cfg, broker, rt.clone(), T0 + 1)
            .start()
            .await
            .unwrap();
        let store = &h.core().store;
        assert_eq!(
            store.list_port_leases().await.unwrap(),
            leases,
            "restart pruned the live departing process's port lease"
        );
        assert!(rt.port_allocator().allocate().is_err());
        startup_stop.await;

        let exit_stop = rt.stop_notify.notified();
        release.send(true).unwrap();
        exit_stop.await;
        rpc_ok(
            h.socket_path(),
            "stop",
            json!({"attempt_id": id, "dry_run": true}),
        )
        .await;
        assert_eq!(get_lane(&h, &id).await, row);
        let remaining_leases = if resume { leases } else { Vec::new() };
        assert_eq!(store.list_port_leases().await.unwrap(), remaining_leases);
        assert!(
            store
                .list_departing_lane_processes()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(rt.port_allocator().allocate().unwrap().base_port(), 52_900);
        if let Some((release, tmpdir)) = replacement {
            assert!(tmpdir.is_dir());
            release.send(true).unwrap();
            stop_kill(h.socket_path(), &id).await;
        }
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn stopping_before_a_parked_lane_is_revoked_finishes_the_parking_on_restart() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    assert!(!cfg.stop_running_lanes_on_shutdown);
    let rt = GatedPosixRuntime::new(52_900, 1, None);
    let stalled = RecordingBroker::new();
    let h = builder(tmp.path(), cfg.clone(), stalled.clone(), rt.clone(), T0)
        .start()
        .await
        .unwrap();
    register_repo(h.socket_path(), None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
    let launched = launch_one(h.socket_path(), 42).await;
    let id = jstr(&launched, "attempt_id");
    let cap = juuid(&launched, "capability_id");
    let pid = launched["pid"].as_u64().unwrap() as u32;
    stalled.stall_revokes.store(true, Ordering::SeqCst);
    let selector = foremand::LaneSelector::AttemptId(id.clone());
    tokio::select! {
        () = stalled.revoke_entered.notified() => {}
        result = h.try_lifecycle().unwrap().park_lane_armed(&selector, 52) =>
            panic!("parking finished before revocation: {result:?}"),
    }
    assert_eq!(get_lane(&h, &id).await.state, LaneState::ParkedArmed);
    h.shutdown().await.unwrap();
    assert!(!stalled.is_revoked(cap));
    assert!(!rt.stop_calls.lock().unwrap().contains(&pid));

    let broker = RecordingBroker::new();
    let stopped = rt.stop_notify.notified();
    let h = builder(tmp.path(), cfg, broker.clone(), rt.clone(), T0 + 1)
        .start()
        .await
        .unwrap();
    assert!(broker.is_revoked(cap));
    stopped.await;
    assert!(rt.stop_calls.lock().unwrap().contains(&pid));
    h.shutdown().await.unwrap();
}

struct BlockedWriter {
    store: Store,
    release: std::sync::mpsc::Sender<()>,
    blocked: tokio::task::JoinHandle<()>,
}

impl BlockedWriter {
    async fn block(h: &ForemandDaemon) -> Self {
        let store = h.core().store.clone();
        let (entered, blocking) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let writer = store.clone();
        let blocked = tokio::spawn(async move {
            writer
                .write_tx(move |_| {
                    let _ = entered.send(());
                    let _ = released.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        blocking.await.unwrap();
        Self {
            store,
            release,
            blocked,
        }
    }

    /// Returns once every write queued behind the blocked one has finished.
    async fn release(self) {
        self.release.send(()).unwrap();
        self.blocked.await.unwrap();
        self.store.write_tx(|_| Ok(())).await.unwrap();
    }
}

#[tokio::test]
async fn parking_a_lane_without_a_port_lease_stops_its_process_before_forgetting_it() {
    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        AliveAtRestart,
        ExitsFirst,
        CallerCancelledThenExits,
    }
    use Case::{AliveAtRestart, CallerCancelledThenExits, ExitsFirst};

    for case in [AliveAtRestart, ExitsFirst, CallerCancelledThenExits] {
        let tmp = TempDir::new().unwrap();
        let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        assert!(!cfg.stop_running_lanes_on_shutdown);
        let rt = GatedPosixRuntime::new(52_900, 1, None);
        let broker = RecordingBroker::new();
        let start = |ts| builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), ts).start();
        let h = start(T0).await.unwrap();
        register_repo(h.socket_path(), None, &"a".repeat(40), CFG_YAML).await;
        let slot_outside_pool = rt.port_allocator().config().max_slots;
        let (row, child, exited) = reattach_test_lane(&h, &rt, slot_outside_pool).await;
        assert_eq!(rt.port_allocator().allocated_count(), 0);
        let id = row.attempt_id.clone();
        let cap = Uuid::parse_str(row.capability_id.as_deref().unwrap()).unwrap();
        let selector = foremand::LaneSelector::AttemptId(id.clone());
        let lifecycle = h.try_lifecycle().unwrap();

        rt.fail_stop_once.lock().unwrap().insert(child);
        let refused = lifecycle.park_lane_armed(&selector, 52).await;
        assert!(matches!(
            refused,
            Err(ForemandError::Runtime(RuntimeError::SignalFailed { pid, .. })) if pid == child.pid
        ));
        assert_eq!(get_lane(&h, &id).await, row);

        let stop = rt.gate_stop(child);
        {
            let parking = lifecycle.park_lane_armed(&selector, 52);
            let mut parking = Box::pin(parking);
            tokio::select! {
                entered = stop.entered => entered.unwrap(),
                result = &mut parking => panic!("parked before the stop finished: {result:?}"),
            }
            assert_eq!(get_lane(&h, &id).await, row);
            if case == CallerCancelledThenExits {
                let revoke = broker.gate_revoke(cap);
                let writer = BlockedWriter::block(&h).await;
                stop.release.send(()).unwrap();
                tokio::time::pause();
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(1)) => {}
                    result = &mut parking => panic!("parked while the writer was blocked: {result:?}"),
                }
                tokio::time::resume();
                assert_eq!(get_lane(&h, &id).await, row);
                drop(parking);
                writer.release().await;
                revoke.entered.await.unwrap();
                let finished = broker.revoke_finished.notified();
                revoke.release.send(()).unwrap();
                finished.await;
                assert!(broker.is_revoked(cap));
            } else {
                stop.release.send(()).unwrap();
                parking.await.unwrap();
            }
        }
        let parked = get_lane(&h, &id).await;
        assert_eq!((parked.state, parked.pid), (LaneState::ParkedArmed, None));
        if case != AliveAtRestart {
            let settling = rt.stop_notify.notified();
            exited
                .send(LaneExitOutcome::Signaled {
                    signal: libc::SIGTERM,
                })
                .unwrap();
            settling.await;
            rpc_ok(
                h.socket_path(),
                "stop",
                json!({"attempt_id": id, "dry_run": true}),
            )
            .await;
            assert_eq!(departing(&h, &id).await, 0);
            assert_eq!(get_lane(&h, &id).await, parked);
        }
        h.shutdown().await.unwrap();

        let h = start(T0 + 1).await.unwrap();
        assert_eq!(get_lane(&h, &id).await, parked);
        assert!(rt.stop_calls.lock().unwrap().contains(&child.pid));
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn failed_stop_keeps_capability_revoked_across_restart() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    let broker = RecordingBroker::signed(CapabilitySecret::new([42; 32]));
    let rt = GatedPosixRuntime::new(52_900, 2, None);
    let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
        .start()
        .await
        .unwrap();
    register_repo(h.socket_path(), None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
    let launched = launch_one(h.socket_path(), 42).await;
    let id = jstr(&launched, "attempt_id");
    let spec = rt.captured_specs.lock().unwrap()[0].clone();
    let token = spec.capability_token.as_deref().unwrap();
    let params = json!({"capability": token});
    rpc_ok(h.lane_socket_path().unwrap(), "status", params.clone()).await;

    let running = get_lane(&h, &id).await;
    let pid = running.pid.unwrap();
    rt.fail_stop_once.lock().unwrap().insert(ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: running.start_time_ns.unwrap() as u64,
    });
    let stopped = rpc(
        h.socket_path(),
        "stop",
        json!({"attempt_id": id, "action": "kill"}),
    )
    .await;
    assert!(stopped.error().is_some());
    assert!(broker.is_revoked(juuid(&launched, "capability_id")));
    assert_eq!(get_lane(&h, &id).await.state, LaneState::Running);
    h.shutdown().await.unwrap();

    let h = builder(tmp.path(), cfg, broker, rt, T0 + 1)
        .start()
        .await
        .unwrap();
    assert_eq!(get_lane(&h, &id).await.state, LaneState::Running);
    let lane_sock = h.lane_socket_path().unwrap();
    let lease = Uuid::new_v4().to_string();
    let mut responses = Vec::new();
    for (op, params) in [
        ("status", params.clone()),
        ("events.subscribe", json!({"capability": token, "limit": 1})),
        (
            "slot.acquire",
            json!({"capability": token, "kind": "build"}),
        ),
        ("slot.status", params),
        (
            "slot.heartbeat",
            json!({"capability": token, "lease_id": lease}),
        ),
        (
            "slot.release",
            json!({"capability": token, "lease_id": lease}),
        ),
        (
            "lane.park_armed",
            json!({"capability": token, "pr_number": 52}),
        ),
    ] {
        responses.push((op, rpc(lane_sock, op, params).await));
    }
    stop_kill(h.socket_path(), &id).await;
    h.shutdown().await.unwrap();
    for (op, response) in responses {
        assert_eq!(
            response.error().map(|e| e.code.as_str()),
            Some(ERR_FORBIDDEN),
            "{op}"
        );
    }
}

#[tokio::test]
async fn a_surviving_lane_authenticates_by_its_stored_digest_until_the_capability_ends() {
    const PR: u64 = 52;
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    let broker = RecordingBroker::signed(CapabilitySecret::new([42; 32]));
    let rt = GatedPosixRuntime::new(52_900, 3, None);
    let start = async |now: i64| {
        builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), now)
            .start()
            .await
            .unwrap()
    };
    let token_of = |spec: usize| {
        let specs = rt.captured_specs.lock().unwrap();
        specs[spec].capability_token.clone().unwrap()
    };
    let code = async |h: &ForemandDaemon, op: &str, token: &str| {
        let mut params = json!({ "capability": token });
        if op == "lane.park_armed" {
            params["pr_number"] = json!(PR);
        }
        let response = rpc(h.lane_socket_path().unwrap(), op, params).await;
        response.error().map(|error| error.code.clone())
    };
    let forbidden = Some(ERR_FORBIDDEN.to_owned());

    let h = start(T0).await;
    register_repo(h.socket_path(), None, &base, CFG_YAML).await;
    for issue in [42, 43] {
        let file = format!("src/{issue}.rs");
        put_issue(&h, ready_issue(issue, &base, &[&file])).await;
    }
    let parked = jstr(&launch_one(h.socket_path(), 42).await, "attempt_id");
    let stopped = jstr(&launch_one(h.socket_path(), 43).await, "attempt_id");
    let (parked_token, stopped_token) = (token_of(0), token_of(1));
    h.shutdown().await.unwrap();

    let h = start(T0 + 1).await;
    let payload = parked_token.split('.').nth(1).unwrap();
    let claims: CapClaims =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    let other_key = CapabilitySecret::new([7; 32]);
    let longer = CapClaims {
        exp_unix: claims.exp_unix + 60,
        ..claims.clone()
    };
    for forged in [&claims, &longer] {
        let forged = sign_capability(&other_key, forged).unwrap();
        assert_eq!(code(&h, "status", &forged).await, forbidden);
    }
    assert_eq!(code(&h, "status", &parked_token).await, None);
    assert_eq!(code(&h, "status", &stopped_token).await, None);
    let forged = sign_capability(&other_key, &claims).unwrap();
    assert_eq!(code(&h, "status", &forged).await, forbidden);
    for _ in 0..2 {
        assert_eq!(code(&h, "lane.park_armed", &parked_token).await, None);
        assert_eq!(code(&h, "status", &parked_token).await, forbidden);
    }
    stop_kill(h.socket_path(), &stopped).await;
    assert_eq!(code(&h, "status", &stopped_token).await, forbidden);
    let resume = json!({ "attempt_id": stopped, "reason": "manual" });
    rpc_ok(h.socket_path(), "resume", resume).await;
    let resumed_token = token_of(2);
    h.shutdown().await.unwrap();

    let h = start(T0 + 2).await;
    for ended in [&parked_token, &stopped_token] {
        assert_eq!(code(&h, "status", ended).await, forbidden);
        assert_eq!(code(&h, "lane.park_armed", ended).await, forbidden);
    }
    assert_eq!(get_lane(&h, &parked).await.state, LaneState::ParkedArmed);
    assert_eq!(code(&h, "status", &resumed_token).await, None);
    h.shutdown().await.unwrap();

    let h = start(claims.exp_unix).await;
    assert_eq!(get_lane(&h, &stopped).await.state, LaneState::Running);
    assert_eq!(code(&h, "status", &resumed_token).await, forbidden);
    h.shutdown().await.unwrap();

    let h = start(T0 + 3).await;
    h.core()
        .store
        .write_tx(|tx| {
            tx.execute(
                "UPDATE lanes SET token_sha256 = NULL, token_exp_unix = NULL",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let before_migration = code(&h, "status", &resumed_token).await;
    stop_kill(h.socket_path(), &stopped).await;
    h.shutdown().await.unwrap();
    assert_eq!(before_migration, forbidden);
}

#[tokio::test]
async fn resumed_lane_rejects_its_previous_capability_before_spawn() {
    for state in [LaneState::Exited, LaneState::ParkedArmed] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
        let broker = RecordingBroker::signed(CapabilitySecret::new([42; 32]));
        let rt = GatedPosixRuntime::new(52_900, 2, None);
        let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        register_repo(h.socket_path(), None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        let attempt_id = Uuid::new_v4();
        let id = attempt_id.to_string();
        let old = broker
            .mint_capability(MintLaneCapRequest {
                aud: CapabilityAudience::Relay,
                repo: "acme/app".into(),
                issue: 42,
                attempt_id,
                account: LaneAccount::Primary,
                ttl_secs: 3600,
                workflow_grants: Vec::new(),
            })
            .await
            .unwrap();
        let mut lane = lane_row(&id, 42, state, old.cap_id);
        lane.pr_number = (state == LaneState::ParkedArmed).then_some(52);
        lane.token_sha256 = Some(sha256_hex(old.token.expose_secret().as_bytes()));
        lane.token_exp_unix = Some(old.claims.exp_unix);
        h.core().store.insert_lane(lane).await.unwrap();
        let expiry = Some(old.claims.exp_unix);
        if state == LaneState::ParkedArmed {
            h.core()
                .revoke_or_enqueue_capability(old.cap_id, expiry)
                .await
                .unwrap();
        } else {
            broker.revoke_capability(old.cap_id, expiry).await.unwrap();
        }
        h.shutdown().await.unwrap();

        let h = builder(tmp.path(), cfg, broker.clone(), rt.clone(), T0 + 1)
            .start()
            .await
            .unwrap();
        let lane_sock = h.lane_socket_path().unwrap();
        let cap_id = old.cap_id.to_string();
        let token = old.token.expose_secret();
        if state == LaneState::ParkedArmed {
            let retry = rpc(
                lane_sock,
                "lane.park_armed",
                json!({"capability": token, "pr_number": 52}),
            )
            .await;
            assert_eq!(retry.error().map(|e| e.code.as_str()), Some(ERR_FORBIDDEN));
            let status = rpc(lane_sock, "status", json!({"capability": token})).await;
            assert_eq!(status.error().map(|e| e.code.as_str()), Some(ERR_FORBIDDEN));
        }

        let GateControl { entered, release } = broker.gate_mint(42);
        let response = {
            let resume = rpc_ok(
                h.socket_path(),
                "resume",
                json!({"attempt_id": id, "reason": "manual"}),
            );
            tokio::pin!(resume);
            tokio::select! {
                result = entered => result.unwrap(),
                result = &mut resume => panic!("resume finished before mint: {result:?}"),
            }
            let resuming = get_lane(&h, &id).await;
            assert_eq!(resuming.state, LaneState::Resuming);
            assert_eq!(resuming.capability_id.as_deref(), Some(cap_id.as_str()));
            let response = rpc(lane_sock, "status", json!({"capability": token})).await;
            assert!(
                h.core()
                    .store
                    .is_capability_revoked(&cap_id, T0 + 1)
                    .await
                    .unwrap()
            );
            release.send(()).unwrap();
            assert_eq!(resume.await["new_state"], json!("running"));
            response
        };
        let replacement = rt.captured_specs.lock().unwrap()[0].clone();
        rpc_ok(
            lane_sock,
            "status",
            json!({"capability": replacement.capability_token.unwrap()}),
        )
        .await;
        stop_kill(h.socket_path(), &id).await;
        h.shutdown().await.unwrap();
        assert_eq!(
            response.error().map(|e| e.code.as_str()),
            Some(ERR_FORBIDDEN)
        );
    }
}

#[test]
fn review_parking_stops_the_departing_process_and_allows_same_pr_retries() {
    let tmp = TempDir::new().unwrap();
    let _reviewer = MockUnixRpcServer::start_at(tmp.path().join("rv.sock"), |op, p| {
        Ok(match op {
            "reviewer.merge_plan" => json!({
                "repo": p["repo"], "pr": p["pr"], "head_sha": p["head_sha"],
                "arm": true, "reasons": [],
            }),
            _ => json!([]),
        })
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
            cfg.default_lane_program = None;
            cfg.webhook.secret = Some(SecretString::from("approval-test"));
            cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
            let rt = GatedPosixRuntime::new(52_500, 2, None);
            let github = Arc::new(MockTrackerClient::new(1));
            let clock = AtomicClock::arc(T0);
            let broker = Arc::new(InMemoryBrokerClient::with_clock(clock.clone()));
            let provenance = Arc::new(InMemoryReviewerProvenance::new());
            let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt.clone(), T0)
                .with_clock(clock.clone())
                .with_broker(broker)
                .with_tracker_write(github.clone())
                .with_reviewer_provenance(provenance.clone())
                .start()
                .await
                .unwrap();
            let name = "acme/app";
            let sock = h.socket_path();
            let lane_sock = h.lane_socket_path().unwrap();
            let head = "b".repeat(40);
            let base = "a".repeat(40);
            let cfg = CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n");
            register_repo(sock, None, &base, &cfg).await;
            seed_repo_catalog(h.core(), name, "main", Some(&cfg));
            put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
            let exit = rt.gate_next_exit();
            let launched = launch_one(sock, 42).await;
            let id = jstr(&launched, "attempt_id");
            provenance.record(name, 52, &head, &id);
            let running = get_lane(&h, &id).await;
            let pid = running.pid.unwrap();
            let stop = rt.gate_stop(ProcessIdentity {
                pid, pgid: pid, start_time_ns: running.start_time_ns.unwrap() as u64,
            });
            let spec = rt.captured_specs.lock().unwrap()[0].clone();
            let token = spec.capability_token.as_deref().unwrap();
            let lane_tmp = Path::new(&spec.env_allowlist["TMPDIR"]);
            fs::write(lane_tmp.join("foreman-result.json"), r#"{"outcome":"failed","notes":"departing result"}"#).unwrap();
            rpc_ok(lane_sock, "status", json!({"capability": token})).await;
            let mut pull = store_pull(name, 52, &head, &base);
            pull.closing_issues = vec![42];
            put_pull(&h, pull).await;
            let mut live = MockPull::open("feat/42-example", &head, vec![42]);
            live.node["baseRefOid"] = json!(base);
            github.seed_pull(name, 52, live);
            let wh = WhClient::new(h.webhook_addr().unwrap(), Some("approval-test"));
            wh.ok("check_run", "approval", json!({
                "action": "completed", "repository": { "full_name": name },
                "check_run": { "name": "Pair review", "status": "completed", "conclusion": "success",
                    "head_sha": head, "app": { "id": REVIEWER_APP_ID }, "pull_requests": [{ "number": 52 }] },
            })).await;
            let parked = get_lane(&h, &id).await;
            assert_eq!(parked.state, LaneState::ParkedArmed);
            stop.entered.await.unwrap();
            assert_eq!(departing(&h, &id).await, 1);
            assert!(h.core().is_cap_revoked_locally(juuid(&launched, "capability_id")));

            let exact = json!({"capability": token, "attempt_id": id, "repo": name, "issue": 42, "pr_number": 52});
            let (founder, lane) = tokio::join!(
                park_ok(sock, &id, 52),
                rpc_ok(lane_sock, "lane.park_armed", exact.clone()),
            );
            assert_eq!(founder, lane);
            for (field, wrong) in [
                ("repo", json!("acme/other")),
                ("attempt_id", json!(Uuid::new_v4())),
                ("issue", json!(43)),
                ("pr_number", json!(53)),
            ] {
                let mut other = exact.clone();
                other[field] = wrong;
                let response = rpc(lane_sock, "lane.park_armed", other).await;
                assert_eq!(response.error().map(|e| e.code.as_str()), Some(ERR_FORBIDDEN));
            }
            let status = rpc(lane_sock, "status", json!({"capability": token})).await;
            assert_eq!(status.error().map(|e| e.code.as_str()), Some(ERR_FORBIDDEN));
            stop.release.send(()).unwrap();
            let watcher_stop = rt.stop_notify.notified();
            exit.send(true).unwrap();
            watcher_stop.await;
            park_ok(sock, &id, 52).await;
            assert_eq!(get_lane(&h, &id).await, parked);
            assert!(!lane_tmp.exists());
            assert_eq!(rt.port_allocator().allocated_count(), 0);
            assert_eq!(departing(&h, &id).await, 0);
            let detail = rpc_ok(sock, "observability.lane_detail", json!({"attempt_id": id})).await;
            let generation = &detail["generations"][0];
            assert_eq!(generation["park_disposition"], "auto_parked");
            assert_eq!(generation["exit_code"], "nonzero");
            assert_eq!(generation["outcome"], Value::Null);
            clock.advance(2 * 86_400);
            let expired = rpc(lane_sock, "lane.park_armed", exact).await;
            assert_eq!(expired.error().map(|e| e.code.as_str()), Some(ERR_FORBIDDEN));
            let events = lane_watch_events(&h).await;
            assert_eq!(events.iter().filter(|e| matches!(e, WatchEvent::LaneParkedArmed { .. })).count(), 1);
            assert!(!events.iter().any(|e| matches!(e, WatchEvent::LaneExited { .. })));
            h.shutdown().await.unwrap();
        });
}

#[tokio::test]
async fn a_manual_park_needs_an_armed_pull_request_only_on_entry() {
    use LaneState::{Merged, ParkedArmed, Running};

    let tmp = TempDir::new().unwrap();
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let rt = GatedPosixRuntime::new(52_700, 4, None);
    let github = Arc::new(MockTrackerClient::new(1));
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .with_tracker_write(github.clone())
        .start()
        .await
        .unwrap();
    let (name, sock) = ("acme/app", h.socket_path());
    let (head, base) = ("b".repeat(40), "a".repeat(40));
    register_repo(sock, None, &base, CFG_YAML).await;
    for issue in [42, 43] {
        put_issue(&h, ready_issue(issue, &base, &[&format!("src/{issue}.rs")])).await;
    }
    let id = jstr(&launch_one(sock, 42).await, "attempt_id");
    let sibling = jstr(&launch_one(sock, 43).await, "attempt_id");
    let park = async |id: &str, pr: u64| {
        let params = json!({ "attempt_id": id, "pr_number": pr });
        rpc(sock, "lane.park_armed", params).await
    };

    let mut stale = store_pull(name, 52, &base, &base);
    stale.closing_issues = vec![42];
    stale.auto_merge = true;
    put_pull(&h, stale).await;
    github.seed_pull(name, 52, MockPull::open("feat/42-example", &head, vec![42]));
    for (pr, branch, closes, change) in [
        (53, "feat/43-other", vec![43], json!({})),
        (54, "issue-42-example", vec![], json!({})),
        (
            55,
            "feat/42-example",
            vec![42],
            json!({ "baseRepository": { "nameWithOwner": "acme/other" } }),
        ),
        (
            56,
            "feat/42-example",
            vec![42],
            json!({ "state": "CLOSED" }),
        ),
        (57, "feat/42-example", vec![42], json!({ "headRefOid": "" })),
    ] {
        github.seed_pull(name, pr, MockPull::open(branch, &head, closes));
        github.arm_pull(name, pr);
        github.update_pull(name, pr, |pull| {
            pull.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
        });
    }
    let running = get_lane(&h, &id).await;
    for pr in 52..=58 {
        assert!(park(&id, pr).await.error().is_some(), "parked for PR #{pr}");
        assert_eq!(get_lane(&h, &id).await, running, "PR #{pr}");
    }
    assert_eq!(running.state, Running);

    github.arm_pull(name, 52);
    let parked = park(&id, 52).await;
    assert_eq!(parked.result().unwrap()["state"], json!("parked_armed"));
    let row = get_lane(&h, &id).await;
    let founder = json!({ "__typename": "User", "login": "founder" });
    github.disarm_pull(name, 52, founder, &format_rfc3339_utc(T0 + 1));
    assert_eq!(park(&id, 52).await.result(), parked.result());
    assert_eq!(get_lane(&h, &id).await, row);
    let missing = tmp.path().join("missing");
    let resume = json!({ "attempt_id": id, "reason": "manual", "command": missing });
    assert!(rpc(sock, "resume", resume).await.error().is_some());
    assert_eq!(get_lane(&h, &id).await.state, ParkedArmed);

    let merged = MockPull::merged(
        "feat/43-other",
        &head,
        &base,
        "2026-12-10T00:00:00Z",
        vec![43],
    );
    github.seed_pull(name, 60, merged);
    let id = sibling;
    let settled = park(&id, 60).await;
    assert_eq!(settled.result().unwrap()["state"], json!("merged"));
    let lane = get_lane(&h, &id).await;
    assert_eq!((lane.state, lane.pr_number), (Merged, Some(60)));
    assert!(!tracked(&h).await.contains(&id));
    let parks = |event: &WatchEvent| matches!(event, WatchEvent::LaneParkedArmed { attempt_id, .. } if attempt_id.to_string() == id);
    assert!(!lane_watch_events(&h).await.iter().any(parks));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_arms_a_handed_back_pr_only_when_its_own_lane_disarmed_it() {
    use LaneState::{ParkedArmed, Running};

    let lanes_app = json!({ "__typename": "Bot", "login": "foreman-lanes" });
    let person = json!({ "__typename": "User", "login": "founder" });
    for (disarmed_by, at, disarm_seen, exit_code, exit_outcome, settled) in [
        (&lanes_app, T0 + 10, true, 0, "hand_back", ParkedArmed),
        (&lanes_app, T0, true, 0, "hand_back", ParkedArmed),
        (&lanes_app, T0 + 10, false, 0, "exited_with_pr", ParkedArmed),
        (&lanes_app, T0 + 10, true, 1, "hand_back", Running),
        (&lanes_app, T0 + 10, false, 1, "exited_with_pr", Running),
        (&person, T0 + 10, true, 0, "hand_back", Running),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        cfg.webhook.secret = Some(SecretString::from("approval-test"));
        let rt = GatedPosixRuntime::new(52_500, 2, None);
        let github = Arc::new(MockTrackerClient::new(1));
        let provenance = Arc::new(InMemoryReviewerProvenance::new());
        let clock = AtomicClock::arc(T0);
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt.clone(), T0)
            .with_clock(clock.clone())
            .with_tracker_write(github.clone())
            .with_reviewer_provenance(provenance.clone())
            .with_merge_planner(Arc::new(ApproveMergePlan))
            .start()
            .await
            .unwrap();
        let (name, sock) = ("acme/app", h.socket_path());
        let (head, base) = ("b".repeat(40), "a".repeat(40));
        let cfg = CFG_YAML.replace("merge:\n", "merge:\n  auto: true\n");
        register_repo(sock, None, &base, &cfg).await;
        seed_repo_catalog(h.core(), name, "main", Some(&cfg));
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        let hand_back = if exit_code == 0 {
            rt.gate_next_successful_exit()
        } else {
            rt.gate_next_exit()
        };
        let id = jstr(&launch_one(sock, 42).await, "attempt_id");
        provenance.record(name, 52, &head, &id);

        let mut pull = store_pull(name, 52, &head, &base);
        pull.closing_issues = vec![42];
        pull.auto_merge = !disarm_seen;
        put_pull(&h, pull).await;
        let files = PrFilesUpdate {
            repo: name,
            pr_number: 52,
            head_sha: &head,
            files: vec!["src/a.rs".into()],
            updated_at: T0,
        };
        h.core().store.set_pr_files(files).await.unwrap();
        let mut live = MockPull::open("feat/42-example", &head, vec![42]);
        live.node["baseRefOid"] = json!(base);
        github.seed_pull(name, 52, live);
        github.disarm_pull(name, 52, disarmed_by.clone(), &format_rfc3339_utc(at));

        clock.set(T0 + 20);
        let lane_tmp = rt.captured_specs.lock().unwrap()[0].env_allowlist["TMPDIR"].clone();
        fs::write(
            Path::new(&lane_tmp).join("foreman-result.json"),
            r#"{"outcome":"hand_back","cause":"review_finding"}"#,
        )
        .unwrap();
        let mut events = h.core().subscribe_events();
        hand_back.send(true).unwrap();
        let exit =
            wait_for_event(&mut events, |e| matches!(e, WatchEvent::LaneExited { .. })).await;
        assert!(
            matches!(&exit, WatchEvent::LaneExited { exit: LaneExitOutcome::Exited { code }, outcome: Some(outcome), pr: Some(52), .. }
                if *code == exit_code && outcome == exit_outcome),
            "{exit:?}"
        );

        clock.set(T0 + 30);
        let finish = rt.gate_next_exit();
        let resume = json!({ "attempt_id": id, "reason": "manual" });
        rpc_ok(sock, "resume", resume).await;
        let wh = WhClient::new(h.webhook_addr().unwrap(), Some("approval-test"));
        wh.ok("check_run", "approval", json!({
            "action": "completed", "repository": { "full_name": name },
            "check_run": { "name": "Pair review", "status": "completed", "conclusion": "success",
                "head_sha": head, "app": { "id": REVIEWER_APP_ID }, "pull_requests": [{ "number": 52 }] },
        }))
        .await;
        assert_eq!(
            get_lane(&h, &id).await.state,
            settled,
            "{disarmed_by} at {at}, exit {exit_code}"
        );
        assert_eq!(
            github.write_count() > 0,
            settled == LaneState::ParkedArmed,
            "{disarmed_by}"
        );
        finish.send(true).unwrap();
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn interrupted_resume_owns_parked_state_in_either_exit_order() {
    use Exit::{Departing, Resume, Stop};
    #[derive(Clone, Copy)]
    enum Exit {
        Departing,
        Resume,
        Stop,
    }

    for order in [[Stop, Departing], [Resume, Departing], [Departing, Resume]] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        let rt = GatedPosixRuntime::new(52_500, 2, None);
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        register_repo(sock, None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        let depart = rt.gate_next_exit();
        let launched = launch_one(sock, 42).await;
        let id = jstr(&launched, "attempt_id");
        let old_pid = launched["pid"].as_u64().unwrap() as u32;
        park_ok(sock, &id, 52).await;
        let rollback = rt.gate_next_exit();
        set_store_fault(&h, true, StartFault::PersistAfterSpawn).await;
        let res = rpc(sock, "resume", json!({"attempt_id":id, "reason":"manual"})).await;
        assert!(res.error().is_some());
        let resuming = get_lane(&h, &id).await;
        assert_eq!(resuming.state, LaneState::Resuming);
        assert_eq!(rt.port_allocator().allocated_count(), 2);
        let specs = rt.captured_specs.lock().unwrap().clone();
        let old_tmp = Path::new(&specs[0].env_allowlist["TMPDIR"]);
        let new_tmp = Path::new(&specs[1].env_allowlist["TMPDIR"]);

        for (index, exit) in order.into_iter().enumerate() {
            if matches!(exit, Stop) {
                rt.exit_gates
                    .lock()
                    .unwrap()
                    .retain(|child, _| child.pid == old_pid);
                let selector = foremand::LaneSelector::AttemptId(id.clone());
                let result = h
                    .try_lifecycle()
                    .unwrap()
                    .stop_lane(&selector, StopAction::Kill, false)
                    .await;
                assert!(
                    matches!(result, Err(ForemandError::Runtime(RuntimeError::SignalFailed { pid, .. })) if pid == old_pid)
                );
                assert_eq!(departing(&h, &id).await, 1);
                assert!(old_tmp.is_dir() && !new_tmp.exists());
                assert_eq!(rt.port_allocator().snapshot_allocated_slots(), vec![0]);
            } else {
                let stopping = rt.stop_notify.notified();
                if matches!(exit, Departing) {
                    depart.send(true).unwrap();
                } else {
                    rollback.send(true).unwrap();
                }
                stopping.await;
                rpc_ok(sock, "stop", json!({"attempt_id":id, "dry_run":true})).await;
            }
            let row = get_lane(&h, &id).await;
            if index == 0 && matches!(exit, Departing) {
                assert_eq!(row, resuming);
                assert!(h.core().store.list_port_leases().await.unwrap().is_empty());
            } else {
                assert_eq!(
                    (
                        row.state,
                        row.pr_number,
                        row.ended_at,
                        row.pid,
                        row.start_time_ns
                    ),
                    (LaneState::ParkedArmed, Some(52), Some(T0), None, None)
                );
            }
        }
        assert!(!old_tmp.exists() && !new_tmp.exists());
        assert_eq!(rt.port_allocator().allocated_count(), 0);
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn immediate_resume_rollback_restores_the_parked_timestamp() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, _, _) = start_env(tmp.path(), false, 52_600).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
    let id = Uuid::new_v4().to_string();
    let mut row = lane_row(&id, 42, LaneState::ParkedArmed, Uuid::new_v4());
    row.pr_number = Some(52);
    row.ended_at = Some(T0 - 1);
    h.core().store.insert_lane(row).await.unwrap();
    set_store_fault(&h, true, StartFault::PersistAfterSpawn).await;
    let res = rpc(sock, "resume", json!({"attempt_id":id, "reason":"manual"})).await;
    assert!(res.error().is_some());
    let row = get_lane(&h, &id).await;
    assert_eq!(
        (row.state, row.pr_number, row.ended_at),
        (LaneState::ParkedArmed, Some(52), Some(T0))
    );
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_resume_queues_the_restored_lanes_capability_for_revocation() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, broker, _) = start_env(tmp.path(), false, 52_600).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
    let file = tmp.path().join("file");
    fs::write(&file, "").unwrap();
    let id = Uuid::new_v4().to_string();
    let cap = Uuid::new_v4();
    let mut row = lane_row(&id, 42, LaneState::ParkedArmed, cap);
    row.pr_number = Some(52);
    row.workspace_path = Some(file.join("workspace").display().to_string());
    h.core().store.insert_lane(row).await.unwrap();
    let pending = async || -> Vec<Uuid> {
        let queue = h.core().pending_revocations().await.unwrap();
        queue.iter().map(|entry| entry.cap_id).collect()
    };
    let revoke = broker.gate_revoke(cap);

    let res = rpc(sock, "resume", json!({"attempt_id":id, "reason":"manual"})).await;
    assert!(res.error().is_some());
    let restored = get_lane(&h, &id).await;
    assert_eq!(restored.state, LaneState::ParkedArmed);
    assert_eq!(restored.capability_id, Some(cap.to_string()));
    assert_eq!(pending().await, [cap]);

    revoke.entered.await.unwrap();
    let next_cap = Uuid::new_v4();
    let next = broker.gate_revoke(next_cap);
    h.core()
        .store
        .enqueue_pending_revocation(&next_cap.to_string(), T0 + 60)
        .await
        .unwrap();
    h.core().notify_revocation_retry();
    revoke.release.send(()).unwrap();
    next.entered.await.unwrap();
    assert!(broker.is_revoked(cap));
    assert_eq!(pending().await, [next_cap]);
    next.release.send(()).unwrap();
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn uncertain_reattachment_blocks_startup_and_preserves_the_lease() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.ensure_directories().unwrap();
    let rt = GatedPosixRuntime::new(52_700, 1, None);
    let id = Uuid::new_v4().to_string();
    let child = ProcessIdentity {
        pid: 88102,
        pgid: 88102,
        start_time_ns: 999_102,
    };
    let mut row = lane_row(&id, 42, LaneState::Starting, Uuid::new_v4());
    row.pid = Some(child.pid);
    row.start_time_ns = Some(child.start_time_ns as i64);
    row.spawn_attempted = true;
    row.port_base = Some(52_700);
    let lease = foreman_store::PortLeaseRecord {
        slot: 0,
        attempt_id: id.clone(),
        port_base: 52_700,
        port_count: 16,
        leased_at: foreman_store::format_rfc3339_utc(T0),
    };
    let store = Store::open(&cfg.db_path).unwrap();
    store.upsert_repo(make_repo("acme/app")).await.unwrap();
    store.insert_lane(row.clone()).await.unwrap();
    store.upsert_port_lease(lease.clone()).await.unwrap();
    let parked_cap = Uuid::new_v4();
    store
        .enqueue_pending_revocation(&parked_cap.to_string(), T0 + 60)
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    rt.fail_stop_once.lock().unwrap().insert(child);
    rt.fail_watch.store(true, Ordering::SeqCst);
    let broker = RecordingBroker::new();
    let result = builder(tmp.path(), cfg.clone(), broker.clone(), rt, T0)
        .start()
        .await;
    assert!(matches!(
        result,
        Err(ForemandError::Runtime(RuntimeError::Io(_)))
    ));
    assert!(broker.is_revoked(parked_cap));
    let store = Store::open(&cfg.db_path).unwrap();
    assert_eq!(store.get_lane(&id).await.unwrap(), Some(row));
    assert_eq!(store.list_port_leases().await.unwrap(), vec![lease]);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_retries_unrecorded_survivors_before_detaching() {
    for (stop, repair) in [(false, true), (true, true), (true, false)] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        cfg.stop_running_lanes_on_shutdown = stop;
        let rt = GatedPosixRuntime::new(52_800, 1, None);
        let release = rt.gate_next_exit();
        let broker = RecordingBroker::new();
        let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        register_repo(h.socket_path(), None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        h.core()
            .store
            .write_tx(|tx| {
                tx.execute_batch(
                    "CREATE TRIGGER fail_identity BEFORE UPDATE OF pid ON lanes
                     WHEN NEW.pid IS NOT NULL BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let res = rpc(
            h.socket_path(),
            "launch",
            json!({"repo":"acme/app","issues":[42]}),
        )
        .await;
        assert!(res.error().is_some());
        let spec = rt.captured_specs.lock().unwrap()[0].clone();
        let id = spec.attempt_id.to_string();
        let td = Path::new(&spec.env_allowlist["TMPDIR"]);
        assert_eq!(get_lane(&h, &id).await.pid, None);
        assert!(tracked(&h).await.contains(&id));
        let child = *rt.exit_gates.lock().unwrap().keys().next().unwrap();
        if !repair {
            let exit = rt.inner.watch_existing(child).await.unwrap();
            assert!(matches!(h.shutdown().await, Err(ForemandError::Store(_))));
            assert!(td.is_dir() && spec.workspace_path.is_dir());
            release.send(true).unwrap();
            exit.await.unwrap();
            continue;
        }
        h.core()
            .store
            .write_tx(|tx| {
                tx.execute_batch("DROP TRIGGER fail_identity;")?;
                Ok(())
            })
            .await
            .unwrap();
        h.shutdown().await.unwrap();

        let h = builder(tmp.path(), cfg, broker, rt.clone(), T0 + 1)
            .start()
            .await
            .unwrap();
        let row = get_lane(&h, &id).await;
        assert_eq!(
            (row.state, row.port_base),
            (LaneState::Starting, Some(52_800))
        );
        assert_eq!(
            (row.pid, row.start_time_ns),
            (Some(child.pid), Some(child.start_time_ns as i64))
        );

        assert!(tracked(&h).await.contains(&id));
        assert!(rt.port_allocator().allocate().is_err());
        assert!(td.is_dir() && spec.workspace_path.is_dir());
        let mut events = h.core().subscribe_events();
        release.send(true).unwrap();
        while !matches!(events.recv().await.unwrap().event, WatchEvent::LaneExited { attempt_id, .. } if attempt_id == spec.attempt_id)
        {
        }
        assert!(!td.exists() && !spec.workspace_path.exists());
        assert!(rt.port_allocator().allocate().is_ok());
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn failed_activation_supervises_the_child_and_holds_resources_until_exit() {
    for state in [LaneState::Starting, LaneState::Resuming] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        let rt = GatedPosixRuntime::new(52_400, 1, None);
        let release = rt.gate_next_exit();
        let broker = RecordingBroker::new();
        let h = builder(tmp.path(), cfg, broker.clone(), rt.clone(), T0)
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        register_repo(sock, None, &base, CFG_YAML).await;
        put_issue(&h, ready_issue(42, &base, &["src/a.rs"])).await;
        set_store_fault(&h, true, StartFault::PersistAfterSpawn).await;
        let response = if state == LaneState::Starting {
            rpc(sock, "launch", json!({"repo":"acme/app", "issues":[42]})).await
        } else {
            let id = Uuid::new_v4().to_string();
            let mut row = lane_row(&id, 42, LaneState::ParkedArmed, Uuid::new_v4());
            row.route = "codex".into();
            row.pr_number = Some(52);
            row.workspace_path = Some(
                h.try_lifecycle()
                    .unwrap()
                    .workspaces_root()
                    .join("primary/acme/app/i42")
                    .display()
                    .to_string(),
            );
            h.core().store.insert_lane(row).await.unwrap();
            rpc(sock, "resume", json!({"attempt_id":id, "reason":"manual"})).await
        };
        assert!(response.error().is_some());
        let spec = rt
            .captured_specs
            .lock()
            .unwrap()
            .first()
            .expect("spawn")
            .clone();
        let id = spec.attempt_id.to_string();
        let td = Path::new(&spec.env_allowlist["TMPDIR"]);
        let ws = &spec.workspace_path;
        let row = get_lane(&h, &id).await;
        assert_eq!(row.state, state);
        assert!(row.pid.is_some() && row.start_time_ns.is_some());
        assert_eq!(row.port_base, Some(52_400));
        assert!(broker.is_revoked(Uuid::parse_str(row.capability_id.as_ref().unwrap()).unwrap()));
        assert!(rt.port_allocator().allocate().is_err());
        assert!(td.is_dir());
        assert!(ws.is_dir());
        assert!(tracked(&h).await.contains(&id));
        if state == LaneState::Resuming {
            let park = rpc(
                sock,
                "lane.park_armed",
                json!({"attempt_id":id, "pr_number":52}),
            )
            .await;
            assert_eq!(park.error().map(|e| e.code.as_str()), Some(ERR_CONFLICT));
            resume_err(sock, &id, "manual").await;
            assert_eq!(get_lane(&h, &id).await, row);
        }
        let mut events = h.core().subscribe_events();
        release.send(true).unwrap();
        loop {
            match events.recv().await.unwrap().event {
                WatchEvent::LaneExited { attempt_id, .. }
                | WatchEvent::LaneParkedArmed { attempt_id, .. }
                    if attempt_id == spec.attempt_id =>
                {
                    break;
                }
                _ => {}
            }
        }
        let row = get_lane(&h, &id).await;
        assert_eq!(row.pid, None);
        assert!(!tracked(&h).await.contains(&id));
        assert!(rt.port_allocator().allocate().is_ok());
        assert!(!td.exists());
        if state == LaneState::Starting {
            assert_eq!(row.state, LaneState::Exited);
            assert!(!ws.exists());
        } else {
            assert_eq!(
                (row.state, row.pr_number),
                (LaneState::ParkedArmed, Some(52))
            );
            assert_eq!(row.ended_at, Some(T0));
            assert!(ws.is_dir());
        }
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn launch_failures_before_the_lane_process_exists_do_not_spend_automatic_attempts() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let broker = RecordingBroker::new();
    let prep = Arc::new(FailableProvisioning {
        fail: AtomicBool::new(false),
        inner: OsWorkspaceAccessPreparer::default(),
    });
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let rt = GatedPosixRuntime::new(52_100, 4, None);
    let h = builder(tmp.path(), cfg, Arc::clone(&broker), Arc::clone(&rt), T0)
        .with_workspace_access(prep.clone() as Arc<dyn WorkspaceAccessPreparer>)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    let missing = tmp.path().join("missing-lane-program");
    let rows = [
        (
            21,
            StartFault::Provision,
            LaneState::Retired,
            "workspace_provision_failed",
        ),
        (
            25,
            StartFault::MarkSpawn,
            LaneState::Retired,
            "spawn_failed",
        ),
        (22, StartFault::Spawn, LaneState::Retired, "spawn_failed"),
        (
            24,
            StartFault::RuntimeAfterSpawn,
            LaneState::Exited,
            "spawn_failed",
        ),
        (
            23,
            StartFault::PersistAfterSpawn,
            LaneState::Exited,
            "spawn_failed",
        ),
    ];
    for (issue, fault, ended, cause) in rows {
        put_issue(&h, ready_issue(issue, &base, &[&format!("src/{issue}.rs")])).await;
        let mut req = json!({ "repo": "acme/app", "issues": [issue] });
        match fault {
            StartFault::Provision => prep.fail.store(true, Ordering::SeqCst),
            StartFault::Spawn => req["command"] = json!(missing.to_str().unwrap()),
            StartFault::RuntimeAfterSpawn => rt.fail_after_spawn.store(true, Ordering::SeqCst),
            StartFault::MarkSpawn | StartFault::PersistAfterSpawn => {
                set_store_fault(&h, true, fault).await;
            }
        }
        let revoked_before = broker.revoked.lock().unwrap().len();
        let spawns_before = rt.captured_specs.lock().unwrap().len();
        for _ in 0..3 {
            assert!(rpc(sock, "launch", req.clone()).await.error().is_some());
        }
        match fault {
            StartFault::Provision => prep.fail.store(false, Ordering::SeqCst),
            StartFault::Spawn => {}
            StartFault::RuntimeAfterSpawn => rt.fail_after_spawn.store(false, Ordering::SeqCst),
            StartFault::MarkSpawn | StartFault::PersistAfterSpawn => {
                set_store_fault(&h, false, fault).await;
            }
        }
        let spawn_called = !matches!(fault, StartFault::Provision | StartFault::MarkSpawn);
        let spawns = rt.captured_specs.lock().unwrap().len() - spawns_before;
        assert_eq!(spawns, if spawn_called { 3 } else { 0 }, "{issue}");
        assert_eq!(broker.revoked.lock().unwrap().len(), revoked_before + 3);
        let failed = h
            .core()
            .store
            .list_lanes_for_issue("acme/app", issue)
            .await
            .unwrap();
        let leases = h.core().store.list_port_leases().await.unwrap();
        assert_eq!(failed.len(), 3);
        for lane in &failed {
            assert_eq!(lane.state, ended, "{lane:?}");
            assert!(
                lane.exit_cause
                    .as_deref()
                    .is_some_and(|c| c.starts_with(cause)),
                "{lane:?}"
            );
            assert!(leases.iter().all(|l| l.attempt_id != lane.attempt_id));
            assert_eq!(lane.spawn_attempted, spawn_called, "{lane:?}");
            if fault != StartFault::Provision {
                assert!(!Path::new(lane.workspace_path.as_deref().unwrap()).exists());
            }
        }
        assert!(tracked(&h).await.is_empty());
        if ended == LaneState::Exited {
            let refused = rpc(
                sock,
                "launch",
                json!({ "repo": "acme/app", "issues": [issue] }),
            )
            .await;
            assert!(
                refused
                    .error()
                    .is_some_and(|e| e.message.contains("attempt limit reached (3/3)")),
                "{refused:?}"
            );
        } else {
            let founder_id = format!("founder-notice:blocked-step:{issue}");
            h.core()
                .store
                .upsert_notice(NoticeRecord {
                    notice_id: founder_id.clone(),
                    repo: "acme/app".into(),
                    kind: NoticeKind::ActionRequired,
                    message: "Founder review".into(),
                    issue: Some(issue),
                    pr: None,
                    acknowledged: false,
                    created_at: T0,
                    updated_at: T0,
                })
                .await
                .unwrap();
            let notices: Vec<_> = failed
                .iter()
                .map(|lane| format!("notice-launch-{}", lane.attempt_id))
                .collect();
            for id in &notices {
                assert!(
                    !h.core()
                        .store
                        .get_notice(id)
                        .await
                        .unwrap()
                        .unwrap()
                        .acknowledged
                );
            }
            let aid = jstr(&launch_one(sock, issue).await, "attempt_id");
            assert_eq!(get_lane(&h, &aid).await.state, LaneState::Running);
            for id in &notices {
                assert!(
                    h.core()
                        .store
                        .get_notice(id)
                        .await
                        .unwrap()
                        .unwrap()
                        .acknowledged
                );
            }
            assert!(
                !h.core()
                    .store
                    .get_notice(&founder_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .acknowledged
            );
            stop_kill(sock, &aid).await;
        }
    }
    put_issue(&h, ready_issue(26, &base, &["src/26.rs"])).await;
    *rt.gate.lock().unwrap() = true;
    let gated_sock = sock.to_path_buf();
    let gated = tokio::spawn(async move { launch_one(&gated_sock, 26).await });
    rt.spawn_entered.notified().await;
    let held = h
        .core()
        .store
        .list_lanes_for_issue("acme/app", 26)
        .await
        .unwrap();
    rt.spawn_release.notify_one();
    assert_eq!(
        (held[0].state, held[0].spawn_attempted),
        (LaneState::Starting, true)
    );
    stop_kill(sock, &jstr(&gated.await.unwrap(), "attempt_id")).await;
    for attempt_num in [5, 6] {
        let mut r = lane_row(
            &Uuid::new_v4().to_string(),
            21,
            LaneState::Exited,
            Uuid::new_v4(),
        );
        r.attempt_num = attempt_num;
        h.core().store.insert_lane(r).await.unwrap();
    }
    let refused = rpc(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [21] }),
    )
    .await;
    assert!(
        refused
            .error()
            .is_some_and(|e| e.message.contains("attempt limit reached (3/3)")),
        "{refused:?}"
    );
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn batch_launch_reports_and_publishes_each_start_failure() -> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let base = "a".repeat(40);
    let rt = GatedPosixRuntime::new(52_140, 3, None);
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
        RecordingBroker::new(),
        rt,
        T0,
    )
    .with_workspace_access(Arc::new(BatchLaunchWorkspaceFaults))
    .start()
    .await?;
    let socket = h.socket_path();
    let repo = "acme/app";
    register_repo(socket, None, &base, CFG_YAML).await;
    for (issue, path) in [(21, "src/a.rs"), (22, "src/b.rs"), (23, "src/c.rs")] {
        put_issue(&h, ready_issue(issue, &base, &[path])).await;
    }
    let mut live = h.core().subscribe_events();
    let failed = rpc(
        socket,
        "launch",
        json!({"repo": repo, "issues": [21, 22, 23]}),
    )
    .await;
    let error = failed
        .error()
        .ok_or_else(|| std::io::Error::other("launch unexpectedly succeeded"))?;
    let mut broadcast = Vec::new();
    while let Ok(event) = live.try_recv() {
        broadcast.push(event.event);
    }
    let actions = rpc_ok(socket, "reconcile", json!({"repo": repo})).await;
    let records = h.core().store.list_lanes_for_repo(repo).await?;
    assert_eq!(records.len(), 3);
    assert_rolled_back_sibling(&records, &broadcast)?;
    assert!(h.core().store.list_port_leases().await?.is_empty());
    for lane in records.into_iter().filter(|lane| lane.issue != 23) {
        let stage = if lane.issue == 21 {
            "workspace_provision_failed"
        } else {
            "spawn_failed"
        };
        let cause = lane
            .exit_cause
            .as_deref()
            .ok_or_else(|| std::io::Error::other("missing exit cause"))?;
        assert!(lane.retired_without_process());
        assert!(cause.starts_with(stage));
        assert!(error.message.contains(&format!(
            "issue #{} (attempt {}): {cause}",
            lane.issue, lane.attempt_id
        )));
        let notice_id = format!("notice-launch-{}", lane.attempt_id);
        assert!(broadcast.iter().any(|event| matches!(event,
            WatchEvent::NoticeEmitted { notice_id: id, kind: NoticeKind::Warning, message, .. }
            if id == &notice_id && message.contains(cause)
        )));
        assert!(
            actions["actions"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|action| { action["notice_id"] == notice_id && action["kind"] == "warning" })
        );
    }
    h.shutdown().await?;
    Ok(())
}

fn assert_rolled_back_sibling(lanes: &[LaneRecord], events: &[WatchEvent]) -> ForemandResult<()> {
    let sibling = lanes
        .iter()
        .find(|lane| lane.issue == 23)
        .ok_or_else(|| std::io::Error::other("missing successful sibling"))?;
    assert!(events.iter().any(|event| matches!(event,
        WatchEvent::LaneStarted { issue: 23, attempt_id, .. } if attempt_id.to_string() == sibling.attempt_id
    )));
    assert_eq!(sibling.state, LaneState::Exited);
    assert!(sibling.pid.is_none());
    let workspace = sibling
        .workspace_path
        .as_deref()
        .ok_or_else(|| std::io::Error::other("missing sibling workspace path"))?;
    assert!(!Path::new(workspace).exists());
    Ok(())
}

struct BatchLaunchWorkspaceFaults;

impl WorkspaceAccessPreparer for BatchLaunchWorkspaceFaults {
    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()> {
        let name = ws
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default();
        if name.starts_with("issue-21-") {
            return Err(ForemandError::WorkspaceProvision {
                reason: "injected copy failure".to_owned(),
            });
        }
        OsWorkspaceAccessPreparer::default().prepare_workspace_access(ws, root, privilege)?;
        if name.starts_with("issue-22-") {
            fs::remove_dir(ws)?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn failed_batch_retires_reservations_stopped_before_spawn_without_leasing_ports() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let broker = RecordingBroker::new();
    let rt = GatedPosixRuntime::new(52_120, 2, None);
    let h = builder(
        tmp.path(),
        test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
        broker.clone(),
        rt.clone(),
        T0,
    )
    .with_workspace_access(Arc::new(FailableProvisioning {
        fail: AtomicBool::new(true),
        inner: OsWorkspaceAccessPreparer::default(),
    }))
    .start()
    .await
    .unwrap();
    let socket = h.socket_path();
    register_repo(socket, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(21, &base, &["src/a.rs"])).await;
    put_issue(&h, ready_issue(22, &base, &["src/b.rs"])).await;

    let GateControl { entered, release } = broker.gate_mint(21);
    let launch = tokio::spawn({
        let socket = socket.to_owned();
        async move {
            rpc(
                &socket,
                "launch",
                json!({"repo":"acme/app", "issues":[21, 22]}),
            )
            .await
        }
    });
    entered.await.unwrap();
    let stopped = rpc_ok(
        socket,
        "stop",
        json!({"repo":"acme/app", "issue":21, "action":"kill"}),
    )
    .await;
    release.send(()).unwrap();
    assert!(launch.await.unwrap().error().is_some());
    assert_eq!(stopped["new_state"], "retired");

    let rows = h
        .core()
        .store
        .list_lanes_for_repo("acme/app")
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|lane| lane.retired_without_process() && lane.pid.is_none())
    );
    assert!(h.core().store.list_port_leases().await.unwrap().is_empty());
    assert!(rt.port_allocator().snapshot_allocated_slots().is_empty());
    assert!(tracked(&h).await.is_empty());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_and_retire_by_issue_skip_lanes_that_never_had_a_process() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let prep = Arc::new(FailableProvisioning {
        fail: AtomicBool::new(false),
        inner: OsWorkspaceAccessPreparer::default(),
    });
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let rt = GatedPosixRuntime::new(52_200, 4, None);
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .with_workspace_access(prep.clone() as Arc<dyn WorkspaceAccessPreparer>)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(31, &base, &["src/31.rs"])).await;
    put_issue(&h, ready_issue(32, &base, &["src/32.rs"])).await;
    let ran = jstr(&launch_one(sock, 31).await, "attempt_id");
    stop_kill(sock, &ran).await;
    let fail_before_process = |issue: u64| {
        let prep = Arc::clone(&prep);
        async move {
            prep.fail.store(true, Ordering::SeqCst);
            let req = json!({ "repo": "acme/app", "issues": [issue] });
            assert!(rpc(sock, "launch", req).await.error().is_some());
            prep.fail.store(false, Ordering::SeqCst);
        }
    };
    fail_before_process(31).await;
    fail_before_process(32).await;

    let resume = json!({ "repo": "acme/app", "issue": 31, "reason": "manual" });
    let resumed = rpc_ok(sock, "resume", resume.clone()).await;
    assert_eq!(jstr(&resumed, "attempt_id"), ran);
    stop_kill(sock, &ran).await;
    fail_before_process(31).await;

    let retire =
        |issue: u64| json!({ "repo": "acme/app", "issue": issue, "basis": { "kind": "founder" } });
    let retired = rpc_ok(sock, "tracker.retire", retire(31)).await;
    assert_eq!(
        (
            &retired["action"],
            &retired["previous_state"],
            &retired["attempts"]
        ),
        (&json!("retired"), &json!("exited"), &json!(3)),
        "{retired}"
    );
    assert_eq!(get_lane(&h, &ran).await.state, LaneState::Retired);

    for issue in [31, 32] {
        let refused = rpc_ok(sock, "tracker.retire", retire(issue)).await;
        assert_eq!(
            (&refused["action"], &refused["previous_state"]),
            (&json!("refused"), &json!("retired")),
            "{refused}"
        );
        let resume = json!({ "repo": "acme/app", "issue": issue, "reason": "manual" });
        let not_resumed = rpc(sock, "resume", resume).await;
        assert!(not_resumed.error().is_some(), "{not_resumed:?}");
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_kills_a_recorded_unattached_process_first_and_refuses_while_it_survives() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, _, rt) = start_env(tmp.path(), false, 52_300).await;
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(41, &base, &["src/41.rs"])).await;
    let orphan = ProcessIdentity {
        pid: 88101,
        pgid: 88101,
        start_time_ns: 999_101,
    };
    let id = Uuid::new_v4().to_string();
    let mut row = lane_row(&id, 41, LaneState::Resuming, Uuid::new_v4());
    row.pid = Some(orphan.pid);
    row.start_time_ns = Some(orphan.start_time_ns as i64);
    row.spawn_attempted = true;
    row.pr_number = Some(51);
    h.core().store.insert_lane(row).await.unwrap();

    rt.fail_stop_once.lock().unwrap().insert(orphan);
    resume_err(sock, &id, "manual").await;
    let kept = get_lane(&h, &id).await;
    assert_eq!(
        (kept.state, kept.pid, kept.start_time_ns),
        (
            LaneState::Resuming,
            Some(orphan.pid),
            Some(orphan.start_time_ns as i64)
        )
    );
    assert!(rt.captured_specs.lock().unwrap().is_empty());

    rt.synthetic.lock().unwrap().insert(orphan, None);
    let req = json!({ "attempt_id": id, "reason": "manual" });
    let resumed = rpc_ok(sock, "resume", req).await;
    let running = get_lane(&h, &id).await;
    assert_eq!(running.state, LaneState::Running);
    assert_ne!(running.pid, Some(orphan.pid));
    assert_eq!(rt.captured_specs.lock().unwrap().len(), 1, "{resumed}");
    stop_kill(sock, &id).await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_rechecks_admission_after_stopping_a_previously_recorded_process() {
    enum AdmissionChange {
        Goal,
        Hold,
        Pressure,
    }

    for (change, pr_number, expected_state, code) in [
        (
            AdmissionChange::Goal,
            Some(51),
            LaneState::ParkedArmed,
            ERR_OUTSIDE_GOAL,
        ),
        (AdmissionChange::Hold, None, LaneState::Exited, ERR_CONFLICT),
        (
            AdmissionChange::Pressure,
            Some(51),
            LaneState::ParkedArmed,
            ERR_CONCURRENCY_LIMIT,
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let base = "a".repeat(40);
        let rt = GatedPosixRuntime::new(52_320, 2, None);
        let pressure = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
        let h = builder(
            tmp.path(),
            test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests),
            RecordingBroker::new(),
            rt.clone(),
            T0,
        )
        .with_pressure_probe(pressure.clone())
        .start()
        .await
        .unwrap();
        let socket = h.socket_path();
        register_repo(socket, None, &base, CFG_YAML).await;
        h.core()
            .set_relation_completeness("acme/app", RelationCompleteness::complete());
        let mut issue = ready_issue(41, &base, &["src/41.rs"]);
        issue.labels.push("current-goal".into());
        put_issue(&h, issue.clone()).await;
        let mut other = ready_issue(42, &base, &["src/42.rs"]);
        other.labels.push("current-goal".into());
        put_issue(&h, other).await;

        let orphan = ProcessIdentity {
            pid: 88_102,
            pgid: 88_102,
            start_time_ns: 999_102,
        };
        let id = Uuid::new_v4().to_string();
        let mut row = lane_row(&id, 41, LaneState::Resuming, Uuid::new_v4());
        row.spawn_attempted = true;
        row.pr_number = pr_number;
        persist_test_lane_process(&h, row, orphan, 0, 52_320).await;

        let GateControl { entered, release } = rt.gate_stop(orphan);
        let mut request = json!({"attempt_id": id});
        if matches!(change, AdmissionChange::Goal) {
            request["goal"] = json!({"version":1, "select":{"label":"current-goal"}});
        }
        let mut resume = tokio::spawn({
            let socket = socket.to_owned();
            async move { rpc(&socket, "resume", request).await }
        });
        tokio::select! {
            result = &mut resume => panic!("resume finished before stopping the recorded process: {result:?}"),
            result = entered => result.unwrap(),
        }
        {
            let mut admission = std::pin::pin!(h.core().governor.lock_admission());
            let available =
                std::future::poll_fn(|cx| std::task::Poll::Ready(admission.as_mut().poll(cx)))
                    .await;
            assert!(available.is_ready());
            drop(available);
        }

        match change {
            AdmissionChange::Goal => {
                issue.labels.retain(|label| label != "current-goal");
                put_issue(&h, issue).await;
            }
            AdmissionChange::Hold => {
                issue.labels.push("foreman: hold".into());
                put_issue(&h, issue).await;
            }
            AdmissionChange::Pressure => {
                pressure.set_level(PressureLevel::Warn);
                h.core().governor.poll_pressure(h.core()).await.unwrap();
            }
        }
        release.send(()).unwrap();
        let response = resume.await.unwrap();
        let latest = get_lane(&h, &id).await;
        if latest.state == LaneState::Running {
            stop_kill(socket, &id).await;
        }
        assert_eq!(response.error().map(|err| err.code.as_str()), Some(code));
        assert_eq!((latest.state, latest.pid), (expected_state, None));
        assert!(tracked(&h).await.is_empty());
        assert!(h.core().store.list_port_leases().await.unwrap().is_empty());
        h.shutdown().await.unwrap();
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn seatbelt_write_fence_fails_closed_on_non_macos() {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.seatbelt_write_fence = true;

    assert!(
        matches!(cfg.validate(), Err(ForemandError::InvalidConfig { .. })),
        "seatbelt_write_fence=true must fail closed on non-macOS"
    );
}

#[cfg(target_os = "macos")]
#[ignore = "requires unsandboxed macOS host (Seatbelt cannot nest)"]
#[tokio::test]
async fn seatbelt_write_fence_wires_spawn_spec_cleans_up_tmpdir_and_reports_status() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.seatbelt_write_fence = true;

    let base = "a".repeat(40);
    let mut gate = FifoRendezvous::open(tmp.path().join("write-fence.fifo")).unwrap();
    cfg.default_lane_program = Some(PathBuf::from("/bin/sh"));
    cfg.default_lane_args = vec![
        "-c".into(),
        "read -r _ < \"$1\" && test -n \"$TMPDIR\" && echo ok > \"$TMPDIR/probe.txt\" && rm \"$TMPDIR/probe.txt\""
            .into(),
        "sh".into(),
        gate.path().to_str().unwrap().into(),
    ];
    let broker = RecordingBroker::new();
    let rt = GatedPosixRuntime::new(51_600, 4, Some(Arc::clone(&broker)));
    let h = builder(tmp.path(), cfg, broker, Arc::clone(&rt), T0)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();

    let st = rpc_ok(sock, "status", json!({})).await;
    assert_eq!(st["seatbelt_write_fence"], json!(true));
    assert!(st["mirrors_dir"].as_str().is_some());
    assert!(st["bases_dir"].as_str().is_some());
    assert!(st["workspaces_dir"].as_str().is_some());
    assert_eq!(st["lane_users"], json!([]));

    register_repo(sock, None, &base, CFG_YAML).await;
    put_issue(&h, ready_issue(77, &base, &["src/sb.rs"])).await;

    let mut events = h.core().subscribe_events();
    let l0 = launch_one(sock, 77).await;
    let aid = jstr(&l0, "attempt_id");
    let ws_path = PathBuf::from(jstr(&l0, "workspace_path"));
    let sandbox = {
        let specs = rt.captured_specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        specs[0]
            .sandbox
            .clone()
            .expect("macOS seatbelt_write_fence must attach SandboxPolicy")
    };
    assert_eq!(sandbox.workspace_path, ws_path);
    let workspaces_root = h.try_lifecycle().unwrap().workspaces_root();
    let account_root = workspaces_root.join("primary");
    assert_eq!(sandbox.tmpdir.parent(), Some(account_root.as_path()));
    let leaf = sandbox.tmpdir.file_name().unwrap().to_str().unwrap();
    assert_eq!(leaf.len(), 9);
    assert!(leaf.starts_with(&format!(".{}", &aid[..6])));
    assert!(
        leaf[7..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    let metadata = fs::metadata(&sandbox.tmpdir).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert_eq!(metadata.uid(), fs::metadata(&account_root).unwrap().uid());
    let default_path = Path::new("/Users/Shared/foreman/workspaces")
        .join(sandbox.tmpdir.strip_prefix(workspaces_root).unwrap());
    let soak_socket = default_path.join(".tmpXXXXXX/.tmpXXXXXX/daemon/run/foremand-lane.sock");
    assert!(soak_socket.as_os_str().len() <= foreman_ipc::MAX_SUN_PATH_BYTES);

    let orphan_tmp = ws_path
        .parent()
        .unwrap()
        .join(format!(".tmp-{aid}-orphanedprevgen"));
    fs::create_dir(&orphan_tmp).unwrap();
    let short_orphan = account_root.join(format!(
        ".{}{}",
        &aid[..6],
        if &leaf[7..] == "42" { "43" } else { "42" }
    ));
    fs::create_dir(&short_orphan).unwrap();
    let non_tmp = account_root.join(format!("{leaf}-other"));
    fs::create_dir(&non_tmp).unwrap();
    gate.signal().unwrap();

    let exited = wait_for_event(
        &mut events,
        |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid),
    )
    .await;
    assert!(
        matches!(
            exited,
            WatchEvent::LaneExited {
                exit: LaneExitOutcome::Exited { code: 0 },
                ..
            }
        ),
        "{exited:?}"
    );
    h.try_lifecycle().unwrap().drain_reclaimer().await.unwrap();

    assert!(
        !sandbox.tmpdir.exists(),
        "per-lane tmpdir {} must be reaped after lane exit",
        sandbox.tmpdir.display()
    );
    assert!(
        !orphan_tmp.exists(),
        "orphaned tmpdir {} must be swept on lane exit",
        orphan_tmp.display()
    );
    assert!(!short_orphan.exists());
    assert!(non_tmp.is_dir());
    assert!(
        sandbox
            .allowed_unix_sockets
            .iter()
            .any(|p| p == Path::new(foreman_protocol::RUN_DIR))
    );

    h.shutdown().await.unwrap();
}

fn lane_exec_env(mut command: std::process::Command, vars: &[(&str, &str)]) -> Vec<String> {
    let output = command.env_clear().envs(vars.iter().copied()).output();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    let env = String::from_utf8(output.stdout).unwrap();
    env.lines().map(str::to_owned).collect()
}

#[test]
fn lane_exec_replaces_shell_startup_variables_after_credential_mappings() {
    use foreman_runtime::seatbelt::{LANE_DEFAULT_LC_ALL, LANE_ZDOTDIR};
    use std::os::unix::fs::PermissionsExt as _;
    let home = TempDir::new().unwrap();
    let home = home.path().canonicalize().unwrap();
    let file = home.join(".config/foreman-lanes/model-env.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, r#"{"ACME_KEY":"mapped"}"#).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    for (var, locale, expected) in [
        ("ENV", None, LANE_DEFAULT_LC_ALL),
        ("ZDOTDIR", Some(" "), LANE_DEFAULT_LC_ALL),
        ("FOREMAN_SEATBELT_ACTIVE", Some("C"), "C"),
        ("KEPT", Some(""), LANE_DEFAULT_LC_ALL),
    ] {
        let mut vars = vec![
            ("BASH_ENV", "x"),
            ("Bash_env", "x"),
            ("Prompt_Command", "x"),
            ("ZDOTDIR", "x"),
            ("zdotdir", "x"),
            ("foreman_seatbelt_active", "1"),
        ];
        vars.extend(locale.map(|value| ("LC_ALL", value)));
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_foremand"));
        command.args(["lane-exec", "--home"]).arg(&home);
        command.args(["--credential", &format!("ACME_KEY={var}")]);
        command.args(["--", "/usr/bin/env"]);
        let mut want = vec![
            format!("LC_ALL={expected}"),
            format!("ZDOTDIR={LANE_ZDOTDIR}"),
        ];
        want.extend((var == "KEPT").then(|| "KEPT=mapped".to_owned()));
        want.sort();
        let mut env = lane_exec_env(command, &vars);
        env.sort();
        assert_eq!(env, want, "{var}");
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires unsandboxed macOS host (Seatbelt cannot nest)"]
fn lane_exec_marks_only_a_launch_that_the_kernel_confirms_as_fenced() {
    const MARKER: (&str, &str) = ("FOREMAN_SEATBELT_ACTIVE", "1");
    let profile = "(version 1)(allow default)(deny file-write*)";
    for (fenced, vars) in [(true, &[MARKER][..]), (true, &[]), (false, &[MARKER])] {
        let foremand = env!("CARGO_BIN_EXE_foremand");
        let mut command = std::process::Command::new("/usr/bin/env");
        if fenced {
            command.args(["/usr/bin/sandbox-exec", "-p", profile, "--"]);
        }
        command.args([foremand, "lane-exec", "--", "/usr/bin/env"]);
        let marked = lane_exec_env(command, vars).contains(&"FOREMAN_SEATBELT_ACTIVE=1".to_owned());
        assert_eq!(marked, fenced && !vars.is_empty());
    }
}

#[tokio::test]
async fn native_launch_and_resume_allocate_migrations_from_the_base_tree() {
    use WorkspaceProvisioningMode::{EmptyDirForTests, GitCow};
    use foreman_protocol::HarnessKind;
    use foremand::ERR_INTERNAL;

    let config = CFG_YAML.replace(
        "name: db-migrate\n    paths: [migrations/*]",
        "name: migrations\n    paths: [migrations/*.sql]\n    allocate: sequential",
    );
    for (mode, migration) in [
        (EmptyDirForTests, "migrations/0009_prev.sql"),
        (GitCow, "migrations/0009_prev café.sql"),
    ] {
        let repo = TestGitRepo::empty();
        let base = repo.commit_file(migration, b"SELECT 1;\n", "existing migration");
        repo.push_ref("main");
        repo.commit_file(
            "migrations/0099_later.sql",
            b"SELECT 2;\n",
            "later migration",
        );
        let checkout = if mode == GitCow {
            repo.origin_url()
        } else {
            repo.work_dir.to_str().unwrap()
        };

        let tmp = TempDir::new().unwrap();
        let mut cfg = test_cfg(tmp.path(), mode);
        cfg.default_lane_program = None;
        cfg.seatbelt_write_fence = false;
        cfg.harness_commands
            .insert(HarnessKind::Codex, PathBuf::from("/usr/bin/true"));
        let rt = GatedPosixRuntime::new(51_850, 4, None);
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), Arc::clone(&rt), T0)
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        register_repo(sock, Some(checkout), &base, &config).await;
        put_issue(
            &h,
            ready_issue_with(21, &base, (&["src/a.rs"], &[]), &["migrations"], None),
        )
        .await;

        let mut events = h.core().subscribe_events();
        let id = jstr(&launch_one(sock, 21).await, "attempt_id");
        for resumed in [false, true] {
            if resumed && mode == EmptyDirForTests {
                put_pull(
                    &h,
                    make_pull(54, "open", &base, vec![21], MergeableLocal::Clean),
                )
                .await;
                h.core()
                    .store
                    .set_pr_files(PrFilesUpdate {
                        repo: "acme/app",
                        pr_number: 54,
                        head_sha: &base,
                        files: sv(&["migrations/0010_self.sql"]),
                        updated_at: T0,
                    })
                    .await
                    .unwrap();
            }
            if resumed {
                let long = json!({"attempt_id": id, "resume_note": "x".repeat(513)});
                let refused = rpc(sock, "resume", long).await;
                let code = refused.error().map(|err| err.code.as_str());
                assert_eq!(code, Some(foreman_protocol::ERR_INVALID_PARAMS));
                rpc_ok(sock, "resume", json!({"attempt_id": id})).await;
            }
            wait_for_event(&mut events, |e| {
                matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == id)
            })
            .await;
            let specs = rt.captured_specs.lock().unwrap();
            let prompt = specs.last().unwrap().args.last().unwrap();
            assert!(
                prompt.ends_with("\n\nAllocated resources:\n- migrations: 10"),
                "{mode:?}, resumed={resumed}: {prompt}"
            );
        }

        if mode == EmptyDirForTests {
            put_pull(
                &h,
                make_pull(54, "closed", &base, vec![21], MergeableLocal::Clean),
            )
            .await;
            let missing = "f".repeat(40);
            register_repo(sock, Some(checkout), &missing, &config).await;
            let res = rpc(sock, "resume", json!({"attempt_id": id})).await;
            assert_eq!(res.error().map(|err| err.code.as_str()), Some(ERR_INTERNAL));
            assert_eq!(get_lane(&h, &id).await.state, LaneState::Exited);

            put_issue(&h, ready_issue(22, &missing, &["migrations/new.sql"])).await;
            let res = rpc(sock, "launch", json!({"repo": "acme/app", "issues": [22]})).await;
            assert_eq!(res.error().map(|err| err.code.as_str()), Some(ERR_INTERNAL));
            assert!(
                h.core()
                    .store
                    .list_lanes_for_issue("acme/app", 22)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(rt.captured_specs.lock().unwrap().len(), 2);

            put_issue(
                &h,
                ready_issue_with(
                    23,
                    &missing,
                    (&["src/b.rs"], &["migrations/0009_prev.sql"]),
                    &[],
                    None,
                ),
            )
            .await;
            launch_one(sock, 23).await;
            let specs = rt.captured_specs.lock().unwrap();
            assert!(
                !specs
                    .last()
                    .unwrap()
                    .args
                    .last()
                    .unwrap()
                    .contains("Allocated resources:")
            );
        }
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn git_cow_dry_run_and_sequential_resume_with_an_unfetched_default_branch() {
    use WorkspaceProvisioningMode::GitCow;
    use foreman_protocol::HarnessKind;

    let config = CFG_YAML.replace(
        "name: db-migrate\n    paths: [migrations/*]",
        "name: migrations\n    paths: [migrations/*.sql]\n    allocate: sequential",
    );
    let repo = TestGitRepo::empty();
    let base = repo.commit_file(
        "migrations/0009_prev.sql",
        b"SELECT 1;\n",
        "existing migration",
    );
    repo.push_ref("main");

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_cfg(tmp.path(), GitCow);
    cfg.default_lane_program = None;
    cfg.seatbelt_write_fence = false;
    cfg.harness_commands
        .insert(HarnessKind::Codex, PathBuf::from("/usr/bin/true"));
    let rt = GatedPosixRuntime::new(51_850, 4, None);
    let mirror_gate = Arc::new(MirrorPreparationGate(Mutex::new(None)));
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), Arc::clone(&rt), T0)
        .with_mirror_auth(mirror_gate.clone())
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    register_repo(sock, Some(repo.origin_url()), &base, &config).await;
    put_issue(
        &h,
        ready_issue_with(21, &base, (&["src/a.rs"], &[]), &["migrations"], None),
    )
    .await;

    let mut events = h.core().subscribe_events();
    let first = juuid(&launch_one(sock, 21).await, "attempt_id");
    wait_for_event(
        &mut events,
        |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if *attempt_id == first),
    )
    .await;

    let advanced = repo.commit_file(
        "migrations/0010_next.sql",
        b"SELECT 2;\n",
        "another migration",
    );
    repo.push_ref("main");
    register_repo(sock, Some(repo.origin_url()), &advanced, &config).await;
    put_issue(&h, ready_issue(22, &advanced, &["migrations/next.sql"])).await;
    let lifecycle = h.try_lifecycle().unwrap();
    let slug = RepoSlug::parse("acme/app").unwrap();
    assert!(!lifecycle.has_mirror_commit(&slug, &advanced).await.unwrap());

    let dry_launch = rpc_ok(
        sock,
        "launch",
        json!({"repo": "acme/app", "issues": [22], "dry_run": true}),
    )
    .await;
    assert_eq!(dry_launch["launched"][0]["state"], "planned");
    let dry_resume = rpc_ok(
        sock,
        "resume",
        json!({"attempt_id": first, "dry_run": true}),
    )
    .await;
    assert_eq!(dry_resume["dry_run"], true);
    assert!(!lifecycle.has_mirror_commit(&slug, &advanced).await.unwrap());

    let (gate, GateControl { entered, release }) = CallGate::new();
    *mirror_gate.0.lock().unwrap() = Some(gate);
    let mut resume = Box::pin(rpc_ok(sock, "resume", json!({"attempt_id": first})));
    tokio::select! {
        result = entered => result.unwrap(),
        result = &mut resume => panic!("resume finished before mirror preparation: {result:?}"),
    }
    {
        let mut admission = std::pin::pin!(h.core().governor.lock_admission());
        let available =
            std::future::poll_fn(|cx| std::task::Poll::Ready(admission.as_mut().poll(cx))).await;
        assert!(available.is_ready());
    }
    release.send(()).unwrap();
    resume.await;
    wait_for_event(
        &mut events,
        |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if *attempt_id == first),
    )
    .await;
    assert!(lifecycle.has_mirror_commit(&slug, &advanced).await.unwrap());
    launch_one(sock, 22).await;
    {
        let specs = rt.captured_specs.lock().unwrap();
        assert_eq!(specs.len(), 3);
        for (spec, number) in specs.iter().zip([10, 11, 11]) {
            let prompt = spec.args.last().unwrap();
            assert!(
                prompt.ends_with(&format!("\n\nAllocated resources:\n- migrations: {number}")),
                "{prompt}"
            );
        }
    }
    h.shutdown().await.unwrap();
}

fn write_roles_file(path: &Path, roles: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "version": 1, "revision": 1, "updated_at": format_rfc3339_utc(T0),
            "roles": roles
        })
        .to_string(),
    )
    .unwrap();
}

async fn roles_file_daemon(root: &Path) -> (ForemandDaemon, Arc<GatedPosixRuntime>) {
    use foreman_protocol::HarnessKind;

    let mut cfg = DaemonConfig::in_dir(root);
    cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    for harness in [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::Agy] {
        cfg.harness_commands.insert(harness, "/usr/bin/true".into());
    }
    let rt = GatedPosixRuntime::new(52_100, 8, None);
    let h = builder(root, cfg, RecordingBroker::new(), Arc::clone(&rt), T0)
        .start()
        .await
        .unwrap();
    let base = "a".repeat(40);
    let checkout = root.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let yaml = format!(
        "{CFG_YAML}design:\n  skill: pair:design\npair:\n  implementer_model: gpt-6.3-astra\n  implementer_effort: high\n  designer_model: fable\n  designer_effort: medium\n"
    );
    register_repo(h.socket_path(), checkout.to_str(), &base, &yaml).await;
    put_issue(&h, ready_issue(1, &base, &["src/app.rs"])).await;
    let mut design = ready_issue(3, &base, &["docs/design.md"]);
    design.body = design
        .body
        .replace("```yaml\n", "```yaml\ndesign: {for: 2}\n");
    put_issue(&h, design).await;
    (h, rt)
}

fn captured_role_invocation(runtime: &GatedPosixRuntime) -> (Vec<String>, Value) {
    let specs = runtime.captured_specs.lock().unwrap();
    let spec = specs.last().unwrap();
    let launcher = fs::read(&spec.env_allowlist["PAIR_LAUNCHER_FILE"]).unwrap();
    (
        spec.args.clone(),
        serde_json::from_slice(&launcher).unwrap(),
    )
}

#[tokio::test]
async fn roles_file_overrides_legacy_models_on_the_command_line_and_in_the_launcher() {
    let tmp = TempDir::new().unwrap();
    let (h, rt) = roles_file_daemon(tmp.path()).await;
    let system = &h.core().config.pair_system_config_path;
    let user = h.core().config.pair_user_config_path.as_ref().unwrap();
    for (path, values) in [
        (
            system.clone(),
            r#"{"implementer_model":"gemini-4-carbon","implementer_effort":"xhigh"}"#,
        ),
        (user.clone(), r#"{"designer_effort":true}"#),
        (
            tmp.path().join("checkout/.pair.json"),
            r#"{"implementer_model":"opus","designer_model":"sonnet"}"#,
        ),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, values).unwrap();
    }
    write_roles_file(
        &tmp.path().join("etc/foreman/roles.json"),
        json!({
            "implementer": {"model":"sonnet", "effort":"low"},
            "designer": {"model":"haiku"}
        }),
    );
    let mut events = h.core().subscribe_events();
    for (issue, model, effort) in [(1, "sonnet", Some("low")), (3, "haiku", None)] {
        let release = rt.gate_next_exit();
        let lane = launch_one(h.socket_path(), issue).await;
        let id = juuid(&lane, "attempt_id");
        let (args, launcher) = captured_role_invocation(&rt);
        release.send(true).unwrap();
        wait_for_event(
            &mut events,
            |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if *attempt_id == id),
        )
        .await;
        assert_eq!(lane["route"], "claude");
        assert!(args.windows(2).any(|p| p == ["--model", model]));
        assert_eq!(
            args.windows(2)
                .find(|p| p[0] == "--effort")
                .map(|p| p[1].as_str()),
            effort
        );
        assert_eq!(launcher["config"]["implementer_model"], "sonnet");
        assert_eq!(launcher["config"]["implementer_effort"], "low");
        assert_eq!(launcher["config"]["designer_model"], "haiku");
        for key in ["reviewer_model", "reviewer_effort"] {
            assert!(launcher["config"].get(key).is_none());
        }
        assert_eq!(
            launcher["config"].get("designer_effort"),
            Some(&Value::Null)
        );
        assert_eq!(launcher["implementer"]["model"], model);
        assert_eq!(launcher["implementer"]["effort"], json!(effort));
        let recorded = get_lane(&h, &id.to_string()).await.role_selection.unwrap();
        assert_eq!(recorded.harness.as_str(), "claude");
        assert_eq!(recorded.model.as_deref(), Some(model));
        assert_eq!(recorded.effort.as_deref(), effort);
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn retired_role_settings_cannot_replace_the_roles_file_at_launch() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let (h, rt) = roles_file_daemon(tmp.path()).await;
    let socket = h.socket_path();
    let path = tmp.path().join("etc/foreman/roles.json");
    let launch = |issues, dry_run| {
        rpc(
            socket,
            "launch",
            json!({"repo":"acme/app", "issues":issues, "dry_run":dry_run}),
        )
    };
    for dry_run in [true, false] {
        let reply = launch(vec![1], dry_run).await;
        let err = reply.error().expect("launch should require the roles file");
        assert_eq!(err.code, ERR_INVALID_PARAMS);
        assert!(err.message.contains(path.to_str().unwrap()), "{err:?}");
        assert!(err.message.contains("foreman roles set"), "{err:?}");
    }

    for (roles, mode, affected) in [
        (Value::Null, 0o600, vec![1]),
        (json!({}), 0o666, vec![3]),
        (
            json!({"implementer":{"model":"sonnet","effort":"low"}}),
            0o600,
            vec![1, 3],
        ),
        (
            json!({"implementer":{"model":"sonnet","effort":"low"},"designer":{"model":"typo"}}),
            0o600,
            vec![3],
        ),
    ] {
        write_roles_file(&path, roles);
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        for dry_run in [true, false] {
            let reply = launch(affected.clone(), dry_run).await;
            let err = reply.error().expect("roles file should refuse launch");
            assert_eq!(err.code, ERR_INVALID_PARAMS);
            assert!(err.message.contains(path.to_str().unwrap()), "{err:?}");
        }
    }
    assert!(
        launch(vec![1], true).await.is_ok(),
        "an invalid designer must not refuse implementer"
    );
    assert!(
        rpc(
            socket,
            "launch",
            json!({
                "repo":"acme/app", "issues":[3], "command":"/usr/bin/true", "dry_run":true
            })
        )
        .await
        .is_ok()
    );
    assert!(rt.captured_specs.lock().unwrap().is_empty());
    for issue in [1, 3] {
        assert!(
            h.core()
                .store
                .list_lanes_for_issue("acme/app", issue)
                .await
                .unwrap()
                .is_empty()
        );
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn roles_file_changes_and_errors_do_not_replace_the_model_on_resume() {
    let tmp = TempDir::new().unwrap();
    let (h, rt) = roles_file_daemon(tmp.path()).await;
    let socket = h.socket_path();
    let path = tmp.path().join("etc/foreman/roles.json");
    write_roles_file(
        &path,
        json!({"implementer":{"model":"gpt-6.3-astra","effort":"high"}}),
    );
    let mut events = h.core().subscribe_events();
    let lane = launch_one(socket, 1).await;
    let id = juuid(&lane, "attempt_id");
    wait_for_event(
        &mut events,
        |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if *attempt_id == id),
    )
    .await;

    register_repo(
        socket,
        tmp.path().join("checkout").to_str(),
        &"a".repeat(40),
        &format!(
            "{CFG_YAML}pair:\n  implementer_model: gpt-6.3-astra\n  implementer_effort: xhigh\n"
        ),
    )
    .await;
    for roles in [
        Some(json!({"implementer":{"model":"sonnet","effort":"low"}})),
        Some(Value::Null),
        None,
    ] {
        if let Some(roles) = roles {
            write_roles_file(&path, roles);
        } else {
            fs::remove_file(&path).unwrap();
        }
        let release = rt.gate_next_exit();
        rpc_ok(
            socket,
            "resume",
            json!({"attempt_id":id, "reason":"manual"}),
        )
        .await;
        let (args, launcher) = captured_role_invocation(&rt);
        release.send(true).unwrap();
        wait_for_event(
            &mut events,
            |e| matches!(e, WatchEvent::LaneExited { attempt_id, .. } if *attempt_id == id),
        )
        .await;
        assert!(args.windows(2).any(|p| p == ["--model", "gpt-6.3-astra"]));
        assert!(
            args.iter()
                .any(|arg| arg == r#"model_reasoning_effort="high""#)
        );
        assert_eq!(launcher["config"]["implementer_model"], "gpt-6.3-astra");
        assert_eq!(launcher["config"]["implementer_effort"], "high");
        assert_eq!(launcher["config"].get("designer_model"), Some(&Value::Null));
        assert_eq!(
            launcher["config"].get("designer_effort"),
            Some(&Value::Null)
        );
    }
    h.shutdown().await.unwrap();
}

async fn wait_for_exit(
    events: &mut tokio::sync::broadcast::Receiver<foremand::PersistedWatchEvent>,
    id: &str,
) {
    wait_for_event(events, |event| {
        matches!(event, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == id)
    })
    .await;
}

/// Starts a daemon with two providers and a fake `claude`, which records each run under `runs`.
/// If `runs/failure` exists, a run ends with that output and exit code 1.
async fn provider_daemon(root: &Path) -> (ForemandDaemon, PathBuf, PathBuf) {
    use foreman_protocol::HarnessKind;
    use std::os::unix::fs::PermissionsExt;

    let runs = root.join("runs");
    fs::create_dir(&runs).unwrap();
    let script = root.join("fake-claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -eu\nn=1\nwhile [ -e '{runs}'/\"$n\".args ]; do n=$((n + 1)); done\n\
             env > '{runs}'/\"$n\".env\ncp \"$PAIR_LAUNCHER_FILE\" '{runs}'/\"$n\".launcher\n\
             printf '%s\\n' \"$@\" > '{runs}'/\"$n\".args\n\
             printf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-%s\"}}\\n' \"$n\"\n\
             if [ -e '{runs}/failure' ]; then cat '{runs}/failure'; exit 1; fi\n",
            runs = runs.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = DaemonConfig::in_dir(root);
    write_roles_file(
        &cfg.roles_file_path,
        json!({"implementer": {"model": "sonnet", "effort": "low"}}),
    );
    let providers_path = cfg.providers_file_path.clone();
    fs::write(
        &providers_path,
        json!({"version": 1, "providers": {
            "opencode": {"base_url": "https://opencode.test", "credential_key": "OPENCODE_API_KEY"},
            "openkodo": {
                "base_url": "https://openkodo.test", "credential_key": "OPENKODO_API_KEY",
                "auth_mode": "api_key",
            },
        }})
        .to_string(),
    )
    .unwrap();
    cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.seatbelt_write_fence = false;
    cfg.harness_commands.insert(HarnessKind::Claude, script);
    let h = builder(
        root,
        cfg,
        RecordingBroker::new(),
        GatedPosixRuntime::new(52_300, 8, None),
        T0,
    )
    .with_workspace_access(LaneCredentials::new(
        root,
        None,
        Some(r#"{"OPENCODE_API_KEY":"code-key","OPENKODO_API_KEY":"kodo-key"}"#),
    ))
    .start()
    .await
    .unwrap();
    (h, runs, providers_path)
}

/// Resumes an exited lane and returns the session ID passed to the recorded `run`.
async fn resumed_session(
    h: &ForemandDaemon,
    (runs, run): (&Path, u32),
    id: &str,
) -> Option<String> {
    let mut events = h.core().subscribe_events();
    let request = json!({"attempt_id": id, "reason": "manual"});
    rpc_ok(h.socket_path(), "resume", request).await;
    wait_for_exit(&mut events, id).await;
    let args = fs::read_to_string(runs.join(format!("{run}.args"))).unwrap();
    let mut args = args.lines().skip_while(|line| *line != "--resume");
    args.nth(1).map(str::to_owned)
}

#[tokio::test]
async fn provider_routes_inject_one_key_and_never_resume_a_session_on_another_provider() {
    let tmp = TempDir::new().unwrap();
    let (h, runs, providers_path) = provider_daemon(tmp.path()).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    let config = |provider: &str| {
        format!(
            "{CFG_YAML}implementer:\n  fallbacks:\n    - {{name: open-weights, provider: {provider}, harness: claude, model: '@preset/deepseek-only'}}\n    - {{name: backup, provider: opencode, harness: claude, model: glm-5}}\n"
        )
    };
    register_repo(sock, None, &base, &config("opencode")).await;
    for n in [1, 2, 3] {
        put_issue(&h, ready_issue(n, &base, &[&format!("src/f{n}.rs")])).await;
    }
    let launch = |issue: u64| {
        json!({
            "repo": "acme/app", "issues": [issue], "route": "open-weights",
            "env": {"OPENCODE_API_KEY": "ambient-key", "openkodo_api_key": "ambient-key"},
        })
    };
    let read =
        |run: u32, kind: &str| fs::read_to_string(runs.join(format!("{run}.{kind}"))).unwrap();
    let assert_provider = |run: u32, provider: &str| {
        let (url, token, blank) = match provider {
            "opencode" => (
                "https://opencode.test",
                "ANTHROPIC_AUTH_TOKEN=code-key",
                "ANTHROPIC_API_KEY=",
            ),
            _ => (
                "https://openkodo.test",
                "ANTHROPIC_API_KEY=kodo-key",
                "ANTHROPIC_AUTH_TOKEN=",
            ),
        };
        let env = read(run, "env");
        let url = format!("ANTHROPIC_BASE_URL={url}");
        for line in [url.as_str(), token, blank] {
            assert!(env.lines().any(|l| l == line), "run {run}: missing {line}");
        }
        assert_eq!(env.matches("-key").count(), 1, "run {run}");
        assert!(
            !env.to_ascii_lowercase().contains("_api_key=ambient"),
            "run {run}"
        );
        let launcher: Value = serde_json::from_str(&read(run, "launcher")).unwrap();
        assert_eq!(launcher["implementer"]["provider"], provider);
    };
    let mut events = h.core().subscribe_events();

    let id = jstr(
        &rpc_ok(sock, "launch", launch(1)).await["launched"][0],
        "attempt_id",
    );
    wait_for_exit(&mut events, &id).await;
    assert_provider(1, "opencode");
    assert!(read(1, "args").contains("--model\n@preset/deepseek-only\n"));

    enum History {
        Kept,
        WithoutProvider,
        Pruned,
        LastPruned,
    }
    for (run, provider, history, resumed) in [
        (2, "openkodo", History::Kept, None),
        (3, "openkodo", History::Kept, Some("sess-2")),
        (4, "openkodo", History::WithoutProvider, None),
        (5, "openkodo", History::Pruned, None),
        (6, "openkodo", History::Kept, Some("sess-5")),
        (7, "opencode", History::Kept, None),
        (8, "openkodo", History::LastPruned, None),
        (9, "openkodo", History::Kept, Some("sess-8")),
    ] {
        register_repo(sock, None, &base, &config(provider)).await;
        let sql = match history {
            History::Kept => None,
            History::WithoutProvider => Some("UPDATE lane_generations SET provider = NULL"),
            History::Pruned => Some("DELETE FROM lane_generations"),
            History::LastPruned => Some(
                "DELETE FROM lane_generations
                 WHERE generation = (SELECT MAX(generation) FROM lane_generations)",
            ),
        };
        if let Some(sql) = sql {
            h.core()
                .store
                .write_tx(move |tx| Ok(tx.execute(sql, [])?))
                .await
                .unwrap();
        }
        let session = resumed_session(&h, (&runs, run), &id).await;
        assert_provider(run, provider);
        assert_eq!(session.as_deref(), resumed, "run {run}");
        let detail = rpc_ok(sock, "observability.lane_detail", json!({"attempt_id": id})).await;
        assert_eq!(detail["generations"][0]["provider"], provider, "run {run}");
        let lane = h.core().store.get_lane(&id).await.unwrap().unwrap();
        assert_eq!(lane.thread_id, Some(format!("sess-{run}")));
    }

    rpc_ok(
        sock,
        "route.exhaust",
        json!({"route": "provider:OpenKodo", "reason": "credit", "retry_after_secs": 300}),
    )
    .await;
    let mut events = h.core().subscribe_events();
    let l2 = rpc_ok(sock, "launch", launch(2)).await["launched"][0].clone();
    assert_eq!(
        (&l2["route"], &l2["account"]),
        (&json!("backup"), &json!("routed"))
    );
    let id = jstr(&l2, "attempt_id");
    wait_for_exit(&mut events, &id).await;
    assert_provider(10, "opencode");
    let capacity = rpc_ok(sock, "capacity.status", json!({})).await;
    let key = &capacity["route_exhaustions"][0]["route"];
    assert_eq!(key, "provider:openkodo");
    let cleared = rpc_ok(
        sock,
        "capacity.clear",
        json!({"route": key, "founder": true}),
    )
    .await;
    assert_eq!(cleared["cleared"], true);

    fs::write(&providers_path, "{").unwrap();
    for request in [
        launch(3),
        json!({"repo": "acme/app", "issues": [3], "route": "claude"}),
    ] {
        let refused = rpc(sock, "launch", request).await;
        let error = refused.error().unwrap();
        assert_eq!(error.code, ERR_INVALID_PARAMS);
        assert!(error.message.contains(providers_path.to_str().unwrap()));
    }
    assert!(!runs.join("11.args").exists());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_terminal_provider_error_marks_what_the_next_launch_must_avoid() {
    let tmp = TempDir::new().unwrap();
    let (h, runs, _) = provider_daemon(tmp.path()).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    let config = format!(
        "{CFG_YAML}implementer:\n  fallbacks:\n    - {{name: open-weights, provider: opencode, harness: claude, model: glm-5}}\n    - {{name: backup, provider: opencode, harness: claude, model: glm-5}}\n    - {{name: kodo, provider: openkodo, harness: claude, model: glm-5}}\n"
    );
    register_repo(sock, None, &base, &config).await;
    let failure = runs.join("failure");
    let result = |status: u16, text: &str| {
        json!({
            "type": "result", "subtype": "success", "is_error": true,
            "api_error_status": status, "result": text,
        })
        .to_string()
    };
    let run = async |issue: u64, route: &str, output: Option<&str>| {
        put_issue(
            &h,
            ready_issue(issue, &base, &[&format!("src/f{issue}.rs")]),
        )
        .await;
        match output {
            Some(output) => fs::write(&failure, output).unwrap(),
            None => drop(fs::remove_file(&failure)),
        }
        let mut events = h.core().subscribe_events();
        let request = json!({"repo": "acme/app", "issues": [issue], "route": route});
        let launched = rpc_ok(sock, "launch", request).await["launched"][0].clone();
        let id = jstr(&launched, "attempt_id");
        wait_for_exit(&mut events, &id).await;
        let lane = get_lane(&h, &id).await;
        (id, lane.route, lane.exit_cause.unwrap())
    };
    let marks = async || {
        let capacity = rpc_ok(sock, "capacity.status", json!({})).await;
        capacity["route_exhaustions"].clone()
    };

    let quoted = "API Error: 429 rate limit, 402 insufficient credits, 401 unauthorized";
    let assistant = json!({
        "type": "assistant", "message": {"content": [{"type": "text", "text": quoted}]},
    });
    let limit = result(429, "API Error: Request rejected (429) · Quota exceeded");
    let limit_in_two_hours = result(429, "API Error: 429 Rate limited, retry in 2 hours");
    let no_credit = result(402, "API Error: 402 Insufficient credits");
    let no_auth = result(401, "Invalid API key · Fix external API key");
    let ambiguous = result(500, "API Error: 500 upstream 429");

    for (issue, route, output) in [
        (1, "open-weights", format!("{limit}\n{assistant}")),
        (2, "open-weights", ambiguous),
        (3, "claude", limit.clone()),
        (4, "claude", no_credit.clone()),
    ] {
        let (_, ran_on, cause) = run(issue, route, Some(&output)).await;
        assert_eq!((ran_on.as_str(), cause.as_str()), (route, "exited(1)"));
        assert_eq!(marks().await, json!([]), "{output}");
    }

    let (unspent, _, cause) = run(5, "open-weights", Some(&no_auth)).await;
    assert_eq!(cause, "not_logged_in: exited(1)");
    let (spent, _, cause) = run(6, "open-weights", None).await;
    assert_eq!(cause, "exited(0)");
    fs::write(&failure, &no_auth).unwrap();
    for (id, expected) in [
        (&unspent, "not_logged_in: exited(1)"),
        (&spent, "exited(1): not_logged_in"),
    ] {
        let mut events = h.core().subscribe_events();
        let request = json!({"attempt_id": id, "reason": "manual"});
        rpc_ok(sock, "resume", request).await;
        wait_for_exit(&mut events, id).await;
        assert_eq!(get_lane(&h, id).await.exit_cause.unwrap(), expected);
    }
    assert_eq!(marks().await, json!([]));

    for (issue, output, key, reset_at, next) in [
        (7, &limit, "route:open-weights", Some(T0 + 3_600), "backup"),
        (
            9,
            &limit_in_two_hours,
            "route:open-weights",
            Some(T0 + 7_200),
            "backup",
        ),
        (11, &no_credit, "provider:opencode", None, "kodo"),
    ] {
        let (_, ran_on, cause) = run(issue, "open-weights", Some(output)).await;
        assert_eq!(
            (ran_on.as_str(), cause.as_str()),
            ("open-weights", "exited(1)")
        );
        let listed = marks().await;
        assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed[0]["route"], key);
        assert_eq!(listed[0]["reset_at"], json!(reset_at), "{key}");
        let (_, ran_on, _) = run(issue + 1, "open-weights", None).await;
        assert_eq!(ran_on, next, "{key}");
        let clear = json!({"route": key, "founder": true});
        assert_eq!(rpc_ok(sock, "capacity.clear", clear).await["cleared"], true);
    }
    assert_eq!(run(13, "open-weights", None).await.1, "open-weights");

    let sql = "CREATE TRIGGER forget_provider AFTER INSERT ON lane_generations
               BEGIN UPDATE lane_generations SET provider = NULL; END";
    let forget = h.core().store.write_tx(move |tx| Ok(tx.execute(sql, [])?));
    forget.await.unwrap();
    run(14, "open-weights", Some(&no_credit)).await;
    let listed = marks().await;
    assert_eq!(listed[0]["route"], "route:open-weights");
    assert_eq!(listed[0]["reset_at"], Value::Null);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fallback_named_like_a_harness_keeps_its_session_until_its_target_changes() {
    let tmp = TempDir::new().unwrap();
    let (h, runs, _) = provider_daemon(tmp.path()).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    let config = |model: &str| {
        let route = |name: &str| {
            format!("    - {{name: {name}, provider: opencode, harness: claude, model: {model}}}\n")
        };
        let routes = [route("codex"), route("agy")].concat();
        format!("{CFG_YAML}implementer:\n  fallbacks:\n{routes}")
    };
    for (issue, name, first) in [(1, "codex", 1), (2, "agy", 4)] {
        register_repo(sock, None, &base, &config("glm-5")).await;
        put_issue(
            &h,
            ready_issue(issue, &base, &[&format!("src/f{issue}.rs")]),
        )
        .await;
        let mut events = h.core().subscribe_events();
        let request = json!({
            "repo": "acme/app", "issues": [issue], "route": name, "account": "routed",
        });
        let lane = rpc_ok(sock, "launch", request).await["launched"][0].clone();
        assert_eq!(
            (&lane["route"], &lane["account"]),
            (&json!(name), &json!("routed"))
        );
        let id = jstr(&lane, "attempt_id");
        wait_for_exit(&mut events, &id).await;
        let kept = resumed_session(&h, (&runs, first + 1), &id).await;
        assert_eq!(kept, Some(format!("sess-{first}")), "{name}");
        register_repo(sock, None, &base, &config("glm-6")).await;
        let dropped = resumed_session(&h, (&runs, first + 2), &id).await;
        assert_eq!(dropped, None, "{name}");
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_provider_only_host_launches_and_resumes_with_a_launcher_that_pair_accepts() {
    use foreman_host_config::pair_config::{ConfigLayer, PairConfigLayers, resolve_pair_config};

    let tmp = TempDir::new().unwrap();
    let (h, runs, _) = provider_daemon(tmp.path()).await;
    let sock = h.socket_path();
    let base = "a".repeat(40);
    register_repo(sock, None, &base, CFG_YAML).await;
    for n in [1, 2] {
        put_issue(&h, ready_issue(n, &base, &[&format!("src/f{n}.rs")])).await;
    }
    let set_provider = |provider: &str| {
        write_roles_file(
            &h.core().config.roles_file_path,
            json!({"implementer": {
                "open-weights": {"provider": provider, "model": "@preset/deepseek-only", "effort": "high"},
            }}),
        );
    };
    let check_launcher = |run: u32, provider: &str| {
        let launcher: Value =
            serde_json::from_slice(&fs::read(runs.join(format!("{run}.launcher"))).unwrap())
                .unwrap();
        assert_eq!(
            launcher["implementer"],
            json!({
                "provider": provider, "model": "@preset/deepseek-only", "effort": "high",
                "resolved_model": "@preset/deepseek-only",
            }),
            "run {run}"
        );
        let layer = ConfigLayer {
            source: "launcher",
            values: launcher["config"].as_object().unwrap(),
        };
        let layers = PairConfigLayers {
            launcher: Some(layer),
            ..Default::default()
        };
        let resolved = resolve_pair_config(Path::new("/tmp/pair/config.json"), layers).unwrap();
        for key in ["implementer_model", "implementer_effort"] {
            assert_eq!(resolved.config.get(key), Some(&Value::Null), "run {run}");
        }
    };
    set_provider("opencode");

    let refused = rpc(
        sock,
        "launch",
        json!({"repo": "acme/app", "issues": [1], "route": "primary"}),
    )
    .await;
    assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);

    let mut events = h.core().subscribe_events();
    let request = |issue: u64| json!({"repo": "acme/app", "issues": [issue]});
    let launched = rpc_ok(sock, "launch", request(1)).await["launched"][0].clone();
    assert_eq!(
        (&launched["route"], &launched["account"]),
        (&json!("open-weights"), &json!("routed"))
    );
    let id = jstr(&launched, "attempt_id");
    wait_for_exit(&mut events, &id).await;
    check_launcher(1, "opencode");
    let recorded = get_lane(&h, &id).await.role_selection.unwrap();
    assert_eq!(
        (recorded.harness.as_str(), recorded.model),
        ("claude", None)
    );

    for (run, provider, session) in [
        (2, "opencode", Some("sess-1")),
        (3, "openkodo", None),
        (4, "openkodo", Some("sess-3")),
    ] {
        set_provider(provider);
        let resumed = resumed_session(&h, (&runs, run), &id).await;
        assert_eq!(resumed.as_deref(), session, "run {run}");
        check_launcher(run, provider);
    }
    h.core()
        .store
        .write_tx(|tx| Ok(tx.execute("UPDATE lanes SET role_model = '@preset/old'", [])?))
        .await
        .unwrap();
    resumed_session(&h, (&runs, 5), &id).await;
    check_launcher(5, "openkodo");

    write_roles_file(
        &h.core().config.roles_file_path,
        json!({"implementer": {
            "claude": {"model": "sonnet", "effort": "low"},
            "open-weights": {"provider": "openkodo", "model": "@preset/deepseek-only"},
        }}),
    );
    rpc_ok(
        sock,
        "route.exhaust",
        json!({"route": "route:open-weights", "reason": "quota", "retry_after_secs": 300}),
    )
    .await;
    let resume = rpc(
        sock,
        "resume",
        json!({"attempt_id": id, "reason": "manual"}),
    )
    .await;
    assert!(resume.error().unwrap().message.contains("exhausted"));
    let mut events = h.core().subscribe_events();
    let native = rpc_ok(sock, "launch", request(2)).await["launched"][0].clone();
    assert_eq!(
        (&native["route"], &native["account"]),
        (&json!("claude"), &json!("primary"))
    );
    wait_for_exit(&mut events, &jstr(&native, "attempt_id")).await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_launch_batch_keeps_the_providers_it_read_when_it_started() {
    let tmp = TempDir::new().unwrap();
    let (origin, sha) = create_bare_origin();
    let (gate, GateControl { entered, release }) = CallGate::new();
    let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::GitCow);
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.harness_commands.insert(
        foreman_protocol::HarnessKind::Claude,
        "/usr/bin/true".into(),
    );
    write_roles_file(
        &cfg.roles_file_path,
        json!({"implementer": {"model": "sonnet", "effort": "low"}}),
    );
    let providers_path = cfg.providers_file_path.clone();
    let h = builder(
        tmp.path(),
        cfg,
        RecordingBroker::new(),
        GatedPosixRuntime::new(52_340, 4, None),
        T0,
    )
    .with_mirror_auth(Arc::new(MirrorPreparationGate(Mutex::new(Some(gate)))))
    .start()
    .await
    .unwrap();
    register_repo(h.socket_path(), Some(origin.origin_url()), &sha, CFG_YAML).await;
    for n in [1, 2] {
        put_issue(&h, ready_issue(n, &sha, &[&format!("src/f{n}.rs")])).await;
    }
    let request = |issue: u64| {
        serde_json::from_value(json!({"repo": "acme/app", "issues": [issue]})).unwrap()
    };
    let lifecycle = h.try_lifecycle().unwrap();
    let mut launch = Box::pin(lifecycle.launch_batch(request(1)));
    tokio::select! {
        result = entered => result.unwrap(),
        result = &mut launch => panic!("launch completed before mirror preparation: {result:?}"),
    }
    fs::write(&providers_path, "{").unwrap();
    release.send(()).unwrap();
    assert_eq!(launch.await.unwrap().launched.len(), 1);
    assert!(matches!(
        lifecycle.launch_batch(request(2)).await,
        Err(ForemandError::InvalidConfig { .. })
    ));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_implementer_launcher_pair_config_thread_id_resume_openrouter() {
    use foreman_protocol::HarnessKind;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let record_dir = tmp.path().join("recorded");
    let checkout_dir = tmp.path().join("checkout");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&record_dir).unwrap();
    fs::create_dir_all(&checkout_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let report = json!({
        "outcome": "hand_back", "cause": "spec_gap", "rounds": 2, "followups": [7],
        "notes": "Storage choice is open. <!-- foreman-append: untrusted -->",
        "findings": ["Missing runbook", "Missing runbook"],
        "questions": [{
            "owner": "coordinator", "question": "Which storage?",
            "options": ["Local files", "Object storage"], "recommendation": "Local files"
        }]
    });
    let parked_pr = 54;
    let parked_report = json!({
        "outcome": "merged", "pr": parked_pr,
        "findings": ["Missing fallback runbook"], "notes": "PR left armed"
    });
    let write_fake_harness = |name: &str, init_line: &str| -> PathBuf {
        let script_path = bin_dir.join(format!("fake-{name}"));
        let rec_prefix = record_dir.join(name);
        let script = format!(
            "#!/bin/sh\n\
             set -eu\n\
             n=1\n\
             while [ -e '{prefix}'.\"$n\".done ]; do n=$((n + 1)); done\n\
             printf '%s\\n' \"$@\" > '{prefix}'.\"$n\".args\n\
             if [ '{name}' = 'agy' ]; then cat > '{prefix}'.\"$n\".stdin; fi\n\
             env > '{prefix}'.\"$n\".env\n\
             test -n \"$PAIR_LAUNCHER_FILE\"\n\
             test -f \"$PAIR_LAUNCHER_FILE\"\n\
             cp \"$PAIR_LAUNCHER_FILE\" '{prefix}'.\"$n\".launcher.json\n\
             ls -ld \"$PAIR_LAUNCHER_FILE\" > '{prefix}'.\"$n\".launcher.ls\n\
             test -n \"$FOREMAN_RESULT\"\n\
             if [ '{name}' = 'agy' ] && [ \"$n\" = 1 ]; then\n\
             cat > \"$FOREMAN_RESULT\" <<'RESULT'\n{report}\nRESULT\n\
             fi\n\
             if [ -n \"${{PARKED_RESULT_GATE:-}}\" ]; then\n\
             read -r _ < \"$PARKED_RESULT_GATE\"\n\
             cat > \"$FOREMAN_RESULT\" <<'RESULT'\n{parked_report}\nRESULT\n\
             fi\n\
             printf '%s\\n' '{init_line}'\n\
             touch '{prefix}'.\"$n\".done\n",
            prefix = rec_prefix.display(),
            name = name,
            init_line = init_line,
        );
        fs::write(&script_path, script).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        script_path
    };

    let fake_agy = write_fake_harness(
        "agy",
        r#"{"event":"init","conversation_id":"agy-conv-e2e-1","init":{"cwd":"/tmp"}}"#,
    );
    let fake_claude = write_fake_harness(
        "claude",
        r#"{"type":"system","subtype":"init","session_id":"claude-sess-e2e-2","model":"claude-sonnet-4-6"}"#,
    );
    let fake_codex = write_fake_harness(
        "codex",
        r#"{"type":"thread.started","thread_id":"codex-thr-e2e-3"}"#,
    );

    let mut cfg = DaemonConfig::in_dir(tmp.path());
    write_roles_file(
        &cfg.roles_file_path,
        json!({
            "implementer":{
                "agy":{"model":"gemini-4-neon","effort":"xhigh"},
                "claude":{"model":"sonnet","effort":"low"},
                "codex":{"model":"gpt-6.2-sol","effort":"ultra"}
            },
            "designer":{"model":"fable","effort":"medium"}
        }),
    );
    cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    cfg.default_stop_grace = Duration::from_secs(2);
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    cfg.seatbelt_write_fence = false;
    cfg.harness_commands.insert(HarnessKind::Agy, fake_agy);
    cfg.harness_commands
        .insert(HarnessKind::Claude, fake_claude);
    cfg.harness_commands.insert(HarnessKind::Codex, fake_codex);

    let sys_pair = cfg.pair_system_config_path.clone();
    let user_pair = cfg.pair_user_config_path.clone().unwrap();
    fs::create_dir_all(sys_pair.parent().unwrap()).unwrap();
    fs::create_dir_all(user_pair.parent().unwrap()).unwrap();
    fs::write(&sys_pair, r#"{ "implementer_model": "gemini-4-carbon" }"#).unwrap();
    fs::set_permissions(&sys_pair, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&user_pair, r#"{ "implementer_effort": "xhigh" }"#).unwrap();
    fs::set_permissions(&user_pair, fs::Permissions::from_mode(0o600)).unwrap();

    let broker = RecordingBroker::new();
    let rt = GatedPosixRuntime::new(51_800, 8, Some(Arc::clone(&broker)));
    let h = builder(tmp.path(), cfg, broker, Arc::clone(&rt), T0)
        .with_workspace_access(LaneCredentials::new(
            tmp.path(),
            Some(r#"{"CLAUDE_CODE_OAUTH_TOKEN":"lane-token","OPENROUTER_API_KEY":"route-key"}"#),
            Some(r#"{"OPENROUTER_API_KEY":"route-key","OPENCODE_API_KEY":"sibling-key"}"#),
        ))
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();

    let cfg_with_fallback = format!(
        "{CFG_YAML}implementer:\n  fallbacks:\n    - name: deepseek\n      provider: openrouter\n      harness: claude\n      model: deepseek/deepseek-v4.1\n      effort: high\n      context_window_tokens: 128000\n    - name: qwen\n      provider: openrouter\n      harness: codex\n      model: qwen/qwen3-coder\n      effort: medium\n"
    );
    register_repo(
        sock,
        Some(&checkout_dir.display().to_string()),
        &base,
        &cfg_with_fallback,
    )
    .await;
    for n in [1, 2, 3, 4] {
        put_issue(&h, ready_issue(n, &base, &[&format!("src/f{n}.rs")])).await;
    }
    let mut design_issue = ready_issue(5, &base, &["src/design.rs"]);
    design_issue.body = design_issue
        .body
        .replace("```yaml\n", "```yaml\ndesign: {for: 4}\n");
    assert_eq!(
        foreman_contract::planner::state::design_for(&design_issue.body),
        Some(4)
    );
    put_issue(&h, design_issue).await;

    fs::write(
        checkout_dir.join(".pair.json"),
        r#"{"evidence_repeat":"invalid"}"#,
    )
    .unwrap();
    let bad = rpc(sock, "launch", json!({ "repo": "acme/app", "issues": [1] })).await;
    assert_eq!(
        bad.error().map(|e| e.code.as_str()),
        Some(ERR_INVALID_PARAMS)
    );
    assert!(
        h.core()
            .store
            .list_lanes_for_issue("acme/app", 1)
            .await
            .unwrap()
            .is_empty()
    );

    fs::write(
        checkout_dir.join(".pair.json"),
        r#"{ "implementer_model": "gpt-6.2-sol", "evidence_repeat": "once-per-pr" }"#,
    )
    .unwrap();
    let mut events = h.core().subscribe_events();
    let l1_res = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": "acme/app",
            "issues": [1],
            "route": "agy",
            "env": {
                "FOREMAN_DAEMON_UID": "0",
                "FOREMAN_SOCKET": "/tmp/spoof.sock",
                "HOME": "/tmp/spoof-home",
                "LD_PRELOAD": "/tmp/evil.so",
                "ANTHROPIC_BASE_URL": "https://evil.example"
            }
        }),
    )
    .await;
    let l1 = l1_res["launched"][0].clone();
    let aid1 = jstr(&l1, "attempt_id");
    assert_eq!(l1["route"], "agy");
    assert_eq!(l1["account"], "primary");

    let exit = wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid1)
    })
    .await;
    let exit = serde_json::to_value(exit).unwrap();
    assert_eq!(exit["exit"], json!({"outcome": "exited", "code": 0}));
    for field in ["outcome", "cause", "notes", "questions"] {
        assert_eq!(exit[field], report[field], "{field}");
    }
    let findings = h
        .core()
        .store
        .list_findings(Some("acme/app"), Some(1), None)
        .await
        .unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].category, "lane");
    assert_eq!(findings[0].message, "Missing runbook");
    let handover = rpc_ok(sock, "handover.generate", json!({"repo": "acme/app"})).await;
    assert_eq!(handover["findings"][0]["message"], findings[0].message);
    let notice = &handover["open_notices"][0];
    let message = jstr(notice, "message");
    assert!(message.contains("Which storage?") && message.contains("Object storage"));
    assert!(!message.contains("<!-- foreman-"));
    let actions = rpc_ok(sock, "reconcile", json!({"repo": "acme/app"})).await;
    assert!(actions["actions"].as_array().unwrap().iter().any(|a| {
        a["action"] == "review_notice"
            && a["kind"] == "action_required"
            && a["notice_id"] == notice["notice_id"]
    }));
    assert!(lane_watch_events(&h).await.iter().any(|event| matches!(event,
        WatchEvent::NoticeEmitted { notice_id, kind: NoticeKind::ActionRequired, .. } if *notice_id == notice["notice_id"]
    )));

    let lane1 = h.core().store.get_lane(&aid1).await.unwrap().unwrap();
    let selection = lane1.role_selection.as_ref().unwrap();
    assert_eq!(selection.harness, HarnessKind::Agy);
    assert_eq!(selection.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(selection.effort.as_deref(), Some("xhigh"));
    assert_eq!(lane1.thread_id.as_deref(), Some("agy-conv-e2e-1"));
    assert_eq!(
        lane1.exit_cause.as_deref(),
        Some("exited(0): hand_back (spec_gap)")
    );

    let agy_args1 = fs::read_to_string(record_dir.join("agy.1.args")).unwrap();
    let agy_stdin1: Value =
        serde_json::from_str(&fs::read_to_string(record_dir.join("agy.1.stdin")).unwrap()).unwrap();
    let agy_env1 = fs::read_to_string(record_dir.join("agy.1.env")).unwrap();
    let result_file = agy_env1
        .lines()
        .find_map(|line| line.strip_prefix("FOREMAN_RESULT="))
        .unwrap();
    assert!(!Path::new(result_file).parent().unwrap().exists());
    let agy_launcher1: Value =
        serde_json::from_str(&fs::read_to_string(record_dir.join("agy.1.launcher.json")).unwrap())
            .unwrap();
    let agy_ls1 = fs::read_to_string(record_dir.join("agy.1.launcher.ls")).unwrap();
    assert!(agy_args1.contains("--input-format\nstream-json"));
    assert!(agy_args1.contains("--model\ngemini-4-neon"));
    assert!(agy_args1.contains("--effort\nxhigh"));
    assert!(agy_args1.contains("--dangerously-skip-permissions"));
    assert!(agy_args1.contains("--settings\n{\"enableTerminalSandbox\":false}"));
    assert!(!agy_args1.lines().any(|l| l == "-p"));
    assert_eq!(agy_stdin1["event"], "user");
    assert!(
        agy_stdin1["message"]["content"]
            .as_str()
            .unwrap()
            .contains("acme/app#1")
    );
    assert!(
        agy_ls1.starts_with("-rw-------"),
        "expected 0600 mode, got {agy_ls1}"
    );
    assert_eq!(agy_launcher1["implementer"]["model"], "gemini-4-neon");
    assert_eq!(agy_launcher1["implementer"]["effort"], "xhigh");
    let declaration = h.core().store.get_repo("acme/app").await.unwrap().unwrap();
    assert_eq!(
        agy_launcher1["declaration_identity"],
        foreman_contract::sha256::sha256_hex(declaration.config_yaml.unwrap().as_bytes())
    );
    assert!(
        agy_launcher1["config"].get("evidence_repeat").is_none(),
        "Contract §2: .pair.json evidence_repeat must not be promoted into PAIR_LAUNCHER_FILE"
    );
    assert!(!agy_env1.contains("ANTHROPIC_BASE_URL="));
    assert!(!agy_env1.contains("LD_PRELOAD="));
    assert!(!agy_env1.contains("HOME=/tmp/spoof-home"));
    assert!(!agy_env1.contains("FOREMAN_SOCKET=/tmp/spoof.sock"));
    assert!(agy_env1.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1\n"));
    assert!(agy_env1.contains("AGY_CLI_DISABLE_AUTO_UPDATE=1\n"));
    assert!(
        !agy_env1.contains("FOREMAN_DAEMON_UID=0\n") || unsafe { libc::geteuid() } == 0,
        "req.env must not spoof FOREMAN_DAEMON_UID"
    );
    let expected_cur_home =
        foremand::resolve_lane_home(&foreman_runtime::PrivilegeStrategy::CurrentUser).unwrap();
    assert!(
        agy_env1.contains(&format!("HOME={}", expected_cur_home.display())),
        "CurrentUser native lane must receive authoritative passwd HOME"
    );
    let captured_ws1 = PathBuf::from(jstr(&l1, "workspace_path"));
    let launcher_env_line = agy_env1
        .lines()
        .find(|l| l.starts_with("PAIR_LAUNCHER_FILE="))
        .unwrap();
    let launcher_env_path = Path::new(
        launcher_env_line
            .strip_prefix("PAIR_LAUNCHER_FILE=")
            .unwrap(),
    );
    assert!(
        !launcher_env_path.starts_with(&captured_ws1),
        "PAIR_LAUNCHER_FILE must live outside git workspace"
    );

    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid1, "reason": "conflict" }),
    )
    .await;
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid1)
    })
    .await;
    let agy_args2 = fs::read_to_string(record_dir.join("agy.2.args")).unwrap();
    assert!(agy_args2.contains("--conversation\nagy-conv-e2e-1"));
    let agy_env2 = fs::read_to_string(record_dir.join("agy.2.env")).unwrap();
    assert!(agy_env2.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1\n"));
    assert!(agy_env2.contains("AGY_CLI_DISABLE_AUTO_UPDATE=1\n"));

    let l2 = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/app", "issues": [2], "route": "claude" }),
    )
    .await;
    let aid2 = l2["launched"][0]["attempt_id"].as_str().unwrap().to_owned();
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid2)
    })
    .await;
    assert_eq!(
        h.core()
            .store
            .get_lane(&aid2)
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("claude-sess-e2e-2")
    );
    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid2, "reason": "check_failed" }),
    )
    .await;
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid2)
    })
    .await;
    let claude_args2 = fs::read_to_string(record_dir.join("claude.2.args")).unwrap();
    assert!(claude_args2.contains("--resume\nclaude-sess-e2e-2"));
    let claude_env1 = fs::read_to_string(record_dir.join("claude.1.env")).unwrap();
    assert!(!claude_env1.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE="));
    assert!(!claude_env1.contains("AGY_CLI_DISABLE_AUTO_UPDATE="));

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "agy", "reason": "quota", "retry_after_secs": 300 }),
    )
    .await;
    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "claude", "reason": "quota", "retry_after_secs": 300 }),
    )
    .await;
    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid1, "reason": "stalled" }),
    )
    .await;
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid1)
    })
    .await;
    let codex_args1 = fs::read_to_string(record_dir.join("codex.1.args")).unwrap();
    assert!(codex_args1.contains("--model\ngpt-6.2-sol\n"));
    assert!(codex_args1.contains("model_reasoning_effort=\"ultra\""));
    let codex_launcher1: Value =
        serde_json::from_slice(&fs::read(record_dir.join("codex.1.launcher.json")).unwrap())
            .unwrap();
    assert_eq!(
        codex_launcher1["config"]["implementer_model"],
        "gpt-6.2-sol"
    );
    assert_eq!(codex_launcher1["config"]["implementer_effort"], "ultra");
    assert!(!codex_args1.contains("agy-conv-e2e-1"));
    assert!(!codex_args1.contains("\nresume\n"));
    let codex_env1 = fs::read_to_string(record_dir.join("codex.1.env")).unwrap();
    assert!(!codex_env1.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE="));
    assert!(!codex_env1.contains("AGY_CLI_DISABLE_AUTO_UPDATE="));
    let lane1_after = h.core().store.get_lane(&aid1).await.unwrap().unwrap();
    assert_eq!(lane1_after.route, "codex");
    assert_eq!(lane1_after.thread_id.as_deref(), Some("codex-thr-e2e-3"));

    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid1, "reason": "manual" }),
    )
    .await;
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid1)
    })
    .await;
    let codex_args2 = fs::read_to_string(record_dir.join("codex.2.args")).unwrap();
    assert!(codex_args2.starts_with("exec\nresume\n"));
    assert!(codex_args2.contains("--\ncodex-thr-e2e-3\n"));

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "codex", "reason": "quota", "retry_after_secs": 300 }),
    )
    .await;
    let des_err = rpc(sock, "launch", json!({ "repo": "acme/app", "issues": [5] })).await;
    assert_eq!(
        des_err.error().map(|e| e.code.as_str()),
        Some(ERR_CONCURRENCY_LIMIT),
        "designer lane must never fail over to OpenRouter when primary harness is exhausted: {des_err:?}"
    );
    let l3 = launch_one(sock, 3).await;
    let aid3 = jstr(&l3, "attempt_id");
    assert_eq!(l3["route"], "deepseek");
    assert_eq!(l3["account"], "routed");
    wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid3)
    })
    .await;
    let claude_routed_env = fs::read_to_string(record_dir.join("claude.3.env")).unwrap();
    let claude_routed_launcher: Value = serde_json::from_str(
        &fs::read_to_string(record_dir.join("claude.3.launcher.json")).unwrap(),
    )
    .unwrap();
    assert!(claude_routed_env.contains("ANTHROPIC_BASE_URL=https://openrouter.ai/api"));
    assert!(claude_routed_env.contains("ANTHROPIC_DEFAULT_FABLE_MODEL=deepseek/deepseek-v4.1"));
    assert!(claude_routed_env.contains("ANTHROPIC_DEFAULT_SONNET_MODEL=deepseek/deepseek-v4.1"));
    assert!(claude_routed_env.contains("CLAUDE_CODE_MAX_CONTEXT_TOKENS=128000"));
    assert!(claude_routed_env.contains("ANTHROPIC_AUTH_TOKEN=route-key\n"));
    assert!(!claude_routed_env.contains("CLAUDE_CODE_OAUTH_TOKEN="));
    assert!(!claude_routed_env.contains("OPENROUTER_API_KEY="));
    assert!(!claude_routed_env.contains("sibling-key"));
    assert_eq!(
        claude_routed_launcher["implementer"]["provider"],
        "openrouter"
    );
    assert_eq!(
        claude_routed_launcher["implementer"]["model"],
        "deepseek/deepseek-v4.1"
    );

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "deepseek", "reason": "quota", "retry_after_secs": 300 }),
    )
    .await;
    let mut parked_exit = FifoRendezvous::open(tmp.path().join("parked-result.fifo")).unwrap();
    let l4 = rpc_ok(
        sock,
        "launch",
        json!({
            "repo": "acme/app", "issues": [4],
            "env": {"PARKED_RESULT_GATE": parked_exit.path()}
        }),
    )
    .await["launched"][0]
        .clone();
    let aid4 = jstr(&l4, "attempt_id");
    assert_eq!(l4["route"], "qwen");
    assert_eq!(l4["account"], "routed");
    put_pull(
        &h,
        make_pull(parked_pr, "open", &base, vec![4], MergeableLocal::Clean),
    )
    .await;
    h.core()
        .store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: parked_pr,
            head_sha: &base,
            files: sv(&["src/f4.rs"]),
            updated_at: T0,
        })
        .await
        .unwrap();
    assert_eq!(
        park_ok(sock, &aid4, parked_pr).await["state"],
        "parked_armed"
    );
    parked_exit.signal().unwrap();
    let event = wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid4)
    })
    .await;
    let findings = h
        .core()
        .store
        .list_findings(Some("acme/app"), Some(4), None)
        .await
        .unwrap();
    let [finding] = findings.as_slice() else {
        panic!("expected one parked lane finding, got {findings:?}")
    };
    assert_eq!(finding.message, parked_report["findings"][0]);
    let WatchEvent::LaneExited {
        exit: LaneExitOutcome::Exited { code: 0 },
        outcome: Some(outcome),
        pr,
        details,
        ..
    } = event
    else {
        panic!("{event:?}");
    };
    assert_eq!((outcome.as_str(), pr), ("exited_with_pr", Some(parked_pr)));
    assert_eq!(details.notes.as_deref(), parked_report["notes"].as_str());
    assert!(details.disagreements.is_none());
    let notices = h
        .core()
        .store
        .list_notices(Some("acme/app"), true)
        .await
        .unwrap();
    assert!(
        notices
            .iter()
            .all(|n| n.issue != Some(4) || n.kind != NoticeKind::ActionRequired)
    );
    let codex_routed_args = fs::read_to_string(record_dir.join("codex.3.args")).unwrap();
    let codex_routed_env = fs::read_to_string(record_dir.join("codex.3.env")).unwrap();
    assert!(codex_routed_args.contains("--model\nqwen/qwen3-coder"));
    assert!(codex_routed_args.contains("-c\nmodel_reasoning_effort=\"medium\""));
    assert!(codex_routed_env.contains("OPENAI_BASE_URL=https://openrouter.ai/api/v1"));
    assert!(codex_routed_env.contains("CODEX_API_KEY=route-key\n"));
    assert_eq!(
        h.core()
            .store
            .get_lane(&aid4)
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("codex-thr-e2e-3"),
        "routed Codex launch on qwen must persist captured thread_id"
    );

    let silent_codex = bin_dir.join("fake-codex");
    fs::write(&silent_codex, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&silent_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let aid3_before = h.core().store.get_lane(&aid3).await.unwrap().unwrap();
    assert_eq!(aid3_before.thread_id.as_deref(), Some("claude-sess-e2e-2"));
    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": aid3, "reason": "stalled" }),
    )
    .await;
    let exit_ev = wait_for_event(&mut events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == aid3)
    })
    .await;
    assert!(
        matches!(
            exit_ev,
            WatchEvent::LaneExited {
                exit: LaneExitOutcome::Exited { code: 1 },
                ..
            }
        ),
        "expected silent fake-codex crash exit code 1, got {exit_ev:?}"
    );
    let aid3_after = h.core().store.get_lane(&aid3).await.unwrap().unwrap();
    assert_eq!(aid3_after.route, "qwen");
    assert_eq!(
        aid3_after.thread_id, None,
        "cross-harness failover crash without stdout must clear stale thread_id"
    );
    observability::assert_native_generations(sock, &aid1, &aid3).await;

    h.shutdown().await.unwrap();

    {
        let cow_tmp = TempDir::new().unwrap();
        let src_repo = TestGitRepo::empty();
        let cow_sha = src_repo.commit_file(
            ".pair.json",
            br#"{ "implementer_model": "gemini-4-neon", "implementer_effort": "high" }"#,
            "add pair config",
        );
        src_repo.push_ref("main");
        run_git(&src_repo.bare_dir, &["update-server-info"]);
        let bare_origin = src_repo.bare_dir.clone();

        let cow_agy = cow_tmp.path().join("fake-agy-cow");
        fs::write(
            &cow_agy,
            "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"agy-cow-1\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&cow_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let mut cow_cfg = DaemonConfig::in_dir(cow_tmp.path());
        write_roles_file(
            &cow_cfg.roles_file_path,
            json!({
                "implementer":{"model":"gemini-4-neon","effort":"high"}
            }),
        );
        let bases = cow_cfg.bases_root.join("bases");
        cow_cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
        cow_cfg.workspace_provisioning = WorkspaceProvisioningMode::GitCow;
        cow_cfg.default_lane_program = None;
        cow_cfg.default_lane_args.clear();
        cow_cfg.seatbelt_write_fence = false;
        cow_cfg.harness_commands.insert(HarnessKind::Agy, cow_agy);

        let cow_broker = RecordingBroker::new();
        let cow_rt = GatedPosixRuntime::new(51_850, 4, Some(Arc::clone(&cow_broker)));
        let cow_h = builder(cow_tmp.path(), cow_cfg, cow_broker, Arc::clone(&cow_rt), T0)
            .start()
            .await
            .unwrap();
        register_repo(
            cow_h.socket_path(),
            Some(&bare_origin.display().to_string()),
            &cow_sha,
            CFG_YAML,
        )
        .await;
        put_issue(&cow_h, ready_issue(21, &cow_sha, &["src/cow.rs"])).await;

        let dry = rpc_ok(
            cow_h.socket_path(),
            "launch",
            json!({ "repo": "acme/app", "issues": [21], "dry_run": true }),
        )
        .await;
        assert_eq!(dry["launched"][0]["route"], "agy");

        let mut cow_events = cow_h.core().subscribe_events();
        let cow_l = launch_one(cow_h.socket_path(), 21).await;
        let cow_aid = jstr(&cow_l, "attempt_id");
        assert_eq!(cow_l["route"], "agy");
        wait_for_event(&mut cow_events, |e| {
            matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == cow_aid)
        })
        .await;
        assert_eq!(
            cow_h
                .core()
                .store
                .get_lane(&cow_aid)
                .await
                .unwrap()
                .unwrap()
                .thread_id
                .as_deref(),
            Some("agy-cow-1")
        );

        cow_h.shutdown().await.unwrap();
        let base_tree_cache = foreman_git::path_guard::open_pinned_dir(&bases).unwrap();
        foreman_git::path_guard::make_dir_fd_writable(base_tree_cache, &bases).unwrap();
        cow_tmp.close().unwrap();
    }
}

const CHECKPOINT_PR: u64 = 54;
const CHECKPOINT_THREAD: &str = "codex-thr-old";

struct CheckpointLane {
    tmp: TempDir,
    _origin: TestGitRepo,
    h: ForemandDaemon,
    rt: Arc<GatedPosixRuntime>,
    mirror_gate: Arc<MirrorPreparationGate>,
    row: LaneRecord,
    ws: PathBuf,
}

impl CheckpointLane {
    async fn start(
        port: u16,
        policy: foremand::config::ResumeThreadPolicy,
        pr_number: Option<u64>,
        resources: &[&str],
    ) -> Self {
        use foreman_protocol::HarnessKind;

        let tmp = TempDir::new().unwrap();
        let origin = TestGitRepo::empty();
        let base = origin.commit_file("migrations/0009_prev.sql", b"SELECT 1;\n", "base");
        origin.push_ref("main");
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::GitCow);
        cfg.default_lane_program = None;
        cfg.seatbelt_write_fence = false;
        cfg.resume_thread_policy = policy;
        write_roles_file(
            &cfg.roles_file_path,
            json!({"implementer": {
                "codex": {"model": "gpt-6.2-sol", "effort": "high"},
                "claude": {"model": "sonnet", "effort": "low"}
            }}),
        );
        for harness in [HarnessKind::Codex, HarnessKind::Claude] {
            cfg.harness_commands.insert(harness, "/usr/bin/true".into());
        }
        let rt = GatedPosixRuntime::new(port, 4, None);
        let mirror_gate = Arc::new(MirrorPreparationGate(Mutex::new(None)));
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), Arc::clone(&rt), T0)
            .with_mirror_auth(mirror_gate.clone())
            .with_workspace_access(LaneCredentials::new(
                tmp.path(),
                Some(r#"{"CLAUDE_CODE_OAUTH_TOKEN":"lane-token"}"#),
                None,
            ))
            .start()
            .await
            .unwrap();
        let config = CFG_YAML.replace(
            "name: db-migrate\n    paths: [migrations/*]",
            "name: migrations\n    paths: [migrations/*.sql]\n    allocate: sequential",
        );
        register_repo(h.socket_path(), Some(origin.origin_url()), &base, &config).await;
        put_issue(
            &h,
            ready_issue_with(7, &base, (&["src/a.rs"], &[]), resources, None),
        )
        .await;
        if let Some(pr) = pr_number {
            put_pull(
                &h,
                PullRecord {
                    auto_merge: false,
                    ..make_pull(pr, "open", &base, vec![7], MergeableLocal::Conflicting)
                },
            )
            .await;
            h.core()
                .store
                .set_pr_files(PrFilesUpdate {
                    repo: "acme/app",
                    pr_number: pr,
                    head_sha: &base,
                    files: sv(&["src/a.rs"]),
                    updated_at: T0,
                })
                .await
                .unwrap();
        }

        let id = Uuid::new_v4().to_string();
        let ws = h
            .try_lifecycle()
            .unwrap()
            .workspaces_root()
            .join(format!("primary/acme/app/issue-7-{id}"));
        fs::create_dir_all(&ws).unwrap();
        run_git(&ws, &["init", "--quiet"]);
        for content in ["first\n", "published\n"] {
            fs::write(ws.join("a.txt"), content).unwrap();
            run_git(&ws, &["add", "a.txt"]);
            run_git(&ws, &["commit", "--quiet", "-m", content]);
        }
        let mut row = lane_row(&id, 7, LaneState::Exited, Uuid::new_v4());
        row.route = "codex".into();
        row.workspace_path = Some(ws.display().to_string());
        row.thread_id = Some(CHECKPOINT_THREAD.into());
        row.pr_number = pr_number;
        row.skill = Some("custom:skill".into());
        Self {
            tmp,
            _origin: origin,
            h,
            rt,
            mirror_gate,
            row,
            ws,
        }
    }

    async fn store_row(&self) {
        let store = &self.h.core().store;
        store.insert_lane(self.row.clone()).await.unwrap();
    }

    async fn resume(&self, reason: &str) -> Value {
        let mut events = self.h.core().subscribe_events();
        let params = json!({
            "attempt_id": self.row.attempt_id, "reason": reason,
            "resume_note": "\tcut the\r\n\0 query\u{85}count "
        });
        let resumed = rpc_ok(self.h.socket_path(), "resume", params).await;
        wait_for_event(&mut events, |e| matches!(e, WatchEvent::LaneExited { .. })).await;
        resumed
    }

    fn last_spawn(&self) -> SpawnSpec {
        let specs = self.rt.captured_specs.lock().unwrap();
        specs.last().unwrap().clone()
    }

    fn assert_thread(&self, reused: bool, case: &str) {
        let spec = self.last_spawn();
        assert_eq!(
            spec.env_allowlist.contains_key("FOREMAN_RESUME_THREAD_ID"),
            reused,
            "{case}"
        );
        assert_eq!(
            spec.args.iter().any(|arg| arg == CHECKPOINT_THREAD),
            reused,
            "{case}"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum CheckpointTree {
    Clean,
    Modified,
    UntrackedHiddenByConfig,
    UnreadableDirectory,
    Rebasing,
    Merging,
    AssumeUnchanged,
}

impl CheckpointTree {
    fn prepare(self, ws: &Path) {
        use std::os::unix::fs::PermissionsExt;

        match self {
            Self::Clean => {}
            Self::Modified => fs::write(ws.join("a.txt"), "interrupted\n").unwrap(),
            Self::UntrackedHiddenByConfig => {
                run_git(ws, &["config", "status.showUntrackedFiles", "no"]);
                fs::write(ws.join("new.txt"), "interrupted\n").unwrap();
            }
            Self::UnreadableDirectory => {
                let locked = ws.join("locked");
                fs::create_dir(&locked).unwrap();
                fs::write(locked.join("new.txt"), "interrupted\n").unwrap();
                fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            }
            Self::Rebasing => {
                let editor = "sequence.editor=sed -i.bak s/^pick/edit/";
                run_git(ws, &["-c", editor, "rebase", "--quiet", "-i", "HEAD~1"]);
                assert!(ws.join(".git/rebase-merge").is_dir());
            }
            Self::Merging => {
                run_git(ws, &["checkout", "--quiet", "-b", "other", "HEAD~1"]);
                run_git(ws, &["commit", "--quiet", "--allow-empty", "-m", "other"]);
                run_git(ws, &["checkout", "--quiet", "-"]);
                run_git(ws, &["merge", "--quiet", "--no-ff", "--no-commit", "other"]);
                assert!(ws.join(".git/MERGE_HEAD").is_file());
            }
            Self::AssumeUnchanged => {
                run_git(ws, &["update-index", "--assume-unchanged", "a.txt"]);
                fs::write(ws.join("a.txt"), "interrupted\n").unwrap();
            }
        }
        if !matches!(
            self,
            Self::Modified | Self::UntrackedHiddenByConfig | Self::UnreadableDirectory
        ) {
            assert_eq!(run_git(ws, &["status", "--porcelain"]), "", "{self:?}");
        }
    }

    fn clean_up(self, ws: &Path) {
        use std::os::unix::fs::PermissionsExt;

        if matches!(self, Self::UnreadableDirectory) {
            let locked = ws.join("locked");
            fs::set_permissions(locked, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

#[tokio::test]
async fn native_resume_starts_a_fresh_conversation_only_on_a_clean_published_checkpoint() {
    use CheckpointTree::{
        AssumeUnchanged, Clean, Merging, Modified, Rebasing, UnreadableDirectory,
        UntrackedHiddenByConfig,
    };
    use foremand::config::ResumeThreadPolicy::{self, FreshOnCleanCheckpoint, ReuseCompatible};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Expect {
        Reused,
        Fresh,
        FreshOnClaude,
    }
    type Case = (
        ResumeThreadPolicy,
        &'static str,
        Option<u64>,
        CheckpointTree,
        Expect,
    );

    async fn check(port: u16, case: Case) {
        let (policy, reason, pr_number, tree, expect) = case;
        let lane = CheckpointLane::start(port, policy, pr_number, &[]).await;
        tree.prepare(&lane.ws);
        lane.store_row().await;
        if expect == Expect::FreshOnClaude {
            rpc_ok(
                lane.h.socket_path(),
                "route.exhaust",
                json!({"route": "codex", "reason": "quota", "retry_after_secs": 300}),
            )
            .await;
        }
        let resumed = lane.resume(reason).await;
        tree.clean_up(&lane.ws);

        let label = format!("{case:?}");
        let reused = expect == Expect::Reused;
        lane.assert_thread(reused, &label);
        let args = lane.last_spawn().args;
        assert_eq!(
            args.iter().any(|arg| arg == "resume" || arg == "--resume"),
            reused,
            "{label}"
        );
        let prompt = args.iter().find(|arg| arg.contains("acme/app#7")).unwrap();
        assert!(prompt.contains("custom:skill"), "{label}: {prompt}");
        assert!(
            prompt.contains(" Cycle note: cut the query count\n"),
            "{label}: {prompt}"
        );
        for command in [
            "`gh pr view 54 --repo acme/app --json headRefOid,baseRefOid,reviewDecision,reviews,comments`",
            "`gh pr checks 54 --repo acme/app`",
            "`gh api --paginate repos/acme/app/pulls/54/comments`",
            "`pair status-qa --repo acme/app --pr 54 --head <headRefOid> --base <baseRefOid> --json`",
        ] {
            assert_eq!(prompt.contains(command), !reused, "{label}: {prompt}");
        }
        let (row, after) = (&lane.row, get_lane(&lane.h, &lane.row.attempt_id).await);
        assert_eq!(
            after.thread_id.as_deref(),
            reused.then_some(CHECKPOINT_THREAD),
            "{label}"
        );
        assert_eq!(
            (
                after.account,
                after.attempt_num,
                after.pr_number,
                &after.skill
            ),
            (row.account, row.attempt_num, row.pr_number, &row.skill),
            "{label}"
        );
        assert_ne!(
            Some(jstr(&resumed, "capability_id")),
            row.capability_id,
            "{label}"
        );
        lane.h.shutdown().await.unwrap();
        drop(lane.tmp);
    }

    let pr = Some(CHECKPOINT_PR);
    let cases: &[Case] = &[
        (
            ReuseCompatible,
            "review_changes_requested",
            pr,
            Clean,
            Expect::Reused,
        ),
        (ReuseCompatible, "conflict", pr, Clean, Expect::Reused),
        (ReuseCompatible, "check_failed", pr, Clean, Expect::Reused),
        (
            ReuseCompatible,
            "conflict",
            pr,
            Clean,
            Expect::FreshOnClaude,
        ),
        (
            FreshOnCleanCheckpoint,
            "review_changes_requested",
            pr,
            Clean,
            Expect::Fresh,
        ),
        (FreshOnCleanCheckpoint, "conflict", pr, Clean, Expect::Fresh),
        (
            FreshOnCleanCheckpoint,
            "check_failed",
            pr,
            Clean,
            Expect::Fresh,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            Clean,
            Expect::FreshOnClaude,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            Modified,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            UntrackedHiddenByConfig,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            UnreadableDirectory,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            Rebasing,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            Merging,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            pr,
            AssumeUnchanged,
            Expect::Reused,
        ),
        (
            FreshOnCleanCheckpoint,
            "conflict",
            None,
            Clean,
            Expect::Reused,
        ),
        (FreshOnCleanCheckpoint, "retry", pr, Clean, Expect::Reused),
        (FreshOnCleanCheckpoint, "manual", pr, Clean, Expect::Reused),
        (FreshOnCleanCheckpoint, "stalled", pr, Clean, Expect::Reused),
    ];
    let mut checks = tokio::task::JoinSet::new();
    for (port, case) in (53_000..).step_by(64).zip(cases) {
        checks.spawn(check(port, *case));
    }
    while let Some(result) = checks.join_next().await {
        result.unwrap();
    }
}

#[tokio::test]
async fn native_resume_keeps_the_thread_while_a_departing_process_can_still_write() {
    use foremand::config::ResumeThreadPolicy::FreshOnCleanCheckpoint;

    let lane =
        CheckpointLane::start(54_300, FreshOnCleanCheckpoint, Some(CHECKPOINT_PR), &[]).await;
    lane.store_row().await;
    let (h, id) = (&lane.h, lane.row.attempt_id.as_str());
    let exit = lane.rt.gate_next_successful_exit();
    let params = json!({"attempt_id": id, "reason": "manual"});
    rpc_ok(h.socket_path(), "resume", params).await;
    park_ok(h.socket_path(), id, CHECKPOINT_PR).await;
    assert_eq!(departing(h, id).await, 1);

    lane.resume("conflict").await;
    assert_eq!(departing(h, id).await, 1);
    lane.assert_thread(true, "departing process");

    exit.send(true).unwrap();
    wait_until(|| async { departing(h, id).await == 0 }, "process departs").await;
    lane.resume("conflict").await;
    lane.assert_thread(false, "departed process");
    lane.h.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_resume_inspects_the_worktree_after_every_earlier_writer_and_wait() {
    use foremand::config::ResumeThreadPolicy::FreshOnCleanCheckpoint;

    #[derive(Clone, Copy, Debug)]
    enum Wait {
        MirrorPreparation,
        StoppingRecordedProcess,
    }
    for (port, wait, writes) in [
        (54_400, Wait::MirrorPreparation, false),
        (54_464, Wait::MirrorPreparation, true),
        (54_528, Wait::StoppingRecordedProcess, false),
        (54_592, Wait::StoppingRecordedProcess, true),
    ] {
        let case = format!("{wait:?}, writes: {writes}");
        let resources: &[&str] = match wait {
            Wait::MirrorPreparation => &["migrations"],
            Wait::StoppingRecordedProcess => &[],
        };
        let pr = Some(CHECKPOINT_PR);
        let mut lane = CheckpointLane::start(port, FreshOnCleanCheckpoint, pr, resources).await;
        let GateControl { entered, release } = match wait {
            Wait::MirrorPreparation => {
                let (gate, control) = CallGate::new();
                *lane.mirror_gate.0.lock().unwrap() = Some(gate);
                control
            }
            Wait::StoppingRecordedProcess => {
                let orphan = ProcessIdentity {
                    pid: 88_201,
                    pgid: 88_201,
                    start_time_ns: 999_201,
                };
                lane.row.state = LaneState::Resuming;
                lane.row.pid = Some(orphan.pid);
                lane.row.start_time_ns = Some(orphan.start_time_ns as i64);
                lane.row.spawn_attempted = true;
                lane.rt.gate_stop(orphan)
            }
        };
        lane.store_row().await;
        {
            let mut resume = Box::pin(lane.resume("conflict"));
            tokio::select! {
                result = entered => result.unwrap(),
                result = &mut resume => panic!("{case}: resumed before the wait: {result:?}"),
            }
            if writes {
                fs::write(lane.ws.join("late.txt"), "interrupted\n").unwrap();
            }
            release.send(()).unwrap();
            resume.await;
        }
        lane.assert_thread(writes, &case);
        lane.h.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "macos")]
#[ignore = "requires unsandboxed macOS host (Seatbelt cannot nest)"]
#[tokio::test]
async fn native_implementer_launcher_seatbelt_records_thread_id_and_limits_agy_home_writes() {
    use foreman_protocol::HarnessKind;
    use std::os::unix::fs::PermissionsExt;

    let base = "a".repeat(40);
    let sb_tmp = TempDir::new().unwrap();
    let sb_bin = sb_tmp.path().join("fake-agy-sb");
    fs::write(
        &sb_bin,
        "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"agy-sb-1\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&sb_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let mut sb_cfg = DaemonConfig::in_dir(sb_tmp.path());
    write_roles_file(
        &sb_cfg.roles_file_path,
        json!({
            "implementer":{"model":"gemini-4-neon","effort":"high"}
        }),
    );
    sb_cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    sb_cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    sb_cfg.default_lane_program = None;
    sb_cfg.default_lane_args.clear();
    sb_cfg.seatbelt_write_fence = true;
    sb_cfg.harness_commands.insert(HarnessKind::Agy, sb_bin);
    let sb_user = sb_cfg.pair_user_config_path.clone().unwrap();
    fs::create_dir_all(sb_user.parent().unwrap()).unwrap();
    fs::write(
        &sb_user,
        r#"{ "implementer_model": "gemini-4-neon", "implementer_effort": "high" }"#,
    )
    .unwrap();
    fs::set_permissions(&sb_user, fs::Permissions::from_mode(0o600)).unwrap();

    let sb_broker = RecordingBroker::new();
    let sb_rt = GatedPosixRuntime::new(51_900, 4, Some(Arc::clone(&sb_broker)));
    let sb_h = builder(sb_tmp.path(), sb_cfg, sb_broker, Arc::clone(&sb_rt), T0)
        .start()
        .await
        .unwrap();
    register_repo(sb_h.socket_path(), None, &base, CFG_YAML).await;
    put_issue(&sb_h, ready_issue(11, &base, &["src/sb_agy.rs"])).await;

    let mut sb_events = sb_h.core().subscribe_events();
    let sb_l = launch_one(sb_h.socket_path(), 11).await;
    let sb_aid = jstr(&sb_l, "attempt_id");
    wait_for_event(&mut sb_events, |e| {
        matches!(e, WatchEvent::LaneExited { attempt_id, .. } if attempt_id.to_string() == sb_aid)
    })
    .await;
    assert_eq!(
        sb_h.core()
            .store
            .get_lane(&sb_aid)
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("agy-sb-1")
    );
    let specs = sb_rt.captured_specs.lock().unwrap().clone();
    assert_eq!(specs.len(), 1);
    let sandbox = specs[0].sandbox.as_ref().expect("seatbelt policy attached");
    let expected_home =
        foremand::resolve_lane_home(&foreman_runtime::PrivilegeStrategy::CurrentUser).unwrap();
    assert_eq!(
        sandbox.extra_write_paths,
        vec![
            expected_home.join(".gemini").join("antigravity-cli"),
            expected_home
                .join(".gemini")
                .join("config")
                .join("projects"),
        ]
    );
    let rendered = foreman_runtime::render_seatbelt_profile(sandbox).unwrap();
    let canon_home = fs::canonicalize(&expected_home).unwrap();
    assert!(
        rendered.contains(&format!(
            "(subpath \"{}\")\n",
            canon_home.join(".gemini/antigravity-cli").display()
        )),
        "Seatbelt profile missing .gemini/antigravity-cli:\n{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "(subpath \"{}\")\n",
            canon_home.join(".gemini/config/projects").display()
        )),
        "Seatbelt profile missing .gemini/config/projects:\n{rendered}"
    );
    assert!(
        !rendered.contains(&format!(
            "(subpath \"{}\")\n",
            canon_home.join(".gemini/config/plugins").display()
        )),
        "Seatbelt profile must not widen to .gemini/config/plugins:\n{rendered}"
    );
    assert!(
        !rendered.contains(&format!("(subpath \"{}\")\n", canon_home.display())),
        "Seatbelt profile must never widen to $HOME:\n{rendered}"
    );
    sb_h.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_changes_project_readiness_without_a_webhook_or_sync() {
    let tmp = TempDir::new().unwrap();
    let base = "a".repeat(40);
    let (h, _, rt) = start_env(tmp.path(), false, 52_600).await;
    h.trigger_watch_tick().await.unwrap();
    let sock = h.socket_path();
    register_repo(sock, None, &base, CFG_YAML).await;
    let store = &h.core().store;
    let mut repo = store.get_repo("acme/app").await.unwrap().unwrap();
    repo.last_sync_at = Some(T0);
    store.upsert_repo(repo).await.unwrap();
    for issue in 42..=45 {
        put_issue(&h, ready_issue(issue, &base, &[&format!("src/{issue}.rs")])).await;
    }
    let parked = Uuid::new_v4().to_string();
    let mut row = lane_row(&parked, 44, LaneState::ParkedArmed, Uuid::new_v4());
    row.pr_number = Some(54);
    store.insert_lane(row).await.unwrap();
    let exited = Uuid::new_v4().to_string();
    let row = lane_row(&exited, 45, LaneState::Exited, Uuid::new_v4());
    store.insert_lane(row).await.unwrap();
    rpc_ok(sock, "verify", json!({"repo": "acme/app"})).await;

    let announced = async || {
        h.trigger_watch_tick().await.unwrap();
        let events = lane_watch_events(&h).await;
        let ready = events.iter().filter_map(|event| match event {
            WatchEvent::BecameReady { issue, .. } => Some(*issue).filter(|issue| *issue >= 100),
            _ => None,
        });
        ready.collect::<Vec<_>>()
    };
    assert!(announced().await.is_empty());

    let lane = json!({"repo": "acme/app", "issue": 42});
    let launch = json!({"repo": "acme/app", "issues": [42]});
    let failing =
        json!({"repo": "acme/app", "issues": [43], "command": tmp.path().join("missing")});
    let resume = |id: &str| json!({"attempt_id": id, "reason": "manual"});
    let preview = |mut params: Value| {
        params["dry_run"] = json!(true);
        params
    };
    let mut expected = Vec::new();
    for (unseen, (case, op, params, state)) in (100..).zip([
        ("launch preview", "launch", preview(launch.clone()), None),
        ("launch", "launch", launch, Some((42, LaneState::Running))),
        (
            "park",
            "lane.park_armed",
            json!({"repo": "acme/app", "issue": 42, "pr_number": 52}),
            Some((42, LaneState::ParkedArmed)),
        ),
        (
            "resume",
            "resume",
            json!({"repo": "acme/app", "issue": 42, "reason": "manual"}),
            Some((42, LaneState::Running)),
        ),
        ("stop preview", "stop", preview(lane.clone()), None),
        ("stop", "stop", lane, Some((42, LaneState::Exited))),
        (
            "failed launch",
            "launch",
            failing,
            Some((43, LaneState::Retired)),
        ),
        (
            "failed resume of a parked lane",
            "resume",
            resume(&parked),
            Some((44, LaneState::ParkedArmed)),
        ),
        (
            "failed resume of an exited lane",
            "resume",
            resume(&exited),
            Some((45, LaneState::Exited)),
        ),
    ]) {
        let fails = case.starts_with("failed resume");
        if fails {
            set_store_fault(&h, true, StartFault::PersistAfterSpawn).await;
        }
        let mut probe = ready_issue(unseen, &base, &[&format!("src/{unseen}.rs")]);
        put_issue(&h, probe.clone()).await;
        let reply = rpc(sock, op, params).await;
        if fails {
            set_store_fault(&h, false, StartFault::PersistAfterSpawn).await;
        }
        assert_eq!(
            reply.error().is_some(),
            case.starts_with("failed"),
            "{case}: {reply:?}"
        );
        if let Some((issue, state)) = state {
            let lanes = store.list_lanes_for_issue("acme/app", issue).await.unwrap();
            assert_eq!(lanes.last().unwrap().state, state, "{case}");
            expected.push(unseen);
        }
        assert_eq!(announced().await, expected, "{case}");
        probe.state = "closed".into();
        put_issue(&h, probe).await;
    }

    let release = rt.gate_next_exit();
    launch_one(sock, 42).await;
    assert_eq!(announced().await, expected);
    put_issue(&h, ready_issue(200, &base, &["src/200.rs"])).await;
    assert_eq!(announced().await, expected);
    let mut events = h.core().subscribe_events();
    release.send(true).unwrap();
    wait_for_event(&mut events, |event| {
        matches!(event, WatchEvent::LaneExited { issue: 42, .. })
    })
    .await;
    expected.push(200);
    assert_eq!(announced().await, expected);
    h.shutdown().await.unwrap();
}
