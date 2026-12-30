use std::future::Future;
use std::pin::Pin;

use foreman_protocol::diag::VisualState;
use serde::{Deserialize, Serialize};

use crate::error::QaResult;

/// Dyn-compatible boxed future alias used by [`CaptureExecutor`] and [`crate::pipeline::VisionAssessor`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Distinguishes visual QA captures of the PR head from base-commit replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureWorkKind {
    ScreenHead,
    ScreenBase,
}

/// Request delivered to a [`CaptureExecutor`] (implemented by `foreman-diagd` client).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub repo: String,
    pub pr: u64,
    pub commit_sha: String,
    pub scenario_id: String,
    pub viewport_key: String,
    pub command: Vec<String>,
    pub timeout_secs: u64,
    pub work_kind: CaptureWorkKind,
    #[serde(default)]
    pub recipe_path: Option<String>,
    #[serde(default)]
    pub recipe_revision: Option<String>,
    #[serde(default)]
    pub check_id: Option<String>,
    #[serde(default)]
    pub state: Option<VisualState>,
    #[serde(default)]
    pub steps: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub viewport_width: Option<u32>,
    #[serde(default)]
    pub viewport_height: Option<u32>,
    #[serde(default)]
    pub device_scale_factor: Option<f64>,
    #[serde(default)]
    pub app_origin: Option<String>,
}

/// Result returned by a [`CaptureExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub screenshot_png: Option<Vec<u8>>,
    pub measurements_json: Option<String>,
    pub stdout_summary: String,
    pub artifacts_dir: Option<String>,
}

/// Executor abstraction for sandboxed diagnostic/capture workloads.
pub trait CaptureExecutor: Send + Sync {
    fn execute_capture<'a>(
        &'a self,
        request: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>>;
}
