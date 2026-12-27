use std::collections::BTreeSet;

use foreman_contract::body::section;
use foreman_contract::evidence::{EvidenceRepeat, failure_reasons};
use foreman_contract::health::VISUAL_QA_CONTEXTS;
use foreman_contract::pr_attention::branch_issue;
use foreman_protocol::{LaneState, RepoLaneRow};

use super::lanes::{gate_status, occupies_slot};
use super::{Admitted, Engine, Pass};
use crate::error::CoordResult;
use crate::gates::changes_ddl;
use crate::github::{Check, CheckOutcome, Pull, PullFile};
use crate::notify::{Alert, AlertStatus};
use crate::state::HandoffState;

const PAIR_REVIEW: &str = "Pair review";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finding {
    Ready,
    /// Something is still running or unknown.
    Pending,
    /// A review, a check or a conflict needs a fix.
    Broken,
    Armed,
    Founder(AlertStatus),
}

fn lane_of(lanes: &[RepoLaneRow], pr: u64) -> Option<&RepoLaneRow> {
    lanes
        .iter()
        .filter(|lane| lane.pr_number == Some(pr))
        .max_by_key(|lane| lane.attempt_num)
}

fn resting_lane(lanes: &[RepoLaneRow], pr: u64) -> Option<&RepoLaneRow> {
    lane_of(lanes, pr).filter(|lane| {
        !lanes
            .iter()
            .any(|other| other.issue == lane.issue && occupies_slot(other.state))
    })
}

impl Engine {
    pub(super) async fn review_pulls(&self, pass: &Pass) -> CoordResult<bool> {
        let open = self.github.open_pulls().await?;
        let (all_armed, unarmed): (Vec<_>, Vec<_>) = open.iter().partition(|pull| pull.is_armed());
        let mut armed = Vec::new();
        for pull in all_armed {
            if self.should_protect_armed_pull(pass, pull).await {
                armed.push(pull);
            }
        }
        let resting: Vec<_> = unarmed
            .into_iter()
            .filter_map(|pull| Some((pull, resting_lane(&pass.lanes, pull.number)?)))
            .collect();
        let heads = resting
            .iter()
            .map(|(pull, _)| (pull.number, pull.head.sha.clone()))
            .collect();
        self.state.retire_handoffs(heads, self.now()).await?;
        for pull in &armed {
            self.report_armed(pass, pull).await?;
        }
        for pull in &armed {
            self.stop_lanes_of(pass, pull).await?;
        }
        let mut halted = !armed.is_empty();
        for (listed, lane) in resting {
            let live = self.github.issue(lane.issue).await?;
            if let Ok(case) = self.goal.admit(&live.issue) {
                let issue = Admitted { live, case };
                halted |= self.hand_off(pass, &issue, listed.number).await?;
            } else {
                let key = (listed.number, lane.issue, listed.head.sha.as_str());
                self.state
                    .record_handoff(key, HandoffState::Invalidated, None, self.now())
                    .await?;
            }
        }
        Ok(halted)
    }

    /// Fail-closed protective scope check for an open armed PR. When `pr_only_protect_labels` is
    /// empty (default), every armed PR in the repository is protected.
    async fn should_protect_armed_pull(&self, pass: &Pass, pull: &Pull) -> bool {
        let protect_labels = &self.config.pr_only_protect_labels;
        if protect_labels.is_empty() {
            return true;
        }
        if pass
            .lanes
            .iter()
            .any(|lane| lane.pr_number == Some(pull.number))
        {
            return true;
        }
        let Ok(links) = self.github.closing_issues(pull.number).await else {
            return true;
        };
        if !links.open
            || !links.complete
            || !links.head_sha.eq_ignore_ascii_case(&pull.head.sha)
            || is_stale_pull_links(pull.updated_at.as_deref(), links.updated_at.as_deref())
            || links.head_ref.is_empty()
            || pull.head.name.is_empty()
            || links.head_ref != pull.head.name
            || links.issues.is_empty()
        {
            return true;
        }
        let mut linked: BTreeSet<u64> = links.issues.into_iter().collect();
        if let Some(num) = branch_issue(&links.head_ref) {
            linked.insert(num);
        }
        if let Some(num) = branch_issue(&pull.head.name) {
            linked.insert(num);
        }
        if pass.lanes.iter().any(|lane| {
            lane.pr_number.is_none()
                && !matches!(lane.state, LaneState::Retired | LaneState::Merged)
                && linked.contains(&lane.issue)
        }) {
            return true;
        }
        for number in linked {
            let Ok(live) = self.github.issue(number).await else {
                return true;
            };
            if protect_labels.iter().any(|lbl| live.issue.has_label(lbl))
                || self.goal.admit(&live.issue).is_ok()
            {
                return true;
            }
        }
        false
    }

