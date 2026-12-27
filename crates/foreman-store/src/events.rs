//! Event log ring-buffer persistence (`events`) and webhook delivery deduplication
//! (`webhook_deliveries`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use foreman_protocol::WatchEvent;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult, u64_to_sql};
use crate::sql::{RowExt as _, opt_u64_to_sql, query_vec};
use crate::store::Store;

/// Synthetic repository tag used for global (non-repo-scoped) watch events.
pub const GLOBAL_EVENT_REPO: &str = "_global";

const EVENT_SELECT: &str =
    "SELECT seq, repo, event_type, issue, pr, payload_json, created_at FROM events";

/// Input payload for appending a row to the `events` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEvent {
    pub repo: String,
    pub event_type: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub payload_json: String,
    pub created_at: i64,
}

impl NewEvent {
    /// Converts a canonical [`WatchEvent`] into a [`NewEvent`] ready for insertion.
    pub fn from_watch_event(event: &WatchEvent) -> StoreResult<Self> {
        let value = serde_json::to_value(event)?;
        Ok(Self {
            repo: value["repo"]
                .as_str()
                .unwrap_or(GLOBAL_EVENT_REPO)
                .to_owned(),
            event_type: event.kind_str().to_owned(),
            issue: value["issue"].as_u64(),
            pr: value["pr_number"].as_u64().or_else(|| value["pr"].as_u64()),
            payload_json: serde_json::to_string(&value)?,
            created_at: event.ts_unix(),
        })
    }
}

/// Persisted row from the `events` ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: i64,
    pub repo: String,
    pub event_type: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub payload_json: String,
    pub created_at: i64,
}

impl EventRecord {
    fn from_row(row: &Row<'_>) -> StoreResult<Self> {
        Ok(Self {
            seq: row.get(0)?,
            repo: row.get(1)?,
            event_type: row.get(2)?,
            issue: row.get_opt_u64(3, "events.issue")?,
            pr: row.get_opt_u64(4, "events.pr")?,
            payload_json: row.get(5)?,
            created_at: row.get(6)?,
        })
    }
}

/// One attempt to process a webhook delivery. It owns the idempotency row it inserts until it is
/// settled, or until the row is inserted again after a prune. Dropping it before then abandons the
/// row.
#[derive(Debug)]
pub struct WebhookDeliveryClaim(Arc<str>);

impl WebhookDeliveryClaim {
    pub fn new(delivery_id: &str) -> Self {
        Self(delivery_id.into())
    }

    pub fn delivery_id(&self) -> &str {
        &self.0
    }
}

/// The claim that owns each unsettled idempotency row, by delivery ID. Only the writer adds owners.
#[derive(Debug, Default)]
pub(crate) struct UnsettledDeliveries(Mutex<HashMap<String, Weak<str>>>);

impl UnsettledDeliveries {
    fn owners(&self) -> MutexGuard<'_, HashMap<String, Weak<str>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, claim: &WebhookDeliveryClaim) -> bool {
        let mut owners = self.owners();
        let owned = owners
            .get(claim.delivery_id())
            .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(&claim.0)));
        if owned {
            owners.remove(claim.delivery_id());
        }
        owned
    }

    /// Deletes the rows whose claims were dropped unsettled. Only the writer calls it, so no row
    /// can change owner meanwhile.
    pub(crate) fn release_abandoned(&self, conn: &Connection) -> StoreResult<()> {
        let abandoned: Vec<String> = self
            .owners()
            .iter()
            .filter(|(_, owner)| owner.strong_count() == 0)
            .map(|(delivery_id, _)| delivery_id.clone())
            .collect();
        abandoned
            .into_iter()
            .map(|delivery_id| {
                delete_webhook_delivery_on(conn, &delivery_id)?;
                self.owners().remove(&delivery_id);
                Ok(())
            })
            .fold(Ok(()), Result::and)
    }
}

/// Counts of rows removed by the age and capacity policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventPruneStats {
    pub deleted_by_age: u64,
    pub deleted_by_cap: u64,
}

