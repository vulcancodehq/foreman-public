#[path = "diagd_e2e/authorization.rs"]
mod authorization;
#[path = "diagd_e2e/pr_check.rs"]
mod pr_check;
#[path = "diagd_e2e/replay.rs"]
mod replay;
#[path = "diagd_e2e/shim.rs"]
mod shim;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_diagd::browser::*;
use foreman_diagd::config::{DiagConfig, DiagConfigError};
use foreman_diagd::peer::*;
use foreman_diagd::recipe::{RecipeError as RE, *};
use foreman_diagd::rpc::*;
use foreman_diagd::service::{DiagServer, DiagService};
use foreman_diagd::workspace::DiagWorkspaceManager;
use foreman_git::{ManifestEnvSalt, MirrorManager, RepoSlug, compute_dependency_manifest_hash};
use foreman_ipc::{IpcError, open_trusted_dir_chain};
use foreman_protocol::diag::{PrCheckConclusion, SyncMirrorResponse};
use foreman_protocol::{
    MAX_ARTIFACT_FRAME_BYTES as MAX_AF, PeerRole, RpcPayload, RpcRequest, RpcResponse,
};
use foreman_runtime::{RuntimeError, process_live_start_time_ns};
use foreman_test_support::{
    FixedClock, SwitchPeerAuth, TestGitRepo, UID_BROKER, UID_DIAGNOSTIC, UID_FOUNDER,
    UID_LANE_PRIMARY, UID_LANE_ROUTED, UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN,
    assert_dropped, rpc_call_with_limit, test_uid_role_map, wait_until_async,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{Barrier, watch};
use tokio::task::JoinHandle;

fn err_code(r: RpcResponse) -> Option<String> {
    match r.payload {
        RpcPayload::Err { error } => Some(error.code),
        _ => None,
    }
}

#[derive(Default)]
struct MockState {
    warm: bool,
    inits: usize,
    opens: usize,
    closes: usize,
    active: usize,
    peak: usize,
    shut_down: bool,
    entered: usize,
    last_open: Option<OpenTabRequest>,
}

#[derive(Default)]
struct MockBrowser {
    st: Mutex<MockState>,
    barrier: Option<(Arc<Barrier>, usize)>,
}

impl BrowserShimDriver for MockBrowser {
    fn ensure_warm<'a>(
        &'a self,
        p: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmBrowserInfo, BrowserError>> {
        Box::pin(async move {
            let mut s = self.st.lock().unwrap();
            if !s.warm {
                s.warm = true;
                s.inits += 1;
            }
            let (pw, br) = (p.playwright_version.clone(), p.browser_version.clone());
            Ok(WarmBrowserInfo {
                playwright_version: pw,
                browser_version: br,
                pid: Some(99),
            })
        })
    }
    fn open_tab<'a>(
        &'a self,
        req: OpenTabRequest,
    ) -> BoxFuture<'a, Result<TabHandle, BrowserError>> {
        Box::pin(async move {
            let (n, wait) = {
                let mut s = self.st.lock().unwrap();
                (s.opens, s.active) = (s.opens + 1, s.active + 1);
                s.peak = s.peak.max(s.active);
                s.last_open = Some(req);
                let b = self.barrier.as_ref().and_then(|(b, lim)| {
                    (s.entered < *lim).then(|| {
                        s.entered += 1;
                        Arc::clone(b)
                    })
                });
                (s.opens, b)
            };
            if let Some(b) = wait {
                b.wait().await;
            }
            Ok(TabHandle {
                tab_id: format!("tab-{n}"),
            })
        })
    }
    fn step<'a>(
        &'a self,
        tab: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        let png = matches!(step, BrowserStep::Screenshot { .. }).then(|| "iVBORw0KGgo=".into());
        let measurement = match step {
            BrowserStep::Measurement { expression, .. } => {
                Some(json!({ "tab": tab, "expr": expression }))
            }
            _ => None,
        };
        Box::pin(async move {
            Ok(BrowserStepResult {
                screenshot_png_b64: png,
                measurement,
            })
        })
    }
    fn close_tab<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), BrowserError>> {
        let mut s = self.st.lock().unwrap();
        (s.active, s.closes) = (s.active - 1, s.closes + 1);
        Box::pin(async { Ok(()) })
    }
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), BrowserError>> {
        let mut s = self.st.lock().unwrap();
        (s.warm, s.shut_down) = (false, true);
        Box::pin(async { Ok(()) })
    }
    fn is_warm(&self) -> bool {
        self.st.lock().unwrap().warm
    }
}

