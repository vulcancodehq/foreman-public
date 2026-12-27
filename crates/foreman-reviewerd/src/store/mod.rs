mod admission;
mod discussions;
mod history;
mod panel;
mod pending_replies;
mod telemetry;
mod triage;

use std::path::Path;
use std::time::Duration;

use foreman_protocol::observability::CaptureStatus;
use foreman_store::sql::{RowExt, opt_u64_to_sql, query_opt, query_vec};
use foreman_store::{Migration, SchemaProfile, Store, StoreConfig, StoreResult, u64_to_sql};
use rusqlite::params;
use tokio::{sync::watch, task::JoinHandle};

pub use crate::model::*;
pub use admission::{
    AdmitOutcome, AdmittedDiscussJob, AdmittedReviewJob, FindingTarget, PRIMARY_REVIEWER,
    ReviewAdmission, ReviewTrackKey,
};
pub use discussions::RoundPublication;
pub(crate) use history::ReviewedJob;
pub use panel::PanelHeadRecord;
pub use pending_replies::JobWithPendingReplies;
pub use telemetry::{JobFilter, JobPosition};
pub use triage::ShadowTriageRecord;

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

const JOB_OBSERVABILITY: Migration = Migration::from_static(
    103,
    "reviewerd_job_observability",
    include_str!("../../migrations/0103_review_job_observability.sql"),
);

const SHADOW_TRIAGE: Migration = Migration::from_static(
    104,
    "reviewerd_shadow_triage",
    include_str!("../../migrations/0104_shadow_triage.sql"),
);

const PANEL_AUTHORITY: Migration = Migration::from_static(
    105,
    "reviewerd_panel_authority",
    include_str!("../../migrations/0105_panel_authority.sql"),
);

#[derive(Debug, Clone)]
pub struct ReviewerStore {
    store: Store,
    pr_job_allowance: Option<u32>,
    pr_track_job_allowance: Option<u32>,
}

