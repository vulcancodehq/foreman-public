//! Multi-project 30-lane soak engine driving a real in-process `foremand` control plane.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::panic::{UnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use foreman_git::{GitHttpAuth, RepoSlug};
use foreman_ipc::{IpcError, UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, ERR_INTERNAL, FrameReader, GovernorStatusView, MAX_CONTROL_FRAME_BYTES,
    MergeableLocal, RpcPayload, RpcRequest, RpcResponse, SlotLeaseView, SlotStatusView, WatchEvent,
    write_json_frame,
};
use foreman_runtime::{
    BoxFuture, DEFAULT_PORT_POOL_BASE, DEFAULT_PORT_POOL_STRIDE, HostPressureProbe,
    LocalPosixRuntime, NativePressureProbe, StaticPressureProbe,
};
use foreman_store::IssueRecord;
use foreman_test_support::TestGitRepo;
use foremand::test_support::MockTrackerClient;
use foremand::{
    ConflictCanceller, DaemonConfig, ForemandBuilder, ForemandDaemon, ForemandResult,
    InMemoryBrokerClient, LaneIdentityPolicy, MirrorAuthProvider, PersistedWatchEvent,
    WakeHandlingMode, WorkspaceProvisioningMode, compute_github_signature,
};
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{Barrier, Semaphore, watch};
use tokio::task::JoinSet;

use crate::metrics::{
    BenchReport, GateThresholds, GateWorkload, HostPressureSummary, LatencyStats,
    current_process_rss_bytes,
};

const WEBHOOK_SECRET: &str = "foreman-bench-hmac-secret";
const RPC_CONCURRENCY: usize = 32;
const CHURN_REPO: &str = "bench/repo-0";
const DISJOINT_PR_NUMBER: u64 = 200;
const FIRST_CONFLICT_PR_NUMBER: u64 = 100;

/// Errors returned when benchmark configuration or runtime execution fails.
#[derive(Debug, Error)]
pub enum BenchError {
    #[error("invalid benchmark configuration: {0}")]
    InvalidConfig(String),
    #[error("foremand error: {0}")]
    Daemon(#[from] foremand::ForemandError),
    #[error("store error: {0}")]
    Store(#[from] foreman_store::StoreError),
    #[error("runtime error: {0}")]
    Runtime(#[from] foreman_runtime::RuntimeError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git setup failed: {0}")]
    Git(String),
    #[error("RPC `{op}` failed: {message}")]
    Rpc { op: String, message: String },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("timed out waiting for {0}")]
    Timeout(String),
}

/// Configuration knobs for the multi-project 30-lane soak benchmark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoakConfig {
    pub repos: usize,
    pub lanes: usize,
    pub max_active_coding: u32,
    pub max_builds: u32,
    pub rpc_requests: usize,
    pub build_jobs: usize,
    pub churn_pushes: usize,
    pub enforce_strict_slas: bool,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            repos: 8,
            lanes: 30,
            max_active_coding: 14,
            max_builds: 6,
            rpc_requests: 200,
            build_jobs: 18,
            churn_pushes: 4,
            enforce_strict_slas: true,
        }
    }
}

impl SoakConfig {
    /// Validates benchmark dimensions before starting `foremand`.
    pub fn validate(&self) -> Result<(), BenchError> {
        for (val, name) in [
            (self.repos, "repos"),
            (self.lanes, "lanes"),
            (self.max_active_coding as usize, "max_active_coding"),
            (self.max_builds as usize, "max_builds"),
            (self.rpc_requests, "rpc_requests"),
            (self.build_jobs, "build_jobs"),
            (self.churn_pushes, "churn_pushes"),
        ] {
            if val == 0 {
                return Err(BenchError::InvalidConfig(format!("{name} must be >= 1")));
            }
        }
        let lanes_u32 = u32::try_from(self.lanes).map_err(|_| {
            BenchError::InvalidConfig(format!("lanes ({}) exceeds u32::MAX", self.lanes))
        })?;
        if self.max_active_coding > lanes_u32 {
            return Err(BenchError::InvalidConfig(format!(
                "max_active_coding ({}) must be <= lanes ({})",
                self.max_active_coding, self.lanes
            )));
        }
        if self.churn_pushes >= 100 {
            return Err(BenchError::InvalidConfig(
                "churn_pushes must be < 100 to avoid PR number collisions".into(),
            ));
        }
        Ok(())
    }
}