impl EventPruneStats {
    pub const fn total_deleted(self) -> u64 {
        self.deleted_by_age + self.deleted_by_cap
    }
}

fn insert_event_in_tx(tx: &Transaction<'_>, event: &NewEvent) -> StoreResult<i64> {
    let issue = opt_u64_to_sql(event.issue, "events.issue")?;
    let pr = opt_u64_to_sql(event.pr, "events.pr")?;
    tx.execute(
        "INSERT INTO events (repo, event_type, issue, pr, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &event.repo,
            &event.event_type,
            issue,
            pr,
            &event.payload_json,
            event.created_at,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn prune_events_in_tx(
    tx: &Transaction<'_>,
    now_unix: i64,
    retention_secs: i64,
    max_rows: usize,
) -> StoreResult<EventPruneStats> {
    let cutoff = now_unix.saturating_sub(retention_secs);
    let deleted_by_age =
        tx.execute("DELETE FROM events WHERE created_at < ?1", params![cutoff])? as u64;

    let deleted_by_cap = if max_rows == 0 {
        tx.execute("DELETE FROM events", [])? as u64
    } else {
        let offset = u64_to_sql(max_rows as u64, "events.max_rows")?;
        tx.execute(
            "DELETE FROM events
             WHERE seq <= (
                 SELECT seq FROM events
                 ORDER BY seq DESC
                 LIMIT 1 OFFSET ?1
             )",
            params![offset],
        )? as u64
    };

    Ok(EventPruneStats {
        deleted_by_age,
        deleted_by_cap,
    })
}

impl Store {
    /// Returns durations for the most recent completed attempts of at least one minute.
    pub async fn recent_lane_durations(
        &self,
        repo: &str,
        since: i64,
        now: i64,
        limit: u32,
    ) -> StoreResult<Vec<i64>> {
        let repo = repo.to_ascii_lowercase();
        self.read(move |conn| {
            query_vec(
                conn,
                "SELECT ended_at - started_at FROM lanes
                 WHERE repo = ?1 AND state IN ('exited', 'merged')
                   AND started_at BETWEEN ?2 AND ?3 AND ended_at - started_at >= 60
                   AND ended_at <= ?3
                 ORDER BY started_at DESC, attempt_id DESC LIMIT ?4",
                params![repo, since, now, limit],
                |row| Ok(row.get(0)?),
            )
        })
        .await
    }

    /// Returns whether ingress has seeded a repository watch baseline.
    pub async fn has_repo_watch_state(&self, repo: &str) -> StoreResult<bool> {
        let repo = repo.to_ascii_lowercase();
        self.read(move |conn| has_watch_state_on(conn, &repo)).await
    }

    /// Commits the projection and its events together, presenting unreadable projections as absent.
    pub async fn reconcile_watch_state_with_events<S, F>(
        &self,
        repo: &str,
        now: i64,
        compute: F,
    ) -> StoreResult<Vec<(i64, WatchEvent)>>
    where
        S: DeserializeOwned + Serialize,
        F: FnOnce(Option<S>) -> (S, Vec<WatchEvent>) + Send + 'static,
    {
        let repo = repo.to_ascii_lowercase();
        let retention_secs = self.config().event_retention_secs;
        let max_rows = self.config().event_max_rows;
        self.write_tx(move |tx| {
            let (stored, previous) = read_watch_row(tx, &repo)?;
            let (next, events) = compute(previous);
            write_watch_row(tx, &repo, stored.as_deref(), &next, now)?;
            let committed = insert_watch_events(tx, &repo, events)?;
            if !committed.is_empty() {
                prune_events_in_tx(tx, now, retention_secs, max_rows)?;
            }
            Ok(committed)
        })
        .await
    }

    /// Appends an event row and enforces the ring-buffer retention policy (age + max rows)
    /// atomically in one `BEGIN IMMEDIATE` transaction using the injected `now_unix`.
    pub async fn append_event_and_prune(
        &self,
        event: NewEvent,
        now_unix: i64,
    ) -> StoreResult<(i64, EventPruneStats)> {
        let ((), seq, stats) = self
            .write_tx_with_event(event, now_unix, |_| Ok(()))
            .await?;
        Ok((seq, stats))
    }

    pub(crate) async fn write_tx_with_event<T, F>(
        &self,
        event: NewEvent,
        now_unix: i64,
        mutate: F,
    ) -> StoreResult<(T, i64, EventPruneStats)>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
    {
        let retention_secs = self.config().event_retention_secs;
        let max_rows = self.config().event_max_rows;
        self.write_tx(move |tx| {
            let value = mutate(tx)?;
            let seq = insert_event_in_tx(tx, &event)?;
            let stats = prune_events_in_tx(tx, now_unix, retention_secs, max_rows)?;
            Ok((value, seq, stats))
        })
        .await
    }

    pub(crate) async fn write_tx_with_optional_event<T, F>(
        &self,
        now_unix: i64,
        mutate: F,
    ) -> StoreResult<Option<(T, i64, EventPruneStats)>>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<Option<(T, NewEvent)>> + Send + 'static,
    {
        let retention_secs = self.config().event_retention_secs;
        let max_rows = self.config().event_max_rows;
        self.write_tx(move |tx| {
            let Some((value, event)) = mutate(tx)? else {
                return Ok(None);
            };
            let seq = insert_event_in_tx(tx, &event)?;
            let stats = prune_events_in_tx(tx, now_unix, retention_secs, max_rows)?;
            Ok(Some((value, seq, stats)))
        })
        .await
    }

    pub(crate) async fn write_tx_with_derived_events<T, F>(
        &self,
        now_unix: i64,
        mutate: F,
    ) -> StoreResult<(T, Vec<(i64, WatchEvent)>, EventPruneStats)>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<(T, Vec<(NewEvent, WatchEvent)>)>
            + Send
            + 'static,
    {
        let retention_secs = self.config().event_retention_secs;
        let max_rows = self.config().event_max_rows;
        self.write_tx(move |tx| {
            let (value, events) = mutate(tx)?;
            let mut committed = Vec::with_capacity(events.len());
            for (row, event) in events {
                let seq = insert_event_in_tx(tx, &row)?;
                committed.push((seq, event));
            }
            let stats = if committed.is_empty() {
                EventPruneStats {
                    deleted_by_age: 0,
                    deleted_by_cap: 0,
                }
            } else {
                prune_events_in_tx(tx, now_unix, retention_secs, max_rows)?
            };
            Ok((value, committed, stats))
        })
        .await
    }

    /// Returns the highest persisted `events.seq` (or `0` when the log is empty).
    pub async fn latest_event_cursor(&self) -> StoreResult<i64> {
        self.latest_event_cursor_for_repo(None).await
    }

    /// Returns the latest replayable sequence for the repository, including global events.
    pub async fn latest_event_cursor_for_repo(&self, repo: Option<&str>) -> StoreResult<i64> {
        let repo = repo.map(str::to_owned);
        self.read(move |conn| Self::latest_event_cursor_for_repo_on(conn, repo.as_deref()))
            .await
    }

    pub(crate) fn latest_event_cursor_for_repo_on(
        conn: &Connection,
        repo: Option<&str>,
    ) -> StoreResult<i64> {
        let seq = match repo {
            Some(repo) => conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE repo = ?1 OR repo = ?2",
                params![repo.to_ascii_lowercase(), GLOBAL_EVENT_REPO],
                |row| row.get(0),
            ),
            None => conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
                row.get(0)
            }),
        }?;
        Ok(seq)
    }

    /// Replays events in sequence order. A repository stream also sees global events.
    pub async fn query_events_since(
        &self,
        repo: Option<&str>,
        since_seq: i64,
        limit: usize,
    ) -> StoreResult<Vec<EventRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let limit_sql = u64_to_sql(limit as u64, "events.limit")?;
        self.read(move |conn| match repo {
            Some(repo_filter) => query_vec(
                conn,
                &format!(
                    "{EVENT_SELECT} WHERE (repo = ?1 OR repo = ?2) AND seq > ?3 ORDER BY seq ASC LIMIT ?4"
                ),
                params![repo_filter.to_ascii_lowercase(), GLOBAL_EVENT_REPO, since_seq, limit_sql],
                EventRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!("{EVENT_SELECT} WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2"),
                params![since_seq, limit_sql],
                EventRecord::from_row,
            ),
        })
        .await
    }

    /// Queries bounded events with `created_at >= since_unix`, optionally filtered by `repo`,
    /// ordered newest-first (`created_at DESC, seq DESC`).
    pub async fn query_events_since_time(
        &self,
        repo: Option<&str>,
        since_unix: i64,
        limit: usize,
    ) -> StoreResult<Vec<EventRecord>> {
        let repo = repo.map(ToOwned::to_owned);
        let limit_sql = u64_to_sql(limit as u64, "events.limit")?;
        self.read(move |conn| match repo {
            Some(repo_filter) => query_vec(
                conn,
                &format!(
                    "{EVENT_SELECT} WHERE repo = ?1 AND created_at >= ?2 \
                     ORDER BY created_at DESC, seq DESC LIMIT ?3"
                ),
                params![repo_filter.to_ascii_lowercase(), since_unix, limit_sql],
                EventRecord::from_row,
            ),
            None => query_vec(
                conn,
                &format!(
                    "{EVENT_SELECT} WHERE created_at >= ?1 \
                     ORDER BY created_at DESC, seq DESC LIMIT ?2"
                ),
                params![since_unix, limit_sql],
                EventRecord::from_row,
            ),
        })
        .await
    }

    /// Records a GitHub webhook `X-GitHub-Delivery` ID for idempotency.
    ///
    /// Returns `Ok(true)` if this is the first time `delivery_id` was seen, or `Ok(false)`
    /// on duplicate delivery.
    pub async fn record_webhook_delivery(
        &self,
        delivery_id: &str,
        repo: Option<&str>,
        event_name: &str,
        received_at: i64,
    ) -> StoreResult<bool> {
        let delivery_id = delivery_id.to_owned();
        let repo = repo.map(ToOwned::to_owned);
        let event_name = event_name.to_owned();
        let unsettled = Arc::clone(self.unsettled_deliveries());
        self.write_conn(move |conn| {
            let inserted =
                insert_webhook_delivery_on(conn, &delivery_id, repo, &event_name, received_at)?;
            if inserted {
                unsettled.owners().remove(&delivery_id);
            }
            Ok(inserted)
        })
        .await
    }

    /// Records a delivery like [`Store::record_webhook_delivery`]. If this inserts the row, `claim`
    /// owns it, even if this future is dropped first.
    pub async fn claim_webhook_delivery(
        &self,
        claim: &WebhookDeliveryClaim,
        repo: Option<&str>,
        event_name: &str,
        received_at: i64,
    ) -> StoreResult<bool> {
        let delivery_id = claim.delivery_id().to_owned();
        let owner = Arc::downgrade(&claim.0);
        let repo = repo.map(ToOwned::to_owned);
        let event_name = event_name.to_owned();
        let unsettled = Arc::clone(self.unsettled_deliveries());
        self.write_conn(move |conn| {
            let inserted =
                insert_webhook_delivery_on(conn, &delivery_id, repo, &event_name, received_at)?;
            if inserted {
                unsettled.owners().insert(delivery_id, owner);
            }
            Ok(inserted)
        })
        .await
    }

    /// Keeps the row that `claim` owns, so a redelivery is a duplicate. Returns `false` if the claim
    /// owns no row.
    #[must_use]
    pub fn settle_webhook_delivery(&self, claim: &WebhookDeliveryClaim) -> bool {
        self.unsettled_deliveries().settle(claim)
    }

    /// Deletes the rows of abandoned claims, so those deliveries can be sent again.
    ///
    /// Writes run in order, so this covers a claim that was still queued when it was abandoned.
    /// [`Store::shutdown`] releases whatever this could not.
    pub async fn release_abandoned_webhook_deliveries(&self) -> StoreResult<()> {
        let unsettled = Arc::clone(self.unsettled_deliveries());
        self.write_conn(move |conn| unsettled.release_abandoned(conn))
            .await
    }

    /// Deletes a webhook delivery idempotency record so a failed delivery can be retried.
    ///
    /// Returns `Ok(true)` if a matching record existed and was deleted.
    pub async fn delete_webhook_delivery(&self, delivery_id: &str) -> StoreResult<bool> {
        let delivery_id = delivery_id.to_owned();
        self.write_conn(move |conn| delete_webhook_delivery_on(conn, &delivery_id))
            .await
    }

    /// Prunes webhook delivery idempotency records older than `cutoff_unix`.
    pub async fn prune_webhook_deliveries(&self, cutoff_unix: i64) -> StoreResult<u64> {
        self.write_tx(move |tx| {
            let deleted = tx.execute(
                "DELETE FROM webhook_deliveries WHERE received_at < ?1",
                params![cutoff_unix],
            )?;
            Ok(deleted as u64)
        })
        .await
    }
}

