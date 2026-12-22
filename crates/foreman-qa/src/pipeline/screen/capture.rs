use foreman_store::QaBaselineRecord;

use std::fmt::Write as _;

use super::{ScreenRun, ScreenSpec};
use crate::baseline::{BaselineKey, BaselineStore};
use crate::diff::sha256_hex;
use crate::error::{QaError, QaResult};
use crate::pipeline::SanitizedDetail;
use crate::pipeline::baseline_files::BaselineFile;
use crate::pr_check::{CaptureOutput, CaptureRequest, CaptureWorkKind};

pub(super) struct BaselineCapture {
    pub(super) hit: bool,
    pub(super) replayed: bool,
    pub(super) png: Option<Vec<u8>>,
}

impl ScreenRun {
    pub(in crate::pipeline) fn baseline_key(&self, screen: &ScreenSpec) -> BaselineKey {
        BaselineKey {
            repo: self.repo.clone(),
            base_sha: self.base_sha.clone(),
            scenario_id: screen.scenario_id.clone(),
            viewport_key: screen.viewport_key.clone(),
        }
    }

    pub(super) async fn capture_png(
        &self,
        screen: &ScreenSpec,
        kind: CaptureWorkKind,
    ) -> QaResult<(Vec<u8>, CaptureOutput)> {
        let (label, sha) = match kind {
            CaptureWorkKind::ScreenBase => ("base", &self.base_sha),
            _ => ("head", &self.head_sha),
        };
        let request = CaptureRequest {
            repo: self.repo.clone(),
            pr: self.config.pr,
            commit_sha: sha.clone(),
            scenario_id: screen.scenario_id.clone(),
            viewport_key: screen.viewport_key.clone(),
            command: screen.capture_command.clone(),
            timeout_secs: screen.timeout_secs,
            work_kind: kind,
            recipe_path: screen.recipe_path.clone(),
            recipe_revision: Some(self.config.recipe_revision.clone()),
            check_id: screen.check_id.clone(),
            state: screen.state.clone(),
            steps: screen.steps.clone(),
            viewport_width: screen.viewport_width,
            viewport_height: screen.viewport_height,
            device_scale_factor: screen.device_scale_factor,
            app_origin: screen.app_origin.clone(),
        };
        let mut output = {
            let _permit = self
                .capture
                .acquire()
                .await
                .map_err(|_| QaError::Capture("capture semaphore closed".into()))?;
            self.executor.execute_capture(&request).await?
        };
        if output.timed_out || output.exit_code != 0 {
            return Err(self.capture_failure(
                screen,
                &output,
                format!(
                    "{label} capture failed for {} (exit={}, timed_out={})",
                    screen.scenario_id, output.exit_code, output.timed_out
                ),
            ));
        }
        let png = output.screenshot_png.take().ok_or_else(|| {
            self.capture_failure(
                screen,
                &output,
                format!(
                    "{label} capture for {} returned no screenshot PNG",
                    screen.scenario_id
                ),
            )
        })?;
        Ok((png, output))
    }

    fn capture_failure(
        &self,
        screen: &ScreenSpec,
        output: &CaptureOutput,
        mut message: String,
    ) -> QaError {
        if !output.stdout_summary.trim().is_empty() {
            let summary = SanitizedDetail::with_limit(
                &output.stdout_summary,
                self.capture_secrets
                    .iter()
                    .chain(screen.private_contents.values()),
                1024,
            );
            let _ = write!(message, "\n{summary}");
        }
        QaError::Capture(message)
    }

    pub(super) async fn capture_baseline(
        &self,
        screen: &mut ScreenSpec,
    ) -> QaResult<BaselineCapture> {
        let key = self.baseline_key(screen);
        let baselines = BaselineStore::new(self.store.clone());
        let cached = baselines
            .lookup_matching_baseline(
                &key,
                &self.config.dep_manifest_hash,
                &self.config.recipe_revision,
            )
            .await?;
        if let Some(record) = &cached
            && let Some(png) = self.load_baseline(screen, &key, record).await
        {
            return Ok(BaselineCapture {
                hit: true,
                replayed: false,
                png: Some(png),
            });
        }
        if screen.reference_is_passing_baseline {
            return Ok(BaselineCapture {
                hit: cached.is_some(),
                replayed: false,
                png: None,
            });
        }
        if cached.is_some() {
            tracing::warn!(
                repo = %self.repo, base_sha = %self.base_sha, scenario_id = %screen.scenario_id,
                viewport_key = %screen.viewport_key,
                "cached baseline PNG missing or corrupted on disk; recapturing base_sha"
            );
        }
        let (png, output) = self
            .capture_png(screen, CaptureWorkKind::ScreenBase)
            .await?;
        let screenshot_sha256 = sha256_hex(&png);
        let (png, artifacts_dir) = if let Some(root) = &self.config.baselines_dir {
            let file = BaselineFile::new(root, &key).ok_or_else(|| QaError::InvalidInput {
                field: "baselines_dir",
                detail: "unsafe baseline file component".to_owned(),
            })?;
            file.persist(png).await?
        } else {
            (png, output.artifacts_dir.unwrap_or_default())
        };
        baselines
            .put_baseline(QaBaselineRecord {
                repo: key.repo,
                base_sha: key.base_sha,
                scenario_id: key.scenario_id,
                viewport_key: key.viewport_key,
                dep_manifest_hash: self.config.dep_manifest_hash.clone(),
                recipe_revision: self.config.recipe_revision.clone(),
                screenshot_sha256,
                artifacts_dir,
                measurements_json: output.measurements_json.unwrap_or_else(|| "{}".to_owned()),
                created_at: self.config.now_unix,
            })
            .await?;
        Ok(BaselineCapture {
            hit: false,
            replayed: true,
            png: Some(png),
        })
    }
    async fn load_baseline(
        &self,
        screen: &mut ScreenSpec,
        key: &BaselineKey,
        record: &QaBaselineRecord,
    ) -> Option<Vec<u8>> {
        if let Some(png) = screen.cached_baseline_png.take() {
            return Some(png);
        }
        let file = BaselineFile::new(self.config.baselines_dir.as_deref()?, key)?;
        file.load(record.screenshot_sha256.clone()).await
    }
}
