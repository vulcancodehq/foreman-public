use std::collections::{HashMap, HashSet};

use super::overlap::conflicts;
use super::{LaneFootprint, Occupant, Plan, issue_foreman_info, lane_conflicts, running_work};
use crate::config::ForemanConfig;
use crate::lint::filed_specs::declaration_paths;
use crate::snapshot::{Issue, Snapshot, open_blocker_names};

/// Inputs for choosing the refinements that one wake pass starts next.
pub struct RefinementSelection<'a> {
    pub snapshot: &'a Snapshot,
    pub config: &'a ForemanConfig,
    pub plan: &'a Plan,
    /// The same running set that produced `plan`.
    pub running: &'a HashSet<u64>,
    pub written: &'a HashSet<u64>,
    pub in_progress: &'a HashSet<u64>,
}

impl RefinementSelection<'_> {
    /// Returns the live refinement capacity left after this wake's reservations. An issue that is
    /// already ready or running is not reserved again, because the plan counts it. A written issue
    /// that is no longer open in the snapshot reserves nothing.
    pub fn free_capacity(&self) -> usize {
        let counted = |number: &u64| {
            self.plan.ready.iter().any(|item| item.number == *number)
                || self
                    .plan
                    .running
                    .iter()
                    .any(|item| item.issue == Some(*number))
        };
        let reserved = self.reserved().filter(|number| !counted(number)).count();
        self.plan.refinement.count.saturating_sub(reserved)
    }

    /// Returns every ranked refine-ahead issue. The plan's public list stops at its budget.
    pub fn ahead_candidates(&self) -> &[u64] {
        &self.plan.ahead_pool.ranked
    }

    fn reserved(&self) -> impl Iterator<Item = &u64> {
        let open: HashSet<u64> = self.snapshot.issues.iter().map(|i| i.number).collect();
        self.written
            .iter()
            .filter(move |number| open.contains(number) && !self.in_progress.contains(number))
            .chain(self.in_progress)
    }

    /// Picks up to `limit` issues whose lanes conflict neither with each other nor with running,
    /// admitted, written, in-progress or `repairs` issues. Ranked `ordinary` issues come first;
    /// `ahead` issues take what is left, within the refine-ahead budget. Paths that an issue
    /// without a lane only mentions change the order in a group, never the eligibility.
    pub fn select(
        &self,
        repairs: &[u64],
        ordinary: &[u64],
        ahead: &[u64],
        limit: usize,
    ) -> Vec<u64> {
        let issues: HashMap<u64, &Issue> = self
            .snapshot
            .issues
            .iter()
            .map(|issue| (issue.number, issue))
            .collect();
        let mut active = ActiveWork {
            config: self.config,
            occupants: running_work(self.snapshot, self.config, self.running, &issues).occupants,
            hints: Vec::new(),
        };
        let occupied = self.plan.batch.iter().chain(self.reserved()).chain(repairs);
        for issue in occupied.filter_map(|number| issues.get(number)) {
            active.add(issue);
        }
        let reserved_ahead = self
            .reserved()
            .filter_map(|number| issues.get(number))
            .filter(|issue| !open_blocker_names(&issue.blocked_by, &self.snapshot.repo).is_empty())
            .count();
        let ahead_budget = self
            .plan
            .ahead_pool
            .lookahead
            .saturating_sub(reserved_ahead);

        let ranked = |numbers: &[u64]| -> Vec<&Issue> {
            numbers
                .iter()
                .filter_map(|number| issues.get(number).copied())
                .collect()
        };
        let mut picked = active.pick(ranked(ordinary), limit);
        let ahead_limit = ahead_budget.min(limit - picked.len());
        picked.extend(active.pick(ranked(ahead), ahead_limit));
        picked
    }
}

struct ActiveWork<'a> {
    config: &'a ForemanConfig,
    occupants: Vec<Occupant>,
    hints: Vec<String>,
}

impl ActiveWork<'_> {
    fn pick(&mut self, mut remaining: Vec<&Issue>, limit: usize) -> Vec<u64> {
        let mut picked = Vec::new();
        while picked.len() < limit {
            remaining.retain(|issue| !self.conflicts_with(issue));
            if remaining.is_empty() {
                break;
            }
            let next = remaining
                .iter()
                .position(|issue| !self.may_overlap(issue))
                .unwrap_or(0);
            let issue = remaining.remove(next);
            self.add(issue);
            picked.push(issue.number);
        }
        picked
    }

    fn add(&mut self, issue: &Issue) {
        match issue_foreman_info(issue).1 {
            Some(lane) => {
                self.occupants
                    .push(Occupant::declared(issue.number, lane, self.config));
            }
            None => self.hints.extend(declaration_paths(issue)),
        }
    }

    fn conflicts_with(&self, issue: &Issue) -> bool {
        let occupants: Vec<&Occupant> = self.occupants.iter().collect();
        issue_foreman_info(issue)
            .1
            .is_some_and(|lane| !lane_conflicts(&lane, &occupants, self.config).is_empty())
    }

    fn may_overlap(&self, issue: &Issue) -> bool {
        let paths = issue_foreman_info(issue).1.map_or_else(
            || declaration_paths(issue),
            |lane: LaneFootprint| lane.touches,
        );
        let mut occupied = self
            .occupants
            .iter()
            .filter_map(|occupant| occupant.lane.as_ref())
            .flat_map(|lane| &lane.touches)
            .chain(&self.hints);
        occupied.any(|entry| paths.iter().any(|path| conflicts(path, entry, self.config)))
    }
}
