use std::collections::BTreeMap;

use foreman_contract::pr_attention::{PrAttention, PrAttentionDetail};
use foreman_protocol::events::PrAttentionEvidence;
use foreman_protocol::{PrAttentionReason, WatchEvent};
use serde::{Deserialize, Serialize};

use super::Signals;
use super::pulls::PullState;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct AttentionState(#[serde(default)] BTreeMap<u64, Vec<Attention>>);

#[derive(Clone, Deserialize, Serialize)]
struct Attention {
    reason: PrAttentionReason,
    #[serde(default)]
    evidence: PrAttentionEvidence,
}

impl AttentionState {
    pub(super) fn new(records: Vec<PrAttention>) -> Self {
        let mut state = Self::default();
        for record in records {
            state
                .0
                .entry(record.pr)
                .or_default()
                .push(Attention::from(record));
        }
        state
    }

    pub(super) fn reconcile(
        mut self,
        old: Option<&Self>,
        pulls: (&PullState, &PullState),
        disarmed_limit: Option<u64>,
        signal: &mut Signals<'_>,
    ) -> Self {
        let Some(old) = old else {
            return self.into_baseline();
        };
        let (current, previous) = pulls;
        for (&pr, pull) in &current.open {
            let before = old.0.get(&pr).map_or(&[][..], Vec::as_slice);
            let records = self.0.entry(pr).or_default();
            if let Some(limit) = disarmed_limit
                && !pull.armed
                && !records
                    .iter()
                    .any(|a| a.reason == PrAttentionReason::Disarmed)
                && (previous.open.get(&pr).is_some_and(|p| p.armed)
                    || before.iter().any(Attention::recent_disarm))
            {
                let owner_issues = records
                    .first()
                    .map_or_else(|| pull.issues.clone(), |a| a.evidence.owner_issues.clone());
                records.push(Attention {
                    reason: PrAttentionReason::Disarmed,
                    evidence: PrAttentionEvidence {
                        head_sha: Some(pull.head_sha.clone()),
                        owner_issues,
                        minutes: Some(0),
                        limit: Some(limit),
                        alert: Some(false),
                        ..PrAttentionEvidence::default()
                    },
                });
            }
            emit_attention(pr, before, records, signal);
        }
        self.into_baseline()
    }

    fn into_baseline(mut self) -> Self {
        for attention in self.0.values_mut().flatten() {
            attention.evidence.minutes = None;
        }
        self.0.retain(|_, records| !records.is_empty());
        self
    }
}

fn emit_attention(pr: u64, before: &[Attention], after: &[Attention], signal: &mut Signals<'_>) {
    if after.is_empty() && !before.is_empty() {
        signal.events.push(WatchEvent::PrAttentionChanged {
            repo: signal.repo.to_owned(),
            pr_number: pr,
            reason: None,
            evidence: Box::default(),
            ts_unix: signal.now,
        });
    }
    for observation in after {
        if !before.iter().any(|old| observation.matches(old)) {
            signal.events.push(WatchEvent::PrAttentionChanged {
                repo: signal.repo.to_owned(),
                pr_number: pr,
                reason: Some(observation.reason),
                evidence: Box::new(observation.evidence.clone()),
                ts_unix: signal.now,
            });
        }
    }
}

impl Attention {
    fn recent_disarm(&self) -> bool {
        self.reason == PrAttentionReason::Disarmed && self.evidence.alert == Some(false)
    }

    fn matches(&self, old: &Self) -> bool {
        if self.reason != old.reason {
            return false;
        }
        let mut identity = self.evidence.clone();
        identity.minutes = None;
        identity == old.evidence
    }
}

impl From<PrAttention> for Attention {
    fn from(record: PrAttention) -> Self {
        let mut evidence = PrAttentionEvidence {
            head_sha: Some(record.head),
            owner_issues: record.owner.issues,
            ..PrAttentionEvidence::default()
        };
        let reason = match record.detail {
            PrAttentionDetail::Disarmed {
                minutes,
                alert,
                limit,
            } => {
                evidence.minutes = Some(minutes);
                evidence.alert = Some(alert);
                evidence.limit = Some(limit);
                PrAttentionReason::Disarmed
            }
            PrAttentionDetail::CleanDisarmed => PrAttentionReason::CleanDisarmed,
            PrAttentionDetail::ReviewRoundsExceeded { rounds, limit } => {
                evidence.rounds = Some(rounds);
                evidence.limit = Some(limit);
                PrAttentionReason::ReviewRoundsExceeded
            }
            PrAttentionDetail::ReviewBlocked { mut exited_issues } => {
                exited_issues.sort_unstable();
                evidence.exited_issues = exited_issues;
                PrAttentionReason::ReviewBlocked
            }
            PrAttentionDetail::ReviewStalled {
                minutes,
                limit,
                since,
            } => {
                evidence.minutes = Some(minutes);
                evidence.limit = Some(limit);
                evidence.since = Some(since);
                PrAttentionReason::ReviewStalled
            }
            PrAttentionDetail::RequiredCheckMissing {
                mut missing,
                mut exited_issues,
            } => {
                missing.sort_unstable();
                exited_issues.sort_unstable();
                evidence.missing = missing;
                evidence.exited_issues = exited_issues;
                PrAttentionReason::RequiredCheckMissing
            }
            PrAttentionDetail::Conflicting { .. } => PrAttentionReason::Conflicting,
        };
        Self { reason, evidence }
    }
}
