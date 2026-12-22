use std::collections::HashMap;
use std::fmt::Display;

use foreman_git::RepoSlug;
use foreman_protocol::{LaneState, PressureLevel, RepoQuotaParams, RepoQuotaView};
use foreman_store::{RepoQuotaRecord, format_rfc3339_utc};

use super::ResourceGovernor;
use crate::error::{ForemandError, ForemandResult};

impl ResourceGovernor {
    /// Global admission mutex serializing cross-repo lane cap checks and reservations.
    ///
    /// Lock hierarchy: `governor.admission_lock` -> `repo_admission_locks` -> `attempt_locks` -> `active_lanes`.
    pub async fn lock_admission(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.admission_lock.lock().await
    }

    fn retry_at_pressure(&self) -> i64 {
        let backoff = i64::try_from(self.config.pressure_poll_interval_secs.max(1)).unwrap_or(5);
        self.clock.now_unix().saturating_add(backoff)
    }

    /// Enforces host pressure and global and repository caps for the entire requested batch.
    pub async fn check_launch_admission(
        &self,
        repo: &str,
        requested_count: usize,
    ) -> ForemandResult<()> {
        let level = self.pressure_level();
        if level != PressureLevel::Normal {
            return Err(ForemandError::ConcurrencyLimit {
                message: format!(
                    "host pressure is {}: pausing new lane launches",
                    level.as_str()
                ),
                retry_at: Some(self.retry_at_pressure()),
            });
        }
        self.check_lane_capacity(repo, None, Some(requested_count), requested_count)
            .await
    }

    /// Critical pressure holds every resume. Warn allows only parked-armed lanes to resume,
    /// subject to the coding cap.
    pub async fn check_resume_admission(
        &self,
        repo: &str,
        attempt_id: &str,
        previous_state: LaneState,
    ) -> ForemandResult<()> {
        let level = self.pressure_level();
        if level == PressureLevel::Critical
            || (level == PressureLevel::Warn && previous_state != LaneState::ParkedArmed)
        {
            return Err(ForemandError::ConcurrencyLimit {
                message: format!("host pressure is {}: holding lane resumes", level.as_str()),
                retry_at: Some(self.retry_at_pressure()),
            });
        }

        let additional_active = (previous_state == LaneState::Exited).then_some(1);
        self.check_lane_capacity(repo, Some(attempt_id), additional_active, 1)
            .await
    }

    async fn check_lane_capacity(
        &self,
        repo: &str,
        replacing: Option<&str>,
        additional_active: Option<usize>,
        additional_coding: usize,
    ) -> ForemandResult<()> {
        let mut active = self.store.list_active_lanes(None).await?;
        if let Some(attempt_id) = replacing {
            active.retain(|lane| lane.attempt_id != attempt_id);
        }
        if let Some(additional) = additional_active {
            self.check_lane_limit(
                "global max_lanes limit",
                active.len(),
                additional,
                self.config.max_lanes,
            )?;
        }

        let coding = active
            .iter()
            .filter(|lane| is_coding_lane_state(lane.state))
            .count();
        self.check_lane_limit(
            "global max_active_coding limit",
            coding,
            additional_coding,
            self.config.max_active_coding,
        )?;

        let repo = repo.trim().to_ascii_lowercase();
        if let Some(additional) = additional_active
            && let Some(quota) = self.store.get_repo_quota(&repo).await?
            && let Some(max_lanes) = quota.max_lanes
        {
            let repo_active = active
                .iter()
                .filter(|lane| lane.repo.eq_ignore_ascii_case(&repo))
                .count();
            self.check_lane_limit(
                format_args!("repo {repo} max_lanes quota"),
                repo_active,
                additional,
                max_lanes,
            )?;
        }
        Ok(())
    }

    fn check_lane_limit(
        &self,
        limit_name: impl Display,
        active: usize,
        additional: usize,
        limit: u32,
    ) -> ForemandResult<()> {
        if active.saturating_add(additional) > limit as usize {
            return Err(ForemandError::ConcurrencyLimit {
                message: format!("{limit_name} reached ({active}+{additional} > {limit})"),
                retry_at: Some(self.retry_at_pressure()),
            });
        }
        Ok(())
    }

    /// Ranks candidate repositories in weighted fair-share order (lowest `active_coding / weight`
    /// first, breaking ties lexicographically by canonical repo name).
    pub async fn rank_repos_by_fairness(&self, repos: &[String]) -> ForemandResult<Vec<String>> {
        let active = self.store.list_active_lanes(None).await?;
        let quotas = self.store.list_repo_quotas().await?;
        let weight_by_repo: HashMap<String, u32> = quotas
            .into_iter()
            .map(|q| (q.repo.to_ascii_lowercase(), q.weight.max(1)))
            .collect();
        let mut coding_by_repo: HashMap<String, u64> = HashMap::new();
        for lane in active {
            if is_coding_lane_state(lane.state) {
                *coding_by_repo
                    .entry(lane.repo.to_ascii_lowercase())
                    .or_insert(0) += 1;
            }
        }

        let mut ranked: Vec<String> = repos
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .collect();
        ranked.sort_by(|a, b| {
            let act_a = coding_by_repo.get(a).copied().unwrap_or(0);
            let act_b = coding_by_repo.get(b).copied().unwrap_or(0);
            let w_a = u64::from(weight_by_repo.get(a).copied().unwrap_or(1));
            let w_b = u64::from(weight_by_repo.get(b).copied().unwrap_or(1));
            (act_a.saturating_mul(w_b))
                .cmp(&act_b.saturating_mul(w_a))
                .then_with(|| a.cmp(b))
        });
        Ok(ranked)
    }

    /// Persists a per-repository quota row (`max_lanes`, `max_builds`, `weight >= 1`).
    pub async fn set_repo_quota(&self, params: RepoQuotaParams) -> ForemandResult<RepoQuotaView> {
        let repo = RepoSlug::parse(&params.repo)?
            .canonical()
            .as_str()
            .to_owned();
        if self.store.get_repo(&repo).await?.is_none() {
            return Err(ForemandError::NotFound {
                entity: "repo",
                key: repo,
            });
        }
        let weight = params.weight.unwrap_or(1);
        if weight == 0 {
            return Err(ForemandError::InvalidParams(
                "weight must be >= 1".to_owned(),
            ));
        }
        let updated_at = format_rfc3339_utc(self.clock.now_unix());
        let rec = RepoQuotaRecord {
            repo,
            max_lanes: params.max_lanes,
            max_builds: params.max_builds,
            weight,
            updated_at,
        };
        let view = rec.to_view();
        self.store.upsert_repo_quota(rec).await?;
        Ok(view)
    }

    /// Lists all configured per-repository quotas.
    pub async fn list_repo_quotas(&self) -> ForemandResult<Vec<RepoQuotaView>> {
        let rows = self.store.list_repo_quotas().await?;
        Ok(rows.iter().map(RepoQuotaRecord::to_view).collect())
    }
}

/// Returns `true` for live coding lane states (`Starting | Running | Resuming`),
/// excluding `ParkedArmed` (which counts toward `max_lanes` but not `max_active_coding`).
pub const fn is_coding_lane_state(state: LaneState) -> bool {
    state.is_live()
}