    async fn report_armed(&self, pass: &Pass, pull: &Pull) -> CoordResult<()> {
        let alert = armed_alert(pull);
        let Some(lane) = lane_of(&pass.lanes, pull.number) else {
            self.state.raise(alert, self.now()).await?;
            return Ok(());
        };
        let key = (pull.number, lane.issue, pull.head.sha.as_str());
        let alert = Some(alert.issue(lane.issue));
        self.state
            .record_handoff(key, HandoffState::Invalidated, alert, self.now())
            .await?;
        Ok(())
    }

    async fn stop_lanes_of(&self, pass: &Pass, pull: &Pull) -> CoordResult<()> {
        for lane in &pass.lanes {
            if lane.pr_number == Some(pull.number) && occupies_slot(lane.state) {
                self.services.stop(&lane.attempt_id).await?;
            }
        }
        Ok(())
    }

    async fn hand_off(&self, pass: &Pass, issue: &Admitted, pr: u64) -> CoordResult<bool> {
        let pull = &self.github.pull(pr).await?;
        let head = pull.head.sha.as_str();
        let was_ready =
            self.state.handoff(pull.number, head).await? == Some(HandoffState::ReadyForFounder);
        let source = format!("handoff:{}", pull.number);
        let alert = |status, occurrence: &str| {
            issue
                .alert(status, source.clone(), occurrence)
                .pull(pull.number, head)
        };
        let (state, alert) = match Box::pin(self.examine(pass, pull)).await? {
            Finding::Ready => (
                HandoffState::ReadyForFounder,
                Some(alert(AlertStatus::ReadyForFounder, head)),
            ),
            Finding::Founder(status) => (
                HandoffState::Held,
                Some(alert(status, &format!("{head}:held"))),
            ),
            Finding::Armed => {
                self.report_armed(pass, pull).await?;
                return Ok(true);
            }
            Finding::Broken if was_ready => (
                HandoffState::Invalidated,
                Some(alert(AlertStatus::NeedsDecision, &format!("{head}:broken"))),
            ),
            Finding::Broken | Finding::Pending => (HandoffState::Invalidated, None),
        };
        let key = (pull.number, issue.number(), head);
        self.state
            .record_handoff(key, state, alert, self.now())
            .await?;
        Ok(false)
    }

    async fn examine(&self, pass: &Pass, pull: &Pull) -> CoordResult<Finding> {
        if pull.is_armed() {
            return Ok(Finding::Armed);
        }
        match standing(pass, pull) {
            Finding::Ready => {}
            unfit => return Ok(unfit),
        }
        let mut checks = self.github.checks(&pull.head.sha).await?;
        match self.review_outcome(&checks) {
            Finding::Ready => {}
            unfinished => return Ok(unfinished),
        }
        checks.extend(self.github.statuses(&pull.head.sha).await?);
        match required_outcome(&pass.repo_config.merge.required_checks, &checks) {
            Finding::Ready => {}
            unfinished => return Ok(unfinished),
        }
        let files = self.github.files(pull.number).await?;
        let last = self.github.pull(pull.number).await?;
        Ok(verdict(pass, pull, &last, files.as_deref()))
    }