fn insert_webhook_delivery_on(
    conn: &Connection,
    delivery_id: &str,
    repo: Option<String>,
    event_name: &str,
    received_at: i64,
) -> StoreResult<bool> {
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO webhook_deliveries (
             delivery_id, repo, event_name, received_at
         ) VALUES (?1, ?2, ?3, ?4)",
        params![delivery_id, repo, event_name, received_at],
    )?;
    Ok(inserted > 0)
}

fn delete_webhook_delivery_on(conn: &Connection, delivery_id: &str) -> StoreResult<bool> {
    let deleted = conn.execute(
        "DELETE FROM webhook_deliveries WHERE delivery_id = ?1",
        [delivery_id],
    )?;
    Ok(deleted > 0)
}

fn has_watch_state_on(conn: &Connection, repo: &str) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM repo_watch_state WHERE repo = ?1)",
        [repo],
        |row| row.get(0),
    )?)
}

/// Returns the stored JSON and its value, which is absent when unreadable.
pub(crate) fn read_watch_row<S: DeserializeOwned>(
    conn: &Connection,
    key: &str,
) -> StoreResult<(Option<String>, Option<S>)> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT state_json FROM repo_watch_state WHERE repo = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let value = stored
        .as_deref()
        .and_then(|state| match serde_json::from_str(state) {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(repo = key, %error, "could not decode stored watch state");
                None
            }
        });
    Ok((stored, value))
}

