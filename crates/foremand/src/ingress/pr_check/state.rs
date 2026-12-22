use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use foreman_ipc::config::{read_user_config_bytes, replace_user_config_0600};
use serde::{Deserialize, Serialize};

pub(super) use crate::core::wakes::{MIN_RETRY_SECS, RetryBackoff};
use crate::error::ForemandResult;

use super::PullKey;
use super::publication::{CheckPublication, Delivery, Report};

const MAX_HISTORY_BYTES: usize = 1024 * 1024;
const MAX_HEADS: usize = 32;
const MAX_FAILURES: u8 = 3;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Claim {
    pub(super) head: String,
    pub(super) id: String,
    pub(super) expires_at: i64,
}

#[derive(Deserialize, Serialize)]
enum Outcome {
    Ready,
    #[serde(rename = "Evaluated")]
    LegacyEvaluated,
    Finished,
    Retry {
        failures: u8,
        #[serde(flatten)]
        backoff: RetryBackoff,
    },
    Exhausted,
}

#[derive(Clone, Copy)]
pub(super) enum Availability {
    Ready,
    Deferred(i64),
    Finished,
}

#[derive(Default, Deserialize, Serialize)]
struct History {
    claim: Option<Claim>,
    heads: BTreeMap<String, Outcome>,
    #[serde(default)]
    recent: VecDeque<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    publications: BTreeMap<String, CheckPublication>,
}

impl History {
    fn trim(&mut self) {
        let active = self.claim.as_ref().map(|claim| &claim.head);
        while self.heads.len() > MAX_HEADS {
            let Some(index) = self.recent.iter().position(|head| Some(head) != active) else {
                break;
            };
            if let Some(head) = self.recent.remove(index) {
                self.heads.remove(&head);
                self.publications.remove(&head);
            }
        }
    }

    fn remember(&mut self, head: String, outcome: Outcome) {
        self.recent.retain(|previous| previous != &head);
        self.recent.push_back(head.clone());
        self.heads.insert(head, outcome);
        self.trim();
    }

    fn attempts(&self, head: &str) -> (u8, RetryBackoff) {
        match self.heads.get(head) {
            Some(Outcome::Retry { failures, backoff }) => (*failures, *backoff),
            _ => (0, RetryBackoff::default()),
        }
    }
}

pub(super) struct PullHistory {
    path: PathBuf,
    history: History,
}

impl PullHistory {
    pub(super) fn load(db_path: &Path, key: &PullKey) -> ForemandResult<Self> {
        let path = db_path
            .canonicalize()?
            .with_file_name("pr-checks")
            .join(&key.repo)
            .join(format!("{}.json", key.pr));
        let mut history: History = read_user_config_bytes(&path, MAX_HISTORY_BYTES)
            .map_err(io::Error::other)?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()?
            .unwrap_or_default();
        if history.recent.is_empty() {
            history.recent.extend(history.heads.keys().cloned());
        }
        history.trim();
        Ok(Self { path, history })
    }

    pub(super) fn claim(&self) -> Option<&Claim> {
        self.history.claim.as_ref()
    }

    pub(super) fn set_claim(&mut self, claim: Option<Claim>) {
        self.history.claim = claim;
    }

    pub(super) fn publication(&self, head: &str) -> Option<&CheckPublication> {
        self.history.publications.get(head)
    }

    pub(super) fn set_publication(&mut self, head: String, check: CheckPublication) {
        if !self.history.heads.contains_key(&head) {
            self.history.remember(head.clone(), Outcome::Ready);
        }
        self.history.publications.insert(head, check);
    }

    pub(super) fn record_publication(&mut self, head: &str, report: Report) {
        if let Some(check) = self.history.publications.get_mut(head) {
            check.delivery = Delivery::PendingPublication(report);
        }
    }

    pub(super) fn pending_publications(&self) -> Vec<(String, CheckPublication, Report)> {
        self.history
            .publications
            .iter()
            .filter_map(|(head, check)| {
                let Delivery::PendingPublication(report) = &check.delivery else {
                    return None;
                };
                Some((head.clone(), check.clone(), report.clone()))
            })
            .collect()
    }

