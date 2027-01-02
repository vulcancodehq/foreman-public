#[cfg(any(test, feature = "test-support"))]
use std::os::unix::fs::MetadataExt;
#[cfg(any(test, feature = "test-support"))]
use std::path::Path;
use std::sync::Arc;

use foreman_git::ConflictOracle;
use foreman_runtime::{
    HostPressureProbe, LaneRuntime, LocalPosixRuntime, NativePressureProbe, SessionTransport,
};
use foreman_store::{SchemaProfile, Store, StoreConfig};
use tokio::sync::watch;
use tracing::warn;

use super::reconciler::ReconcilerTask;
use super::runtime::{spawn_maintenance_loop, spawn_pressure_poll_loop};
use super::{CatchupCoordinator, ForemandDaemon};
use crate::broker::{BrokerClient, UnixBrokerClient};
use crate::config::DaemonConfig;
use crate::core::{CoreServices, DaemonCore, ReviewerProvenance, spawn_revocation_retry_loop};
#[cfg(any(test, feature = "test-support"))]
use crate::error::ForemandError;
use crate::error::ForemandResult;
use crate::lifecycle::{LaneLifecycle, LaneLogFiles, MirrorAuthProvider};
use crate::peer::{
    BoundUnixListener, Clock, FounderPeerPolicy, LanePeerPolicy, OsPeerAuthenticator,
    PeerAuthenticator, SystemClock, bind_founder_unix_listener, bind_lane_unix_listener,
};
use crate::rpc::{LaneRpcServer, RpcServer};
use crate::sidecar::SidecarEndpoints;
use crate::sync::{
    ConflictCanceller, DeltaSyncer, MergePlanEvaluator, SyncContext, SystemTimeSource, TimeSource,
    TrackerDeltaClient,
};
use crate::tracker_write::TrackerWriteClient;
use crate::webhook::WebhookServer;
use crate::workspace_access::{OsRestrictedWorkspaceDeleter, WorkspaceAccessPreparer};

pub struct ForemandBuilder {
    config: DaemonConfig,
    broker: Option<Arc<dyn BrokerClient>>,
    clock: Option<Arc<dyn Clock>>,
    authenticator: Option<Arc<dyn PeerAuthenticator>>,
    founder_policy: Option<FounderPeerPolicy>,
    sidecar_endpoints: Option<SidecarEndpoints>,
    runtime: Option<Arc<dyn LaneRuntime>>,
    session_transport: Option<Arc<dyn SessionTransport>>,
    lane_log_files: Option<Arc<dyn LaneLogFiles>>,
    workspace_access: Option<Arc<dyn WorkspaceAccessPreparer>>,
    workspace_deleter: Option<Arc<OsRestrictedWorkspaceDeleter>>,
    mirror_auth: Option<Arc<dyn MirrorAuthProvider>>,
    delta_client: Option<Arc<dyn TrackerDeltaClient>>,
    tracker_write: Option<Arc<dyn TrackerWriteClient>>,
    reviewer_provenance: Option<Arc<dyn ReviewerProvenance>>,
    time_source: Option<Arc<dyn TimeSource>>,
    oracle: Option<Arc<ConflictOracle>>,
    conflict_canceller: Option<Arc<dyn ConflictCanceller>>,
    merge_planner: Option<Arc<dyn MergePlanEvaluator>>,
    pressure_probe: Option<Arc<dyn HostPressureProbe>>,
    webhook_enabled: Option<bool>,
    enable_lifecycle: bool,
    #[cfg(any(test, feature = "test-support"))]
    allow_system_sidecar_endpoints: bool,
    #[cfg(any(test, feature = "test-support"))]
    no_workflow_changes: bool,
}

