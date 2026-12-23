mod admission;
mod discussions;
mod history;
mod pending_replies;

use std::path::Path;
use std::time::Duration;

use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt, query_vec};
use foreman_store::{Migration, SchemaProfile, Store, StoreConfig, StoreResult, u64_to_sql};
use tokio::{sync::watch, task::JoinHandle};

pub use crate::model::*;
pub use admission::{
    AdmitOutcome, AdmittedDiscussJob, AdmittedReviewJob, FindingTarget, PRIMARY_REVIEWER,
    ReviewAdmission, ReviewTrackKey,
};
pub use discussions::RoundPublication;
pub(crate) use history::ReviewedJob;
pub use pending_replies::JobWithPendingReplies;

pub const REVIEWERD_MIGRATION_VERSION: i64 = 100;
pub(crate) const DAEMON_RESTARTED: &str = "daemon_restarted";
pub(crate) const DAEMON_RESTARTED_MESSAGE: &str = "reviewer job interrupted by daemon restart";

const INITIAL_SCHEMA: Migration = Migration::from_static(
    REVIEWERD_MIGRATION_VERSION,
    "reviewerd_jobs_and_loops",
    include_str!("../../migrations/0100_jobs_and_loops.sql"),
);

const REVIEW_TRACKS: Migration = Migration::from_static(
    101,
    "reviewerd_review_tracks",
    include_str!("../../migrations/0101_review_tracks.sql"),
);

const JOB_ORIGIN: Migration = Migration::from_static(
    102,
    "reviewerd_job_origin_ownership",
    include_str!("../../migrations/0102_job_origin_ownership.sql"),
);

#[derive(Debug, Clone)]
pub struct ReviewerStore {
    store: Store,
}

pub(crate) struct OrphanedCheck {
    pub repo: String,
    pub job_id: String,
    pub round: u32,
    pub check_run_id: u64,
}