/// Runs the multi-project soak benchmark against an in-process `foremand`.
pub async fn run_soak(config: SoakConfig) -> Result<BenchReport, BenchError> {
    config.validate()?;
    let started = Instant::now();

    let work_root = TempDir::new()?;
    let daemon_dir = work_root.path().join("daemon");
    let caps_dir = work_root.path().join("caps");
    std::fs::create_dir_all(&daemon_dir)?;
    std::fs::create_dir_all(&caps_dir)?;

    let fixtures = run_git_fixture(|| SoakFixtures {
        churn: ChurnFixtures::new(config.churn_pushes),
        other_repos: (1..config.repos).map(RepoFixture::simple).collect(),
    })?;

    let mut daemon_cfg = DaemonConfig::in_dir(&daemon_dir);
    daemon_cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
    daemon_cfg.workspace_provisioning = WorkspaceProvisioningMode::EmptyDirForTests;
    daemon_cfg.lane_socket_path = Some(daemon_dir.join("run/foremand-lane.sock"));
    daemon_cfg.governor.max_lanes = u32::try_from(config.lanes).map_err(|_| {
        BenchError::InvalidConfig(format!("lanes ({}) exceeds u32::MAX", config.lanes))
    })?;
    daemon_cfg.governor.max_active_coding = config.max_active_coding;
    daemon_cfg.governor.max_builds = config.max_builds;
    daemon_cfg.governor.max_builds_per_lane = 1;
    daemon_cfg.governor.pressure_poll_interval_secs = 3600;
    daemon_cfg.sync_tick_interval = Duration::from_secs(3600);
    daemon_cfg.revocation_retry_interval = Duration::from_secs(3600);
    daemon_cfg.max_rpc_connections = 256;
    daemon_cfg.webhook.secret = Some(SecretString::from(WEBHOOK_SECRET));
    daemon_cfg.wake_handling = WakeHandlingMode::QueueForResume;
    daemon_cfg.default_lane_program = Some(PathBuf::from("/bin/sh"));
    daemon_cfg.default_lane_args = vec!["-c".into(), "exec sleep 600".into()];
    daemon_cfg.stop_running_lanes_on_shutdown = true;

    let runtime = Arc::new(LocalPosixRuntime::with_defaults()?);
    let daemon = ForemandBuilder::new(daemon_cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_runtime(runtime)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .with_mirror_auth(Arc::new(NoopMirrorAuth))
        .with_conflict_canceller(Arc::new(NoopConflictCanceller))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            foreman_protocol::PressureLevel::Normal,
        )))
        .with_webhook_enabled(true)
        .start()
        .await?;

    let result = run_stages(&daemon, &config, &fixtures, &caps_dir, started).await;
    let shutdown_res = daemon.shutdown().await;
    let report = result?;
    shutdown_res?;
    Ok(report)
}

async fn run_stages(
    daemon: &ForemandDaemon,
    config: &SoakConfig,
    fixtures: &SoakFixtures,
    caps_dir: &Path,
    started: Instant,
) -> Result<BenchReport, BenchError> {
    let rpc = fresh_rpc_client(daemon.socket_path());
    let lane_sock = daemon
        .lane_socket_path()
        .ok_or_else(|| BenchError::Protocol("foremand lane socket missing".into()))?;
    let lane_rpc = fresh_rpc_client(lane_sock);
    let repo_remotes: Vec<_> = std::iter::once(&fixtures.churn.churn_repo)
        .chain(&fixtures.other_repos)
        .collect();

    let stage_a = run_stage_a(daemon, &rpc, config, &repo_remotes, caps_dir).await?;
    let stage_b = run_stage_b(&rpc, &lane_rpc, config, &stage_a.live_caps).await?;
    let stage_c = run_stage_c(daemon, config, &fixtures.churn).await?;
    let stage_d = run_stage_d(daemon, &rpc, config).await?;
    let stage_f =
        run_stage_f_sample_peak_and_teardown(daemon, &rpc, &stage_a.all_attempt_ids).await?;

    let mut report = BenchReport {
        passed: false,
        strict_slas: config.enforce_strict_slas,
        duration_ms: started.elapsed().as_millis() as u64,
        repos_count: config.repos,
        lanes_target: config.lanes,
        total_active_issues_peak: stage_a.peak_active_lanes,
        active_coding_lanes_peak: stage_a.peak_active_coding,
        max_active_coding_cap: config.max_active_coding,
        unique_port_bases_observed: stage_a.unique_port_bases,
        build_jobs_completed: stage_b.completed,
        max_concurrent_build_slots: stage_b.peak_concurrent,
        max_builds_cap: config.max_builds,
        churn_pushes_completed: stage_c.pushes_completed,
        max_conflict_wake_ms: stage_c.wake_latency.max_us.div_ceil(1_000),
        conflict_wake_latency: stage_c.wake_latency,
        disjoint_false_conflicts: stage_c.disjoint_false_conflicts,
        rpc_requests_completed: stage_d.completed,
        rpc_latency: stage_d.latency,
        sqlite_lock_errors: stage_d.sqlite_lock_errors,
        scaffolding_rss_bytes: stage_f.peak_rss_bytes,
        pressure: stage_f.peak_pressure,
        leaked_ports: stage_f.leaked_ports,
        leaked_build_slots: stage_f.leaked_build_slots,
        gates: Vec::new(),
    };

    let thresholds = GateThresholds::for_run(
        config.enforce_strict_slas,
        config.lanes,
        config.max_active_coding,
        config.max_builds,
        GateWorkload {
            churn_pushes: config.churn_pushes,
            build_jobs: config.build_jobs,
            rpc_requests: config.rpc_requests,
        },
    );
    report.evaluate_gates(thresholds);
    Ok(report)
}

struct StageAResult {
    all_attempt_ids: Vec<String>,
    live_caps: Vec<String>,
    peak_active_lanes: u32,
    peak_active_coding: u32,
    unique_port_bases: usize,
}