pub(crate) fn write_watch_row<S: Serialize>(
    tx: &Transaction<'_>,
    key: &str,
    stored: Option<&str>,
    next: &S,
    now: i64,
) -> StoreResult<()> {
    let state_json = serde_json::to_string(next)?;
    if stored != Some(&state_json) {
        tx.execute(
            "INSERT INTO repo_watch_state (repo, state_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo) DO UPDATE SET state_json = excluded.state_json,
                 updated_at = excluded.updated_at",
            params![key, state_json, now],
        )?;
    }
    Ok(())
}

/// Inserts a pull request change's events, unless its repository has no watch baseline yet.
pub(crate) fn commit_pull_events(
    tx: &Transaction<'_>,
    repo: &str,
    events: Vec<WatchEvent>,
    now: i64,
    (retention_secs, max_rows): (i64, usize),
) -> StoreResult<Vec<(i64, WatchEvent)>> {
    let repo = repo.to_ascii_lowercase();
    if events.is_empty() || !has_watch_state_on(tx, &repo)? {
        return Ok(Vec::new());
    }
    let committed = insert_watch_events(tx, &repo, events)?;
    prune_events_in_tx(tx, now, retention_secs, max_rows)?;
    Ok(committed)
}

fn insert_watch_events(
    tx: &Transaction<'_>,
    repo: &str,
    events: Vec<WatchEvent>,
) -> StoreResult<Vec<(i64, WatchEvent)>> {
    events
        .into_iter()
        .map(|event| {
            let mut row = NewEvent::from_watch_event(&event)?;
            row.repo.make_ascii_lowercase();
            if row.repo != repo {
                return Err(StoreError::InvalidValue {
                    field: "events.repo",
                    detail: "event repository differs from its watch projection".to_owned(),
                });
            }
            Ok((insert_event_in_tx(tx, &row)?, event))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::future::{Future, ready};
    use std::sync::mpsc;

    use super::*;
    use crate::test_support::TempStore;

    async fn queue_and_drop(write: impl Future) {
        tokio::select! {
            biased;
            _ = write => unreachable!("the writer is held"),
            () = ready(()) => {}
        }
    }

    async fn claim(store: &Store, delivery_id: &str) -> (WebhookDeliveryClaim, bool) {
        let claim = WebhookDeliveryClaim::new(delivery_id);
        let inserted = store.claim_webhook_delivery(&claim, Some("org/app"), "push", 1_000);
        let inserted = inserted.await.unwrap();
        (claim, inserted)
    }

    async fn is_recorded(store: &Store, delivery_id: &'static str) -> bool {
        store
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM webhook_deliveries WHERE delivery_id = ?1)",
                    [delivery_id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_abandoned_claims_release_their_rows() {
        let mut store = TempStore::open().unwrap();
        let (open, held) = mpsc::channel::<()>();
        queue_and_drop(store.write_conn(move |_| {
            held.recv().unwrap();
            Ok(())
        }))
        .await;
        let queued = WebhookDeliveryClaim::new("queued");
        queue_and_drop(store.claim_webhook_delivery(&queued, None, "push", 1_000)).await;
        drop(queued);
        open.send(()).unwrap();

        let (live, inserted) = claim(&store, "live").await;
        assert!(inserted);
        let (duplicate, inserted) = claim(&store, "live").await;
        assert!(!inserted);
        assert!(!store.settle_webhook_delivery(&duplicate));
        drop(duplicate);
        store.release_abandoned_webhook_deliveries().await.unwrap();
        assert!(!is_recorded(&store, "queued").await);
        assert!(is_recorded(&store, "live").await);

        drop(claim(&store, "abandoned").await);
        store.reopen().await.unwrap();
        assert!(!is_recorded(&store, "abandoned").await);
        assert!(is_recorded(&store, "live").await);
        drop(live);
    }

    #[tokio::test]
    async fn a_pruned_claim_never_releases_the_row_that_replaced_its_own() {
        let mut store = TempStore::open().unwrap();
        for (delivery_id, replaced_by_claim) in [("claimed", true), ("recorded", false)] {
            let (pruned, inserted) = claim(&store, delivery_id).await;
            assert!(inserted);
            assert_eq!(store.prune_webhook_deliveries(1_001).await.unwrap(), 1);
            if replaced_by_claim {
                let replacement = WebhookDeliveryClaim::new(delivery_id);
                let inserted = store.claim_webhook_delivery(&replacement, None, "push", 2_000);
                assert!(inserted.await.unwrap());
                assert!(!store.settle_webhook_delivery(&pruned));
                assert!(store.settle_webhook_delivery(&replacement));
            } else {
                let inserted = store.record_webhook_delivery(delivery_id, None, "push", 2_000);
                assert!(inserted.await.unwrap());
                assert!(!store.settle_webhook_delivery(&pruned));
            }
            drop(pruned);
            store.release_abandoned_webhook_deliveries().await.unwrap();
            assert!(is_recorded(&store, delivery_id).await, "{delivery_id}");
        }
        store.reopen().await.unwrap();
        assert!(is_recorded(&store, "claimed").await);
        assert!(is_recorded(&store, "recorded").await);
    }
}