impl ReviewerStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let cfg = StoreConfig {
            extra_migrations: vec![INITIAL_SCHEMA, REVIEW_TRACKS, JOB_ORIGIN],
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
        };
        Ok(Self {
            store: Store::open_with_config(path, cfg)?,
        })
    }

    pub fn spawn_wal_checkpoint_task(
        &self,
        interval: Duration,
        shutdown: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        self.store.spawn_wal_checkpoint_task(interval, shutdown)
    }

    pub async fn shutdown(&self) -> StoreResult<()> {
        self.store.shutdown().await
    }

    /// Transitions any persisted `queued` or `running` jobs left behind by a prior daemon
    /// crash/restart to `failed` (`daemon_restarted`), returning how many rows were recovered.
    pub async fn recover_orphaned_jobs(&self, now_unix: i64) -> StoreResult<usize> {
        self.recover_orphaned_jobs_returning_checks(now_unix)
            .await
            .map(|(count, _)| count)
    }

    pub(crate) async fn recover_orphaned_jobs_returning_checks(
        &self,
        now_unix: i64,
    ) -> StoreResult<(usize, Vec<OrphanedCheck>)> {
        self.store
            .write_tx(move |tx| {
                let recovered = query_vec(
                    tx,
                    "UPDATE review_jobs
                     SET state = ?1, error_code = ?2, error_message = ?3,
                         updated_at = ?4, completed_at = ?4
                     WHERE state IN ('queued', 'running')
                     RETURNING repo, job_id, round, check_run_id",
                    (
                        JobState::Failed.as_str(),
                        DAEMON_RESTARTED,
                        DAEMON_RESTARTED_MESSAGE,
                        now_unix,
                    ),
                    |row| {
                        row.get_opt_u64(3, "check_run_id")?
                            .map(|check_run_id| {
                                Ok(OrphanedCheck {
                                    repo: row.get(0)?,
                                    job_id: row.get(1)?,
                                    round: row.get_u32(2, "round")?,
                                    check_run_id,
                                })
                            })
                            .transpose()
                    },
                )?;
                Ok((recovered.len(), recovered.into_iter().flatten().collect()))
            })
            .await
    }

    pub(crate) async fn record_check_run_id(
        &self,
        job_id: &str,
        id: u64,
        now_unix: i64,
    ) -> StoreResult<bool> {
        let job_id = job_id.to_owned();
        let id = u64_to_sql(id, "check_run_id")?;
        self.store
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE review_jobs SET check_run_id = ?1, updated_at = ?2
                     WHERE job_id = ?3 AND state IN ('queued', 'running')",
                    (id, now_unix, job_id),
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Records that a running discussion posted an approving review. The approval counts once the job
    /// completes.
    pub async fn confirm_closing_approval(
        &self,
        job_id: &str,
        base_sha: &str,
        review_url: &str,
        now_unix: i64,
    ) -> StoreResult<()> {
        let (job_id, base, url) = (
            job_id.to_owned(),
            base_sha.to_ascii_lowercase(),
            review_url.to_owned(),
        );
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_jobs SET review_url = ?1, base_sha = ?2, updated_at = ?3
                     WHERE job_id = ?4 AND kind = 'discuss'",
                    (&url, &base, now_unix, &job_id),
                )?;
                Ok(())
            })
            .await
    }

    /// Transitions a job from `queued` -> `running`; returns `false` if already terminal/running.
    pub async fn mark_job_running(
        &self,
        job_id: &str,
        (head_sha, base_sha, merge_base_sha): (&str, &str, &str),
        updated_at: i64,
    ) -> StoreResult<bool> {
        let (job_id, head, base, mb) = (
            job_id.to_owned(),
            head_sha.to_ascii_lowercase(),
            base_sha.to_ascii_lowercase(),
            merge_base_sha.to_ascii_lowercase(),
        );
        self.store
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE review_jobs SET state = ?1, head_sha = ?2, base_sha = ?3,
                     merge_base_sha = ?4, updated_at = ?5
                     WHERE job_id = ?6 AND state = 'queued'",
                    (
                        JobState::Running.as_str(),
                        &head,
                        &base,
                        &mb,
                        updated_at,
                        &job_id,
                    ),
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Transitions a non-terminal (`queued` or `running`) job to a terminal state. Returns
    /// `false` if the job was already terminal, preventing overwritten verdicts/cancel states. Keeps
    /// the payload, review URL and check run ID that the job recorded earlier when the update has none.
    pub async fn complete_job(&self, u: JobCompletionUpdate) -> StoreResult<bool> {
        let check_run = opt_u64_to_sql(u.check_run_id, "check_run_id")?;
        self.store
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE review_jobs
                     SET state = ?1, verdict = ?2, summary = ?3,
                         review_url = COALESCE(?4, review_url),
                         check_run_id = COALESCE(?5, check_run_id), error_code = ?6, error_message = ?7,
                         payload_json = COALESCE(?8, payload_json), updated_at = ?9, completed_at = ?10
                     WHERE job_id = ?11 AND state IN ('queued', 'running')",
                    (
                        u.state.as_str(),
                        u.verdict.map(ReviewVerdict::as_str),
                        &u.summary,
                        &u.review_url,
                        check_run,
                        &u.error_code,
                        &u.error_message,
                        &u.payload_json,
                        u.updated_at,
                        u.completed_at,
                        &u.job_id,
                    ),
                )?;
                Ok(changed > 0)
            })
            .await
    }

    pub async fn get_job(&self, job_id: &str) -> StoreResult<Option<ReviewJobRecord>> {
        let id = job_id.to_owned();
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT job_id, loop_id, repo, pr_number, kind, scope, round, state,
                            head_sha, base_sha, base_ref_name, merge_base_sha, verdict, summary,
                            review_url, check_run_id, error_code, error_message, payload_json,
                            created_at, updated_at, completed_at, reviewer_id,
                            origin_issue, origin_attempt_id, origin_account
                     FROM review_jobs WHERE job_id = ?1",
                    (&id,),
                    |row| {
                        Ok(ReviewJobRecord {
                            job_id: row.get(0)?,
                            loop_id: row.get(1)?,
                            repo: row.get(2)?,
                            pr_number: row.get_u64(3, "pr_number")?,
                            kind: row.get_enum(4)?,
                            scope: row.get_enum(5)?,
                            round: row.get_u32(6, "round")?,
                            state: row.get_enum(7)?,
                            head_sha: row.get(8)?,
                            base_sha: row.get(9)?,
                            base_ref_name: row.get(10)?,
                            merge_base_sha: row.get(11)?,
                            verdict: row.get_opt_enum(12)?,
                            summary: row.get(13)?,
                            review_url: row.get(14)?,
                            check_run_id: row.get_opt_u64(15, "check_run_id")?,
                            error_code: row.get(16)?,
                            error_message: row.get(17)?,
                            payload_json: row.get(18)?,
                            created_at: row.get(19)?,
                            updated_at: row.get(20)?,
                            completed_at: row.get(21)?,
                            reviewer_id: row.get(22)?,
                            origin: admission::origin_from_row(row, 23)?,
                        })
                    },
                )
            })
            .await
    }

    /// Records a round before its review is posted, so that an interrupted publication cannot lose
    /// findings that the author may have seen. [`Self::confirm_round`] or [`Self::discard_round`]
    /// follows.
    pub async fn insert_round(&self, r: ReviewRoundRecord) -> StoreResult<()> {
        let findings_json = serde_json::to_string(&r.findings)?;
        let (head, base, mb) = (
            r.head_sha.to_ascii_lowercase(),
            r.base_sha.to_ascii_lowercase(),
            r.merge_base_sha.to_ascii_lowercase(),
        );
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO review_rounds (
                         loop_id, round, job_id, head_sha, base_sha, base_ref_name,
                         merge_base_sha, verdict, findings_json, review_url, session_id, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    (
                        &r.loop_id,
                        i64::from(r.round),
                        &r.job_id,
                        &head,
                        &base,
                        &r.base_ref_name,
                        &mb,
                        r.verdict.as_str(),
                        &findings_json,
                        &r.review_url,
                        &r.session_id,
                        r.created_at,
                    ),
                )?;
                Ok(())
            })
            .await
    }

    /// Forgets a round whose review GitHub refused.
    pub async fn discard_round(&self, loop_id: &str, round: u32) -> StoreResult<()> {
        let lid = loop_id.to_owned();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "DELETE FROM review_rounds WHERE loop_id = ?1 AND round = ?2",
                    (&lid, i64::from(round)),
                )?;
                Ok(())
            })
            .await
    }

    pub async fn upsert_performance_decision(
        &self,
        d: StoredPerformanceDecision,
    ) -> StoreResult<()> {
        let pr = u64_to_sql(d.pr_number, "pr_number")?;
        let repo_key = d.repo.to_ascii_lowercase();
        let head = d.head_sha.to_ascii_lowercase();
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO performance_decisions (
                         repo, pr_number, head_sha, declaration_identity, block_digest,
                         verdict, issues_json, decided_at, recorded_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(repo, pr_number, head_sha, declaration_identity, block_digest)
                     DO UPDATE SET verdict = excluded.verdict, issues_json = excluded.issues_json,
                         decided_at = excluded.decided_at, recorded_at = excluded.recorded_at",
                    (
                        &repo_key,
                        pr,
                        &head,
                        &d.declaration_identity,
                        &d.block_digest,
                        d.verdict.as_str(),
                        &d.issues_json,
                        d.decided_at,
                        d.recorded_at,
                    ),
                )?;
                Ok(())
            })
            .await
    }

    pub async fn get_performance_decision(
        &self,
        (repo, pr_number): (&str, u64),
        head_sha: &str,
        (declaration_identity, block_digest): (&str, &str),
    ) -> StoreResult<Option<StoredPerformanceDecision>> {
        let (repo_key, pr, head, decl, digest) = (
            repo.to_ascii_lowercase(),
            u64_to_sql(pr_number, "pr_number")?,
            head_sha.to_ascii_lowercase(),
            declaration_identity.to_owned(),
            block_digest.to_owned(),
        );
        self.store
            .read(move |conn| {
                query_opt(
                    conn,
                    "SELECT repo, pr_number, head_sha, declaration_identity, block_digest,
                            verdict, issues_json, decided_at, recorded_at
                     FROM performance_decisions
                     WHERE repo = ?1 AND pr_number = ?2 AND head_sha = ?3
                       AND declaration_identity = ?4 AND block_digest = ?5",
                    (&repo_key, pr, &head, &decl, &digest),
                    |row| {
                        Ok(StoredPerformanceDecision {
                            repo: row.get(0)?,
                            pr_number: row.get_u64(1, "pr_number")?,
                            head_sha: row.get(2)?,
                            declaration_identity: row.get(3)?,
                            block_digest: row.get(4)?,
                            verdict: row.get_enum(5)?,
                            issues_json: row.get(6)?,
                            decided_at: row.get(7)?,
                            recorded_at: row.get(8)?,
                        })
                    },
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upgrading_a_live_review_keeps_primary_exclusivity_and_allows_other_tracks() {
        assert_eq!(
            INITIAL_SCHEMA.checksum(),
            "07f4744b5c22d2f0a5c75efffdeec4044aeb5fd1185c251b39dad808061e5f69"
        );
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("reviewer.db");
        let old = Store::open_with_config(
            &db,
            StoreConfig {
                extra_migrations: vec![INITIAL_SCHEMA],
                ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
            },
        )
        .unwrap();
        old.write_tx(|tx| {
            tx.execute_batch(
                "INSERT INTO review_loops VALUES ('legacy-loop', 'acme/test', 1, 'main', 1, 1);
                 INSERT INTO review_jobs (
                    job_id, loop_id, repo, pr_number, kind, scope, round, state, head_sha,
                    base_sha, base_ref_name, merge_base_sha, created_at, updated_at
                 ) VALUES ('legacy-job', 'legacy-loop', 'acme/test', 1, 'review', 'full', 1,
                    'running', 'head', 'base', 'main', 'base', 1, 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
        old.shutdown().await.unwrap();

        let store = ReviewerStore::open(&db).unwrap();
        let primary = ReviewTrackKey::primary("Acme/Test", 1);
        let secondary = ReviewTrackKey {
            reviewer_id: "secondary",
            ..primary
        };
        let request = |track, loop_id| ReviewAdmission {
            track,
            scope: ReviewScope::Full,
            loop_id,
            head_sha: "head",
            base_sha: "base",
            base_ref_name: "main",
            max_rounds: 3,
            now: 2,
            origin: None,
        };
        let outcome = store
            .admit_review_job(request(primary, None))
            .await
            .unwrap();
        assert!(
            matches!(outcome, AdmitOutcome::ActiveJobExists { existing_job_id } if existing_job_id == "legacy-job")
        );
        let wrong_loop = store
            .admit_review_job(request(secondary, Some("legacy-loop")))
            .await
            .unwrap();
        assert!(matches!(wrong_loop, AdmitOutcome::LoopWrongPr));
        let admitted = store
            .admit_review_job(request(secondary, None))
            .await
            .unwrap();
        let AdmitOutcome::Admitted(other) = admitted else {
            panic!("{admitted:?}")
        };
        assert_ne!(other.loop_id, "legacy-loop");
        let duplicate = store
            .admit_review_job(request(secondary, None))
            .await
            .unwrap();
        assert!(
            matches!(duplicate, AdmitOutcome::ActiveJobExists { existing_job_id } if existing_job_id == other.job_id)
        );
        assert_eq!(
            store.get_job("legacy-job").await.unwrap().unwrap().state,
            JobState::Running
        );
        store.shutdown().await.unwrap();
    }
}