impl ReviewerStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let cfg = StoreConfig {
            extra_migrations: vec![
                INITIAL_SCHEMA,
                REVIEW_TRACKS,
                JOB_ORIGIN,
                JOB_OBSERVABILITY,
                SHADOW_TRIAGE,
                PANEL_AUTHORITY,
            ],
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
        };
        Ok(Self {
            store: Store::open_with_config(path, cfg)?,
            pr_job_allowance: None,
            pr_track_job_allowance: None,
        })
    }

    /// Caps the reviews and discussions together that one pull request may ever start, over every
    /// loop and reviewer. `None` leaves only the limits of each loop.
    #[must_use]
    pub fn with_pr_job_allowance(mut self, allowance: Option<u32>) -> Self {
        self.pr_job_allowance = allowance;
        self
    }

    /// Caps the reviews and discussions that each reviewer may ever start on one pull request.
    #[must_use]
    pub fn with_pr_track_job_allowance(mut self, allowance: Option<u32>) -> Self {
        self.pr_track_job_allowance = allowance;
        self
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
    /// Transcripts that were still open, even of settled jobs, become `interrupted`.
    pub async fn recover_orphaned_jobs(&self, now_unix: i64) -> StoreResult<usize> {
        self.recover_orphaned_jobs_returning_ids(now_unix)
            .await
            .map(|orphans| orphans.len())
    }

    pub(crate) async fn recover_orphaned_jobs_returning_ids(
        &self,
        now_unix: i64,
    ) -> StoreResult<Vec<String>> {
        self.store
            .write_tx(move |tx| {
                let recovered: Vec<(String, String, i64, String)> = query_vec(
                    tx,
                    "UPDATE review_jobs
                     SET state = ?1, error_code = ?2, error_message = ?3,
                         updated_at = ?4, completed_at = ?4, completed_at_ms = ?4 * 1000
                     WHERE state IN ('queued', 'running')
                     RETURNING job_id, repo, pr_number, head_sha",
                    (
                        JobState::Failed.as_str(),
                        DAEMON_RESTARTED,
                        DAEMON_RESTARTED_MESSAGE,
                        now_unix,
                    ),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                for (_, repo, pr, head) in &recovered {
                    panel::recompute_head(tx, (repo, *pr, head), now_unix)?;
                }
                tx.execute(
                    "UPDATE review_jobs SET capture_status = ?1 WHERE capture_status = ?2",
                    (
                        CaptureStatus::Interrupted.as_str(),
                        CaptureStatus::Active.as_str(),
                    ),
                )?;
                Ok(recovered.into_iter().map(|(job_id, ..)| job_id).collect())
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
                     WHERE job_id = ?3",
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
    /// The panels of the job's head change with it.
    pub async fn complete_job(&self, u: JobCompletionUpdate) -> StoreResult<bool> {
        let check_run = opt_u64_to_sql(u.check_run_id, "check_run_id")?;
        let duration_ms = opt_u64_to_sql(u.timing.duration_ms, "duration_ms")?;
        let phases_json = u
            .timing
            .phases
            .map(|phases| serde_json::to_string(&phases))
            .transpose()?;
        self.store
            .write_tx(move |tx| {
                let ended: Option<(String, i64, String)> = query_opt(
                    tx,
                    "UPDATE review_jobs
                     SET state = ?1, verdict = ?2, summary = ?3,
                         review_url = COALESCE(?4, review_url),
                         check_run_id = COALESCE(?5, check_run_id), error_code = ?6, error_message = ?7,
                         payload_json = COALESCE(?8, payload_json), updated_at = ?9, completed_at = ?10,
                         completed_at_ms = ?12, duration_ms = ?13, phases_json = ?14,
                         current_phase = CASE WHEN ?1 = 'completed' THEN NULL ELSE current_phase END
                     WHERE job_id = ?11 AND state IN ('queued', 'running')
                     RETURNING repo, pr_number, head_sha",
                    params![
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
                        u.timing.completed_at_ms,
                        duration_ms,
                        &phases_json,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                let Some((repo, pr, head)) = ended else {
                    return Ok(false);
                };
                panel::recompute_head(tx, (&repo, pr, &head), u.updated_at)?;
                Ok(true)
            })
            .await
    }

    /// The state of the reviewer's newest job for this head, including one that recorded no round.
    pub async fn latest_job_state_for_head(
        &self,
        track: ReviewTrackKey<'_>,
        head_sha: &str,
    ) -> StoreResult<Option<JobState>> {
        let (track, head) = (track.db()?, head_sha.to_ascii_lowercase());
        self.store
            .read(move |conn| {
                let (repo, pr, reviewer) = track.params();
                query_opt(
                    conn,
                    "SELECT state FROM review_jobs
                     WHERE repo = ?1 AND pr_number = ?2 AND reviewer_id = ?3 AND head_sha = ?4
                     ORDER BY rowid DESC LIMIT 1",
                    (repo, pr, reviewer, &head),
                    |row| row.get_enum(0),
                )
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
            facts: AdmissionFacts::default(),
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

    async fn open_before_telemetry(db: &Path, rows: &'static str) {
        let old = Store::open_with_config(
            db,
            StoreConfig {
                extra_migrations: vec![INITIAL_SCHEMA, REVIEW_TRACKS, JOB_ORIGIN],
                ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
            },
        )
        .unwrap();
        old.write_tx(move |tx| Ok(tx.execute_batch(rows)?))
            .await
            .unwrap();
        old.shutdown().await.unwrap();
    }

    const LEGACY_JOBS: &str = "\
        INSERT INTO review_loops (loop_id, repo, pr_number, base_ref_name, created_at, updated_at)
        VALUES ('l', 'acme/test', 1, 'main', 1, 1);
        INSERT INTO review_jobs (
            job_id, loop_id, repo, pr_number, kind, scope, round, state, head_sha, base_sha,
            base_ref_name, merge_base_sha, created_at, updated_at, payload_json, origin_issue,
            origin_attempt_id, origin_account
        ) VALUES
            ('legacy-a', 'l', 'acme/test', 1, 'review', 'full', 1, 'completed', 'h', 'b', 'main',
             'b', 5, 5, '[{\"id\":\"1.1\",\"severity\":\"blocking\",\"path\":null,\"line\":null,
             \"title\":\"t\",\"body\":\"b\"}]', 7, '00000000-0000-0000-0000-000000000007', 'primary'),
            ('legacy-b', 'l', 'acme/test', 1, 'review', 'full', 2, 'running', 'h', 'b', 'main',
             'b', 5, 5, NULL, NULL, NULL, NULL);";

    fn admission(repo: &'static str, admitted_at_ms: i64) -> ReviewAdmission<'static> {
        ReviewAdmission {
            track: ReviewTrackKey::primary(repo, 1),
            scope: ReviewScope::Full,
            loop_id: None,
            head_sha: "head",
            base_sha: "base",
            base_ref_name: "main",
            max_rounds: 3,
            now: admitted_at_ms / 1000,
            origin: None,
            facts: AdmissionFacts {
                admitted_at_ms: Some(admitted_at_ms),
                ..AdmissionFacts::default()
            },
        }
    }

    async fn admit(store: &ReviewerStore, repo: &'static str, admitted_at_ms: i64) -> String {
        let admitted = store.admit_review_job(admission(repo, admitted_at_ms));
        match admitted.await.unwrap() {
            AdmitOutcome::Admitted(job) => job.job_id,
            refused => panic!("{refused:?}"),
        }
    }

    #[tokio::test]
    async fn legacy_jobs_keep_unknown_values_and_their_place_in_the_listing() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("reviewer.db");
        open_before_telemetry(&db, LEGACY_JOBS).await;
        let store = ReviewerStore::open(&db).unwrap();
        let newer = admit(&store, "acme/newer", 5_001).await;
        let older = admit(&store, "acme/older", 4_999).await;

        let mut listed = Vec::new();
        let mut after = None;
        loop {
            let filter = JobFilter::default();
            let page = store.list_jobs(filter, 9_000, after, 1).await.unwrap();
            let Some(job) = page.into_iter().next() else {
                break;
            };
            after = Some(JobPosition {
                order_ts_ms: job.order_ts_ms,
                job_id: job.job_id.clone(),
            });
            listed.push(job);
        }
        let ids: Vec<_> = listed.iter().map(|job| job.job_id.as_str()).collect();
        assert_eq!(ids, [&newer, "legacy-b", "legacy-a", &older]);
        let legacy = &listed[2];
        assert_eq!(legacy.order_ts_ms, 5_000);
        assert_eq!(legacy.capture_status, CaptureStatus::Unavailable);
        assert_eq!(legacy.origin_issue, Some(7));
        assert_eq!(legacy.findings_by_severity.unwrap().high, 1);
        assert_eq!(
            (legacy.admitted_at_ms, legacy.duration_ms, legacy.phases_ms),
            (None, None, None)
        );
        assert_eq!(
            (
                legacy.harness,
                legacy.transcript_bytes,
                legacy.bytes_dropped
            ),
            (None, None, None)
        );
        assert_eq!(listed[1].findings_by_severity, None);
        let of_issue = JobFilter {
            issue: Some(7),
            ..JobFilter::default()
        };
        let found = store.list_jobs(of_issue, 9_000, None, 9).await.unwrap();
        assert_eq!(found.len(), 1);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_restart_interrupts_open_transcripts_and_leaves_settled_jobs_as_they_were() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("reviewer.db");
        open_before_telemetry(&db, LEGACY_JOBS).await;
        let store = ReviewerStore::open(&db).unwrap();
        let queued = admit(&store, "acme/queued", 6_000).await;
        let running = admit(&store, "acme/running", 6_000).await;
        let shas = ("head", "base", "base");
        store.mark_job_running(&running, shas, 6).await.unwrap();
        store.record_check_run_id(&running, 77, 6).await.unwrap();
        let settled = admit(&store, "acme/settled", 6_000).await;
        let update = JobCompletionUpdate {
            job_id: settled.clone(),
            state: JobState::Completed,
            verdict: Some(ReviewVerdict::Approve),
            summary: None,
            review_url: None,
            check_run_id: None,
            error_code: None,
            error_message: None,
            payload_json: None,
            updated_at: 7,
            completed_at: Some(7),
            timing: JobTiming {
                duration_ms: Some(900),
                ..JobTiming::default()
            },
        };
        store.complete_job(update).await.unwrap();

        let mut recovered = store.recover_orphaned_jobs_returning_ids(8).await.unwrap();
        recovered.sort();
        let mut orphans = [queued.clone(), running.clone(), "legacy-b".to_owned()];
        orphans.sort();
        assert_eq!(recovered, orphans);
        let kept = store.get_job(&running).await.unwrap().unwrap();
        assert_eq!(kept.check_run_id, Some(77));
        let jobs = store.list_jobs(JobFilter::default(), 9_000, None, 9).await;
        let jobs = jobs.unwrap();
        let job = |id: &str| jobs.iter().find(|job| job.job_id == id).unwrap();
        for (id, state, error, capture, duration) in [
            (
                queued.as_str(),
                "failed",
                Some(DAEMON_RESTARTED),
                CaptureStatus::Interrupted,
                None,
            ),
            (
                &running,
                "failed",
                Some(DAEMON_RESTARTED),
                CaptureStatus::Interrupted,
                None,
            ),
            (
                "legacy-b",
                "failed",
                Some(DAEMON_RESTARTED),
                CaptureStatus::Unavailable,
                None,
            ),
            (
                &settled,
                "completed",
                None,
                CaptureStatus::Interrupted,
                Some(900),
            ),
            (
                "legacy-a",
                "completed",
                None,
                CaptureStatus::Unavailable,
                None,
            ),
        ] {
            let job = job(id);
            assert_eq!(
                (job.state.as_str(), job.error_code.as_deref()),
                (state, error)
            );
            assert_eq!(
                (job.capture_status, job.duration_ms),
                (capture, duration),
                "{id}"
            );
        }
        assert_eq!(job(&settled).verdict.as_deref(), Some("approve"));
        store.shutdown().await.unwrap();
    }
}
