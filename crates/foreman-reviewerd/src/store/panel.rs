use std::collections::BTreeMap;

use foreman_store::sql::{RowExt, query_opt, query_vec};
use foreman_store::{StoreResult, u64_to_sql};
use rusqlite::types::Value;
use rusqlite::{Connection, Row, ToSql, params, params_from_iter};

use super::{
    JobPayload, JobState, PRIMARY_REVIEWER, PerformanceRecord, ReviewFinding, ReviewVerdict,
    ReviewerStore,
};
use crate::panel_authority::{
    AggregateDecision, AggregatePanelState, PanelHeadAnchor, PanelPolicySnapshot, TrackHeadStatus,
    evaluate_panel,
};
use crate::split::ReviewStrategy;

const COLUMNS: &str = "repo, pr_number, head_sha, merge_base_sha, policy_rev, required_tracks_json,
     check_run_id, aggregate_state, published_state, published_at, created_at, updated_at,
     mode_policy_json, evidence_after, state_rev";
const AT_ANCHOR: &str = "repo = ?1 AND pr_number = ?2 AND head_sha = ?3 AND merge_base_sha = ?4";

/// The panel that one comparison of a PR requires, and what its `Pair review` check says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelHeadRecord {
    pub anchor: PanelHeadAnchor,
    pub policy: PanelPolicySnapshot,
    pub check_run_id: Option<u64>,
    pub aggregate_state: AggregatePanelState,
    /// Rises with every change of the policy or the aggregate state.
    pub state_rev: u64,
    /// Set once a publication of the current state and policy was recorded.
    pub published_state: Option<AggregatePanelState>,
    pub published_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Jobs up to this `rowid` ended before the policy last changed, so they say nothing about it.
    evidence_after: i64,
}

struct AnchorInDb {
    repo: String,
    pr_number: i64,
    head: String,
    merge_base: String,
}

impl AnchorInDb {
    fn new(anchor: &PanelHeadAnchor) -> StoreResult<Self> {
        Ok(Self {
            repo: anchor.repo.to_ascii_lowercase(),
            pr_number: u64_to_sql(anchor.pr_number, "pr_number")?,
            head: anchor.head_sha.to_ascii_lowercase(),
            merge_base: anchor.merge_base_sha.to_ascii_lowercase(),
        })
    }

    fn load(&self, conn: &Connection) -> StoreResult<Option<PanelHeadRecord>> {
        query_opt(
            conn,
            &format!("SELECT {COLUMNS} FROM review_panel_heads WHERE {AT_ANCHOR}"),
            (&self.repo, self.pr_number, &self.head, &self.merge_base),
            decode_head,
        )
    }

    /// Applies `change`, whose own parameters start at `?5`, and returns the row if it matched.
    fn update(
        &self,
        conn: &Connection,
        (change, condition): (&str, &str),
        values: &[&dyn ToSql],
    ) -> StoreResult<Option<PanelHeadRecord>> {
        let key: [&dyn ToSql; 4] = [&self.repo, &self.pr_number, &self.head, &self.merge_base];
        query_opt(
            conn,
            &format!(
                "UPDATE review_panel_heads SET {change} WHERE {AT_ANCHOR} AND {condition}
                 RETURNING {COLUMNS}"
            ),
            params_from_iter(key.iter().chain(values)),
            decode_head,
        )
    }

    /// A new state forgets the published one, because a publication that is still under way may change
    /// the check after the state has changed back.
    fn recompute(
        &self,
        conn: &Connection,
        now: i64,
    ) -> StoreResult<Option<(PanelHeadRecord, AggregateDecision)>> {
        let Some(record) = self.load(conn)? else {
            return Ok(None);
        };
        let statuses = self.track_statuses(conn, &record)?;
        let decision = evaluate_panel(&record.policy.tracks, &statuses);
        let change = "aggregate_state = ?5, updated_at = ?6, state_rev = state_rev + 1,
             published_state = NULL, published_at = NULL";
        let state = decision.state().as_str();
        let changed = self.update(conn, (change, "aggregate_state != ?5"), &[&state, &now])?;
        Ok(Some((changed.unwrap_or(record), decision)))
    }

    fn track_statuses(
        &self,
        conn: &Connection,
        panel: &PanelHeadRecord,
    ) -> StoreResult<BTreeMap<String, TrackHeadStatus>> {
        let mut statuses = BTreeMap::new();
        for track in &panel.policy.tracks {
            let scope = [
                self.repo.clone().into(),
                self.pr_number.into(),
                track.reviewer_id.clone().into(),
                self.head.clone().into(),
                self.merge_base.clone().into(),
                track.backend.as_str().to_owned().into(),
                track.model.clone().into(),
                track.effort.as_str().to_owned().into(),
                panel.evidence_after.into(),
            ];
            if let Some(job) = newest_job(conn, &scope)? {
                let split_required = !panel.policy.mode.required_concerns.is_empty();
                let status = self.status(conn, &scope, split_required, job)?;
                statuses.insert(track.reviewer_id.clone(), status);
            }
        }
        Ok(statuses)
    }

    /// A discussion that posted no approval leaves the verdict of the review it discussed. Only the
    /// first review of a loop runs split, so a later one inherits that from an earlier one.
    fn status(
        &self,
        conn: &Connection,
        scope: &TrackScope,
        split_required: bool,
        job: DecidingJob,
    ) -> StoreResult<TrackHeadStatus> {
        let failed = TrackHeadStatus::Failed {
            job_id: job.job_id.clone(),
            error_code: job.error_code.clone(),
        };
        if !job.state.is_terminal() {
            return Ok(TrackHeadStatus::Active { job_id: job.job_id });
        }
        if job.state != JobState::Completed || !job.valid {
            return Ok(failed);
        }
        let reviews = valid_reviews(conn, scope, &job)?;
        let approvable = !split_required || reviews.iter().any(|review| review.split);
        let round = job.round;
        let mut deciding = reviews.into_iter();
        let Some(review) = deciding.find(|r| r.round == round && r.same_comparison) else {
            return Ok(failed);
        };
        let (verdict, base_sha) = match job.closing_base_sha {
            Some(base_sha) => (ReviewVerdict::Approve, base_sha),
            None if review.verdict == ReviewVerdict::Approve && review.blocks => return Ok(failed),
            None => (review.verdict, review.base_sha),
        };
        Ok(match verdict {
            ReviewVerdict::Approve if approvable => TrackHeadStatus::Approved {
                round,
                base_sha,
                base_ref_name: review.base_ref_name,
                merge_base_sha: self.merge_base.clone(),
            },
            ReviewVerdict::Approve => failed,
            ReviewVerdict::RequestChanges => TrackHeadStatus::ChangesRequested { round },
            ReviewVerdict::Comment => TrackHeadStatus::CommentOnly { round },
        })
    }
}

/// `?1` to `?9` of both queries below: repository, PR, reviewer, head, merge base, harness, model,
/// effort, and the newest `rowid` that is too old to count.
type TrackScope = [Value; 9];

struct DecidingJob {
    job_id: String,
    state: JobState,
    error_code: Option<String>,
    loop_id: String,
    round: u32,
    /// Set if it is a discussion that posted an approval.
    closing_base_sha: Option<String>,
    /// It ran for exactly this comparison, under the required profile.
    valid: bool,
}