async fn run_stage_a(
    daemon: &ForemandDaemon,
    rpc: &UnixRpcPool,
    config: &SoakConfig,
    repo_remotes: &[&RepoFixture],
    caps_dir: &Path,
) -> Result<StageAResult, BenchError> {
    let plan_items = prepare_lane_plan(daemon, rpc, config, repo_remotes).await?;

    let max_coding = config.max_active_coding as usize;
    let to_park = config.lanes.saturating_sub(max_coding);
    let mut all_attempt_ids = Vec::with_capacity(config.lanes);
    let mut peak_active_lanes = 0u32;
    let mut peak_active_coding = 0u32;
    let mut observed_ports = BTreeSet::new();

    let mut checked_cap_refusal = false;
    let mut live_coding_count = 0usize;
    let mut next_idx = 0usize;
    let mut cap_paths = Vec::with_capacity(config.lanes - to_park);

    while next_idx < config.lanes {
        let capacity = max_coding.saturating_sub(live_coding_count);
        let chunk_end = (next_idx + capacity).min(config.lanes);
        let mut chunk_to_park = Vec::new();

        for (offset, (repo, issue)) in plan_items[next_idx..chunk_end].iter().enumerate() {
            let abs_idx = next_idx + offset;
            let (att_id, port_base) = if abs_idx < to_park {
                let res = launch_one(rpc, repo, *issue, None).await?;
                chunk_to_park.push((res.0.clone(), *issue));
                res
            } else {
                let cap_slot = abs_idx - to_park;
                let cap_tmp = caps_dir.join(format!("lane-{cap_slot}.tmp"));
                let cap_final = caps_dir.join(format!("lane-{cap_slot}.cap"));
                let res = launch_one(rpc, repo, *issue, Some((&cap_tmp, &cap_final))).await?;
                cap_paths.push(cap_final);
                res
            };
            observed_ports.insert(port_base);
            all_attempt_ids.push(att_id);
            live_coding_count += 1;
        }

        verify_unique_port_leases(daemon, all_attempt_ids.len()).await?;

        let gov = fetch_governor_status(rpc).await?;
        peak_active_lanes = peak_active_lanes.max(gov.active_lanes);
        peak_active_coding = peak_active_coding.max(gov.active_coding_lanes);

        if !checked_cap_refusal
            && gov.active_coding_lanes == config.max_active_coding
            && let Some((next_repo, next_issue)) = plan_items.get(chunk_end)
        {
            check_launch_refused(rpc, next_repo, *next_issue).await?;
            checked_cap_refusal = true;
        }

        for (att_id, issue) in chunk_to_park {
            rpc_ok(
                rpc,
                "lane.park_armed",
                json!({ "attempt_id": att_id, "pr_number": 1_000 + issue }),
            )
            .await?;
            live_coding_count -= 1;
        }
        next_idx = chunk_end;
    }

    if config.lanes > max_coding && !checked_cap_refusal {
        return Err(BenchError::Protocol(
            "expected ERR_CONCURRENCY_LIMIT refusal check to execute when lanes > max_active_coding"
                .into(),
        ));
    }

    let mut live_caps = Vec::with_capacity(cap_paths.len());
    for path in cap_paths {
        live_caps.push(wait_for_cap_file(&path).await?);
    }

    Ok(StageAResult {
        all_attempt_ids,
        live_caps,
        peak_active_lanes,
        peak_active_coding,
        unique_port_bases: observed_ports.len(),
    })
}

async fn prepare_lane_plan(
    daemon: &ForemandDaemon,
    rpc: &UnixRpcPool,
    config: &SoakConfig,
    repo_remotes: &[&RepoFixture],
) -> Result<Vec<(String, u64)>, BenchError> {
    let cfg_yaml = format!(
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: {}\n  max_running: {}\n",
        config.lanes, config.lanes
    );

    for (idx, remote) in repo_remotes.iter().enumerate() {
        let repo_name = format!("bench/repo-{idx}");
        rpc_ok(
            rpc,
            "repo.register",
            json!({
                "repo": repo_name,
                "checkout_path": remote.repo.origin_url(),
                "default_branch": "main",
                "default_sha": remote.base_sha,
                "config_yaml": cfg_yaml,
            }),
        )
        .await?;
    }

    let now_ts = Utc::now().timestamp();
    let today = Utc::now().format("%Y-%m-%dT00:00:00Z").to_string();
    let mut plan_items: Vec<(String, u64)> = Vec::with_capacity(config.lanes);
    for i in 0..config.lanes {
        let repo_idx = i % config.repos;
        let repo_name = format!("bench/repo-{repo_idx}");
        let issue_num = (i + 1) as u64;
        let base_sha = &repo_remotes[repo_idx].base_sha;
        let body = format!(
            "## Goal\nImplement bench #{issue_num}.\n\n## Done when\n- [ ] Passes.\n\n\
             ## Out of scope\nNone.\n\n## Choices made\nDirect.\n\n## Foreman\n```yaml\n\
             lane:\n  base: {base_sha}\n  refreshed_at: {today}\n  touches: [src/issue_{issue_num}.rs]\n```\n"
        );
        daemon
            .core()
            .store
            .upsert_issue(IssueRecord {
                repo: repo_name.clone(),
                number: issue_num,
                state: "open".into(),
                issue_type: Some("Task".into()),
                title: format!("Bench issue #{issue_num}"),
                body,
                labels: vec![
                    "area: core".into(),
                    "priority: p1".into(),
                    "spec: ready".into(),
                ],
                milestone: Some("v1".into()),
                foreman_block_json: None,
                updated_at: now_ts,
            })
            .await?;
        plan_items.push((repo_name, issue_num));
    }
    Ok(plan_items)
}

