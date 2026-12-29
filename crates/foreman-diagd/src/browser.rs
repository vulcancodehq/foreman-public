mod origin;
mod shim;
mod usage;

pub use origin::{
    validate_app_origin, validate_app_origin_with_allowlist, validate_same_origin_target,
    validate_same_origin_target_with_allowlist,
};
use shim::{ShimClient, ShimProc};
pub use usage::WarmShimLease;
use usage::{TabOperation, Usage};

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::config::{DiagConfig, bundled_playwright_browsers, resolve_playwright_package};
use crate::recipe::{BrowserProfile, build_scrubbed_browser_env};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub const DEFAULT_FIXED_CLOCK_ISO: &str = "2026-01-01T12:00:00.000Z";
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_PING_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("invalid browser parameter: {0}")]
    InvalidParam(String),
    #[error("cross-origin refused: {0}")]
    CrossOriginRefused(String),
    #[error("browser shim I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("browser shim RPC ({0}): {1}")]
    ShimRpc(String, String),
    #[error("browser shim timed out after {0:?}")]
    Timeout(Duration),
    #[error("browser shim closed: {0}")]
    Closed(String),
}

use BrowserError as BE;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmBrowserInfo {
    pub playwright_version: String,
    pub browser_version: String,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenTabRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub app_origin: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
    pub locale: String,
    pub timezone: String,
    pub color_scheme: String,
    pub reduced_motion: String,
    pub service_workers: String,
    pub fixed_clock_iso: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabHandle {
    pub tab_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserStep {
    Route {
        url_pattern: String,
        #[serde(default = "ok_status")]
        status: u16,
        content_type: Option<String>,
        body: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body_file: Option<String>,
        #[serde(default)]
        hold: bool,
        #[serde(default)]
        abort: bool,
    },
    Release {
        url_pattern: String,
    },
    Wait {
        selector: Option<String>,
        state: Option<String>,
        timeout_ms: Option<u64>,
    },
    Hover {
        selector: String,
    },
    Focus {
        selector: String,
    },
    Click {
        selector: String,
    },
    Scroll {
        selector: Option<String>,
        x: Option<i32>,
        y: Option<i32>,
        block: Option<String>,
        #[serde(default)]
        restore: bool,
    },
    Press {
        selector: Option<String>,
        key: String,
    },
    Navigate {
        url: String,
    },
    Screenshot {
        #[serde(default)]
        full_page: bool,
        selector: Option<String>,
    },
    Measurement {
        #[serde(skip_serializing_if = "Option::is_none")]
        expression: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        property: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

fn ok_status() -> u16 {
    200
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowserStepResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_png_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Value>,
}

pub trait BrowserShimDriver: Send + Sync {
    fn ensure_warm<'a>(
        &'a self,
        profile: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmBrowserInfo, BrowserError>>;
    /// Warms the shim like `ensure_warm` and blocks version switches until the lease drops.
    fn lease_warm<'a>(
        &'a self,
        profile: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmShimLease, BrowserError>> {
        Box::pin(async move {
            self.ensure_warm(profile).await?;
            Ok(WarmShimLease::default())
        })
    }
    fn open_tab<'a>(
        &'a self,
        req: OpenTabRequest,
    ) -> BoxFuture<'a, Result<TabHandle, BrowserError>>;
    fn step<'a>(
        &'a self,
        tab_id: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>>;
    fn close_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), BrowserError>>;
    /// Stops counting an abandoned tab as active without contacting the shim. Callers must not
    /// reuse the ids of tabs they release this way.
    fn release_tab(&self, _tab_id: &str) {}
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), BrowserError>>;
    fn is_warm(&self) -> bool;
}

fn validate_tab_id(tab_id: &str) -> Result<(), BrowserError> {
    if !tab_id.is_empty() && tab_id.bytes().all(|byte| byte.is_ascii_graphic()) {
        Ok(())
    } else {
        Err(BE::InvalidParam(format!(
            "tab_id must be printable ASCII without spaces: {tab_id:?}"
        )))
    }
}

struct WarmShim {
    proc: ShimProc,
    key: (String, String),
    info: WarmBrowserInfo,
}

pub struct OsPlaywrightShimDriver {
    node: PathBuf,
    shim: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    browsers: Option<PathBuf>,
    package: Option<PathBuf>,
    playwright_install_root: PathBuf,
    founder_uid: Option<u32>,
    allowed_origins: Vec<String>,
    grace: Duration,
    rpc_timeout: Duration,
    warm: AtomicBool,
    warm_turn: AsyncMutex<()>,
    state: AsyncMutex<Option<WarmShim>>,
    usage: Usage,
}

impl OsPlaywrightShimDriver {
    pub fn from_config(cfg: &DiagConfig) -> Self {
        Self {
            node: cfg.node_binary.clone(),
            shim: cfg.shim_path.clone(),
            home: cfg.diag_home.clone(),
            tmp: cfg.diag_home.join("tmp/playwright"),
            browsers: cfg.playwright_browsers_path.clone(),
            package: cfg.playwright_package_path.clone(),
            playwright_install_root: cfg.playwright_install_root.clone(),
            founder_uid: cfg.founder_uid,
            allowed_origins: cfg.allowed_app_origins.clone(),
            grace: Duration::from_secs(cfg.cleanup_grace_secs),
            rpc_timeout: RPC_TIMEOUT,
            warm: AtomicBool::new(false),
            warm_turn: AsyncMutex::new(()),
            state: AsyncMutex::new(None),
            usage: Usage::default(),
        }
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout.max(Duration::from_millis(50));
        self
    }

    async fn spawn(&self, p: &BrowserProfile) -> Result<WarmShim, BrowserError> {
        p.validate()
            .map_err(|error| BE::InvalidParam(error.to_string()))?;
        let package = resolve_playwright_package(
            self.package.as_deref(),
            &self.playwright_install_root,
            &p.playwright_version,
            self.founder_uid,
        )
        .map_err(|error| BE::InvalidParam(error.to_string()))?;
        let base_env = std::env::vars().collect::<std::collections::HashMap<_, _>>();
        let mut browsers = self.browsers.as_deref();
        if browsers.is_none()
            && !base_env.contains_key("PLAYWRIGHT_BROWSERS_PATH")
            && let Some(package) = &package
            && bundled_playwright_browsers(package, self.founder_uid)
                .map_err(|error| BE::InvalidParam(error.to_string()))?
        {
            browsers = Some(Path::new("0"));
        }
        let env = build_scrubbed_browser_env(&base_env, &self.home, &self.tmp, browsers);
        let _ = (
            std::fs::create_dir_all(&self.home),
            std::fs::create_dir_all(&self.tmp),
        );
        let mut cmd = Command::new(&self.node);
        cmd.arg(&self.shim).env_clear().envs(&env);
        let proc = ShimProc::spawn(cmd)?;
        let init = json!({
            "locale": p.locale, "timezone": p.timezone, "theme": p.theme.as_str(),
            "fonts": p.fonts, "playwright_version": p.playwright_version,
            "browser_version": p.browser_version,
            "playwright_package_path": package,
        });
        let value = match proc.client.call("init", init, RPC_TIMEOUT, None).await {
            Ok(value) => value,
            Err(error) => {
                let stderr = proc.stop(self.grace).await.await.unwrap_or_default();
                return Err(if stderr.is_empty() {
                    error
                } else {
                    BE::Closed(format!("{error} ({stderr})"))
                });
            }
        };
        let info = serde_json::from_value(value)
            .map_err(|e| BE::ShimRpc("bad_init".into(), e.to_string()))?;
        Ok(WarmShim {
            proc,
            key: (p.playwright_version.clone(), p.browser_version.clone()),
            info,
        })
    }

    async fn clear_proc(&self, slot: &mut Option<WarmShim>) {
        if let Some(warm) = slot.take() {
            self.warm.store(false, Ordering::SeqCst);
            self.usage.retire();
            warm.proc.stop(self.grace).await.abort();
        }
    }

    async fn clear_if_current(&self, client: &ShimClient) {
        let mut state = self.state.lock().await;
        if state
            .as_ref()
            .is_some_and(|warm| warm.proc.client.same_process(client))
        {
            self.clear_proc(&mut state).await;
        }
    }

    async fn recover_timed_out_tab(&self, client: &ShimClient, op: &str, tab_id: &str) -> bool {
        if op == "close_tab" {
            return false;
        }
        for (op, params) in [
            ("close_tab", json!({ "tab_id": tab_id })),
            ("ping", json!({})),
        ] {
            let reply = client.call(op, params, HEALTH_PING_TIMEOUT, None);
            if reply.await.is_err() {
                return false;
            }
        }
        true
    }

    async fn warm_for(
        &self,
        p: &BrowserProfile,
    ) -> Result<(WarmBrowserInfo, WarmShimLease), BrowserError> {
        let wanted = (p.playwright_version.clone(), p.browser_version.clone());
        let _turn = self.warm_turn.lock().await;
        let mut child_exits = signal(SignalKind::child())?;
        loop {
            let client = {
                let mut state = self.state.lock().await;
                if self.usage.is_closed() {
                    return Err(BE::Closed("driver shut down".into()));
                }
                let alive = state.as_ref().filter(|warm| warm.proc.is_alive());
                if let Some(warm) = alive.filter(|warm| warm.key == wanted) {
                    return Ok((warm.info.clone(), self.usage.lease()));
                }
                if let Some(warm) = alive.filter(|_| !self.usage.is_idle()) {
                    warm.proc.client.clone()
                } else {
                    self.clear_proc(&mut state).await;
                    let warm = self.spawn(p).await?;
                    let info = warm.info.clone();
                    *state = Some(warm);
                    self.warm.store(true, Ordering::SeqCst);
                    return Ok((info, self.usage.lease()));
                }
            };
            tokio::select! {
                () = self.usage.wait_idle() => {}
                () = client.exited() => {}
                _ = child_exits.recv() => {}
            }
        }
    }

    async fn checkout(&self) -> Result<(ShimClient, WarmShimLease), BrowserError> {
        let mut state = self.state.lock().await;
        match state.as_ref() {
            Some(warm) if warm.proc.is_alive() => {
                Ok((warm.proc.client.clone(), self.usage.lease()))
            }
            Some(_) => {
                self.clear_proc(&mut state).await;
                Err(BE::Closed("shim exited".into()))
            }
            None => Err(BE::Closed("not initialized".into())),
        }
    }

    async fn call_tab<T: serde::de::DeserializeOwned>(
        &self,
        client: &ShimClient,
        operation: &mut TabOperation<'_>,
        op: &str,
        params: Value,
    ) -> Result<T, BrowserError> {
        let opening = operation.take_opening();
        match client.call(op, params, self.rpc_timeout, opening).await {
            Ok(value) => serde_json::from_value(value)
                .map_err(|e| BE::ShimRpc(format!("bad_{op}"), e.to_string())),
            Err(error) => {
                let clear = match error {
                    BE::Closed(_) | BE::Io(_) => true,
                    BE::Timeout(_) => {
                        let recovered = self
                            .recover_timed_out_tab(client, op, operation.tab_id())
                            .await;
                        if recovered {
                            operation.set_ends_tab(true);
                        }
                        !recovered
                    }
                    _ => false,
                };
                if clear {
                    self.clear_if_current(client).await;
                }
                Err(error)
            }
        }
    }
}

impl BrowserShimDriver for OsPlaywrightShimDriver {
    fn ensure_warm<'a>(
        &'a self,
        p: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmBrowserInfo, BrowserError>> {
        Box::pin(async move {
            let (info, _lease) = self.warm_for(p).await?;
            Ok(info)
        })
    }

    fn lease_warm<'a>(
        &'a self,
        p: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmShimLease, BrowserError>> {
        Box::pin(async move {
            let (_, lease) = self.warm_for(p).await?;
            Ok(lease)
        })
    }

    fn open_tab<'a>(
        &'a self,
        mut req: OpenTabRequest,
    ) -> BoxFuture<'a, Result<TabHandle, BrowserError>> {
        Box::pin(async move {
            req.app_origin =
                validate_app_origin_with_allowlist(&req.app_origin, &self.allowed_origins)?;
            let tab_id = req
                .tab_id
                .take()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| format!("tab-{}", Uuid::new_v4()));
            validate_tab_id(&tab_id)?;
            req.tab_id = Some(tab_id.clone());
            let params = serde_json::to_value(&req).map_err(|e| BE::InvalidParam(e.to_string()))?;
            let (client, lease) = self.checkout().await?;
            let Some(mut operation) = lease.open_tab(&tab_id) else {
                return Err(BE::ShimRpc("duplicate_tab".into(), tab_id));
            };
            let tab: TabHandle = self
                .call_tab(&client, &mut operation, "open_tab", params)
                .await?;
            if tab.tab_id != tab_id {
                return Err(BE::ShimRpc(
                    "bad_open_tab".into(),
                    format!("requested tab {tab_id:?}, shim returned {:?}", tab.tab_id),
                ));
            }
            operation.set_ends_tab(false);
            Ok(tab)
        })
    }

    fn step<'a>(
        &'a self,
        tab_id: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        Box::pin(async move {
            validate_tab_id(tab_id)?;
            let (client, lease) = self.checkout().await?;
            let mut operation = lease.use_tab(tab_id, false);
            let params = json!({ "tab_id": tab_id, "step": step });
            self.call_tab(&client, &mut operation, "step", params).await
        })
    }

    fn close_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            validate_tab_id(tab_id)?;
            let (client, lease) = self.checkout().await?;
            let mut operation = lease.use_tab(tab_id, true);
            let _: Value = self
                .call_tab(
                    &client,
                    &mut operation,
                    "close_tab",
                    json!({ "tab_id": tab_id }),
                )
                .await?;
            Ok(())
        })
    }

    fn release_tab(&self, tab_id: &str) {
        self.usage.release_tab(tab_id);
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            let mut proc = {
                let mut g = self.state.lock().await;
                self.warm.store(false, Ordering::SeqCst);
                self.usage.close();
                g.take()
            };
            if let Some(ref p) = proc {
                let _ = p
                    .proc
                    .client
                    .call("shutdown", json!({}), self.grace, None)
                    .await;
            }
            self.clear_proc(&mut proc).await;
            Ok(())
        })
    }

    fn is_warm(&self) -> bool {
        self.warm.load(Ordering::SeqCst)
    }
}
