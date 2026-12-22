use std::collections::{BTreeMap, BTreeSet};

use foreman_protocol::{WatchEvent, is_zero_sha, validate_commit_sha};
use foreman_store::PullRecord;
use serde::{Deserialize, Serialize};

use crate::core::LoadedRepoState;

use crate::ingress::DeltaPullMergeState;

use super::{IssueGates, MergeCommits, RepoWatchState, Signals};

#[derive(Default, Deserialize, Serialize)]
pub(super) struct PullState {
    pub(super) open: BTreeMap<u64, OpenPull>,
    merged: BTreeMap<u64, MergedPull>,
    closed: BTreeMap<u64, String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct OpenPull {
    pub(super) issues: Vec<u64>,
    pub(super) head_sha: String,
    branch: String,
    pub(super) armed: bool,
    merge_state: ObservedMergeState,
}

#[derive(Clone, Default, Deserialize, Serialize)]
enum ObservedMergeState {
    #[default]
    Unknown,
    NotBehind,
    Behind(String),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct MergedPull {
    issue: Option<u64>,
    sha: Option<String>,
}

impl PullState {
    pub(super) fn observe(
        rows: &LoadedRepoState,
        merge_commits: &MergeCommits,
        merge_states: Vec<DeltaPullMergeState>,
    ) -> Self {
        let mut observed = Self::default();
        let states: BTreeMap<_, _> = merge_states
            .into_iter()
            .map(|state| (state.number, state))
            .collect();
        for pr in &rows.pulls {
            match pr.state.to_ascii_lowercase().as_str() {
                "open" => {
                    let status = ObservedMergeState::from_evidence(pr, states.get(&pr.number));
                    observed.open.insert(pr.number, OpenPull::new(pr, status));
                }
                "merged" => {
                    observed.merged.insert(
                        pr.number,
                        MergedPull {
                            issue: pr.closing_issues.iter().copied().min().or_else(|| {
                                rows.lanes
                                    .iter()
                                    .filter(|lane| lane.pr_number == Some(pr.number))
                                    .map(|lane| lane.issue)
                                    .min()
                            }),
                            sha: merge_commits.get(&pr.number).cloned(),
                        },
                    );
                }
                "closed" => {
                    observed.closed.insert(pr.number, pr.head_sha.clone());
                }
                _ => {}
            }
        }
        observed
    }

    pub(super) fn remember_merges(
        &mut self,
        old: &Self,
        pull_numbers: &BTreeSet<u64>,
        main_commits: &BTreeSet<String>,
    ) {
        for (&pr, merged) in &old.merged {
            let retained_commit = merged
                .sha
                .as_ref()
                .is_some_and(|sha| main_commits.contains(sha));
            if !pull_numbers.contains(&pr) && !retained_commit {
                continue;
            }
            self.merged
                .entry(pr)
                .and_modify(|next| {
                    if next.sha.is_none() {
                        next.sha.clone_from(&merged.sha);
                    }
                })
                .or_insert_with(|| merged.clone());
        }
    }

    pub(super) fn merge_lookup(&self) -> BTreeMap<&str, u64> {
        self.merged
            .iter()
            .filter_map(|(&pr, entry)| Some((entry.sha.as_deref()?, pr)))
            .collect()
    }

    pub(super) fn diff(
        &mut self,
        old: &RepoWatchState,
        gates: &IssueGates,
        signal: &mut Signals<'_>,
    ) {
        for (&pr, pull) in &mut self.open {
            let previous = old.pulls.open.get(&pr);
            pull.diff(pr, previous, signal);
            for issue in pull.pending_approvals(gates) {
                if previous.is_none_or(|p| !p.pending_approvals(&old.gates).any(|n| n == issue)) {
                    signal.events.push(WatchEvent::ApprovalArmed {
                        repo: signal.repo.to_owned(),
                        pr_number: pr,
                        issue,
                        ts_unix: signal.now,
                    });
                }
            }
        }
        self.diff_terminal(&old.pulls, signal);
    }