async fn check_launch_refused(rpc: &UnixRpcPool, repo: &str, issue: u64) -> Result<(), BenchError> {
    match rpc
        .call("launch", json!({ "repo": repo, "issues": [issue] }))
        .await
    {
        Err(IpcError::Remote { code, .. }) if code == ERR_CONCURRENCY_LIMIT => Ok(()),
        Err(IpcError::Remote { code, .. }) => Err(BenchError::Protocol(format!(
            "expected {ERR_CONCURRENCY_LIMIT} when live coding full, got {code}"
        ))),
        Err(err) => Err(rpc_error("launch", err)),
        Ok(_) => Err(BenchError::Protocol(
            "launch succeeded when live coding full".into(),
        )),
    }
}

async fn launch_one(
    rpc: &UnixRpcPool,
    repo: &str,
    issue: u64,
    cap_export: Option<(&Path, &Path)>,
) -> Result<(String, u16), BenchError> {
    let params = match cap_export {
        Some((cap_tmp, cap_final)) => {
            let tmp_str = cap_tmp
                .to_str()
                .ok_or_else(|| BenchError::Protocol("non-utf8 cap_tmp path".into()))?;
            let final_str = cap_final
                .to_str()
                .ok_or_else(|| BenchError::Protocol("non-utf8 cap_final path".into()))?;
            json!({
                "repo": repo,
                "issues": [issue],
                "command": "/bin/sh",
                "args": [
                    "-c",
                    "printf '%s' \"$FOREMAN_LANE_CAP\" > \"$1\" && mv \"$1\" \"$2\" && exec sleep 600",
                    "_",
                    tmp_str,
                    final_str,
                ],
            })
        }
        None => json!({ "repo": repo, "issues": [issue] }),
    };
    let launched = rpc_ok(rpc, "launch", params).await?;
    let att_id = launched["launched"][0]["attempt_id"]
        .as_str()
        .ok_or_else(|| BenchError::Protocol("launch missing attempt_id".into()))?
        .to_owned();
    let port_base = launched["launched"][0]["port_base"]
        .as_u64()
        .ok_or_else(|| BenchError::Protocol("launch missing port_base".into()))?
        as u16;
    verify_port_slice(port_base)?;
    Ok((att_id, port_base))
}

fn verify_port_slice(port_base: u16) -> Result<(), BenchError> {
    if port_base < DEFAULT_PORT_POOL_BASE
        || !usize::from(port_base - DEFAULT_PORT_POOL_BASE)
            .is_multiple_of(usize::from(DEFAULT_PORT_POOL_STRIDE))
    {
        return Err(BenchError::Protocol(format!(
            "port_base {port_base} is not aligned to {DEFAULT_PORT_POOL_BASE} + slot * {DEFAULT_PORT_POOL_STRIDE}"
        )));
    }
    Ok(())
}