    pub(super) fn has_pending_publications(&self) -> bool {
        self.history
            .publications
            .values()
            .any(CheckPublication::pending)
    }

    pub(super) fn availability(&self, head: &str, now: i64) -> Availability {
        match self.history.heads.get(head) {
            Some(Outcome::Finished | Outcome::Exhausted) => Availability::Finished,
            Some(Outcome::Retry { backoff, .. }) if now < backoff.at => {
                Availability::Deferred(backoff.at)
            }
            _ => Availability::Ready,
        }
    }

    pub(super) fn evaluated(&mut self, head: String) {
        self.history.remember(head, Outcome::Finished);
    }

    pub(super) fn reopen_evaluated(&mut self, head: &str) {
        if matches!(self.history.heads.get(head), Some(Outcome::Finished)) {
            self.history.remember(head.to_owned(), Outcome::Ready);
        }
    }

    pub(super) fn deferred(&mut self, head: String, now: i64) -> i64 {
        let (failures, mut backoff) = self.history.attempts(&head);
        let at = backoff.defer(now);
        self.history
            .remember(head, Outcome::Retry { failures, backoff });
        at
    }

    pub(super) fn failed(&mut self, head: String, now: i64) -> Option<i64> {
        let failures = self.history.attempts(&head).0.saturating_add(1);
        if failures >= MAX_FAILURES {
            self.history.remember(head, Outcome::Exhausted);
            None
        } else {
            let at = now.saturating_add(MIN_RETRY_SECS * i64::from(failures));
            self.history.remember(
                head,
                Outcome::Retry {
                    failures,
                    backoff: RetryBackoff::first_at(at),
                },
            );
            Some(at)
        }
    }

    pub(super) fn save(self) -> ForemandResult<Self> {
        let bytes = serde_json::to_vec(&self.history)?;
        if bytes.len() > MAX_HISTORY_BYTES {
            return Err(io::Error::other("PR check history exceeds its size limit").into());
        }
        replace_user_config_0600(&self.path, &bytes)?;
        Ok(self)
    }

    pub(super) fn remove(self) -> ForemandResult<()> {
        match std::fs::remove_file(self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use foreman_ipc::{Clock, IpcError};
    use foreman_protocol::{ERR_CONCURRENCY_LIMIT, RpcError};
    use foreman_test_support::AtomicClock;

    use super::*;
    use crate::ingress::pr_check::DispatchOutcome;
    use crate::ingress::pr_check::publication::RunResponse;

    #[test]
    fn retries_survive_reload_and_only_execution_failures_exhaust_a_head() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::File::create(&db).unwrap();
        let key = PullKey {
            repo: "acme/app".into(),
            pr: 7,
        };
        let head = "a".repeat(40);
        let clock = AtomicClock::new(100);
        for (code, delay) in [
            (ERR_CONCURRENCY_LIMIT, Some(15)),
            (ERR_CONCURRENCY_LIMIT, Some(30)),
            ("cancelled", Some(60)),
            ("connect", Some(120)),
            (ERR_CONCURRENCY_LIMIT, Some(240)),
            (ERR_CONCURRENCY_LIMIT, Some(300)),
            ("cancelled", Some(300)),
            ("workspace_error", Some(15)),
            ("cancelled", Some(15)),
            ("workspace_error", Some(30)),
            ("workspace_error", None),
        ] {
            let now = clock.get();
            let mut history = PullHistory::load(&db, &key).unwrap();
            assert!(matches!(
                history.availability(&head, now),
                Availability::Ready
            ));
            let result = Err(if code == "connect" {
                IpcError::Connect {
                    path: dir.path().join("diag.sock"),
                    source: io::ErrorKind::ConnectionRefused.into(),
                }
            } else {
                IpcError::from_rpc_error(RpcError::new(code, "fixture"))
            });
            let claim = Claim {
                head: head.clone(),
                id: "fixture".into(),
                expires_at: now + 60,
            };
            let retry =
                DispatchOutcome::classify(&claim.id, &result).record(&mut history, claim, now);
            assert_eq!(retry, delay.map(|delay| now + delay));
            history.save().unwrap();
            let reopened = PullHistory::load(&db, &key).unwrap();
            if let Some(at) = retry {
                assert!(
                    matches!(reopened.availability(&head, at - 1), Availability::Deferred(retry_at) if retry_at == at)
                );
                clock.set(at);
            } else {
                assert!(matches!(
                    reopened.availability(&head, now + 86_400),
                    Availability::Finished
                ));
            }
        }
        let mut history = PullHistory::load(&db, &key).unwrap();
        let now = clock.get();
        let successor = "b".repeat(40);
        assert!(matches!(
            history.availability(&successor, now),
            Availability::Ready
        ));
        history.evaluated(successor.clone());
        history.save().unwrap();
        assert!(matches!(
            PullHistory::load(&db, &key)
                .unwrap()
                .availability(&successor, now),
            Availability::Finished
        ));
    }

    #[test]
    fn history_retains_recent_heads_and_the_active_head() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::File::create(&db).unwrap();
        let key = PullKey {
            repo: "acme/app".into(),
            pr: 7,
        };
        let mut history = PullHistory::load(&db, &key).unwrap();
        let active = format!("{:040x}", 1);
        history.evaluated(active.clone());
        history.set_claim(Some(Claim {
            head: active.clone(),
            id: "fixture".into(),
            expires_at: 300,
        }));
        for n in 2..=40 {
            history.evaluated(format!("{n:040x}"));
        }
        history.save().unwrap();
        let reopened = PullHistory::load(&db, &key).unwrap();
        assert_eq!(reopened.history.heads.len(), MAX_HEADS);
        assert!(matches!(
            reopened.availability(&active, 310),
            Availability::Finished
        ));
        assert!(matches!(
            reopened.availability(&format!("{:040x}", 9), 310),
            Availability::Ready
        ));
        assert!(matches!(
            reopened.availability(&format!("{:040x}", 10), 310),
            Availability::Finished
        ));
    }