struct RepoFixture {
    repo: TestGitRepo,
    slug: RepoSlug,
}

impl RepoFixture {
    fn new(slug: &str) -> Self {
        Self {
            repo: TestGitRepo::empty(),
            slug: RepoSlug::parse(slug).unwrap(),
        }
    }
    fn commit(&self, files: &[(&str, &str)], msg: &str) -> String {
        for (rel, body) in files {
            self.repo.write_file(rel, body.as_bytes());
        }
        let sha = self.repo.commit_all(msg);
        self.repo.push_ref("main");
        sha
    }
    async fn sync(&self, m: &MirrorManager) {
        m.ensure_mirror(&self.slug, self.repo.origin_url())
            .await
            .unwrap();
        m.fetch(&self.slug).await.unwrap();
    }
}

fn checks_json(argv: &[&str], env_json: &str) -> String {
    let a = serde_json::to_string(argv).unwrap();
    format!(
        r#"{{"version":1,"recipe":"web","environment":"isolated","browser_profile":{{"locale":"en-GB","timezone":"Europe/London","theme":"dark","fonts":["Inter"],"playwright_version":"1.52.0","browser_version":"136.0"}},"launch":{{"argv":["node","s.mjs"],"timeoutSeconds":30}},"doctor":{{"argv":["node","--version"]}},"cleanup":{{"argv":["node","c.mjs"]}},"checks":[{{"id":"unit-check","feature":"src/a.js","credentials":[],"env":{env_json},"drive":{{"argv":{a}}},"evidence":["out.png"]}}]}}"#
    )
}

struct TestEnv {
    tmp: TempDir,
    sock: PathBuf,
    ws: Arc<DiagWorkspaceManager>,
    svc: Arc<DiagService>,
    auth: Arc<SwitchPeerAuth>,
    sd: watch::Sender<bool>,
    handle: JoinHandle<Result<(), IpcError>>,
}

impl TestEnv {
    fn start(br: Arc<dyn BrowserShimDriver>, uid: u32, tabs: usize, grace: u64) -> Self {
        Self::start_with_roles(br, uid, tabs, grace, test_uid_role_map())
    }

    fn start_with_roles(
        br: Arc<dyn BrowserShimDriver>,
        uid: u32,
        tabs: usize,
        grace: u64,
        roles: UidRoleMap,
    ) -> Self {
        Self::start_with_service(br, uid, (tabs, grace), roles, |service| service)
    }

    fn start_with_service(
        br: Arc<dyn BrowserShimDriver>,
        uid: u32,
        (tabs, grace): (usize, u64),
        roles: UidRoleMap,
        configure: impl FnOnce(DiagService) -> DiagService,
    ) -> Self {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("diag.sock");
        let mut cfg = DiagConfig::for_testing(tmp.path(), sock.clone(), roles);
        (cfg.max_parallel_tabs, cfg.cleanup_grace_secs) = (tabs, grace);
        let ws = Arc::new(DiagWorkspaceManager::start(&cfg).unwrap());
        let svc = Arc::new(configure(DiagService::new(
            cfg,
            Arc::clone(&ws),
            br,
            FixedClock::arc(1_700_000_000),
        )));
        let auth = SwitchPeerAuth::arc(uid);
        let srv = DiagServer::bind(
            &sock,
            Arc::clone(&svc),
            Arc::clone(&auth) as Arc<dyn PeerAuthenticator>,
            0o600,
        )
        .unwrap();
        let (sd, rx) = watch::channel(false);
        let handle = tokio::spawn(async move { srv.serve(rx).await });
        Self {
            tmp,
            sock,
            ws,
            svc,
            auth,
            sd,
            handle,
        }
    }
    async fn stop(self) {
        let _ = self.sd.send(true);
        self.handle.await.unwrap().unwrap();
    }
}

async fn rpc(sock: &Path, op: &str, params: Value) -> RpcResponse {
    rpc_call_with_limit(sock, op, params, MAX_AF).await
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(sock: &Path, op: &str, params: Value) -> T {
    match rpc(sock, op, params).await.payload {
        RpcPayload::Ok { result } => serde_json::from_value(result).unwrap(),
        RpcPayload::Err { error } => panic!("{op} failed: {} ({})", error.message, error.code),
        other => panic!("{op} unexpected payload: {other:?}"),
    }
}

fn j(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}
