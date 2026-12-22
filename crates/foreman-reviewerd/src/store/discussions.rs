use foreman_store::StoreResult;
use foreman_store::sql::{RowExt, query_opt, query_vec};
use rusqlite::{Connection, Row};
use uuid::Uuid;

use super::{
    AdmitOutcome, DiscussionActor, DiscussionTurnRecord, FindingDisposition, FindingTarget,
    ReviewFinding, ReviewerStore, SettledFinding,
};

pub(super) const TURN_COLUMNS: &str = "discussion_id, loop_id, round, finding_id, exchange_index, actor, body, disposition, created_at";

pub(super) fn decode_turn(row: &Row<'_>) -> StoreResult<DiscussionTurnRecord> {
    Ok(DiscussionTurnRecord {
        discussion_id: row.get(0)?,
        loop_id: row.get(1)?,
        round: row.get_u32(2, "round")?,
        finding_id: row.get(3)?,
        exchange_index: row.get_u32(4, "exchange_index")?,
        actor: row.get_enum(5)?,
        body: row.get(6)?,
        disposition: row.get_opt_enum(7)?,
        created_at: row.get(8)?,
    })
}

pub(super) fn finding_turns(
    conn: &Connection,
    loop_id: &str,
    round: u32,
    finding_id: &str,
) -> StoreResult<Vec<DiscussionTurnRecord>> {
    query_vec(
        conn,
        &format!(
            "SELECT {TURN_COLUMNS} FROM review_discussions
                  WHERE loop_id = ?1 AND round = ?2 AND finding_id = ?3
                  ORDER BY exchange_index"
        ),
        (loop_id, i64::from(round), finding_id),
        decode_turn,
    )
}

struct NewTurn<'a> {
    id: &'a str,
    loop_id: &'a str,
    round: u32,
    finding_id: &'a str,
    exchange_index: u32,
    actor: DiscussionActor,
    body: &'a str,
    disposition: Option<FindingDisposition>,
    now: i64,
}

impl NewTurn<'_> {
    fn insert(&self, conn: &Connection) -> StoreResult<()> {
        conn.execute(
            "INSERT INTO review_discussions (
                 discussion_id, loop_id, round, finding_id, exchange_index, actor, body, disposition, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                self.id, self.loop_id, i64::from(self.round), self.finding_id,
                i64::from(self.exchange_index), self.actor.as_str(), self.body,
                self.disposition.map(FindingDisposition::as_str), self.now,
            ),
        )?;
        Ok(())
    }
}

fn next_exchange_index(
    conn: &Connection,
    loop_id: &str,
    round: u32,
    finding_id: &str,
) -> StoreResult<u32> {
    let last = query_opt(
        conn,
        "SELECT COALESCE(MAX(exchange_index), 0) FROM review_discussions
         WHERE loop_id = ?1 AND round = ?2 AND finding_id = ?3",
        (loop_id, i64::from(round), finding_id),
        |row| row.get_u32(0, "exchange_index"),
    )?
    .unwrap_or(0);
    Ok(last.saturating_add(1))
}

pub struct RoundPublication {
    pub payload_json: String,
    pub review_url: Option<String>,
    pub resolutions: Vec<SettledFinding>,
}

impl ReviewerStore {
    pub async fn record_respond_turn(
        &self,
        target: FindingTarget<'_>,
        response: &str,
        disposition: Option<FindingDisposition>,
        now: i64,
    ) -> StoreResult<AdmitOutcome<(String, u32)>> {
        let track = target.track.db()?;
        let lid = target.loop_id.to_owned();
        let fid = target.finding_id.to_owned();
        let round = target.round;
        let body = response.to_owned();
        self.store
            .write_tx(move |tx| {
                if let Some(refusal) = track.loop_refusal(tx, &lid)? {
                    return Ok(refusal);
                }
                if let Some(existing_job_id) = track.active_job(tx)? {
                    return Ok(AdmitOutcome::ActiveJobExists { existing_job_id });
                }
                let Some(findings) = query_opt(
                    tx,
                    "SELECT findings_json FROM review_rounds WHERE loop_id = ?1 AND round = ?2",
                    (&lid, i64::from(round)),
                    |row| row.get_json::<Vec<ReviewFinding>>(0),
                )?
                else {
                    return Ok(AdmitOutcome::RoundNotFound);
                };
                if !findings.iter().any(|f| f.id == fid) {
                    return Ok(AdmitOutcome::FindingNotFound);
                }
                let index = next_exchange_index(tx, &lid, round, &fid)?;
                let id = Uuid::new_v4().to_string();
                NewTurn {
                    id: &id,
                    loop_id: &lid,
                    round,
                    finding_id: &fid,
                    exchange_index: index,
                    actor: DiscussionActor::Implementer,
                    body: &body,
                    disposition,
                    now,
                }
                .insert(tx)?;
                Ok(AdmitOutcome::Admitted((id, index)))
            })
            .await
    }

    pub async fn record_discuss_exchange(
        &self,
        (job_id, loop_id): (&str, &str),
        payload_json: String,
        (implementer_message, settled): (&str, SettledFinding),
        now: i64,
    ) -> StoreResult<()> {
        let (job_id, lid, message) = (
            job_id.to_owned(),
            loop_id.to_owned(),
            implementer_message.to_owned(),
        );
        self.store
            .write_tx(move |tx| {
                let index = next_exchange_index(tx, &lid, settled.round, &settled.finding_id)?;
                let turn = NewTurn {
                    id: &Uuid::new_v4().to_string(),
                    loop_id: &lid,
                    round: settled.round,
                    finding_id: &settled.finding_id,
                    exchange_index: index,
                    actor: DiscussionActor::Implementer,
                    body: &message,
                    disposition: None,
                    now,
                };
                turn.insert(tx)?;
                NewTurn {
                    id: &settled.turn_id,
                    exchange_index: index.saturating_add(1),
                    actor: DiscussionActor::Reviewer,
                    body: &settled.resolution.reply,
                    disposition: Some(settled.resolution.disposition),
                    ..turn
                }
                .insert(tx)?;
                tx.execute(
                    "UPDATE review_jobs SET payload_json = ?1 WHERE job_id = ?2",
                    (&payload_json, &job_id),
                )?;
                Ok(())
            })
            .await
    }

    /// Records a published review and its decisions on earlier findings atomically.
    pub async fn confirm_round(
        &self,
        (job_id, loop_id, round): (&str, &str, u32),
        publication: RoundPublication,
        now: i64,
    ) -> StoreResult<()> {
        let (job_id, lid) = (job_id.to_owned(), loop_id.to_owned());
        self.store
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE review_jobs SET payload_json = ?1, review_url = ?2 WHERE job_id = ?3",
                    (&publication.payload_json, &publication.review_url, &job_id),
                )?;
                tx.execute(
                    "UPDATE review_rounds SET review_url = ?1 WHERE loop_id = ?2 AND round = ?3",
                    (&publication.review_url, &lid, i64::from(round)),
                )?;
                for settled in &publication.resolutions {
                    let resolution = &settled.resolution;
                    let index = next_exchange_index(tx, &lid, settled.round, &settled.finding_id)?;
                    NewTurn {
                        id: &settled.turn_id,
                        loop_id: &lid,
                        round: settled.round,
                        finding_id: &settled.finding_id,
                        exchange_index: index,
                        actor: DiscussionActor::Reviewer,
                        body: &resolution.reply,
                        disposition: Some(resolution.disposition),
                        now,
                    }
                    .insert(tx)?;
                }
                Ok(())
            })
            .await
    }
}