/// A review has no merge base until it runs, so one that never ran counts for every merge base of its
/// head. A job that only its round ties to this comparison is kept, so that it fails the track rather
/// than reveal an older approval.
fn newest_job(conn: &Connection, scope: &TrackScope) -> StoreResult<Option<DecidingJob>> {
    query_opt(
        conn,
        "SELECT j.job_id, j.state, j.error_code, j.loop_id, j.round,
                IIF(j.kind = 'discuss' AND j.review_url IS NOT NULL, j.base_sha, NULL),
                (j.head_sha, j.merge_base_sha) = (?4, ?5)
                    AND (j.harness, j.model, j.effort) IS (?6, ?7, ?8)
         FROM review_jobs j
         LEFT JOIN review_rounds r ON r.loop_id = j.loop_id AND r.round = j.round
         WHERE (j.repo, j.pr_number, j.reviewer_id) = (?1, ?2, ?3) AND j.rowid > ?9
           AND ((j.head_sha = ?4 AND j.merge_base_sha IN (?5, ''))
                OR (r.head_sha, r.merge_base_sha) = (?4, ?5))
         ORDER BY j.rowid DESC LIMIT 1",
        params_from_iter(scope),
        |row| {
            Ok(DecidingJob {
                job_id: row.get(0)?,
                state: row.get_enum(1)?,
                error_code: row.get(2)?,
                loop_id: row.get(3)?,
                round: row.get_u32(4, "round")?,
                closing_base_sha: row.get(5)?,
                valid: row.get_bool(6, "valid")?,
            })
        },
    )
}

struct ValidReview {
    round: u32,
    same_comparison: bool,
    verdict: ReviewVerdict,
    /// A finding asks for changes.
    blocks: bool,
    base_sha: String,
    base_ref_name: String,
    split: bool,
}

/// The completed reviews of the job's loop, up to its round, that count as evidence. Every approval
/// and every inherited split review comes from here. One whose verdict or findings cannot be read is
/// left out.
fn valid_reviews(
    conn: &Connection,
    scope: &TrackScope,
    job: &DecidingJob,
) -> StoreResult<Vec<ValidReview>> {
    let within = [job.loop_id.clone().into(), job.round.into()];
    let reviews = query_vec(
        conn,
        "SELECT s.round, (s.head_sha, s.merge_base_sha) = (?4, ?5), r.verdict, r.findings_json,
                r.base_sha, r.base_ref_name, s.payload_json
         FROM review_jobs s
         JOIN review_rounds r ON (r.job_id, r.loop_id, r.round) = (s.job_id, s.loop_id, s.round)
         WHERE (s.repo, s.pr_number, s.reviewer_id) = (?1, ?2, ?3) AND s.rowid > ?9
           AND s.loop_id = ?10 AND s.round <= ?11 AND s.kind = 'review' AND s.state = 'completed'
           AND (s.harness, s.model, s.effort) = (?6, ?7, ?8)
           AND s.head_sha != '' AND s.merge_base_sha != ''
           AND (r.head_sha, r.merge_base_sha) = (s.head_sha, s.merge_base_sha)",
        params_from_iter(scope.iter().chain(&within)),
        |row| {
            let findings = row.get_json::<Vec<ReviewFinding>>(3);
            let (Ok(verdict), Ok(findings)) = (row.get_enum(2), findings) else {
                return Ok(None);
            };
            let payload = row.get::<_, Option<String>>(6)?;
            let mode = payload.and_then(|json| JobPayload::parse(&json).ok()?.review_mode);
            Ok(Some(ValidReview {
                round: row.get_u32(0, "round")?,
                same_comparison: row.get_bool(1, "same_comparison")?,
                verdict,
                blocks: findings.iter().any(|f| f.severity.requests_changes()),
                base_sha: row.get(4)?,
                base_ref_name: row.get(5)?,
                split: mode.is_some_and(|selection| selection.mode == ReviewStrategy::Split),
            }))
        },
    )?;
    Ok(reviews.into_iter().flatten().collect())
}

fn decode_head(row: &Row<'_>) -> StoreResult<PanelHeadRecord> {
    Ok(PanelHeadRecord {
        anchor: PanelHeadAnchor {
            repo: row.get(0)?,
            pr_number: row.get_u64(1, "pr_number")?,
            head_sha: row.get(2)?,
            merge_base_sha: row.get(3)?,
        },
        policy: PanelPolicySnapshot {
            policy_rev: row.get(4)?,
            tracks: row.get_json(5)?,
            mode: row.get_json(12)?,
        },
        check_run_id: row.get_opt_u64(6, "check_run_id")?,
        aggregate_state: row.get_enum(7)?,
        published_state: row.get_opt_enum(8)?,
        published_at: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        evidence_after: row.get(13)?,
        state_rev: row.get_u64(14, "state_rev")?,
    })
}

/// Brings every panel of a head up to date with its jobs. A caller that ends a job runs it in the same
/// transaction, so no crash can leave a panel behind an outcome that is already stored.
pub(super) fn recompute_head(
    conn: &Connection,
    (repo, pr_number, head): (&str, i64, &str),
    now: i64,
) -> StoreResult<()> {
    let merge_bases = query_vec(
        conn,
        "SELECT merge_base_sha FROM review_panel_heads
         WHERE repo = ?1 AND pr_number = ?2 AND head_sha = ?3",
        (repo, pr_number, head),
        |row| Ok(row.get::<_, String>(0)?),
    )?;
    for merge_base in merge_bases {
        let key = AnchorInDb {
            repo: repo.to_owned(),
            pr_number,
            head: head.to_owned(),
            merge_base,
        };
        key.recompute(conn, now)?;
    }
    Ok(())
}

