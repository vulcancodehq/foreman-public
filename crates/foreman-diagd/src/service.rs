mod check;
mod jobs;
mod replay;
mod server;
mod watch_events;

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;

use foreman_git::RepoSlug;
use foreman_ipc::{CancelTarget, PeerCredentials};
use foreman_protocol::diag::SyncMirrorParams;
use foreman_protocol::{PeerRole, RestartAck, RpcError, RpcRequest, RpcResponse};
use foreman_runtime::{DirectPipeTransport, SessionTransport};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::browser::BrowserShimDriver;
use crate::config::DiagConfig;
use crate::peer::{Clock, SystemClock, is_peer_role_allowed};
use crate::recipe::load_pinned_recipe;
use crate::rpc::*;
use crate::workspace::DiagWorkspaceManager;
use jobs::{Cancellation, JobRegistry};
pub use server::DiagServer;
use watch_events::{DiagnosticChange, DiagnosticWatch};

const RESTART_OP: &str = "diag.restart";

fn err(code: &'static str, msg: impl Display) -> RpcError {
    RpcError::new(code, msg.to_string())
}

pub struct DiagService {
    config: DiagConfig,
    base_env: HashMap<String, String>,
    workspaces: Arc<DiagWorkspaceManager>,
    browser: Arc<dyn BrowserShimDriver>,
    clock: Arc<dyn Clock>,
    session_transport: Arc<dyn SessionTransport>,
    started_at: i64,
    user: String,
    tab_slots: Arc<Semaphore>,
    jobs: JobRegistry,
    watch_events: DiagnosticWatch,
}

impl DiagService {
    pub fn new(
        config: DiagConfig,
        workspaces: Arc<DiagWorkspaceManager>,
        browser: Arc<dyn BrowserShimDriver>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .ok()
            .flatten()
            .map(|u| u.name)
            .unwrap_or_else(|| format!("uid:{}", nix::unistd::geteuid().as_raw()));
        Self {
            jobs: JobRegistry::new(config.max_concurrent_jobs.max(1), Arc::clone(&clock)),
            tab_slots: Arc::new(Semaphore::new(config.max_parallel_tabs.max(1))),
            watch_events: DiagnosticWatch::default(),
            started_at: clock.now_unix(),
            config,
            base_env: std::env::vars().collect(),
            workspaces,
            browser,
            clock,
            session_transport: Arc::new(DirectPipeTransport),
            user,
        }
    }

    pub fn with_session_transport(mut self, transport: Arc<dyn SessionTransport>) -> Self {
        self.session_transport = transport;
        self
    }

    pub fn with_base_env(mut self, base_env: HashMap<String, String>) -> Self {
        self.base_env = base_env;
        self
    }

    pub fn with_system_defaults(
        cfg: DiagConfig,
        browser: Arc<dyn BrowserShimDriver>,
    ) -> Result<Self, crate::workspace::DiagWorkspaceError> {
        let ws = Arc::new(DiagWorkspaceManager::start(&cfg)?);
        Ok(Self::new(cfg, ws, browser, Arc::new(SystemClock)))
    }

    pub fn config(&self) -> &DiagConfig {
        &self.config
    }

    pub fn workspaces(&self) -> &Arc<DiagWorkspaceManager> {
        &self.workspaces
    }