async fn verify_unique_port_leases(
    daemon: &ForemandDaemon,
    expected_active: usize,
) -> Result<(), BenchError> {
    let leases = daemon.core().store.list_port_leases().await?;
    if leases.len() != expected_active {
        return Err(BenchError::Protocol(format!(
            "expected {expected_active} active port leases, found {}",
            leases.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for lease in &leases {
        verify_port_slice(lease.port_base)?;
        if !seen.insert(lease.port_base) {
            return Err(BenchError::Protocol(format!(
                "duplicate port_base {} across active port_leases",
                lease.port_base
            )));
        }
    }
    Ok(())
}

async fn wait_for_cap_file(path: &Path) -> Result<String, BenchError> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.is_empty()
        {
            return Ok(text);
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(BenchError::Timeout(format!(
        "lane capability file {}",
        path.display()
    )))
}

struct StageBResult {
    completed: usize,
    peak_concurrent: usize,
}

async fn run_stage_b(
    rpc: &UnixRpcPool,
    lane_rpc: &UnixRpcPool,
    config: &SoakConfig,
    live_caps: &[String],
) -> Result<StageBResult, BenchError> {
    let total_jobs = config.build_jobs;
    let first_wave_target = (config.max_builds as usize).min(total_jobs);
    let start_barrier = Arc::new(Barrier::new(total_jobs));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let acquired_total = Arc::new(AtomicUsize::new(0));
    let (wave_tx, wave_rx) = watch::channel(0usize);

    let mut set = JoinSet::new();
    for job_idx in 0..total_jobs {
        let barrier = Arc::clone(&start_barrier);
        let in_flight = Arc::clone(&in_flight);
        let peak_in_flight = Arc::clone(&peak_in_flight);
        let acquired_total = Arc::clone(&acquired_total);
        let wave_tx = wave_tx.clone();
        let mut wave_rx = wave_rx.clone();
        let lane_cap = live_caps.get(job_idx).cloned();
        let client = if lane_cap.is_some() {
            lane_rpc.clone()
        } else {
            rpc.clone()
        };

        set.spawn(async move {
            barrier.wait().await;
            let acquire_params = match &lane_cap {
                Some(cap) => json!({
                    "kind": "build",
                    "capability": cap,
                    "wait_timeout_ms": 15_000,
                }),
                None => json!({
                    "kind": "build",
                    "holder_id": format!("bench-founder-build-{job_idx}"),
                    "wait_timeout_ms": 15_000,
                }),
            };
            let lease: SlotLeaseView =
                rpc_ok_typed(&client, "slot.acquire", acquire_params).await?;

            let active = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            peak_in_flight.fetch_max(active, Ordering::AcqRel);
            let ord = acquired_total.fetch_add(1, Ordering::AcqRel) + 1;
            wave_tx.send_modify(|n| *n += 1);

            let wait_res = if ord <= first_wave_target {
                wait_for_build_wave(&mut wave_rx, first_wave_target).await
            } else {
                Ok(())
            };

            in_flight.fetch_sub(1, Ordering::AcqRel);
            let release_params = match &lane_cap {
                Some(cap) => json!({ "lease_id": lease.lease_id, "capability": cap }),
                None => json!({ "lease_id": lease.lease_id }),
            };
            let _: SlotLeaseView = rpc_ok_typed(&client, "slot.release", release_params).await?;
            wait_res?;
            Ok::<(), BenchError>(())
        });
    }

    let mut completed = 0usize;
    while let Some(joined) = set.join_next().await {
        joined.map_err(|e| BenchError::Protocol(format!("build slot task panicked: {e}")))??;
        completed += 1;
    }

    let status: SlotStatusView =
        rpc_ok_typed(rpc, "slot.status", json!({ "kind": "build" })).await?;
    if status.active_count != 0 {
        return Err(BenchError::Protocol(format!(
            "expected 0 active build slots after Stage B, found {}",
            status.active_count
        )));
    }

    Ok(StageBResult {
        completed,
        peak_concurrent: peak_in_flight.load(Ordering::Acquire),
    })
}

async fn wait_for_build_wave(
    wave_rx: &mut watch::Receiver<usize>,
    first_wave_target: usize,
) -> Result<(), BenchError> {
    tokio::time::timeout(
        Duration::from_secs(10),
        wave_rx.wait_for(|&n| n >= first_wave_target),
    )
    .await
    .map_err(|_| BenchError::Timeout("Stage B first-wave build slot saturation".into()))
    .and_then(|res| {
        res.map(|_| ())
            .map_err(|e| BenchError::Protocol(format!("build slot wave channel closed: {e}")))
    })
}

struct StageCResult {
    pushes_completed: usize,
    wake_latency: LatencyStats,
    disjoint_false_conflicts: usize,
}

async fn run_stage_c(
    daemon: &ForemandDaemon,
    config: &SoakConfig,
    fixtures: &ChurnFixtures,
) -> Result<StageCResult, BenchError> {
    let webhook_addr = daemon
        .webhook_addr()
        .ok_or_else(|| BenchError::Protocol("foremand webhook listener missing".into()))?;
    let webhook_secret = SecretString::from(WEBHOOK_SECRET);

    open_conflict_prs(webhook_addr, &webhook_secret, fixtures).await?;
    let mut subscription = open_disjoint_pr_and_subscribe_with_handshake(
        daemon,
        webhook_addr,
        &webhook_secret,
        fixtures,
    )
    .await?;

    let mut wake_samples_us = Vec::with_capacity(config.churn_pushes);
    let mut disjoint_false_conflicts = 0usize;

    for push_idx in 0..config.churn_pushes {
        let new_main_sha = run_git_fixture(|| {
            fixtures.churn_repo.repo.commit_on_branch(
                "main",
                &format!("conflict_{push_idx}.txt"),
                format!("line1\nmain-churn-{push_idx}\nline3\n").as_bytes(),
                "main churn",
            )
        })?;

        let push_payload = json!({
            "repository": { "full_name": CHURN_REPO },
            "ref": "refs/heads/main",
            "after": new_main_sha,
        });
        let delivery_id = format!("bench-churn-push-{push_idx}");
        let secret_clone = webhook_secret.clone();

        let t0 = Instant::now();
        let wh_handle = tokio::spawn(async move {
            post_signed_webhook(
                webhook_addr,
                &secret_clone,
                "push",
                &delivery_id,
                &push_payload,
            )
            .await
        });
        let (wake_us, false_conflicts) =
            measure_conflict_wake(&mut subscription, wh_handle, push_idx, &new_main_sha, t0)
                .await?;
        disjoint_false_conflicts += false_conflicts;
        wake_samples_us.push(wake_us);
    }

    let disjoint_pr = daemon
        .core()
        .store
        .get_pull(CHURN_REPO, DISJOINT_PR_NUMBER)
        .await?
        .ok_or_else(|| BenchError::Protocol("disjoint PR missing from store".into()))?;
    if disjoint_pr.mergeable_local != MergeableLocal::Clean {
        disjoint_false_conflicts += 1;
    }
    for push_idx in 0..config.churn_pushes {
        let pr_num = FIRST_CONFLICT_PR_NUMBER + push_idx as u64;
        let pr = daemon
            .core()
            .store
            .get_pull(CHURN_REPO, pr_num)
            .await?
            .ok_or_else(|| BenchError::Protocol(format!("conflict PR #{pr_num} missing")))?;
        if pr.mergeable_local != MergeableLocal::Conflicting {
            return Err(BenchError::Protocol(format!(
                "expected PR #{pr_num} Conflicting, got {:?}",
                pr.mergeable_local
            )));
        }
    }

    Ok(StageCResult {
        pushes_completed: wake_samples_us.len(),
        wake_latency: LatencyStats::from_samples(&wake_samples_us),
        disjoint_false_conflicts,
    })
}

async fn open_conflict_prs(
    webhook_addr: SocketAddr,
    webhook_secret: &SecretString,
    fixtures: &ChurnFixtures,
) -> Result<(), BenchError> {
    for (idx, head_sha) in fixtures.conflict_heads.iter().enumerate() {
        let pr_num = FIRST_CONFLICT_PR_NUMBER + idx as u64;
        let payload = pr_opened_payload(
            CHURN_REPO,
            pr_num,
            head_sha,
            &fixtures.churn_repo.base_sha,
            &format!("pr-conflict-{idx}"),
        );
        post_signed_webhook(
            webhook_addr,
            webhook_secret,
            "pull_request",
            &format!("bench-open-{pr_num}"),
            &payload,
        )
        .await?;
    }
    Ok(())
}

async fn measure_conflict_wake(
    (sub_stream, reader): &mut (UnixStream, FrameReader),
    mut wh_handle: tokio::task::JoinHandle<Result<Value, BenchError>>,
    push_idx: usize,
    new_main_sha: &str,
    t0: Instant,
) -> Result<(u64, usize), BenchError> {
    let target_pr = FIRST_CONFLICT_PR_NUMBER + push_idx as u64;
    let mut disjoint_false_conflicts = 0;
    let mut wh_done = false;

    let wake_res = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                res = &mut wh_handle, if !wh_done => {
                    wh_done = true;
                    res.map_err(|e| BenchError::Protocol(format!("webhook task panicked: {e}")))??;
                }
                ev = read_stream_event(sub_stream, reader) => {
                    let ev = ev?;
                    if let WatchEvent::PrConflictDetected { pr_number, base_sha, .. } = ev.event {
                        if pr_number == DISJOINT_PR_NUMBER {
                            disjoint_false_conflicts += 1;
                        }
                        if pr_number == target_pr && base_sha.eq_ignore_ascii_case(new_main_sha) {
                            return Ok::<u64, BenchError>(t0.elapsed().as_micros() as u64);
                        }
                    }
                }
            }
        }
    })
    .await;

    let wake_us = match wake_res {
        Ok(inner) => match inner {
            Ok(us) => us,
            Err(err) => {
                if !wh_done {
                    wh_handle.abort();
                }
                return Err(err);
            }
        },
        Err(_) => {
            if !wh_done {
                wh_handle.abort();
            }
            return Err(BenchError::Timeout(format!(
                "PrConflictDetected for PR #{target_pr} on churn push {push_idx}"
            )));
        }
    };

    if !wh_done {
        match tokio::time::timeout(Duration::from_secs(15), &mut wh_handle).await {
            Ok(joined) => {
                joined
                    .map_err(|e| BenchError::Protocol(format!("webhook task panicked: {e}")))??;
            }
            Err(_) => {
                wh_handle.abort();
                return Err(BenchError::Timeout(format!(
                    "webhook HTTP response for churn push {push_idx}"
                )));
            }
        }
    }
    Ok((wake_us, disjoint_false_conflicts))
}

