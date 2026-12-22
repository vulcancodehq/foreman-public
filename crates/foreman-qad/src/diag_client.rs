//! `diag.sock` v1 framed JSON-RPC client implementing [`foreman_qa::CaptureExecutor`],
//! backed by [`foreman_ipc::UnixRpcPool`] with asymmetric frame limits (`16 MiB` request /
//! `64 MiB` artifact response) and `RetryPolicy::Never` (safe for non-idempotent executions).

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use foreman_ipc::{IpcError, UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::diag::MAX_REPLAY_TIMEOUT_SECS;
use foreman_protocol::{ERR_CONCURRENCY_LIMIT, MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES};
use foreman_qa::{
    BoxFuture, CaptureExecutor, CaptureOutput, CaptureRequest, CaptureWorkKind,
    MAX_ENCODED_PNG_BYTES, QaError, QaResult,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const DEFAULT_DIAG_RPC_GRACE: Duration = Duration::from_secs(15);
pub const DEFAULT_DIAG_MAX_TIMEOUT: Duration = Duration::from_secs(MAX_REPLAY_TIMEOUT_SECS);
pub const DEFAULT_DIAG_APP_ORIGIN: &str = "http://127.0.0.1:4173";
const MAX_SCREENSHOT_B64_BYTES: usize = MAX_ENCODED_PNG_BYTES.div_ceil(3) * 4;
pub(crate) const DIAG_CAPACITY_WAIT: &str = "diagnostic concurrency limit reached";

pub const fn diag_op_for_work_kind(kind: CaptureWorkKind) -> &'static str {
    match kind {
        CaptureWorkKind::PrCheck => "diag.pr_check",
        CaptureWorkKind::ScreenHead | CaptureWorkKind::ScreenBase => "diag.replay",
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MeasurementsWire {
    Str(String),
    Val(Value),
}

#[derive(Deserialize)]
struct DiagResultWire {
    exit_code: i32,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    screenshot_png_b64: Option<String>,
    #[serde(default)]
    measurements_json: Option<MeasurementsWire>,
    #[serde(default)]
    stdout_summary: String,
    #[serde(default)]
    artifacts_dir: Option<String>,
}

pub struct UnixDiagCaptureExecutor {
    pool: UnixRpcPool,
    rpc_grace: Duration,
    max_timeout: Duration,
    default_app_origin: String,
    app_origin_override: Option<String>,
}

impl UnixDiagCaptureExecutor {
    pub fn new(p: impl Into<PathBuf>) -> Self {
        Self::with_options(p, DEFAULT_DIAG_RPC_GRACE, DEFAULT_DIAG_MAX_TIMEOUT, None)
    }

    pub fn with_options(
        socket_path: impl Into<PathBuf>,
        rpc_grace: Duration,
        max_timeout: Duration,
        expected_diag_uid: Option<u32>,
    ) -> Self {
        let cfg = UnixRpcPoolConfig {
            max_idle: 4,
            max_write_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            max_read_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
            timeout: max_timeout,
            expected_peer_uid: expected_diag_uid,
            ..UnixRpcPoolConfig::default()
        };
        Self {
            pool: UnixRpcPool::new(socket_path.into(), cfg),
            rpc_grace,
            max_timeout,
            default_app_origin: DEFAULT_DIAG_APP_ORIGIN.to_owned(),
            app_origin_override: None,
        }
    }

    pub fn with_app_origin(mut self, origin: impl Into<String>) -> Self {
        self.app_origin_override = Some(origin.into());
        self
    }

    pub fn with_default_app_origin(mut self, origin: impl Into<String>) -> Self {
        self.default_app_origin = origin.into();
        self
    }

    fn app_origin<'a>(&'a self, r: &'a CaptureRequest) -> Option<&'a str> {
        r.app_origin
            .as_deref()
            .or(self.app_origin_override.as_deref())
            .or_else(|| {
                r.recipe_path
                    .is_none()
                    .then_some(self.default_app_origin.as_str())
            })
    }

    async fn invoke(&self, r: &CaptureRequest) -> QaResult<CaptureOutput> {
        let op = diag_op_for_work_kind(r.work_kind);
        let rpc_grace = if op == "diag.replay" && self.app_origin(r).is_none() {
            self.rpc_grace.saturating_add(Duration::from_secs(30))
        } else {
            self.rpc_grace
        };
        let max_cmd_secs = self.max_timeout.saturating_sub(rpc_grace).as_secs().max(1);
        let cmd_secs = r.timeout_secs.clamp(1, max_cmd_secs);
        let rpc_timeout = Duration::from_secs(cmd_secs).saturating_add(rpc_grace);
        let params = self.capture_params(r, cmd_secs);
        let w: DiagResultWire = self
            .pool
            .call_typed_with_timeout(op, params, rpc_timeout)
            .await
            .map_err(|error| map_diag_error(op, error))?;

        let screenshot_png = match w.screenshot_png_b64 {
            Some(encoded) => Some(
                tokio::task::spawn_blocking(move || decode_screenshot_png(&encoded))
                    .await
                    .map_err(|error| {
                        QaError::ImageDecode(format!("screenshot decode task failed: {error}"))
                    })??,
            ),
            None => None,
        };
        let measurements_json = w
            .measurements_json
            .map(|m| match m {
                MeasurementsWire::Str(s) => Ok(s),
                MeasurementsWire::Val(v) => serde_json::to_string(&v).map_err(QaError::from),
            })
            .transpose()?;
        Ok(CaptureOutput {
            exit_code: w.exit_code,
            timed_out: w.timed_out,
            screenshot_png,
            measurements_json,
            stdout_summary: w.stdout_summary,
            artifacts_dir: w.artifacts_dir,
        })
    }

    fn capture_params(&self, r: &CaptureRequest, cmd_secs: u64) -> Value {
        match r.work_kind {
            CaptureWorkKind::PrCheck => json!({
                "repo": r.repo,
                "pr": r.pr,
                "commit_sha": r.commit_sha,
                "command": r.command,
                "timeout_secs": cmd_secs,
            }),
            CaptureWorkKind::ScreenHead | CaptureWorkKind::ScreenBase => {
                let mut map = Map::from_iter([
                    ("repo".into(), json!(r.repo)),
                    ("pr".into(), json!(r.pr)),
                    ("commit_sha".into(), json!(r.commit_sha)),
                    ("scenario_id".into(), json!(r.scenario_id)),
                    ("viewport_key".into(), json!(r.viewport_key)),
                    ("work_kind".into(), json!(r.work_kind)),
                    ("timeout_secs".into(), json!(cmd_secs)),
                ]);
                if let Some(origin) = self.app_origin(r) {
                    map.insert("app_origin".into(), json!(origin));
                }
                if let Some(ref rp) = r.recipe_path {
                    map.insert("recipe_path".into(), json!(rp));
                }
                if let Some(ref rev) = r.recipe_revision
                    && rev.len() == 40
                    && rev.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    map.insert("recipe_revision".into(), json!(rev));
                }
                if let Some(ref steps) = r.steps {
                    map.insert("steps".into(), json!(steps));
                }
                if let Some(ref id) = r.check_id {
                    map.insert("check_id".into(), json!(id));
                }
                if let Some(ref state) = r.state {
                    map.insert("state".into(), json!(state));
                }
                if let Some(w) = r.viewport_width {
                    map.insert("viewport_width".into(), json!(w));
                }
                if let Some(h) = r.viewport_height {
                    map.insert("viewport_height".into(), json!(h));
                }
                if let Some(dpr) = r.device_scale_factor {
                    map.insert("device_scale_factor".into(), json!(dpr));
                }
                Value::Object(map)
            }
        }
    }
}

fn map_diag_error(op: &str, error: IpcError) -> QaError {
    let reason = match &error {
        IpcError::Remote { code, .. } if code == ERR_CONCURRENCY_LIMIT => {
            DIAG_CAPACITY_WAIT.to_owned()
        }
        _ => format!("diagd {op} failed: {error}"),
    };
    QaError::Capture(reason)
}

impl CaptureExecutor for UnixDiagCaptureExecutor {
    fn execute_capture<'a>(
        &'a self,
        req: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>> {
        Box::pin(async move { self.invoke(req).await })
    }
}

fn decode_screenshot_png(encoded: &str) -> QaResult<Vec<u8>> {
    if encoded.is_empty() {
        return Err(QaError::ImageDecode(
            "diagd returned empty screenshot_png_b64".into(),
        ));
    }
    if encoded.len() > MAX_SCREENSHOT_B64_BYTES {
        return Err(QaError::ImageBomb(
            "diagd screenshot base64 exceeds cap".into(),
        ));
    }
    let bytes = B64
        .decode(encoded)
        .map_err(|error| QaError::ImageDecode(format!("invalid screenshot base64: {error}")))?;
    if bytes.len() > MAX_ENCODED_PNG_BYTES {
        return Err(QaError::ImageBomb(
            "diagd screenshot decoded size exceeds cap".into(),
        ));
    }
    Ok(bytes)
}