impl ReviewerStore {
    /// Starts the panel of a comparison, or restarts it when the policy changed. After a restart only
    /// jobs from the PR's oldest active one on count, or only later ones when none is active, and each
    /// must still match the new policy. The check run is kept either way.
    pub async fn upsert_panel_head(
        &self,
        anchor: &PanelHeadAnchor,
        policy: &PanelPolicySnapshot,
        now: i64,
    ) -> StoreResult<PanelHeadRecord> {
        let key = AnchorInDb::new(anchor)?;
        let policy_rev = policy.policy_rev.clone();
        let tracks = serde_json::to_string(&policy.tracks)?;
        let mode = serde_json::to_string(&policy.mode)?;
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO review_panel_heads (
                         repo, pr_number, head_sha, merge_base_sha, policy_rev,
                         required_tracks_json, aggregate_state, created_at, updated_at,
                         mode_policy_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)
                     ON CONFLICT (repo, pr_number, head_sha, merge_base_sha) DO UPDATE SET
                         policy_rev = excluded.policy_rev,
                         required_tracks_json = excluded.required_tracks_json,
                         mode_policy_json = excluded.mode_policy_json,
                         evidence_after = COALESCE(
                             (SELECT MIN(rowid) - 1 FROM review_jobs
                              WHERE repo = excluded.repo AND pr_number = excluded.pr_number
                                AND state IN ('queued', 'running')),
                             (SELECT MAX(rowid) FROM review_jobs), 0),
                         aggregate_state = excluded.aggregate_state,
                         state_rev = state_rev + 1,
                         published_state = NULL, published_at = NULL,
                         updated_at = excluded.updated_at
                     WHERE policy_rev != excluded.policy_rev",
                    params![
                        key.repo,
                        key.pr_number,
                        key.head,
                        key.merge_base,
                        policy_rev,
                        tracks,
                        AggregatePanelState::InProgress.as_str(),
                        now,
                        mode,
                    ],
                )?;
                key.load(tx)?
                    .ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into())
            })
            .await
    }

    /// Takes their check run from all comparisons of the head, and none of them counts as published
    /// until its state is written again. It must precede every new run, because GitHub follows only the
    /// newest run of a commit.
    pub async fn clear_head_check_runs(&self, anchor: &PanelHeadAnchor) -> StoreResult<()> {
        let key = AnchorInDb::new(anchor)?;
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_panel_heads
                     SET check_run_id = NULL, published_state = NULL, published_at = NULL
                     WHERE repo = ?1 AND pr_number = ?2 AND head_sha = ?3",
                    (&key.repo, key.pr_number, &key.head),
                )?;
                Ok(())
            })
            .await
    }

    /// Gives the comparison a new check run. Returns `false` and changes nothing when it has no panel,
    /// or when any comparison of the head still owns a run.
    pub async fn own_panel_check_run(
        &self,
        anchor: &PanelHeadAnchor,
        check_run_id: u64,
        now: i64,
    ) -> StoreResult<bool> {
        let key = AnchorInDb::new(anchor)?;
        let id = u64_to_sql(check_run_id, "check_run_id")?;
        self.store
            .write_tx(move |tx| {
                let change = "check_run_id = ?5, updated_at = ?6,
                     published_state = NULL, published_at = NULL";
                let unowned = "NOT EXISTS (
                     SELECT 1 FROM review_panel_heads
                     WHERE repo = ?1 AND pr_number = ?2 AND head_sha = ?3
                       AND check_run_id IS NOT NULL)";
                Ok(key.update(tx, (change, unowned), &[&id, &now])?.is_some())
            })
            .await
    }

    pub async fn load_panel_head(
        &self,
        anchor: &PanelHeadAnchor,
    ) -> StoreResult<Option<PanelHeadRecord>> {
        let key = AnchorInDb::new(anchor)?;
        self.store.read(move |conn| key.load(conn)).await
    }

    /// The panels of every comparison that reviewed this head.
    pub async fn panel_heads_for_head(
        &self,
        repo: &str,
        pr_number: u64,
        head_sha: &str,
    ) -> StoreResult<Vec<PanelHeadRecord>> {
        let (repo, head) = (repo.to_ascii_lowercase(), head_sha.to_ascii_lowercase());
        let pr = u64_to_sql(pr_number, "pr_number")?;
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    &format!(
                        "SELECT {COLUMNS} FROM review_panel_heads
                         WHERE repo = ?1 AND pr_number = ?2 AND head_sha = ?3
                         ORDER BY merge_base_sha"
                    ),
                    (&repo, pr, &head),
                    decode_head,
                )
            })
            .await
    }

    /// The status of every required reviewer with a job for exactly this comparison, judged by the
    /// policy of its panel. Empty when the comparison has no panel.
    pub async fn summarize_panel_tracks(
        &self,
        anchor: &PanelHeadAnchor,
    ) -> StoreResult<BTreeMap<String, TrackHeadStatus>> {
        let key = AnchorInDb::new(anchor)?;
        self.store
            .read(move |conn| match key.load(conn)? {
                Some(panel) => key.track_statuses(conn, &panel),
                None => Ok(BTreeMap::new()),
            })
            .await
    }

    /// The primary track's latest completed review record for this comparison.
    pub async fn panel_performance_record(
        &self,
        anchor: &PanelHeadAnchor,
    ) -> StoreResult<Option<PerformanceRecord>> {
        let key = AnchorInDb::new(anchor)?;
        self.store
            .read(move |conn| {
                let Some(panel) = key.load(conn)? else {
                    return Ok(None);
                };
                let Some(track) = panel
                    .policy
                    .tracks
                    .iter()
                    .find(|track| track.reviewer_id == PRIMARY_REVIEWER)
                else {
                    return Ok(None);
                };
                let scope: TrackScope = [
                    key.repo.clone().into(),
                    key.pr_number.into(),
                    track.reviewer_id.clone().into(),
                    key.head.clone().into(),
                    key.merge_base.clone().into(),
                    track.backend.as_str().to_owned().into(),
                    track.model.clone().into(),
                    track.effort.as_str().to_owned().into(),
                    panel.evidence_after.into(),
                ];
                let payload: Option<String> = query_opt(
                    conn,
                    "SELECT j.payload_json
                     FROM review_jobs j
                     LEFT JOIN review_rounds r ON r.loop_id = j.loop_id AND r.round = j.round
                     WHERE (j.repo, j.pr_number, j.reviewer_id) = (?1, ?2, ?3)
                       AND j.rowid > ?9 AND j.kind = 'review' AND j.state = 'completed'
                       AND (j.harness, j.model, j.effort) = (?6, ?7, ?8)
                       AND ((j.head_sha = ?4 AND j.merge_base_sha IN (?5, ''))
                            OR (r.head_sha, r.merge_base_sha) = (?4, ?5))
                     ORDER BY j.rowid DESC LIMIT 1",
                    params_from_iter(scope),
                    |row| Ok(row.get::<_, Option<String>>(0)?),
                )?
                .flatten();
                Ok(payload
                    .and_then(|json| JobPayload::parse(&json).ok())
                    .and_then(|payload| payload.performance))
            })
            .await
    }

    /// Returns `None` when the comparison has no panel.
    pub async fn recompute_and_persist_panel_state(
        &self,
        anchor: &PanelHeadAnchor,
        now: i64,
    ) -> StoreResult<Option<(PanelHeadRecord, AggregateDecision)>> {
        let key = AnchorInDb::new(anchor)?;
        self.store.write_tx(move |tx| key.recompute(tx, now)).await
    }

    /// Records that check run `check_run_id` shows the state that the caller read. Returns `false` and
    /// records nothing when the policy or the state changed since, even if it changed back, or when
    /// the comparison does not own that run.
    pub async fn mark_panel_published(
        &self,
        anchor: &PanelHeadAnchor,
        (expected_policy_rev, expected_state_rev): (&str, u64),
        (state, check_run_id): (AggregatePanelState, u64),
        now: i64,
    ) -> StoreResult<bool> {
        let key = AnchorInDb::new(anchor)?;
        let policy_rev = expected_policy_rev.to_owned();
        let state_rev = u64_to_sql(expected_state_rev, "state_rev")?;
        let check_run_id = u64_to_sql(check_run_id, "check_run_id")?;
        self.store
            .write_tx(move |tx| {
                let change = "published_state = ?6, published_at = ?8";
                let current = "policy_rev = ?5 AND aggregate_state = ?6 AND state_rev = ?9
                     AND check_run_id = ?7";
                let values: [&dyn ToSql; 5] = [
                    &policy_rev,
                    &state.as_str(),
                    &check_run_id,
                    &now,
                    &state_rev,
                ];
                Ok(key.update(tx, (change, current), &values)?.is_some())
            })
            .await
    }

    /// The panels whose check does not show their current state, longest unchanged first. Only the head
    /// of a PR's newest job that ran counts, so a superseded head is never listed.
    pub async fn list_unreconciled_panel_heads(&self) -> StoreResult<Vec<PanelHeadRecord>> {
        self.store
            .read(|conn| {
                query_vec(
                    conn,
                    &format!(
                        "SELECT {COLUMNS} FROM review_panel_heads p
                         WHERE (published_state IS NULL OR published_state != aggregate_state)
                           AND head_sha = COALESCE(
                               (SELECT j.head_sha FROM review_jobs j
                                WHERE j.repo = p.repo AND j.pr_number = p.pr_number
                                  AND j.merge_base_sha != ''
                                ORDER BY j.rowid DESC LIMIT 1),
                               head_sha)
                         ORDER BY updated_at, repo, pr_number, head_sha, merge_base_sha"
                    ),
                    (),
                    decode_head,
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use foreman_protocol::HarnessKind;
    use foreman_store::{SchemaProfile, Store, StoreConfig};

    use super::*;
    use crate::config::{ReviewMode, ReviewerEffort, ReviewerProfile};
    use crate::store::{
        INITIAL_SCHEMA, JOB_OBSERVABILITY, JOB_ORIGIN, JobCompletionUpdate, JobTiming,
        REVIEW_TRACKS, SHADOW_TRIAGE,
    };

    const SINGLE: &str = r#"{"findings":[],"resolutions":[],"review_mode":{"mode":"single","by":"config","lines":9}}"#;
    const SPLIT: &str = r#"{"findings":[],"resolutions":[],"review_mode":{"mode":"split","by":"config","lines":9}}"#;

    fn anchor(head: &str, merge_base: &str) -> PanelHeadAnchor {
        PanelHeadAnchor {
            repo: "Acme/Test".to_owned(),
            pr_number: 1,
            head_sha: head.to_owned(),
            merge_base_sha: merge_base.to_owned(),
        }
    }

    fn policy_of(
        (backend, model, effort): (HarnessKind, &str, ReviewerEffort),
        (mode, split_min_lines): (ReviewMode, Option<u64>),
    ) -> PanelPolicySnapshot {
        let [primary, second] = ["primary", "second"].map(|id| ReviewerProfile {
            reviewer_id: id.to_owned(),
            backend,
            model: model.to_owned(),
            effort,
        });
        let lines = split_min_lines.and_then(NonZeroU64::new);
        PanelPolicySnapshot::from_profiles(&primary, &[second], mode, lines)
    }

    fn policy(model: &str) -> PanelPolicySnapshot {
        let profile = (HarnessKind::Claude, model, ReviewerEffort::High);
        policy_of(profile, (ReviewMode::Single, None))
    }

    fn open() -> (tempfile::TempDir, ReviewerStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = ReviewerStore::open(temp.path().join("reviewer.db")).unwrap();
        (temp, store)
    }

    async fn run_sql(store: &ReviewerStore, sql: String) {
        let run = store.store.write_tx(move |tx| Ok(tx.execute_batch(&sql)?));
        run.await.unwrap();
    }

    async fn recompute(
        store: &ReviewerStore,
        at: &PanelHeadAnchor,
        now: i64,
    ) -> (PanelHeadRecord, AggregatePanelState) {
        let recomputed = store.recompute_and_persist_panel_state(at, now).await;
        let (record, decision) = recomputed.unwrap().unwrap();
        assert_eq!(record.aggregate_state, decision.state());
        (record, decision.state())
    }

    /// Adds a single-mode job by `claude`, `opus` and `high` of `reviewer`'s only loop on head `h1`, given as `id kind round state merge-base
    /// review-url verdict-of-its-round`, where `-` leaves a value out. It ends the active job.
    async fn add_job(store: &ReviewerStore, reviewer: &str, job: &str) {
        let fields: Vec<_> = job.split_whitespace().collect();
        let [id, kind, round, state, merge_base, url, verdict] = fields[..] else {
            panic!("{job}")
        };
        let sql = format!(
            "UPDATE review_jobs SET state = 'failed'
             WHERE reviewer_id = '{reviewer}' AND state IN ('queued', 'running');
             INSERT OR IGNORE INTO review_loops
                 (loop_id, repo, pr_number, reviewer_id, base_ref_name, created_at, updated_at)
             VALUES ('{reviewer}', 'acme/test', 1, '{reviewer}', 'main', 1, 1);
             INSERT INTO review_jobs
                 (job_id, loop_id, repo, pr_number, reviewer_id, kind, scope, round, state, head_sha,
                  base_sha, base_ref_name, merge_base_sha, review_url, error_code, created_at, updated_at,
                  harness, model, effort, payload_json)
             VALUES ('{id}', '{reviewer}', 'acme/test', 1, '{reviewer}', '{kind}', 'full', {round},
                  '{state}', 'h1', 'base', 'main', REPLACE('{merge_base}', '-', ''),
                  NULLIF('{url}', '-'), 'code', 1, 1, 'claude', 'opus', 'high', '{SINGLE}');
             INSERT INTO review_rounds
                 (loop_id, round, job_id, head_sha, base_sha, base_ref_name, merge_base_sha, verdict,
                  findings_json, created_at)
             SELECT '{reviewer}', {round}, '{id}', 'h1', 'base', 'main', 'mb1', '{verdict}', '[]', 1
             WHERE '{verdict}' != '-';"
        );
        run_sql(store, sql).await;
    }

    async fn add_approvals(store: &ReviewerStore) {
        for reviewer in ["second", "primary"] {
            let job = format!("{reviewer} review 1 completed mb1 - approve");
            add_job(store, reviewer, &job).await;
        }
    }

    async fn primary_status(store: &ReviewerStore, merge_base: &str) -> String {
        use TrackHeadStatus::{Active, Approved, ChangesRequested, CommentOnly, Failed, Missing};
        let at = anchor("H1", merge_base);
        let policy = policy("opus");
        store.upsert_panel_head(&at, &policy, 1).await.unwrap();
        let statuses = store.summarize_panel_tracks(&at).await.unwrap();
        match statuses.get("primary").unwrap_or(&Missing) {
            Missing => "missing".to_owned(),
            Active { job_id } => format!("active {job_id}"),
            Approved {
                round,
                base_sha: base,
                base_ref_name: base_ref,
                merge_base_sha: merge_base,
            } => format!("approved {round} {base} {base_ref} {merge_base}"),
            ChangesRequested { round } => format!("changes {round}"),
            CommentOnly { round } => format!("comment {round}"),
            Failed { job_id, error_code } => {
                format!("failed {job_id} {}", error_code.as_deref().unwrap_or("-"))
            }
        }
    }

    #[tokio::test]
    async fn the_newest_job_of_a_track_decides_its_status() {
        let (_temp, store) = open();
        assert_eq!(primary_status(&store, "mb1").await, "missing");
        for row in "a review  1 failed    -   - -               | failed a code | failed a code
                    b review  2 queued    -   - -               | active b      | active b
                    c review  3 completed mb1 - request_changes | changes 3     | failed b code
                    d discuss 3 running   mb1 - -               | active d      | failed b code
                    e discuss 3 stale     mb1 - -               | failed e code | failed b code
                    f discuss 3 completed mb1 - -               | changes 3     | failed b code
                    g discuss 3 failed    mb1 u -               | failed g code | failed b code
                    h discuss 3 completed mb1 u -      | approved 3 base main mb1 | failed b code
                    i review  4 completed mb1 - comment         | comment 4     | failed b code
                    j review  5 failed    mb1 u approve         | failed j code | failed b code
                    k discuss 5 completed mb1 - -               | failed k code | failed b code
                    l review  6 completed mb1 u -               | failed l code | failed b code
                    m review  7 completed mb1 - approve | approved 7 base main mb1 | failed b code
                    n review  8 cancelled -   - -               | failed n code | failed n code"
            .lines()
        {
            let columns: Vec<_> = row.split('|').map(str::trim).collect();
            add_job(&store, "primary", columns[0]).await;
            assert_eq!(primary_status(&store, "mb1").await, columns[1], "{row}");
            assert_eq!(primary_status(&store, "mb2").await, columns[2], "{row}");
        }
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_approval_counts_only_for_its_own_head_and_merge_base() {
        let (_temp, store) = open();
        let at = anchor("h1", "mb1");
        let unknown = store.recompute_and_persist_panel_state(&at, 1);
        assert_eq!(unknown.await.unwrap(), None);
        add_approvals(&store).await;
        for (head, merge_base, state) in [
            ("h1", "mb1", AggregatePanelState::Approved),
            ("H1", "MB1", AggregatePanelState::Approved),
            ("h2", "mb1", AggregatePanelState::InProgress),
            ("h1", "mb2", AggregatePanelState::InProgress),
            ("h1", "", AggregatePanelState::InProgress),
        ] {
            let at = anchor(head, merge_base);
            store
                .upsert_panel_head(&at, &policy("opus"), 5)
                .await
                .unwrap();
            let (record, recomputed) = recompute(&store, &at, 6).await;
            assert_eq!(recomputed, state, "{head} {merge_base}");
            assert_eq!(store.load_panel_head(&at).await.unwrap(), Some(record));
        }
        for (repo, pr_number) in [("acme/other", 1), ("acme/test", 2)] {
            let other = PanelHeadAnchor {
                repo: repo.to_owned(),
                pr_number,
                ..anchor("h1", "mb1")
            };
            store
                .upsert_panel_head(&other, &policy("opus"), 5)
                .await
                .unwrap();
            let state = recompute(&store, &other, 6).await.1;
            assert_eq!(state, AggregatePanelState::InProgress, "{repo} {pr_number}");
        }
        let panels = store.panel_heads_for_head("Acme/Test", 1, "H1").await;
        let merge_bases: Vec<_> = panels
            .unwrap()
            .into_iter()
            .map(|panel| panel.anchor.merge_base_sha)
            .collect();
        assert_eq!(merge_bases, ["", "mb1", "mb2"]);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tracks_that_race_to_record_a_check_run_agree_on_one() {
        let (_temp, store) = open();
        let at = anchor("h1", "mb1");
        assert!(!store.own_panel_check_run(&at, 7, 1).await.unwrap());
        store
            .upsert_panel_head(&at, &policy("opus"), 1)
            .await
            .unwrap();
        let (one, other) = tokio::join!(
            store.own_panel_check_run(&at, 7, 2),
            store.own_panel_check_run(&at, 8, 3)
        );
        let (one, other) = (one.unwrap(), other.unwrap());
        assert_ne!(one, other);
        let panel = store.load_panel_head(&at).await.unwrap().unwrap();
        assert_eq!(panel.check_run_id, Some(if one { 7 } else { 8 }));
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_old_approval_does_not_satisfy_a_changed_policy() {
        let claude = |model, effort| (HarnessKind::Claude, model, effort);
        let opus = claude("opus", ReviewerEffort::High);
        let (single, auto) = ((ReviewMode::Single, None), (ReviewMode::Auto, Some(600)));
        for (name, old_mode, profile, mode, payload) in [
            (
                "model",
                single,
                claude("sonnet", ReviewerEffort::High),
                single,
                SINGLE,
            ),
            (
                "effort",
                single,
                claude("opus", ReviewerEffort::Xhigh),
                single,
                SINGLE,
            ),
            (
                "backend",
                single,
                (HarnessKind::Codex, "opus", ReviewerEffort::High),
                single,
                SINGLE,
            ),
            ("mode", single, opus, (ReviewMode::Split, None), SPLIT),
            (
                "threshold",
                auto,
                opus,
                (ReviewMode::Auto, Some(300)),
                SINGLE,
            ),
        ] {
            let (_temp, store) = open();
            let at = anchor("h1", "mb1");
            let old = policy_of(opus, old_mode);
            store.upsert_panel_head(&at, &old, 1).await.unwrap();
            add_approvals(&store).await;
            assert_eq!(
                recompute(&store, &at, 2).await.1,
                AggregatePanelState::Approved
            );
            let kept = store.upsert_panel_head(&at, &old, 3).await.unwrap();
            assert_eq!(kept.aggregate_state, AggregatePanelState::Approved);

            let new = policy_of(profile, mode);
            store.upsert_panel_head(&at, &new, 4).await.unwrap();
            assert_eq!(
                recompute(&store, &at, 5).await.1,
                AggregatePanelState::InProgress,
                "{name}"
            );
            let stamp = format!(
                "UPDATE review_jobs SET harness = '{}', model = '{}', effort = '{}',
                 payload_json = '{payload}'",
                profile.0.as_str(),
                profile.1,
                profile.2.as_str()
            );
            add_job(&store, "primary", "closing discuss 1 completed mb1 u -").await;
            run_sql(&store, stamp.clone()).await;
            assert_eq!(
                recompute(&store, &at, 6).await.1,
                AggregatePanelState::FailedClosed,
                "{name}"
            );

            for reviewer in ["primary", "second"] {
                let job = format!("{reviewer}2 review 2 completed mb1 - approve");
                add_job(&store, reviewer, &job).await;
            }
            run_sql(&store, stamp).await;
            assert_eq!(
                recompute(&store, &at, 7).await.1,
                AggregatePanelState::Approved,
                "{name}"
            );
            store.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_changed_policy_counts_the_jobs_that_were_active_when_it_changed() {
        let (_temp, store) = open();
        let at = anchor("h1", "mb1");
        store
            .upsert_panel_head(&at, &policy("opus"), 1)
            .await
            .unwrap();
        add_approvals(&store).await;
        for reviewer in ["primary", "second"] {
            let job = format!("{reviewer}2 review 2 running mb1 - approve");
            add_job(&store, reviewer, &job).await;
        }
        let stamp = "UPDATE review_jobs SET model = 'sonnet' WHERE state = 'running'";
        run_sql(&store, stamp.to_owned()).await;
        for finished in ["primary2", "second2"] {
            store
                .upsert_panel_head(&at, &policy("sonnet"), 2)
                .await
                .unwrap();
            let state = recompute(&store, &at, 3).await.1;
            assert_eq!(state, AggregatePanelState::InProgress, "{finished}");
            let done =
                format!("UPDATE review_jobs SET state = 'completed' WHERE job_id = '{finished}'");
            run_sql(&store, done).await;
        }
        let state = recompute(&store, &at, 4).await.1;
        assert_eq!(state, AggregatePanelState::Approved);

        let elsewhere = "UPDATE review_jobs SET state = 'running', pr_number = 2
             WHERE job_id = 'primary'";
        run_sql(&store, elsewhere.to_owned()).await;
        for model in ["opus", "sonnet"] {
            store
                .upsert_panel_head(&at, &policy(model), 5)
                .await
                .unwrap();
        }
        let state = recompute(&store, &at, 6).await.1;
        assert_eq!(state, AggregatePanelState::InProgress);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_approval_needs_evidence_of_its_policy_comparison_and_findings() {
        let opus = (HarnessKind::Claude, "opus", ReviewerEffort::High);
        let finding = |severity| {
            format!(
                r#"UPDATE review_rounds SET findings_json = '[{{"id":"2.1","severity":"{severity}",
                   "path":null,"line":null,"title":"t","body":"b"}}]' WHERE round = 2"#
            )
        };
        let job = |change: &str| format!("UPDATE review_jobs SET {change} WHERE job_id = 'new'");
        let round = |change: &str| format!("UPDATE review_rounds SET {change} WHERE round = 2");
        let (single, split) = (ReviewMode::Single, ReviewMode::Split);
        for (change, mode, review_approves, closing_approves) in [
            (String::new(), single, true, true),
            (String::new(), ReviewMode::Auto, true, true),
            (String::new(), split, false, false),
            (job(&format!("payload_json = '{SPLIT}'")), split, true, true),
            (job("payload_json = NULL"), split, false, false),
            (job("payload_json = '{'"), split, false, false),
            (job("harness = 'codex'"), single, false, false),
            (job("model = 'sonnet'"), single, false, false),
            (job("effort = 'low'"), single, false, false),
            (
                job("harness = NULL, model = NULL, effort = NULL"),
                single,
                false,
                false,
            ),
            (finding("low"), single, true, true),
            (finding("medium"), single, false, true),
            (finding("blocking"), single, false, true),
            (round("findings_json = '{'"), single, false, false),
            (round("verdict = 'unknown'"), single, false, false),
            (job("merge_base_sha = ''"), single, false, false),
            (job("merge_base_sha = 'mb2'"), single, false, false),
            (job("head_sha = 'h2'"), single, false, false),
            (round("merge_base_sha = 'mb2'"), single, false, false),
            (round("head_sha = 'h2'"), single, false, false),
            (round("job_id = 'primary'"), single, false, false),
        ] {
            let (_temp, store) = open();
            let at = anchor("h1", "mb1");
            let policy = policy_of(opus, (mode, None));
            store.upsert_panel_head(&at, &policy, 1).await.unwrap();
            add_approvals(&store).await;
            if mode == split {
                run_sql(
                    &store,
                    format!("UPDATE review_jobs SET payload_json = '{SPLIT}'"),
                )
                .await;
            }
            assert_eq!(
                recompute(&store, &at, 2).await.1,
                AggregatePanelState::Approved
            );

            run_sql(
                &store,
                format!(
                    "UPDATE review_jobs SET payload_json = '{SINGLE}' WHERE job_id = 'primary'"
                ),
            )
            .await;
            add_job(&store, "primary", "new review 2 completed mb1 - approve").await;
            run_sql(&store, change.clone()).await;
            let expected = |approves| match approves {
                true => AggregatePanelState::Approved,
                false => AggregatePanelState::FailedClosed,
            };
            let state = recompute(&store, &at, 3).await.1;
            assert_eq!(
                state,
                expected(review_approves),
                "review: {mode:?} {change}"
            );
            add_job(&store, "primary", "closing discuss 2 completed mb1 u -").await;
            let state = recompute(&store, &at, 4).await.1;
            assert_eq!(
                state,
                expected(closing_approves),
                "closing: {mode:?} {change}"
            );
            store.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_later_review_inherits_only_a_valid_split_review_of_its_loop() {
        let opus = (HarnessKind::Claude, "opus", ReviewerEffort::High);
        let split = policy_of(opus, (ReviewMode::Split, None));
        let single = policy_of(opus, (ReviewMode::Single, None));
        let job = |change: &str| format!("UPDATE review_jobs SET {change} WHERE job_id = 'first'");
        let round =
            |change: &str| format!("UPDATE review_rounds SET {change} WHERE job_id = 'first'");
        let both = |change: &str| format!("{}; {}", job(change), round(change));
        let other_loop = "INSERT INTO review_loops
                (loop_id, repo, pr_number, reviewer_id, base_ref_name, created_at, updated_at)
             VALUES ('other', 'acme/test', 1, 'primary', 'main', 1, 1);
             UPDATE review_jobs SET loop_id = 'other' WHERE job_id = 'first';
             UPDATE review_rounds SET loop_id = 'other' WHERE job_id = 'first'";
        for (first, before, change, approves) in [
            (SPLIT, &split, String::new(), true),
            (SINGLE, &split, String::new(), false),
            (SPLIT, &single, String::new(), false),
            (SINGLE, &single, String::new(), false),
            (SPLIT, &split, job("payload_json = '{'"), false),
            (SPLIT, &split, job("state = 'failed'"), false),
            (SPLIT, &split, job("harness = 'codex'"), false),
            (SPLIT, &split, job("model = 'sonnet'"), false),
            (SPLIT, &split, job("effort = NULL"), false),
            (SPLIT, &split, job("merge_base_sha = ''"), false),
            (SPLIT, &split, job("head_sha = ''"), false),
            (SPLIT, &split, job("repo = 'other/test'"), false),
            (SPLIT, &split, job("pr_number = 2"), false),
            (SPLIT, &split, job("reviewer_id = 'other'"), false),
            (SPLIT, &split, job("kind = 'discuss'"), false),
            (SPLIT, &split, both("head_sha = ''"), false),
            (SPLIT, &split, both("merge_base_sha = ''"), false),
            (SPLIT, &split, both("round = 3"), false),
            (SPLIT, &split, round("head_sha = 'h9'"), false),
            (SPLIT, &split, round("findings_json = '{'"), false),
            (SPLIT, &split, round("verdict = 'unknown'"), false),
            (
                SPLIT,
                &split,
                "DELETE FROM review_rounds WHERE job_id = 'first'".to_owned(),
                false,
            ),
            (SPLIT, &split, other_loop.to_owned(), false),
        ] {
            for later in [format!("'{SINGLE}'"), "NULL".to_owned()] {
                let (_temp, store) = open();
                let at = anchor("h1", "mb1");
                store.upsert_panel_head(&at, before, 1).await.unwrap();
                add_job(
                    &store,
                    "primary",
                    "first review 1 completed mb1 - request_changes",
                )
                .await;
                run_sql(
                    &store,
                    format!(
                        "UPDATE review_jobs SET head_sha = 'h0', payload_json = '{first}';
                         UPDATE review_rounds SET head_sha = 'h0';"
                    ),
                )
                .await;
                store.upsert_panel_head(&at, &split, 2).await.unwrap();
                add_job(&store, "primary", "later review 2 completed mb1 - approve").await;
                add_job(&store, "second", "s review 1 completed mb1 - approve").await;
                run_sql(
                    &store,
                    format!(
                        "UPDATE review_jobs SET payload_json = {later} WHERE job_id = 'later';
                         UPDATE review_jobs SET payload_json = '{SPLIT}' WHERE job_id = 's';
                         {change};"
                    ),
                )
                .await;
                let expected = if approves {
                    AggregatePanelState::Approved
                } else {
                    AggregatePanelState::FailedClosed
                };
                let state = recompute(&store, &at, 3).await.1;
                assert_eq!(state, expected, "{first} {before:?} {change} {later}");
                add_job(&store, "primary", "closing discuss 2 completed mb1 u -").await;
                let state = recompute(&store, &at, 4).await.1;
                assert_eq!(
                    state, expected,
                    "closing: {first} {before:?} {change} {later}"
                );
                store.shutdown().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_closing_discussion_settles_only_a_completed_review_of_its_track() {
        let opus = (HarnessKind::Claude, "opus", ReviewerEffort::High);
        for (mode, payload) in [(ReviewMode::Single, SINGLE), (ReviewMode::Split, SPLIT)] {
            for (change, settled) in [
                ("state = 'completed'", true),
                ("state = 'failed'", false),
                ("repo = 'other/test'", false),
                ("pr_number = 2", false),
                ("reviewer_id = 'other'", false),
                ("kind = 'discuss'", false),
                (
                    "head_sha = 'h0' WHERE job_id = 'a';
                     UPDATE review_rounds SET head_sha = 'h0'",
                    false,
                ),
            ] {
                let (_temp, store) = open();
                let at = anchor("h1", "mb1");
                let policy = policy_of(opus, (mode, None));
                store.upsert_panel_head(&at, &policy, 1).await.unwrap();
                add_job(&store, "second", "s review 1 completed mb1 - approve").await;
                add_job(
                    &store,
                    "primary",
                    "a review 1 completed mb1 u request_changes",
                )
                .await;
                run_sql(
                    &store,
                    format!(
                        "UPDATE review_jobs SET payload_json = '{payload}';
                         UPDATE review_jobs SET {change} WHERE job_id = 'a';"
                    ),
                )
                .await;
                for (job, expected) in [
                    (
                        "b discuss 1 completed mb1 - -",
                        AggregatePanelState::ChangesRequested,
                    ),
                    (
                        "c discuss 1 completed mb1 u -",
                        AggregatePanelState::Approved,
                    ),
                ] {
                    add_job(&store, "primary", job).await;
                    let expected = if settled {
                        expected
                    } else {
                        AggregatePanelState::FailedClosed
                    };
                    let state = recompute(&store, &at, 2).await.1;
                    assert_eq!(state, expected, "{mode:?} {change} {job}");
                }
                store.shutdown().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_closing_discussion_needs_evidence_of_its_own() {
        for (change, state) in [
            ("model = 'opus'", AggregatePanelState::Approved),
            ("model = 'sonnet'", AggregatePanelState::FailedClosed),
            ("merge_base_sha = ''", AggregatePanelState::FailedClosed),
            ("merge_base_sha = 'mb2'", AggregatePanelState::FailedClosed),
            ("head_sha = 'h2'", AggregatePanelState::FailedClosed),
            ("effort = NULL", AggregatePanelState::FailedClosed),
        ] {
            let (_temp, store) = open();
            let at = anchor("h1", "mb1");
            store
                .upsert_panel_head(&at, &policy("opus"), 1)
                .await
                .unwrap();
            add_approvals(&store).await;
            add_job(&store, "primary", "closing discuss 1 completed mb1 u -").await;
            run_sql(
                &store,
                format!("UPDATE review_jobs SET {change} WHERE job_id = 'closing'"),
            )
            .await;
            assert_eq!(recompute(&store, &at, 2).await.1, state, "{change}");
            store.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_review_without_a_merge_base_approves_no_comparison() {
        let (_temp, store) = open();
        add_approvals(&store).await;
        run_sql(
            &store,
            "UPDATE review_jobs SET merge_base_sha = ''".to_owned(),
        )
        .await;
        for merge_base in ["mb1", "mb2", ""] {
            let at = anchor("h1", merge_base);
            store
                .upsert_panel_head(&at, &policy("opus"), 1)
                .await
                .unwrap();
            let state = recompute(&store, &at, 2).await.1;
            assert_eq!(state, AggregatePanelState::FailedClosed, "{merge_base}");
        }
        run_sql(
            &store,
            "UPDATE review_rounds SET merge_base_sha = ''".to_owned(),
        )
        .await;
        let state = recompute(&store, &anchor("h1", ""), 3).await.1;
        assert_eq!(state, AggregatePanelState::FailedClosed);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn only_the_owned_check_run_reconciles_a_panel() {
        let (_temp, store) = open();
        let (at, policy) = (anchor("h1", "mb1"), policy("opus"));
        let read = store.upsert_panel_head(&at, &policy, 1).await.unwrap();
        let mark = async |id, now| {
            let state = (read.aggregate_state, id);
            let revs = (policy.policy_rev.as_str(), read.state_rev);
            let marked = store.mark_panel_published(&at, revs, state, now).await;
            let left = store.list_unreconciled_panel_heads().await.unwrap().len();
            (marked.unwrap(), left)
        };
        assert_eq!(mark(7, 2).await, (false, 1));
        assert!(store.own_panel_check_run(&at, 7, 3).await.unwrap());
        let before = store.load_panel_head(&at).await.unwrap().unwrap();
        assert_eq!((before.published_state, before.published_at), (None, None));
        assert_eq!(mark(8, 4).await, (false, 1));
        assert_eq!(store.load_panel_head(&at).await.unwrap(), Some(before));
        assert_eq!(mark(7, 5).await, (true, 0));
        assert!(!store.own_panel_check_run(&at, 8, 6).await.unwrap());
        assert_eq!(store.list_unreconciled_panel_heads().await.unwrap(), []);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_job_that_ends_updates_the_panels_of_its_head_with_it() {
        for restarted in [false, true] {
            for (merge_base, updated) in [("-", vec!["mb1", "mb2"]), ("mb1", vec!["mb1"])] {
                let (_temp, store) = open();
                for at in [
                    anchor("h1", "mb1"),
                    anchor("h1", "mb2"),
                    anchor("h2", "mb1"),
                ] {
                    store
                        .upsert_panel_head(&at, &policy("opus"), 1)
                        .await
                        .unwrap();
                }
                let job = format!("last review 1 running {merge_base} - -");
                add_job(&store, "second", &job).await;
                if restarted {
                    assert_eq!(store.recover_orphaned_jobs(2).await.unwrap(), 1);
                } else {
                    let failed = JobCompletionUpdate {
                        job_id: "last".to_owned(),
                        state: JobState::Failed,
                        verdict: None,
                        summary: None,
                        review_url: None,
                        check_run_id: None,
                        error_code: None,
                        error_message: None,
                        payload_json: None,
                        updated_at: 2,
                        completed_at: Some(2),
                        timing: JobTiming::default(),
                    };
                    assert!(store.complete_job(failed).await.unwrap());
                }
                let panels = store.panel_heads_for_head("acme/test", 1, "h1").await;
                let failed: Vec<_> = panels
                    .unwrap()
                    .into_iter()
                    .filter(|panel| {
                        let failed = panel.aggregate_state == AggregatePanelState::FailedClosed;
                        assert_eq!(panel.state_rev, 1 + u64::from(failed));
                        failed
                    })
                    .map(|panel| panel.anchor.merge_base_sha)
                    .collect();
                assert_eq!(failed, updated, "{restarted} {merge_base}");
                store.shutdown().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_head_has_one_check_run_that_only_a_cleared_head_replaces() {
        let (_temp, store) = open();
        let (at, policy) = (anchor("h1", "mb1"), policy("opus"));
        let sibling = anchor("h1", "mb2");
        let elsewhere = [
            anchor("h2", "mb1"),
            PanelHeadAnchor {
                pr_number: 2,
                ..at.clone()
            },
            PanelHeadAnchor {
                repo: "acme/other".to_owned(),
                ..at.clone()
            },
        ];
        let load = async |at| store.load_panel_head(at).await.unwrap().unwrap();
        let own = async |at, id| store.own_panel_check_run(at, id, 2).await.unwrap();
        let mark = async |read: &PanelHeadRecord| {
            let revs = (read.policy.policy_rev.as_str(), read.state_rev);
            let shown = (read.aggregate_state, read.check_run_id.unwrap());
            let marked = store.mark_panel_published(&read.anchor, revs, shown, 3);
            marked.await.unwrap()
        };
        for panel in elsewhere.iter().chain([&at, &sibling]) {
            store.upsert_panel_head(panel, &policy, 1).await.unwrap();
        }
        for panel in elsewhere.iter().chain([&at]) {
            assert!(own(panel, 7).await);
            assert!(mark(&load(panel).await).await);
        }
        let owner = load(&at).await;
        for refused in [&sibling, &at] {
            assert!(!own(refused, 8).await);
        }
        assert_eq!(load(&at).await, owner);

        store.clear_head_check_runs(&sibling).await.unwrap();
        let cleared = PanelHeadRecord {
            check_run_id: None,
            published_state: None,
            published_at: None,
            ..owner.clone()
        };
        assert_eq!(load(&at).await, cleared);
        assert!(!mark(&owner).await);
        assert!(own(&sibling, 8).await);
        assert!(!mark(&owner).await);
        assert_eq!(load(&at).await, cleared);
        assert_eq!(load(&sibling).await.check_run_id, Some(8));
        for other in &elsewhere {
            let panel = load(other).await;
            assert_eq!(panel.check_run_id, Some(7), "{other:?}");
            assert!(panel.published_state.is_some(), "{other:?}");
        }
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_delayed_publisher_cannot_mark_a_later_state() {
        use AggregatePanelState::{Approved, ChangesRequested};
        let (_temp, store) = open();
        let at = anchor("h1", "mb1");
        let mark = async |read: &PanelHeadRecord| {
            let revs = (read.policy.policy_rev.as_str(), read.state_rev);
            let state = (read.aggregate_state, 7);
            let marked = store.mark_panel_published(&at, revs, state, 9).await;
            let left = store.list_unreconciled_panel_heads().await.unwrap().len();
            (marked.unwrap(), left)
        };
        let opened = store
            .upsert_panel_head(&at, &policy("opus"), 1)
            .await
            .unwrap();
        assert!(store.own_panel_check_run(&at, 7, 1).await.unwrap());
        assert_eq!((opened.state_rev, mark(&opened).await), (1, (true, 0)));

        add_job(&store, "second", "s review 1 completed mb1 - approve").await;
        let mut reads = vec![opened];
        for (job, state) in [
            (
                "a review 1 completed mb1 - request_changes",
                ChangesRequested,
            ),
            ("b discuss 1 completed mb1 u -", Approved),
            (
                "c review 2 completed mb1 - request_changes",
                ChangesRequested,
            ),
        ] {
            add_job(&store, "primary", job).await;
            let (read, recomputed) = recompute(&store, &at, 2).await;
            assert_eq!(recomputed, state);
            assert_eq!((read.published_state, read.published_at), (None, None));
            for delayed in &reads {
                assert_eq!(mark(delayed).await, (false, 1), "{job}: {delayed:?}");
            }
            assert_eq!(mark(&read).await, (true, 0), "{job}");
            let (unchanged, _) = recompute(&store, &at, 3).await;
            assert_eq!(unchanged.state_rev, read.state_rev);
            assert_eq!(
                (unchanged.published_state, unchanged.published_at),
                (Some(state), Some(9))
            );
            reads.push(read);
        }

        run_sql(&store, "DELETE FROM review_jobs".to_owned()).await;
        for model in ["sonnet", "opus"] {
            let read = store
                .upsert_panel_head(&at, &policy(model), 4)
                .await
                .unwrap();
            let last = reads.last().unwrap();
            let expected = PanelHeadRecord {
                policy: policy(model),
                aggregate_state: AggregatePanelState::InProgress,
                state_rev: last.state_rev + 1,
                published_state: None,
                published_at: None,
                check_run_id: Some(7),
                updated_at: 4,
                ..last.clone()
            };
            assert_eq!(read, expected);
            for delayed in &reads {
                assert_eq!(mark(delayed).await, (false, 1), "{model}: {delayed:?}");
            }
            reads.push(read);
        }
        assert_eq!(mark(reads.last().unwrap()).await, (true, 0));
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn upgrading_keeps_the_reviews_that_a_panel_then_counts() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("reviewer.db");
        let cfg = StoreConfig {
            extra_migrations: vec![
                INITIAL_SCHEMA,
                REVIEW_TRACKS,
                JOB_ORIGIN,
                JOB_OBSERVABILITY,
                SHADOW_TRIAGE,
            ],
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
        };
        let old = ReviewerStore {
            store: Store::open_with_config(&db, cfg).unwrap(),
            pr_job_allowance: None,
            pr_track_job_allowance: None,
        };
        add_approvals(&old).await;
        let before = old.get_job("primary").await.unwrap();
        old.shutdown().await.unwrap();

        let store = ReviewerStore::open(&db).unwrap();
        assert_eq!(store.get_job("primary").await.unwrap(), before);
        assert_eq!(
            primary_status(&store, "mb1").await,
            "approved 1 base main mb1"
        );
        let at = anchor("h1", "mb1");
        assert_eq!(
            recompute(&store, &at, 2).await.1,
            AggregatePanelState::Approved
        );
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn performance_record_is_scoped_to_the_primary_track_and_its_review() {
        let (_temp, store) = open();
        let at = anchor("h1", "mb1");
        store
            .upsert_panel_head(&at, &policy("opus"), 1)
            .await
            .unwrap();
        let payload = r#"{"findings":[],"resolutions":[],"performance":{"declaration_identity":"decl","obligations":[{"issue":42,"id":"search-p95","workload":"search","input_class":"large","workload_digest":"digest","reason":null}]}}"#;
        add_job(&store, "primary", "p review 1 completed mb1 - approve").await;
        run_sql(
            &store,
            format!("UPDATE review_jobs SET payload_json = '{payload}' WHERE job_id = 'p'"),
        )
        .await;
        let record = store.panel_performance_record(&at).await.unwrap().unwrap();
        assert_eq!(record.declaration_identity.as_deref(), Some("decl"));
        assert_eq!(record.obligations.len(), 1);
        assert_eq!(record.obligations[0].id.as_deref(), Some("search-p95"));

        add_job(&store, "primary", "d discuss 1 completed mb1 - -").await;
        assert_eq!(
            store.panel_performance_record(&at).await.unwrap(),
            Some(record.clone())
        );

        run_sql(
            &store,
            "UPDATE review_jobs SET payload_json = '{\"findings\":[],\"resolutions\":[]}' WHERE job_id = 'p'"
                .to_owned(),
        )
        .await;
        assert_eq!(store.panel_performance_record(&at).await.unwrap(), None);

        run_sql(
            &store,
            format!("UPDATE review_jobs SET payload_json = '{payload}' WHERE job_id = 'p'"),
        )
        .await;
        let other_policy = policy("sonnet");
        store
            .upsert_panel_head(&at, &other_policy, 2)
            .await
            .unwrap();
        assert_eq!(store.panel_performance_record(&at).await.unwrap(), None);
        store.shutdown().await.unwrap();
    }
}