async fn open_disjoint_pr_and_subscribe_with_handshake(
    daemon: &ForemandDaemon,
    webhook_addr: SocketAddr,
    webhook_secret: &SecretString,
    fixtures: &ChurnFixtures,
) -> Result<(UnixStream, FrameReader), BenchError> {
    let handshake_cursor = daemon.core().latest_event_cursor().await?;
    let disjoint_payload = pr_opened_payload(
        CHURN_REPO,
        DISJOINT_PR_NUMBER,
        &fixtures.disjoint_head,
        &fixtures.churn_repo.base_sha,
        "pr-disjoint",
    );
    post_signed_webhook(
        webhook_addr,
        webhook_secret,
        "pull_request",
        "bench-open-disjoint",
        &disjoint_payload,
    )
    .await?;

    let mut stream = UnixStream::connect(daemon.socket_path()).await?;
    let request = RpcRequest::new(
        "events.subscribe",
        json!({
            "repo": CHURN_REPO,
            "since_seq": handshake_cursor,
        }),
    );
    write_json_frame(&mut stream, &request, MAX_CONTROL_FRAME_BYTES)
        .await
        .map_err(|e| BenchError::Protocol(format!("write events.subscribe: {e}")))?;
    let mut reader = FrameReader::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = read_stream_event(&mut stream, &mut reader).await?;
            if matches!(
                ev.event,
                WatchEvent::PrOpened {
                    pr_number: DISJOINT_PR_NUMBER,
                    ..
                }
            ) {
                return Ok::<(), BenchError>(());
            }
        }
    })
    .await
    .map_err(|_| BenchError::Timeout("events.subscribe handshake PrOpened(disjoint)".into()))??;

    Ok((stream, reader))
}

async fn read_stream_event(
    stream: &mut UnixStream,
    reader: &mut FrameReader,
) -> Result<PersistedWatchEvent, BenchError> {
    let resp: RpcResponse = reader
        .read_json_frame(stream, MAX_CONTROL_FRAME_BYTES)
        .await
        .map_err(|e| BenchError::Protocol(format!("read events.subscribe frame: {e}")))?
        .ok_or_else(|| {
            BenchError::Protocol("events.subscribe stream closed unexpectedly".into())
        })?;
    match resp.payload {
        RpcPayload::StreamChunk { result } | RpcPayload::Ok { result } => {
            serde_json::from_value(result)
                .map_err(|e| BenchError::Protocol(format!("decode PersistedWatchEvent: {e}")))
        }
        other => Err(BenchError::Protocol(format!(
            "unexpected events.subscribe frame: {other:?}"
        ))),
    }
}

