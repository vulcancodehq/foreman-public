use std::collections::HashMap;
use std::collections::hash_map::Entry;

use foreman_store::sql::{RowExt, query_opt, query_vec};
use foreman_store::{StoreResult, u64_to_sql};
use rusqlite::{Connection, Row};

use super::{JobPayload, PendingReply, ReplyOutcome, ReviewFinding, ReviewerStore};
use crate::split::ModeSelection;

/// A finished job with decisions that are not on GitHub yet.
#[derive(Debug, Clone)]
pub struct JobWithPendingReplies {
    pub job_id: String,
    pub repo: String,
    pub pr_number: u64,
    pub payload: JobPayload,
    /// The review of each round that a pending reply is about, where GitHub gave its URL.
    pub review_urls: HashMap<u32, String>,
    /// The title of the finding that each pending reply is about, by the reply's `turn_id`.
    pub titles: HashMap<String, String>,
}

const PENDING: &str =
    "SELECT job_id, repo, pr_number, payload_json, loop_id FROM review_jobs
     WHERE state NOT IN ('queued', 'running')
       AND CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pending_replies[0]') END IS NOT NULL";

impl ReviewerStore {
    /// Returns only finished jobs with outstanding replies, ordered by pull request and admission.
    pub async fn jobs_with_pending_replies(
        &self,
        pull: Option<(&str, u64)>,
    ) -> StoreResult<Vec<JobWithPendingReplies>> {
        let pull = pull
            .map(|(repo, pr)| -> StoreResult<_> {
                Ok((repo.to_ascii_lowercase(), u64_to_sql(pr, "pr_number")?))
            })
            .transpose()?;
        self.store
            .read(move |conn| {
                let decode = |row: &Row<'_>| decode_job(conn, row);
                match pull {
                    Some((repo, pr)) => query_vec(
                        conn,
                        &format!("{PENDING} AND repo = ?1 AND pr_number = ?2 ORDER BY rowid"),
                        (repo, pr),
                        decode,
                    ),
                    None => query_vec(
                        conn,
                        &format!("{PENDING} ORDER BY repo, pr_number, rowid"),
                        (),
                        decode,
                    ),
                }
            })
            .await
    }

    pub async fn begin_reply(
        &self,
        job_id: &str,
        turn_id: &str,
        now: i64,
    ) -> StoreResult<Option<PendingReply>> {
        let (job_id, turn_id) = (job_id.to_owned(), turn_id.to_owned());
        self.store
            .write_tx(move |tx| {
                edit_payload(tx, &job_id, |payload| {
                    payload
                        .pending_replies
                        .iter_mut()
                        .find(|r| r.turn_id == turn_id)
                        .map(|reply| {
                            let before = reply.clone();
                            reply.sent_at.get_or_insert(now);
                            before
                        })
                })
            })
            .await
    }

    pub async fn end_reply(
        &self,
        job_id: &str,
        turn_id: &str,
        outcome: ReplyOutcome,
    ) -> StoreResult<()> {
        let (job_id, turn_id) = (job_id.to_owned(), turn_id.to_owned());
        self.store
            .write_tx(move |tx| {
                edit_payload(tx, &job_id, |payload| {
                    let pending = &mut payload.pending_replies;
                    let Some(index) = pending.iter().position(|r| r.turn_id == turn_id) else {
                        return;
                    };
                    match outcome {
                        ReplyOutcome::Posted => {
                            pending.remove(index);
                        }
                        ReplyOutcome::NotPosted(error) => {
                            pending[index].sent_at = None;
                            pending[index].error = Some(error);
                        }
                        ReplyOutcome::Unclear(error) => pending[index].error = Some(error),
                    }
                })
            })
            .await
    }

    pub async fn record_review_mode(
        &self,
        job_id: &str,
        mode: ModeSelection,
        changed_lines: Option<u64>,
    ) -> StoreResult<()> {
        let job_id = job_id.to_owned();
        self.store
            .write_tx(move |tx| {
                edit_payload(tx, &job_id, |payload| {
                    payload.review_mode = Some(mode);
                    payload.changed_lines = changed_lines;
                })
            })
            .await
    }
}

fn edit_payload<T>(
    conn: &Connection,
    job_id: &str,
    edit: impl FnOnce(&mut JobPayload) -> T,
) -> StoreResult<T> {
    let raw = query_opt(
        conn,
        "SELECT payload_json FROM review_jobs WHERE job_id = ?1",
        (job_id,),
        |row| Ok(row.get::<_, Option<String>>(0)?),
    )?
    .flatten();
    let mut payload = JobPayload::parse(raw.as_deref().unwrap_or("[]"))?;
    let result = edit(&mut payload);
    conn.execute(
        "UPDATE review_jobs SET payload_json = ?1 WHERE job_id = ?2",
        (serde_json::to_string(&payload)?, job_id),
    )?;
    Ok(result)
}

fn decode_job(conn: &Connection, row: &Row<'_>) -> StoreResult<JobWithPendingReplies> {
    let loop_id: String = row.get(4)?;
    let payload = JobPayload::parse(&row.get::<_, String>(3)?)?;
    let (mut review_urls, mut titles, mut rounds) =
        (HashMap::new(), HashMap::new(), HashMap::new());
    for reply in &payload.pending_replies {
        let findings = match rounds.entry(reply.round) {
            Entry::Occupied(occupied) => occupied.into_mut(),
            Entry::Vacant(slot) => {
                let findings = query_opt(
                    conn,
                    "SELECT review_url, findings_json FROM review_rounds WHERE loop_id = ?1 AND round = ?2",
                    (&loop_id, i64::from(reply.round)),
                    |row| {
                        let url: Option<String> = row.get(0)?;
                        let raw: String = row.get(1)?;
                        Ok((
                            url,
                            serde_json::from_str::<Vec<ReviewFinding>>(&raw).unwrap_or_default(),
                        ))
                    },
                )?;
                let (url, findings) = findings.unwrap_or_default();
                review_urls.extend(url.map(|url| (reply.round, url)));
                slot.insert(findings)
            }
        };
        if let Some(finding) = findings.iter().find(|f| f.id == reply.finding_id) {
            titles.insert(reply.turn_id.clone(), finding.title.clone());
        }
    }
    Ok(JobWithPendingReplies {
        job_id: row.get(0)?,
        repo: row.get(1)?,
        pr_number: row.get_u64(2, "pr_number")?,
        payload,
        review_urls,
        titles,
    })
}