    /// Sweeps pre-existing orphaned workspace directories under `workspaces_root` and orphaned
    /// per-job temp directories under `<diag_home>/tmp` (preserving `playwright`) on startup.
    /// Also removes old base trees.
    pub async fn sweep_orphaned_dirs(&self) -> (usize, usize) {
        let ws_swept = self.workspaces.sweep_orphaned_workspaces().await;
        self.workspaces.prune_base_trees().await;
        let tmp_root = self.config.diag_home.join("tmp");
        let tmp_swept = tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(&tmp_root) else {
                return 0;
            };
            let mut swept = 0usize;
            for entry in entries.flatten() {
                if entry.file_name() == "playwright" {
                    continue;
                }
                let path = entry.path();
                if let Ok(meta) = std::fs::symlink_metadata(&path) {
                    let removed = if meta.file_type().is_dir() {
                        std::fs::remove_dir_all(&path).is_ok()
                    } else {
                        std::fs::remove_file(&path).is_ok()
                    };
                    if removed {
                        swept += 1;
                    }
                }
            }
            swept
        })
        .await
        .unwrap_or(0);
        (ws_swept, tmp_swept)
    }

    /// Gracefully stops the warm browser shim and shuts down `WorkspaceReaper`.
    pub async fn shutdown(self: Arc<Self>) {
        self.begin_shutdown();
        if let Err(e) = self.browser.shutdown().await {
            tracing::warn!(error = %e, "failed to shut down warm browser");
        }
        match Arc::try_unwrap(self) {
            Ok(svc) => match Arc::try_unwrap(svc.workspaces) {
                Ok(ws) => ws.shutdown().await,
                Err(shared_ws) => {
                    let _ = shared_ws.reaper().drain().await;
                }
            },
            Err(shared_svc) => {
                let _ = shared_svc.workspaces.reaper().drain().await;
            }
        }
    }

    pub fn begin_shutdown(&self) {
        self.jobs.close();
    }

    pub async fn handle_request(&self, peer: PeerCredentials, req: RpcRequest) -> RpcResponse {
        self.handle_connected_request(peer, req, std::future::pending())
            .await
    }

    async fn handle_connected_request(
        &self,
        peer: PeerCredentials,
        req: RpcRequest,
        disconnected: impl Future<Output = ()>,
    ) -> RpcResponse {
        let Some(role) = self
            .config
            .uid_map
            .resolve(peer.uid)
            .filter(|role| is_peer_role_allowed(Some(*role)))
        else {
            return RpcResponse::err(req.id, err(ERR_FORBIDDEN, "caller not authorized"));
        };
        let op = match req.validate() {
            Ok(o) => o.to_owned(),
            Err(e) => return RpcResponse::err(req.id, e),
        };
        match self
            .dispatch((role, peer.uid), &op, req.params, disconnected)
            .await
        {
            Ok(v) => RpcResponse::ok(req.id, v),
            Err(e) => RpcResponse::err(req.id, e),
        }
    }

    async fn dispatch(
        &self,
        (role, peer_uid): (PeerRole, u32),
        op: &str,
        params: serde_json::Value,
        disconnected: impl Future<Output = ()>,
    ) -> Result<serde_json::Value, RpcError> {
        match op {
            "diag.ping" => {
                parse_ping_params(params)?;
                to_json(PingResponse {
                    status: "ok".into(),
                    user: self.user.clone(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    pid: std::process::id(),
                    uptime_secs: self.clock.now_unix().saturating_sub(self.started_at).max(0)
                        as u64,
                    warm_browser: self.browser.is_warm(),
                    mirror_root: self.workspaces.mirrors().root().to_owned(),
                    restart_supported: true,
                })
            }
            RESTART_OP => to_json(RestartAck::authorize(Some(role), op, params)?),
            "diag.sync_mirror" => {
                if role != PeerRole::Founder {
                    return Err(err(ERR_FORBIDDEN, "mirror sync requires the founder peer"));
                }
                let params: SyncMirrorParams = parse_strict_params(params, "diag.sync_mirror")?;
                let response = self
                    .workspaces
                    .sync_mirror(params, peer_uid, &self.config.diag_home)
                    .await?;
                to_json(response)
            }
            "diag.cancel" => {
                let (target, reason) = parse_cancel_params(params)?;
                let allow_configured = role == PeerRole::Founder;
                if matches!(&target, CancelTarget::JobId(id) if is_configured_job_id(id))
                    && !allow_configured
                {
                    return Err(err(
                        ERR_FORBIDDEN,
                        "configured PR checks require the founder peer",
                    ));
                }
                self.jobs.cancel(target, reason, allow_configured)
            }
            "diag.watch_events" => {
                if role != PeerRole::Founder {
                    return Err(err(
                        ERR_FORBIDDEN,
                        "watch observations require the founder peer",
                    ));
                }
                foreman_protocol::parse_empty_params(params, "diag.watch_events")?;
                self.watch_events.snapshot()
            }
            "diag.pr_check" => self.handle_pr_check(role, params).await,
            "diag.replay" => self.handle_replay(params, disconnected).await,
            _ => Err(err(ERR_UNKNOWN_OP, format!("unknown op: {op}"))),
        }
    }

    async fn handle_replay(
        &self,
        params: serde_json::Value,
        disconnected: impl Future<Output = ()>,
    ) -> Result<serde_json::Value, RpcError> {
        let (p, slug) = parse_replay_params(params, &self.config.allowed_app_origins)?;
        let jid = p
            .job_id
            .clone()
            .unwrap_or_else(|| format!("replay-{}", Uuid::new_v4()));
        if is_configured_job_id(&jid) {
            return Err(err(
                ERR_INVALID_PARAMS,
                "automatic job IDs require a configured PR check",
            ));
        }
        let (job, rx) = self.jobs.admit(&jid, p.repo.clone(), p.pr)?;
        let run = self.run_replay(&jid, &slug, &p, rx);
        let res = if p.app_origin.is_none() {
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => result,
                () = disconnected => {
                    let _ = self.jobs.cancel(CancelTarget::JobId(jid.clone()), Some("replay caller disconnected".into()), true);
                    run.await
                }
            }
        } else {
            run.await
        };
        job.complete(res, |response| completed_state(response.timed_out))
    }

    async fn handle_pr_check(
        &self,
        role: PeerRole,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        if role != PeerRole::Founder
            && (params.get("configured").is_some()
                || params
                    .get("job_id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_configured_job_id))
        {
            return Err(err(
                ERR_FORBIDDEN,
                "configured PR checks require the founder peer",
            ));
        }
        let (p, slug) = parse_pr_check_params(params)?;
        let jid = p
            .job_id
            .clone()
            .unwrap_or_else(|| format!("prcheck-{}", Uuid::new_v4()));
        let record = |change| self.watch_events.record(&p, change, self.clock.now_unix());
        let (job, rx) = self
            .jobs
            .admit(&jid, p.repo.clone(), p.pr)
            .inspect_err(|error| {
                if error.code != ERR_CANCELLED {
                    record(DiagnosticChange::Held {
                        reason: error.code.clone(),
                        status: None,
                    });
                }
            })?;
        let result = self.run_pr_check(&jid, &slug, &p, rx).await;
        let error_code = match &result {
            Err(error) => Some(error.code.as_str()),
            Ok(response) => response
                .verification
                .as_ref()
                .and_then(|facts| facts.error_code.as_deref()),
        };
        if let Some(code) = error_code.filter(|code| *code != ERR_CANCELLED) {
            record(DiagnosticChange::Held {
                reason: code.to_owned(),
                status: None,
            });
        }
        job.complete(result, |response| {
            match response
                .verification
                .as_ref()
                .and_then(|facts| facts.error_code.as_deref())
            {
                Some(ERR_CANCELLED) => DiagJobState::Cancelled,
                Some(_) => DiagJobState::Failed,
                None => completed_state(response.timed_out),
            }
        })
    }

    async fn load_recipe(
        &self,
        slug: &RepoSlug,
        sha: &str,
        rev: Option<&str>,
        rp: &str,
    ) -> Result<crate::recipe::ChecksRecipe, RpcError> {
        load_pinned_recipe(self.workspaces.mirrors(), slug, rev.unwrap_or(sha), rp)
            .await
            .map_err(|e| err(ERR_RECIPE_INVALID, e))
    }
}

fn completed_state(timed_out: bool) -> DiagJobState {
    if timed_out {
        DiagJobState::TimedOut
    } else {
        DiagJobState::Completed
    }
}

fn check_cancelled(rx: &Cancellation) -> Result<(), RpcError> {
    rx.borrow()
        .clone()
        .map_or(Ok(()), |r| Err(err(ERR_CANCELLED, r)))
}

fn to_json<T: serde::Serialize>(val: T) -> Result<serde_json::Value, RpcError> {
    serde_json::to_value(val).map_err(|e| err(ERR_INTERNAL, e))
}