struct StageDResult {
    completed: usize,
    latency: LatencyStats,
    sqlite_lock_errors: usize,
}

async fn run_stage_d(
    daemon: &ForemandDaemon,
    rpc: &UnixRpcPool,
    config: &SoakConfig,
) -> Result<StageDResult, BenchError> {
    let core = Arc::clone(daemon.core());
    let repos = config.repos;
    let sqlite_lock_errors = Arc::new(AtomicUsize::new(0));

    let writer_locks = Arc::clone(&sqlite_lock_errors);
    let writer = tokio::spawn(async move {
        let now = Utc::now().timestamp();
        for i in 0..24usize {
            let repo = format!("bench/repo-{}", i % repos);
            let ev = WatchEvent::NoticeEmitted {
                repo,
                notice_id: format!("bench-wal-write-{i}"),
                kind: foreman_protocol::NoticeKind::Info,
                message: format!("bench WAL concurrent write {i}"),
                ts_unix: now,
            };
            if let Err(err) = core.emit_event(ev).await {
                if is_sqlite_lock_error(&err.to_string()) {
                    writer_locks.fetch_add(1, Ordering::AcqRel);
                } else {
                    return Err(BenchError::Daemon(err));
                }
            }
            tokio::task::yield_now().await;
        }
        Ok::<(), BenchError>(())
    });

    let sem = Arc::new(Semaphore::new(RPC_CONCURRENCY));
    let mut set = JoinSet::new();
    for i in 0..config.rpc_requests {
        let permit = Arc::clone(&sem)
            .acquire_owned()
            .await
            .map_err(|e| BenchError::Protocol(format!("semaphore closed: {e}")))?;
        let client = rpc.clone();
        let repo = format!("bench/repo-{}", i % repos);
        let lock_counter = Arc::clone(&sqlite_lock_errors);

        let (op, params) = match i % 5 {
            0 => ("ping", json!({})),
            1 => ("status", json!({})),
            2 => ("bootstrap", json!({ "repo": repo })),
            3 => ("plan", json!({ "repo": repo })),
            _ => ("slot.status", json!({ "kind": "build" })),
        };

        set.spawn(async move {
            let _permit = permit;
            let t0 = Instant::now();
            let response = client.call(op, params).await;
            let elapsed_us = t0.elapsed().as_micros() as u64;
            match response {
                Ok(_) => Ok(elapsed_us),
                Err(IpcError::Remote { code, message, .. })
                    if code == ERR_INTERNAL || is_sqlite_lock_error(&message) =>
                {
                    lock_counter.fetch_add(1, Ordering::AcqRel);
                    Ok(elapsed_us)
                }
                Err(err) => Err(rpc_error(op, err)),
            }
        });
    }

    let mut samples_us = Vec::with_capacity(config.rpc_requests);
    while let Some(joined) = set.join_next().await {
        let elapsed =
            joined.map_err(|e| BenchError::Protocol(format!("RPC storm task panicked: {e}")))??;
        samples_us.push(elapsed);
    }

    writer
        .await
        .map_err(|e| BenchError::Protocol(format!("WAL writer task panicked: {e}")))??;

    Ok(StageDResult {
        completed: samples_us.len(),
        latency: LatencyStats::from_samples(&samples_us),
        sqlite_lock_errors: sqlite_lock_errors.load(Ordering::Acquire),
    })
}

fn is_sqlite_lock_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("sqlite_busy")
        || lower.contains("database is locked")
        || lower.contains("database table is locked")
}

struct StageFResult {
    peak_rss_bytes: Option<u64>,
    peak_pressure: HostPressureSummary,
    leaked_ports: usize,
    leaked_build_slots: usize,
}

async fn run_stage_f_sample_peak_and_teardown(
    daemon: &ForemandDaemon,
    rpc: &UnixRpcPool,
    attempt_ids: &[String],
) -> Result<StageFResult, BenchError> {
    let peak_rss_bytes = current_process_rss_bytes();
    let peak_pressure = HostPressureSummary::from(NativePressureProbe.sample()?);

    for attempt_id in attempt_ids {
        rpc_ok(
            rpc,
            "stop",
            json!({ "attempt_id": attempt_id, "action": "kill" }),
        )
        .await?;
    }

    let store = &daemon.core().store;
    let leaked_ports = store.list_port_leases().await?.len();
    let leaked_build_slots = store
        .list_active_build_slots(None, Utc::now().timestamp())
        .await?
        .len();

    Ok(StageFResult {
        peak_rss_bytes,
        peak_pressure,
        leaked_ports,
        leaked_build_slots,
    })
}

struct NoopMirrorAuth;

impl MirrorAuthProvider for NoopMirrorAuth {
    fn http_auth_for(
        &self,
        _slug: &RepoSlug,
        _url: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        Box::pin(async { Ok(None) })
    }
}

struct NoopConflictCanceller;

