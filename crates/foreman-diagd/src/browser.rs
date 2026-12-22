mod origin;
mod shim;

pub use origin::{
    validate_app_origin, validate_app_origin_with_allowlist, validate_same_origin_target,
    validate_same_origin_target_with_allowlist,
};
use shim::{ShimClient, ShimProc};

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::process::Command;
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
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), BrowserError>>;
    fn is_warm(&self) -> bool;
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
    next_id: AtomicU64,
    warm: AtomicBool,
    state: AsyncMutex<Option<WarmShim>>,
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
            next_id: AtomicU64::new(1),
            warm: AtomicBool::new(false),
            state: AsyncMutex::new(None),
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
        let value = match proc
            .client
            .call(&self.next_id, "init", init, RPC_TIMEOUT)
            .await
        {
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

    async fn recover_timed_out_tab(
        &self,
        client: &ShimClient,
        op: &str,
        tab_id: Option<&str>,
    ) -> bool {
        if matches!(op, "close_tab" | "ping" | "shutdown") {
            return false;
        }
        if let Some(tab_id) = tab_id
            && client
                .call(
                    &self.next_id,
                    "close_tab",
                    json!({ "tab_id": tab_id }),
                    HEALTH_PING_TIMEOUT,
                )
                .await
                .is_err()
        {
            return false;
        }
        client
            .call(&self.next_id, "ping", json!({}), HEALTH_PING_TIMEOUT)
            .await
            .is_ok()
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<T, BrowserError> {
        let client = {
            let mut state = self.state.lock().await;
            match state.as_ref() {
                Some(warm) if warm.proc.is_alive() => warm.proc.client.clone(),
                Some(_) => {
                    self.clear_proc(&mut state).await;
                    return Err(BE::Closed("shim exited".into()));
                }
                None => return Err(BE::Closed("not initialized".into())),
            }
        };
        let tab_id = params
            .get("tab_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match client
            .call(&self.next_id, op, params, self.rpc_timeout)
            .await
        {
            Ok(value) => serde_json::from_value(value)
                .map_err(|e| BE::ShimRpc(format!("bad_{op}"), e.to_string())),
            Err(error) => {
                let clear = match error {
                    BE::Closed(_) | BE::Io(_) => true,
                    BE::Timeout(_) => {
                        !self
                            .recover_timed_out_tab(&client, op, tab_id.as_deref())
                            .await
                    }
                    _ => false,
                };
                if clear {
                    self.clear_if_current(&client).await;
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
            let wanted = (p.playwright_version.clone(), p.browser_version.clone());
            let mut g = self.state.lock().await;
            if let Some(cur) = g.as_mut() {
                if cur.proc.is_alive() && cur.key == wanted {
                    return Ok(cur.info.clone());
                }
                self.clear_proc(&mut g).await;
            }
            let proc = self.spawn(p).await?;
            let info = proc.info.clone();
            *g = Some(proc);
            self.warm.store(true, Ordering::SeqCst);
            Ok(info)
        })
    }

    fn open_tab<'a>(
        &'a self,
        mut req: OpenTabRequest,
    ) -> BoxFuture<'a, Result<TabHandle, BrowserError>> {
        Box::pin(async move {
            req.app_origin =
                validate_app_origin_with_allowlist(&req.app_origin, &self.allowed_origins)?;
            if req.tab_id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                req.tab_id = Some(format!("tab-{}", Uuid::new_v4()));
            }
            let params = serde_json::to_value(&req).map_err(|e| BE::InvalidParam(e.to_string()))?;
            self.call("open_tab", params).await
        })
    }

    fn step<'a>(
        &'a self,
        tab_id: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        Box::pin(async move {
            self.call("step", json!({ "tab_id": tab_id, "step": step }))
                .await
        })
    }

    fn close_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            let _: Value = self.call("close_tab", json!({ "tab_id": tab_id })).await?;
            Ok(())
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            let mut proc = {
                let mut g = self.state.lock().await;
                self.warm.store(false, Ordering::SeqCst);
                g.take()
            };
            if let Some(ref p) = proc {
                let _ = p
                    .proc
                    .client
                    .call(&self.next_id, "shutdown", json!({}), self.grace)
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
