use foreman_host_config::models::find_model_by_prefix;
use foreman_protocol::HarnessKind;
use serde_json::Value;

use super::{Engine, Mode};
use crate::error::{CoordError, CoordResult};

fn refuse<T>(reason: impl Into<String>) -> CoordResult<T> {
    Err(CoordError::Startup(reason.into()))
}

fn log_interrupted(alerts: usize) {
    if alerts > 0 {
        tracing::warn!(alerts, "alerts may have been sent before the last exit");
    }
}

fn family(role: &str, model: Option<&str>) -> CoordResult<HarnessKind> {
    match model.and_then(find_model_by_prefix) {
        Some(known) => Ok(known.harness),
        None => refuse(format!("the {role} model is missing or unknown")),
    }
}

impl Engine {
    /// Refuses to start unless every guard holds, then settles what a stopped daemon left behind.
    pub async fn startup(&self) -> CoordResult<()> {
        self.require_no_interlock()?;
        self.services.require_sidecars()?;
        let status = self.services.status().await?;
        status.require_pr_only().map_err(CoordError::Startup)?;
        self.reviewer_family().await?;
        self.require_review_allowance().await?;

        self.kill_leftover_judges().await?;
        let interrupted = self.state.settle_interrupted_deliveries(self.now()).await?;
        log_interrupted(interrupted);
        self.state.settle_interrupted_checks(self.now()).await?;
        if self.state.draining().await? {
            self.change_mode(Mode::Draining)?;
        }
        Ok(())
    }

    pub(super) async fn kill_leftover_judges(&self) -> CoordResult<()> {
        for (job, process) in self.state.open_judges().await? {
            if let Some(process) = process {
                self.judge.kill_leftover(process).await?;
            }
            self.state.release_job(job, self.now()).await?;
        }
        self.active_judge.send_replace(None);
        Ok(())
    }

    fn require_no_interlock(&self) -> CoordResult<()> {
        if !self.has_interlock() {
            return Ok(());
        }
        refuse(format!(
            "{} exists after an emergency stop; reconcile it, then run `foreman-coordinatord reset-emergency-stop`",
            self.config.interlock().display()
        ))
    }

    pub(super) async fn reviewer_family(&self) -> CoordResult<HarnessKind> {
        let explained = self.services.repo_config(&self.config.route).await?;
        let row = explained
            .rows
            .iter()
            .find(|row| row.key == "implementer.model" && row.error.is_none());
        let implementer = family(
            "implementer",
            row.map(|row| &row.value).and_then(Value::as_str),
        )?;
        let facts = self.services.reviewer().await?;
        let reviewer = family("reviewer", facts.model.as_deref())?;
        if implementer == reviewer {
            return refuse(format!(
                "implementer and reviewer both use {} models",
                reviewer.as_str()
            ));
        }
        Ok(reviewer)
    }

    async fn require_review_allowance(&self) -> CoordResult<()> {
        let max = self.config.budgets.max_review_rounds;
        let facts = self.services.reviewer().await?;
        let tracks = facts.workflow_panel_tracks;
        match facts.pr_job_allowance {
            Some(allowance) if allowance < tracks => refuse(format!(
                "foreman-reviewerd allows {allowance} jobs per pull request, but its workflow_panel requires {tracks} reviews; raise pr_job_allowance"
            )),
            Some(allowance) if allowance <= max => Ok(()),
            Some(allowance) => refuse(format!(
                "foreman-reviewerd allows {allowance} jobs per pull request, above max_review_rounds {max}"
            )),
            None => refuse("foreman-reviewerd has no pr_job_allowance"),
        }
    }
}