impl ConflictCanceller for NoopConflictCanceller {
    fn cancel_by_pr<'a>(&'a self, _repo: &'a str, _pr_number: u64) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

struct SoakFixtures {
    churn: ChurnFixtures,
    other_repos: Vec<RepoFixture>,
}

struct RepoFixture {
    repo: TestGitRepo,
    base_sha: String,
}

impl RepoFixture {
    fn simple(idx: usize) -> Self {
        let repo = TestGitRepo::empty();
        let base_sha = repo.commit_file(
            "README.md",
            format!("# bench/repo-{idx}\n").as_bytes(),
            "initial",
        );
        repo.push_ref("main");
        Self { repo, base_sha }
    }
}

struct ChurnFixtures {
    churn_repo: RepoFixture,
    conflict_heads: Vec<String>,
    disjoint_head: String,
}

impl ChurnFixtures {
    fn new(churn_pushes: usize) -> Self {
        let repo = TestGitRepo::empty();
        for i in 0..churn_pushes {
            repo.write_file(&format!("conflict_{i}.txt"), b"line1\nbase\nline3\n");
        }
        let base_sha = repo.commit_file("disjoint.txt", b"disjoint-base\n", "base");
        repo.push_ref("main");

        let mut conflict_heads = Vec::with_capacity(churn_pushes);
        for i in 0..churn_pushes {
            let branch = format!("pr-conflict-{i}");
            repo.checkout_new_branch(&branch, Some(&base_sha));
            let head = repo.commit_file(
                &format!("conflict_{i}.txt"),
                format!("line1\npr-side-{i}\nline3\n").as_bytes(),
                &format!("pr conflict {i}"),
            );
            repo.push_ref(&branch);
            conflict_heads.push(head);
        }

        repo.checkout_new_branch("pr-disjoint", Some(&base_sha));
        let disjoint_head =
            repo.commit_file("disjoint_only.txt", b"disjoint-pr-change\n", "disjoint pr");
        repo.push_ref("pr-disjoint");
        repo.checkout("main");

        Self {
            churn_repo: RepoFixture { repo, base_sha },
            conflict_heads,
            disjoint_head,
        }
    }
}

fn run_git_fixture<T>(operation: impl FnOnce() -> T + UnwindSafe) -> Result<T, BenchError> {
    catch_unwind(operation).map_err(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("Git fixture panicked");
        BenchError::Git(message.to_owned())
    })
}

fn pr_opened_payload(
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    base_sha: &str,
    branch: &str,
) -> Value {
    json!({
        "action": "opened",
        "repository": { "full_name": repo },
        "pull_request": {
            "number": pr_number,
            "state": "open",
            "merged": false,
            "draft": false,
            "merge_commit_sha": null,
            "auto_merge": { "merge_method": "squash" },
            "body": format!("Closes #{pr_number}"),
            "head": { "sha": head_sha, "ref": branch },
            "base": { "sha": base_sha, "ref": "main" },
        }
    })
}

async fn post_signed_webhook(
    addr: SocketAddr,
    secret: &SecretString,
    event: &str,
    delivery: &str,
    payload: &Value,
) -> Result<Value, BenchError> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| BenchError::Protocol(format!("serialize webhook: {e}")))?;
    let sig = compute_github_signature(secret, &body);
    let head = format!(
        "POST /foreman/webhooks HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nX-GitHub-Event: {event}\r\nX-GitHub-Delivery: {delivery}\r\n\
         X-Hub-Signature-256: {sig}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await?;
    let text = String::from_utf8_lossy(&resp);
    let (headers, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| BenchError::Protocol(format!("invalid HTTP status line: {headers}")))?;
    if status != 200 {
        return Err(BenchError::Protocol(format!(
            "webhook {event}/{delivery} returned HTTP {status}: {resp_body}"
        )));
    }
    Ok(serde_json::from_str(resp_body).unwrap_or_else(|_| json!({ "raw": resp_body })))
}

async fn fetch_governor_status(rpc: &UnixRpcPool) -> Result<GovernorStatusView, BenchError> {
    let status = rpc_ok(rpc, "status", json!({})).await?;
    serde_json::from_value(status["governor"].clone())
        .map_err(|e| BenchError::Protocol(format!("decode GovernorStatusView: {e}")))
}

fn fresh_rpc_client(socket: &Path) -> UnixRpcPool {
    UnixRpcPool::new(
        socket.to_path_buf(),
        UnixRpcPoolConfig {
            max_idle: 0,
            max_write_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            max_read_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            timeout: Duration::MAX,
            expected_peer_uid: None,
            ..UnixRpcPoolConfig::default()
        },
    )
}

fn rpc_error(op: &str, err: IpcError) -> BenchError {
    match err {
        IpcError::Remote { code, message, .. } => BenchError::Rpc {
            op: op.to_owned(),
            message: format!("{code}: {message}"),
        },
        IpcError::Connect { source, .. } => BenchError::Io(source),
        other => BenchError::Protocol(format!("{op}: {other}")),
    }
}

async fn rpc_ok(rpc: &UnixRpcPool, op: &str, params: Value) -> Result<Value, BenchError> {
    rpc.call(op, params).await.map_err(|err| rpc_error(op, err))
}

async fn rpc_ok_typed<T: DeserializeOwned>(
    rpc: &UnixRpcPool,
    op: &str,
    params: Value,
) -> Result<T, BenchError> {
    rpc.call_typed(op, params)
        .await
        .map_err(|err| rpc_error(op, err))
}