    fn review_outcome(&self, checks: &[Check]) -> Finding {
        let review = checks.iter().find(|check| {
            check.name == PAIR_REVIEW && check.app_id == Some(self.config.reviewer_app_id)
        });
        match review.map(|check| check.outcome) {
            None | Some(CheckOutcome::Pending) => Finding::Pending,
            Some(CheckOutcome::Passed) => Finding::Ready,
            Some(CheckOutcome::Skipped | CheckOutcome::Failed) => Finding::Broken,
        }
    }
}

pub(super) fn armed_alert(pull: &Pull) -> Alert {
    let head = pull.head.sha.as_str();
    Alert::new(
        AlertStatus::PreArmedPrHalted,
        format!("armed:{}", pull.number),
        head,
    )
    .pull(pull.number, head)
}

fn verdict(pass: &Pass, first: &Pull, last: &Pull, files: Option<&[PullFile]>) -> Finding {
    if last.is_armed() {
        return Finding::Armed;
    }
    if last.head.sha != first.head.sha || last.base.sha != first.base.sha {
        return Finding::Pending;
    }
    match standing(pass, last) {
        Finding::Ready => {}
        unfit => return unfit,
    }
    let complete = files.filter(|files| last.changed_files == Some(files.len()));
    match complete.map(|files| diff_status(pass, files)) {
        Some(None) if has_receipts(pass, last) => Finding::Ready,
        Some(Some(status)) => Finding::Founder(status),
        _ => Finding::Founder(AlertStatus::NeedsDecision),
    }
}

fn standing(pass: &Pass, pull: &Pull) -> Finding {
    if !pull.is_open() {
        return Finding::Pending;
    }
    match pull.mergeable {
        None => Finding::Pending,
        Some(_) if pull.draft => Finding::Pending,
        Some(false) => Finding::Broken,
        Some(true) if pull.base.name != pass.snapshot.repo.default_branch => {
            Finding::Founder(AlertStatus::NeedsDecision)
        }
        Some(true) => Finding::Ready,
    }
}

fn required_outcome(required: &[String], checks: &[Check]) -> Finding {
    let mut pending = false;
    for name in required {
        if VISUAL_QA_CONTEXTS.contains(&name.as_str()) || name == PAIR_REVIEW {
            continue;
        }
        let mut found = checks.iter().filter(|check| &check.name == name).peekable();
        pending |= found.peek().is_none();
        for check in found {
            match check.outcome {
                CheckOutcome::Failed => return Finding::Broken,
                CheckOutcome::Pending => pending = true,
                CheckOutcome::Passed | CheckOutcome::Skipped => {}
            }
        }
    }
    if pending {
        Finding::Pending
    } else {
        Finding::Ready
    }
}

fn has_receipts(pass: &Pass, pull: &Pull) -> bool {
    let body = pull.body.as_deref().unwrap_or_default();
    let is_clear =
        |body: &str, repeat| failure_reasons(Some(body), &pull.head.sha, repeat).is_empty();
    let as_failures = body.replace("Evidence result: pass ", "Evidence result: fail ");
    section(body, "Checks").is_some()
        && !is_clear(&as_failures, EvidenceRepeat::EveryHead)
        && is_clear(body, EvidenceRepeat::EveryHead)
        && is_clear(body, EvidenceRepeat::from_config(&pass.repo_config))
}

fn is_stale_pull_links(observed_at: Option<&str>, live_at: Option<&str>) -> bool {
    let Some(observed_unix) = observed_at.and_then(foreman_store::parse_rfc3339_to_unix) else {
        return true;
    };
    let Some(live_unix) = live_at.and_then(foreman_store::parse_rfc3339_to_unix) else {
        return true;
    };
    live_unix < observed_unix
}

fn diff_status(pass: &Pass, files: &[PullFile]) -> Option<AlertStatus> {
    let names = files.iter().flat_map(|file| {
        std::iter::once(file.filename.as_str()).chain(file.previous_filename.as_deref())
    });
    if let Some(status) = gate_status(pass.gate.check_files(names)) {
        return Some(status);
    }
    let is_unsafe =
        |file: &PullFile| !file.is_complete() || file.patch.as_deref().is_some_and(changes_ddl);
    files
        .iter()
        .any(is_unsafe)
        .then_some(AlertStatus::NeedsDecision)
}