impl ForemandBuilder {
    pub fn new(config: DaemonConfig) -> Self {
        Self {
            config,
            broker: None,
            clock: None,
            authenticator: None,
            founder_policy: None,
            sidecar_endpoints: None,
            runtime: None,
            session_transport: None,
            lane_log_files: None,
            workspace_access: None,
            workspace_deleter: None,
            mirror_auth: None,
            delta_client: None,
            tracker_write: None,
            reviewer_provenance: None,
            time_source: None,
            oracle: None,
            conflict_canceller: None,
            merge_planner: None,
            pressure_probe: None,
            webhook_enabled: None,
            enable_lifecycle: true,
            #[cfg(any(test, feature = "test-support"))]
            allow_system_sidecar_endpoints: false,
            #[cfg(any(test, feature = "test-support"))]
            no_workflow_changes: false,
        }
    }

    /// Disables lane lifecycle, webhook ingress, and GitHub synchronization.
    #[cfg(any(test, feature = "test-support"))]
    pub fn without_lifecycle(mut self) -> Self {
        self.enable_lifecycle = false;
        self
    }

    /// Lets a test build use sidecar sockets under `/var/run/foreman`, which it otherwise refuses.
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_system_sidecar_endpoints(mut self) -> Self {
        self.allow_system_sidecar_endpoints = true;
        self
    }

    /// Classifies every pull request as free of workflow changes. A test without sidecar endpoints
    /// gets this by default.
    #[cfg(any(test, feature = "test-support"))]
    pub fn assume_no_workflow_changes(mut self) -> Self {
        self.no_workflow_changes = true;
        self
    }