    #[test]
    fn verified_publication_survives_reload_without_making_the_head_available_to_execute() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::File::create(&db).unwrap();
        let key = PullKey {
            repo: "acme/app".into(),
            pr: 7,
        };
        let head = "a".repeat(40);
        let clock = AtomicClock::new(100);
        let mut history = PullHistory::load(&db, &key).unwrap();
        let legacy = serde_json::json!({"claim": null, "heads": { head.clone(): "Evaluated" }});
        replace_user_config_0600(&history.path, &serde_json::to_vec(&legacy).unwrap()).unwrap();
        history = PullHistory::load(&db, &key).unwrap();
        assert!(matches!(
            history.availability(&head, clock.get()),
            Availability::Ready
        ));
        let response: RunResponse = serde_json::from_value(serde_json::json!({
            "job_id": "fixture", "exit_code": 0, "timed_out": false,
            "verification": {
                "verified": true, "conclusion": "success", "cleanup_ok": true,
                "clean_before": true, "clean_after": true,
                "finished_at": clock.now_utc().to_rfc3339(), "reasons": [],
            }
        }))
        .unwrap();
        let pending = Report::Verified(response.verified().unwrap());
        history.evaluated(head.clone());
        history.set_publication(
            head.clone(),
            CheckPublication {
                name: "check".into(),
                app_id: 7,
                config_commit: "b".repeat(40),
                default_branch: "main".into(),
                round: 1,
                attempt: 2,
                check_run_id: Some(51),
                delivery: Delivery::PendingPublication(pending),
                retry: None,
            },
        );
        history.save().unwrap();
        let reopened = PullHistory::load(&db, &key).unwrap();
        assert!(matches!(
            reopened.availability(&head, clock.get()),
            Availability::Finished
        ));
        let pending = reopened.pending_publications();
        let [(stored_head, check, report)] = pending.as_slice() else {
            panic!("expected one pending publication");
        };
        assert_eq!(stored_head, &head);
        assert_eq!(
            (check.round, check.attempt, check.check_run_id),
            (1, 2, Some(51))
        );
        assert_eq!(
            report.conclusion(),
            Some(foreman_protocol::diag::PrCheckConclusion::Success)
        );
    }
}