    fn diff_terminal(&self, old: &Self, signal: &mut Signals<'_>) {
        for (&pr_number, merge) in &self.merged {
            if !old.merged.contains_key(&pr_number) {
                signal.events.push(WatchEvent::PrMerged {
                    repo: signal.repo.to_owned(),
                    issue: merge.issue,
                    pr_number,
                    merge_sha: merge.sha.clone(),
                    ts_unix: signal.now,
                });
            }
        }
        for (&pr_number, head_sha) in &self.closed {
            if !old.closed.contains_key(&pr_number) && !self.merged.contains_key(&pr_number) {
                signal.events.push(WatchEvent::PrClosed {
                    repo: signal.repo.to_owned(),
                    pr_number,
                    head_sha: head_sha.clone(),
                    ts_unix: signal.now,
                });
            }
        }
    }
}

impl OpenPull {
    fn new(pr: &PullRecord, merge_state: ObservedMergeState) -> Self {
        let mut issues = pr.closing_issues.clone();
        issues.retain(|&issue| issue > 0);
        issues.sort_unstable();
        issues.dedup();
        Self {
            issues,
            head_sha: pr.head_sha.clone(),
            branch: pr.branch.clone(),
            armed: pr.auto_merge,
            merge_state,
        }
    }

    fn diff(&mut self, pr_number: u64, old: Option<&Self>, signal: &mut Signals<'_>) {
        let repo = signal.repo;
        let ts_unix = signal.now;
        match old {
            None => signal.events.push(WatchEvent::PrOpened {
                repo: repo.to_owned(),
                issue: self.issues.first().copied(),
                issues: self.issues.clone(),
                branch: (!self.branch.is_empty()).then(|| self.branch.clone()),
                armed: self.armed,
                pr_number,
                head_sha: self.head_sha.clone(),
                ts_unix,
            }),
            Some(old) if old.issues.is_empty() && !self.issues.is_empty() => {
                signal.events.push(WatchEvent::PrLinked {
                    repo: repo.to_owned(),
                    pr_number,
                    issues: self.issues.clone(),
                    head_sha: self.head_sha.clone(),
                    ts_unix,
                });
            }
            Some(_) => {}
        }
        let same_head = old.filter(|old| old.head_sha.eq_ignore_ascii_case(&self.head_sha));
        if let Some(old) = same_head
            && matches!(self.merge_state, ObservedMergeState::Unknown)
        {
            self.merge_state = old.merge_state.clone();
        }
        if let ObservedMergeState::Behind(base_sha) = &self.merge_state
            && same_head.is_none_or(|old| !matches!(old.merge_state, ObservedMergeState::Behind(_)))
        {
            signal.events.push(WatchEvent::PrBehind {
                repo: repo.to_owned(),
                pr_number,
                head_sha: self.head_sha.clone(),
                base_sha: base_sha.clone(),
                ts_unix,
            });
        }
    }

    fn pending_approvals<'a>(&'a self, gates: &'a IssueGates) -> impl Iterator<Item = u64> + 'a {
        self.issues.iter().copied().filter(|issue| {
            self.armed
                && gates
                    .get(issue)
                    .is_some_and(|labels| labels.contains("needs: approval"))
        })
    }
}

impl ObservedMergeState {
    fn from_evidence(pr: &PullRecord, evidence: Option<&DeltaPullMergeState>) -> Self {
        let Some(evidence) = evidence.filter(|e| e.head_sha.eq_ignore_ascii_case(&pr.head_sha))
        else {
            return Self::Unknown;
        };
        match evidence.status.to_ascii_uppercase().as_str() {
            "BEHIND" => validate_commit_sha(&evidence.base_sha)
                .filter(|sha| !is_zero_sha(sha))
                .map_or(Self::Unknown, Self::Behind),
            "CLEAN" | "DIRTY" | "BLOCKED" | "DRAFT" | "HAS_HOOKS" | "UNSTABLE" => Self::NotBehind,
            _ => Self::Unknown,
        }
    }
}
