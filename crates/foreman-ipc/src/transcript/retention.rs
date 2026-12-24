use std::collections::HashMap;

use uuid::Uuid;

use super::dir::StoredTranscript;

const DAY_MS: i64 = 86_400_000;

/// Age at which completed telemetry detail is removed from a sidecar's database.
pub const TELEMETRY_TTL_MS: i64 = 90 * DAY_MS;

/// Retention of a sidecar's transcripts.
pub const TRANSCRIPT_SWEEP: SweepLimits = SweepLimits {
    ttl_ms: 14 * DAY_MS,
    target_bytes: 1024 * 1024 * 1024,
};

#[derive(Debug, Clone, Copy)]
pub struct SweepLimits {
    /// Counts from the completion of the owner.
    pub ttl_ms: i64,
    /// Size that a sweep reduces the directory to. Transcripts in use can exceed it.
    pub target_bytes: u64,
}

/// What a database says about the owner of a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptUse {
    InUse,
    Completed {
        at_ms: i64,
    },
    /// Recorded as removed, although the file may still exist.
    Pruned,
}

/// Chooses the transcripts to remove, oldest completion first. One without an owner counts as
/// completed at its last change.
pub fn transcripts_to_remove(
    stored: Vec<StoredTranscript>,
    uses: &HashMap<Uuid, TranscriptUse>,
    now_ms: i64,
    limits: SweepLimits,
) -> Vec<Uuid> {
    let mut total: u64 = stored.iter().map(|transcript| transcript.size).sum();
    let mut completed: Vec<_> = stored
        .into_iter()
        .filter_map(|transcript| {
            let at_ms = match uses.get(&transcript.id) {
                Some(TranscriptUse::InUse) => return None,
                Some(TranscriptUse::Completed { at_ms }) => *at_ms,
                Some(TranscriptUse::Pruned) => i64::MIN,
                None => transcript.modified_ms,
            };
            Some((at_ms, transcript.id, transcript.size))
        })
        .collect();
    completed.sort_unstable();
    completed
        .into_iter()
        .take_while(|&(at_ms, _, size)| {
            let expired = at_ms.saturating_add(limits.ttl_ms) <= now_ms;
            let remove = expired || total > limits.target_bytes;
            total = total.saturating_sub(size);
            remove
        })
        .map(|(_, id, _)| id)
        .collect()
}

#[cfg(feature = "async-server")]
mod sweep {
    use std::collections::HashMap;
    use std::error::Error;
    use std::future::Future;
    use std::io;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::watch;
    use tokio::task::JoinHandle;
    use tokio::time::MissedTickBehavior;
    use uuid::Uuid;

    use super::{SweepLimits, TranscriptUse, transcripts_to_remove};
    use crate::transcript::TranscriptDir;

    /// The database that records what became of each transcript.
    pub trait TranscriptIndex: Sync {
        type Error: Error + Send + Sync + 'static;

        fn transcript_uses(
            &self,
            ids: Vec<Uuid>,
        ) -> impl Future<Output = Result<HashMap<Uuid, TranscriptUse>, Self::Error>> + Send;

        /// Records the removal of a transcript that is not in use.
        fn mark_transcript_pruned(
            &self,
            id: Uuid,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    }

    async fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(io::Error::other)?
    }

    /// Removes expired transcripts, and the oldest completed ones above the size target. Each
    /// removal is recorded first, so that the next sweep repeats an interrupted one.
    pub async fn sweep_transcripts(
        dir: &Arc<TranscriptDir>,
        index: &impl TranscriptIndex,
        now_ms: i64,
        limits: SweepLimits,
    ) -> io::Result<usize> {
        let listed = Arc::clone(dir);
        let stored = blocking(move || listed.list()).await?;
        let ids = stored.iter().map(|transcript| transcript.id).collect();
        let uses = index.transcript_uses(ids).await.map_err(io::Error::other)?;
        let expired = transcripts_to_remove(stored, &uses, now_ms, limits);
        let mut removed = 0;
        for id in expired {
            index
                .mark_transcript_pruned(id)
                .await
                .map_err(io::Error::other)?;
            let dir = Arc::clone(dir);
            match blocking(move || dir.remove(id)).await {
                Ok(()) => removed += 1,
                Err(error) => tracing::warn!(%id, %error, "failed to remove a transcript"),
            }
        }
        Ok(removed)
    }

    /// Runs `work` now and then at every `interval` until shutdown.
    pub fn spawn_periodic<F>(
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
        work: impl Fn() -> F + Send + 'static,
    ) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send,
    {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|stop| *stop) => return,
                    _ = ticks.tick() => {}
                }
                work().await;
            }
        })
    }
}
#[cfg(feature = "async-server")]
pub use sweep::{TranscriptIndex, spawn_periodic, sweep_transcripts};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_and_surplus_transcripts_go_oldest_first_and_used_ones_stay() {
        let stored = |id: u128, size, modified_ms| StoredTranscript {
            id: Uuid::from_u128(id),
            size,
            modified_ms,
        };
        let completed = |at_ms| TranscriptUse::Completed { at_ms };
        let uses = HashMap::from([
            (Uuid::from_u128(1), TranscriptUse::InUse),
            (Uuid::from_u128(2), completed(900)),
            (Uuid::from_u128(3), completed(100)),
            (Uuid::from_u128(4), completed(950)),
            (Uuid::from_u128(5), TranscriptUse::Pruned),
        ]);
        let all = || {
            vec![
                stored(1, 50, 0),
                stored(2, 10, 0),
                stored(3, 10, 990),
                stored(4, 10, 0),
                stored(5, 10, 990),
                stored(6, 10, 940),
            ]
        };
        for (target_bytes, expected) in [
            (1000, vec![5, 3]),
            (80, vec![5, 3]),
            (79, vec![5, 3, 2]),
            (65, vec![5, 3, 2, 6]),
            (0, vec![5, 3, 2, 6, 4]),
        ] {
            let limits = SweepLimits {
                ttl_ms: 500,
                target_bytes,
            };
            let removed = transcripts_to_remove(all(), &uses, 1000, limits);
            let expected: Vec<_> = expected.into_iter().map(Uuid::from_u128).collect();
            assert_eq!(removed, expected, "{target_bytes}");
        }
    }
}