    pub fn with_broker(mut self, broker: Arc<dyn BrokerClient>) -> Self {
        self.broker = Some(broker);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn with_authenticator(mut self, auth: Arc<dyn PeerAuthenticator>) -> Self {
        self.authenticator = Some(auth);
        self
    }

    pub fn with_founder_policy(mut self, policy: FounderPeerPolicy) -> Self {
        self.founder_policy = Some(policy);
        self
    }

    pub fn with_sidecar_endpoints(mut self, endpoints: SidecarEndpoints) -> Self {
        self.sidecar_endpoints = Some(endpoints);
        self
    }

    pub fn with_runtime(mut self, runtime: Arc<dyn LaneRuntime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_session_transport(mut self, transport: Arc<dyn SessionTransport>) -> Self {
        self.session_transport = Some(transport);
        self
    }

    /// Stores the lane logs in `files` instead of `config.lane_logs_dir`.
    pub fn with_lane_log_files(mut self, files: Arc<dyn LaneLogFiles>) -> Self {
        self.lane_log_files = Some(files);
        self
    }

    pub fn with_workspace_access(mut self, preparer: Arc<dyn WorkspaceAccessPreparer>) -> Self {
        self.workspace_access = Some(preparer);
        self
    }

    pub fn with_workspace_deleter(mut self, deleter: Arc<OsRestrictedWorkspaceDeleter>) -> Self {
        self.workspace_deleter = Some(deleter);
        self
    }

    pub fn with_mirror_auth(mut self, mirror_auth: Arc<dyn MirrorAuthProvider>) -> Self {
        self.mirror_auth = Some(mirror_auth);
        self
    }

    pub fn with_delta_client(mut self, client: Arc<dyn TrackerDeltaClient>) -> Self {
        self.delta_client = Some(client);
        self
    }

    pub fn with_tracker_write(mut self, client: Arc<dyn TrackerWriteClient>) -> Self {
        self.tracker_write = Some(client);
        self
    }

    pub fn with_reviewer_provenance(mut self, provenance: Arc<dyn ReviewerProvenance>) -> Self {
        self.reviewer_provenance = Some(provenance);
        self
    }

    pub fn with_time_source(mut self, time: Arc<dyn TimeSource>) -> Self {
        self.time_source = Some(time);
        self
    }

    pub fn with_conflict_oracle(mut self, oracle: Arc<ConflictOracle>) -> Self {
        self.oracle = Some(oracle);
        self
    }

    pub fn with_conflict_canceller(mut self, canceller: Arc<dyn ConflictCanceller>) -> Self {
        self.conflict_canceller = Some(canceller);
        self
    }

    pub fn with_merge_planner(mut self, planner: Arc<dyn MergePlanEvaluator>) -> Self {
        self.merge_planner = Some(planner);
        self
    }

    /// Injects a custom host memory/VM pressure probe (useful for deterministic testing).
    pub fn with_pressure_probe(mut self, probe: Arc<dyn HostPressureProbe>) -> Self {
        self.pressure_probe = Some(probe);
        self
    }

    /// Explicitly enables or disables binding the loopback HTTP webhook listener.
    /// Defaults to `config.webhook.secret.is_some()`.
    pub fn with_webhook_enabled(mut self, enabled: bool) -> Self {
        self.webhook_enabled = Some(enabled);
        self
    }

    /// Acquires the founder socket lock and recovers persisted lanes before serving RPCs.
    pub async fn start(mut self) -> ForemandResult<ForemandDaemon> {
        self.config.ensure_directories()?;
        let bound = RpcListeners::bind(&self.config)?;
        let core = self.open_core()?;
        for record in core.store.list_repos().await? {
            let config = record.config_yaml.as_deref();
            if let Err(error) = core.refuse_unmergeable_visual_qa(&record.repo, config) {
                let _ = core.shutdown().await;
                return Err(error);
            }
            core.report_unmergeable_visual_qa(&record.repo, config)
                .await?;
        }
        let lifecycle = self.build_lifecycle(&core)?;
        let (delta_syncer, sync_ctx) = self.build_sync(&core, lifecycle.as_ref());
        let webhook = self
            .prepare_runtime(&core, lifecycle.as_ref(), sync_ctx.as_ref())
            .await?;
        core.watch_relay_policy().await?;
        let webhook_addr = webhook.as_ref().map(WebhookServer::local_addr);
        let webhook_deliveries = webhook.as_ref().map(WebhookServer::deliveries);

        let catchup = Arc::new(CatchupCoordinator::new(
            self.time_source
                .take()
                .unwrap_or_else(|| Arc::new(SystemTimeSource::new())),
            core.config.webhook.catchup_silence_secs,
        ));
        let synced = delta_syncer.is_some().then(|| Arc::clone(&catchup));
        queue_boot_syncs(&core, synced.as_deref()).await?;
        let (rpc, lane_rpc) = self.build_rpc_servers(&core, lifecycle.as_ref(), bound, synced);
        let (shutdown_tx, stop) = watch::channel(false);
        if let Some(ctx) = &sync_ctx {
            ctx.bind_pr_check_shutdown(stop.clone());
        }
        let rpc_task = tokio::spawn(rpc.serve(stop.clone()));
        let lane_rpc_task = lane_rpc.map(|server| tokio::spawn(server.serve(stop.clone())));
        let webhook_task = webhook.map(|server| tokio::spawn(server.serve(stop.clone())));
        let retry_task = spawn_revocation_retry_loop(Arc::clone(&core), stop.clone());
        let maintenance_task =
            spawn_maintenance_loop(Arc::clone(&core), lifecycle.clone(), stop.clone());
        let pressure_task = spawn_pressure_poll_loop(Arc::clone(&core), stop.clone());
        let watch_tasks = Arc::new(super::watch_tasks::WatchTasks::new(&core));
        let watch_task = Arc::clone(&watch_tasks).spawn(
            Arc::clone(&core),
            sync_ctx.clone(),
            lifecycle.clone(),
            stop.clone(),
        );
        let reconciler = sync_ctx
            .clone()
            .map(|ctx| ReconcilerTask::spawn(ctx, stop.clone()));
        let sync_task = delta_syncer
            .as_ref()
            .zip(sync_ctx.as_ref())
            .map(|(syncer, ctx)| {
                Arc::clone(&catchup).spawn(Arc::clone(syncer), Arc::clone(ctx), stop)
            });

        Ok(ForemandDaemon {
            socket_path: core.config.socket_path.clone(),
            lane_socket_path: core.config.lane_socket_path.clone(),
            core,
            lifecycle,
            sync_ctx,
            delta_syncer,
            catchup,
            webhook_addr,
            shutdown_tx,
            rpc_task: Some(rpc_task),
            lane_rpc_task,
            webhook_task,
            webhook_deliveries,
            sync_task,
            retry_task: Some(retry_task),
            maintenance_task: Some(maintenance_task),
            pressure_task: Some(pressure_task),
            watch_tasks,
            watch_task: Some(watch_task),
            reconciler,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn isolate_sidecar_endpoints(&mut self) -> ForemandResult<()> {
        let invalid = |reason: String| ForemandError::InvalidConfig { reason };
        let is_system = |path: &Path| {
            foreman_ipc::peer::is_system_run_path(path)
                .map(|matches| matches || may_be_inside(path, Path::new(foreman_protocol::RUN_DIR)))
                .map_err(|error| invalid(error.to_string()))
        };
        let config = &self.config;
        let broker_socket = &config.broker_socket_path;
        let endpoints = match self.sidecar_endpoints.take() {
            Some(endpoints) => endpoints,
            None => {
                self.no_workflow_changes = true;
                let dir = config
                    .socket_path
                    .parent()
                    .or_else(|| config.db_path.parent())
                    .ok_or_else(|| invalid("test sidecars need a control directory".to_owned()))?;
                let mut endpoints = SidecarEndpoints::in_dir(dir);
                let replace_broker = match is_system(broker_socket) {
                    Err(_) if self.allow_system_sidecar_endpoints => true,
                    checked => checked?,
                };
                if !replace_broker {
                    endpoints.broker.clone_from(broker_socket);
                }
                endpoints
            }
        };
        if !self.allow_system_sidecar_endpoints {
            let connected_broker = self.broker.is_none().then_some(broker_socket);
            for path in [
                &endpoints.broker,
                &endpoints.relay,
                &endpoints.reviewer,
                &endpoints.qa_lane,
                &endpoints.qa_founder,
                &endpoints.diag,
            ]
            .into_iter()
            .chain(connected_broker)
            {
                if is_system(path)? {
                    return Err(invalid(format!(
                        "test daemon refuses system sidecar socket {}",
                        path.display()
                    )));
                }
            }
        }
        self.sidecar_endpoints = Some(endpoints);
        Ok(())
    }

    fn open_core(&mut self) -> ForemandResult<Arc<DaemonCore>> {
        #[cfg(any(test, feature = "test-support"))]
        self.isolate_sidecar_endpoints()?;
        let store = Store::open_with_config(
            &self.config.db_path,
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )?;
        let broker = self.broker.take().unwrap_or_else(|| {
            Arc::new(UnixBrokerClient::with_expected_uid(
                &self.config.broker_socket_path,
                self.config.rpc_read_timeout,
                self.config.expected_broker_uid,
            ))
        });
        let clock = self.clock.take().unwrap_or_else(|| Arc::new(SystemClock));
        let endpoints = self
            .sidecar_endpoints
            .take()
            .unwrap_or_else(|| SidecarEndpoints::with_broker(&self.config.broker_socket_path));
        let probe = self
            .pressure_probe
            .take()
            .unwrap_or_else(|| Arc::new(NativePressureProbe));
        let mut core = DaemonCore::with_services(
            self.config.clone(),
            store,
            CoreServices {
                broker,
                clock,
                sidecar_endpoints: endpoints,
                pressure_probe: probe,
            },
        )?
        .with_github_sync_configured(self.enable_lifecycle && self.delta_client.is_some());
        #[cfg(any(test, feature = "test-support"))]
        if self.no_workflow_changes {
            core = core.assume_no_workflow_changes();
        }
        if let Some(writer) = self.tracker_write.take() {
            core = core.with_tracker_write(writer);
        }
        if let Some(provenance) = self.reviewer_provenance.take() {
            core = core.with_reviewer_provenance(provenance);
        }
        Ok(Arc::new(core))
    }

    fn build_lifecycle(
        &mut self,
        core: &Arc<DaemonCore>,
    ) -> ForemandResult<Option<Arc<LaneLifecycle>>> {
        if !self.enable_lifecycle {
            return Ok(None);
        }
        let runtime = match self.runtime.take() {
            Some(runtime) => runtime,
            None => Arc::new(LocalPosixRuntime::with_defaults()?),
        };
        let lifecycle = LaneLifecycle::new(
            Arc::clone(core),
            runtime,
            self.workspace_access.take(),
            self.workspace_deleter.take(),
            self.mirror_auth.take(),
        )?;
        let lifecycle = match self.session_transport.take() {
            Some(transport) => lifecycle.with_session_transport(transport),
            None => lifecycle,
        };
        let lifecycle = match self.lane_log_files.take() {
            Some(files) => lifecycle.with_lane_log_files(files),
            None => lifecycle,
        };
        Ok(Some(Arc::new(lifecycle)))
    }

    fn build_sync(
        &mut self,
        core: &Arc<DaemonCore>,
        lifecycle: Option<&Arc<LaneLifecycle>>,
    ) -> (Option<Arc<DeltaSyncer>>, Option<Arc<SyncContext>>) {
        let Some(lifecycle) = lifecycle else {
            return (None, None);
        };
        if self.delta_client.is_none() {
            warn!(
                "No GitHub token (FOREMAN_GITHUB_TOKEN or --github-token-env).                  GitHub sync, tracker writes and mirror auth are disabled."
            );
        }
        let syncer = self
            .delta_client
            .take()
            .map(|client| Arc::new(DeltaSyncer::new(client)));
        let oracle = self
            .oracle
            .take()
            .unwrap_or_else(|| Arc::new(ConflictOracle::new()));
        let mut ctx = SyncContext::with_oracle(
            Arc::clone(core),
            Arc::clone(lifecycle),
            oracle,
            syncer.clone(),
        );
        if let Some(canceller) = self.conflict_canceller.take() {
            ctx = ctx.with_conflict_canceller(canceller);
        }
        if let Some(planner) = self.merge_planner.take() {
            ctx = ctx.with_merge_planner(planner);
        }
        (syncer, Some(Arc::new(ctx)))
    }

    async fn prepare_runtime(
        &self,
        core: &DaemonCore,
        lifecycle: Option<&Arc<LaneLifecycle>>,
        sync: Option<&Arc<SyncContext>>,
    ) -> ForemandResult<Option<WebhookServer>> {
        let enable_webhook = self
            .webhook_enabled
            .unwrap_or_else(|| core.config.webhook.secret.is_some());
        core.retry_pending_revocations().await;
        let prepared = async {
            let webhook = match sync {
                Some(ctx) if enable_webhook => Some(WebhookServer::bind(Arc::clone(ctx)).await?),
                _ => None,
            };
            if let Some(lifecycle) = lifecycle {
                Box::pin(lifecycle.recover_persisted_lanes()).await?;
                Box::pin(lifecycle.halt_armed_lanes(None)).await?;
            }
            Ok(webhook)
        }
        .await;
        if prepared.is_err() {
            if let Some(lifecycle) = lifecycle {
                let _ = lifecycle.shutdown().await;
            }
            let _ = core.shutdown().await;
        }
        prepared
    }

    fn build_rpc_servers(
        &mut self,
        core: &Arc<DaemonCore>,
        lifecycle: Option<&Arc<LaneLifecycle>>,
        bound: RpcListeners,
        catchup: Option<Arc<CatchupCoordinator>>,
    ) -> (RpcServer, Option<LaneRpcServer>) {
        let auth = self
            .authenticator
            .take()
            .unwrap_or_else(|| Arc::new(OsPeerAuthenticator));
        let policy = self
            .founder_policy
            .take()
            .unwrap_or_else(FounderPeerPolicy::current_euid);
        let mut founder = RpcServer::from_bound(
            &core.config.socket_path,
            bound.founder,
            Arc::clone(core),
            Arc::clone(&auth),
            policy,
        )
        .with_catchup(catchup);
        let mut lane = bound.lane.map(|(path, listener)| {
            let policy = LanePeerPolicy::new(policy.expected_uid(), core.allowed_lane_uids());
            LaneRpcServer::from_bound(&path, listener, Arc::clone(core), auth, policy)
        });
        if let Some(lifecycle) = lifecycle {
            founder = founder.with_lifecycle(Arc::clone(lifecycle));
            lane = lane.map(|server| server.with_lifecycle(Arc::clone(lifecycle)));
        }
        (founder, lane)
    }
}

struct RpcListeners {
    lane: Option<(std::path::PathBuf, BoundUnixListener)>,
    founder: BoundUnixListener,
}

impl RpcListeners {
    fn bind(config: &DaemonConfig) -> ForemandResult<Self> {
        let founder = bind_founder_unix_listener(&config.socket_path)?;
        let lane = if let Some(path) = config.lane_socket_path.as_ref() {
            Some((path.clone(), bind_lane_unix_listener(path)?))
        } else {
            None
        };
        Ok(Self { founder, lane })
    }
}

async fn queue_boot_syncs(
    core: &DaemonCore,
    catchup: Option<&CatchupCoordinator>,
) -> ForemandResult<()> {
    if let Some(catchup) = catchup {
        let repos = core.store.list_repos().await?.into_iter();
        catchup.queue_boot(repos.map(|repo| repo.repo.to_ascii_lowercase()).collect());
    }
    Ok(())
}

/// Compares directories by identity, so another spelling of `dir` on a case-insensitive volume
/// still matches. A symlink that cannot be resolved counts as inside.
#[cfg(any(test, feature = "test-support"))]
fn may_be_inside(path: &Path, dir: &Path) -> bool {
    let identity = |path: &Path| {
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    };
    let dir = identity(dir);
    path.ancestors()
        .find_map(|entry| match std::fs::canonicalize(entry) {
            Ok(real) => {
                Some(dir.is_some() && real.ancestors().any(|parent| identity(parent) == dir))
            }
            Err(_) => entry.is_symlink().then_some(true),
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_proven_outside_a_directory_are_accepted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("foreman");
        std::fs::create_dir_all(run_dir.join("diag")).unwrap();
        std::os::unix::fs::symlink(run_dir.join("diag"), tmp.path().join("link")).unwrap();
        for (link, target) in [
            ("dangling.sock", "Foreman/diag/diag.sock"),
            ("dangling", "Foreman/absent"),
        ] {
            std::os::unix::fs::symlink(tmp.path().join(target), tmp.path().join(link)).unwrap();
        }
        let other_case = tmp.path().join("Foreman");
        for (path, inside) in [
            ("foreman/diag/diag.sock", true),
            ("link/diag.sock", true),
            ("Foreman/diag/diag.sock", other_case.exists()),
            ("dangling.sock", true),
            ("dangling/diag.sock", true),
            ("foreman-other/diag.sock", false),
            ("diag.sock", false),
        ] {
            assert_eq!(
                may_be_inside(&tmp.path().join(path), &run_dir),
                inside,
                "{path}"
            );
        }
        let absent = tmp.path().join("absent");
        assert!(!may_be_inside(&run_dir, &absent));
        assert!(may_be_inside(&tmp.path().join("dangling.sock"), &absent));
    }
}
