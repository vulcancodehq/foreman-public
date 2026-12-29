use foreman_store::sql::{RowExt, query_vec};
use foreman_store::{StoreResult, u64_to_sql};
use rusqlite::params;

use super::{ReviewScope, ReviewerStore};
use crate::split::ReviewStrategy;
use crate::triage::ShadowTriageAssessment;

const COLUMNS: &str =
    "repo, pr_number, head_sha, merge_base_sha, policy_version, job_id, scope, live_strategy,
     shadow_tier, recommended_arm, risk_floors_json, changed_files_count, changed_lines,
     changed_crates_count, docs_only, paths_truncated, human_complexity_label, recorded_at";

/// What shadow triage said about one head of a PR. The latest review of the head and merge base
/// replaces the record of an earlier one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowTriageRecord {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub job_id: String,
    pub scope: ReviewScope,
    pub live_strategy: ReviewStrategy,
    pub assessment: ShadowTriageAssessment,
    pub recorded_at: i64,
}

impl ReviewerStore {
    pub async fn record_shadow_triage(&self, record: &ShadowTriageRecord) -> StoreResult<()> {
        let r = record.clone();
        let a = r.assessment;
        let (repo, head, merge_base) = (
            r.repo.to_ascii_lowercase(),
            r.head_sha.to_ascii_lowercase(),
            r.merge_base_sha.to_ascii_lowercase(),
        );
        let pr = u64_to_sql(r.pr_number, "pr_number")?;
        let floors = serde_json::to_string(&a.risk_floors)?;
        let files = u64_to_sql(a.changed_files_count, "changed_files_count")?;
        let lines = u64_to_sql(a.changed_lines, "changed_lines")?;
        let crates = u64_to_sql(a.changed_crates_count, "changed_crates_count")?;
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    &format!(
                        "INSERT OR REPLACE INTO review_shadow_triage ({COLUMNS})
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                                 ?15, ?16, ?17, ?18)"
                    ),
                    params![
                        repo,
                        pr,
                        head,
                        merge_base,
                        a.policy_version,
                        r.job_id,
                        r.scope.as_str(),
                        r.live_strategy.as_str(),
                        a.tier.as_str(),
                        a.recommended_arm.as_str(),
                        floors,
                        files,
                        lines,
                        crates,
                        a.docs_only,
                        a.paths_truncated,
                        a.human_complexity_label,
                        r.recorded_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn list_shadow_triage(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> StoreResult<Vec<ShadowTriageRecord>> {
        let repo = repo.to_ascii_lowercase();
        let pr = u64_to_sql(pr_number, "pr_number")?;
        self.store
            .read(move |conn| {
                query_vec(
                    conn,
                    &format!(
                        "SELECT {COLUMNS} FROM review_shadow_triage
                         WHERE repo = ?1 AND pr_number = ?2 ORDER BY recorded_at, head_sha"
                    ),
                    (repo, pr),
                    |row| {
                        Ok(ShadowTriageRecord {
                            repo: row.get(0)?,
                            pr_number: row.get_u64(1, "pr_number")?,
                            head_sha: row.get(2)?,
                            merge_base_sha: row.get(3)?,
                            job_id: row.get(5)?,
                            scope: row.get_enum(6)?,
                            live_strategy: row.get_enum(7)?,
                            assessment: ShadowTriageAssessment {
                                policy_version: row.get_u32(4, "policy_version")?,
                                tier: row.get_enum(8)?,
                                recommended_arm: row.get_enum(9)?,
                                risk_floors: row.get_json(10)?,
                                changed_files_count: row.get_u64(11, "changed_files_count")?,
                                changed_lines: row.get_u64(12, "changed_lines")?,
                                changed_crates_count: row.get_u64(13, "changed_crates_count")?,
                                docs_only: row.get_bool(14, "docs_only")?,
                                paths_truncated: row.get_bool(15, "paths_truncated")?,
                                human_complexity_label: row.get(16)?,
                            },
                            recorded_at: row.get(17)?,
                        })
                    },
                )
            })
            .await
    }
}
