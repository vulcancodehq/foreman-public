//! Decides what the required reviewers of one PR head say together. Anything short of an approval
//! from every required reviewer refuses the merge.

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU64;

use data_encoding::HEXLOWER;
use foreman_protocol::{HarnessKind, wire_enum};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::config::{ReviewMode, ReviewerEffort, ReviewerProfile};
use crate::prompt::WORKFLOW_CHECKLIST;
use crate::split::Concern;
use crate::store::ReviewVerdict;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredTrackSpec {
    pub reviewer_id: String,
    pub backend: HarnessKind,
    pub model: String,
    pub effort: ReviewerEffort,
}

impl From<&ReviewerProfile> for RequiredTrackSpec {
    fn from(profile: &ReviewerProfile) -> Self {
        Self {
            reviewer_id: profile.reviewer_id.clone(),
            backend: profile.backend,
            model: profile.model.clone(),
            effort: profile.effort,
        }
    }
}

/// How the policy lets a review run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelModePolicy {
    pub review_mode: ReviewMode,
    pub split_min_lines: Option<NonZeroU64>,
    /// The concerns that every approval must have reviewed separately. Only a split review does that,
    /// so this is empty unless the policy always splits.
    pub required_concerns: Vec<String>,
    /// The comparison changes workflow files, so every review gets the workflow checklist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow_checklist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelPolicySnapshot {
    /// Changes whenever a required track, how reviews run or an applied checklist changes.
    pub policy_rev: String,
    pub tracks: Vec<RequiredTrackSpec>,
    pub mode: PanelModePolicy,
}

impl PanelPolicySnapshot {
    /// The order of `secondary` does not matter. The first profile of a repeated ID counts.
    pub fn from_profiles(
        primary: &ReviewerProfile,
        secondary: &[ReviewerProfile],
        review_mode: ReviewMode,
        split_min_lines: Option<NonZeroU64>,
    ) -> Self {
        let mut others: Vec<_> = secondary.iter().collect();
        others.sort_by_key(|profile| &profile.reviewer_id);
        let mut seen = HashSet::new();
        let tracks: Vec<RequiredTrackSpec> = std::iter::once(primary)
            .chain(others)
            .filter(|profile| seen.insert(&profile.reviewer_id))
            .map(Into::into)
            .collect();
        let fields: Vec<_> = tracks
            .iter()
            .map(|track| json!([track.reviewer_id, track.backend, track.model, track.effort]))
            .collect();
        let required_concerns = match review_mode {
            ReviewMode::Split => Concern::ALL.map(|concern| concern.to_string()).to_vec(),
            ReviewMode::Single | ReviewMode::Auto => Vec::new(),
        };
        let canonical =
            json!([fields, review_mode, split_min_lines, required_concerns]).to_string();
        Self {
            policy_rev: HEXLOWER.encode(&Sha256::digest(canonical)),
            tracks,
            mode: PanelModePolicy {
                review_mode,
                split_min_lines,
                required_concerns,
                workflow_checklist: false,
            },
        }
    }

    pub fn requires(&self, reviewer_id: &str) -> bool {
        let mut tracks = self.tracks.iter();
        tracks.any(|track| track.reviewer_id == reviewer_id)
    }

    pub fn with_workflow_checklist(mut self) -> Self {
        let canonical = json!([self.policy_rev, WORKFLOW_CHECKLIST]).to_string();
        self.policy_rev = HEXLOWER.encode(&Sha256::digest(canonical));
        self.mode.workflow_checklist = true;
        self
    }
}

/// Whether any path is under `.github/workflows` or is `.github/foreman.yml`, in any letter case.
pub fn touches_workflow_policy_files(paths: &[String]) -> bool {
    paths.iter().any(|path| {
        let path = path.to_ascii_lowercase();
        let mut segments = path.split('/').filter(|part| !matches!(*part, "" | "."));
        segments.next() == Some(".github")
            && match segments.next() {
                Some("workflows") => true,
                Some("foreman.yml") => segments.next().is_none(),
                _ => false,
            }
    })
}

/// The comparison that a panel reviews. An approval of another head or merge base never counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelHeadAnchor {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub merge_base_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrackHeadStatus {
    Missing,
    Active {
        job_id: String,
    },
    Approved {
        round: u32,
        base_sha: String,
        base_ref_name: String,
        merge_base_sha: String,
    },
    ChangesRequested {
        round: u32,
    },
    CommentOnly {
        round: u32,
    },
    Failed {
        job_id: String,
        error_code: Option<String>,
    },
}

impl TrackHeadStatus {
    /// The verdict of a review that still counts.
    pub const fn verdict(&self) -> Option<ReviewVerdict> {
        match self {
            Self::Approved { .. } => Some(ReviewVerdict::Approve),
            Self::ChangesRequested { .. } => Some(ReviewVerdict::RequestChanges),
            Self::CommentOnly { .. } => Some(ReviewVerdict::Comment),
            Self::Missing | Self::Active { .. } | Self::Failed { .. } => None,
        }
    }
}

wire_enum!(
    "snake_case",
    pub enum AggregatePanelState {
        InProgress,
        Approved,
        ChangesRequested,
        FailedClosed,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AggregateDecision {
    Approved,
    ChangesRequested { blocking_tracks: Vec<String> },
    FailedClosed { failed_tracks: Vec<String> },
    InProgress { pending_tracks: Vec<String> },
}

impl AggregateDecision {
    pub const fn state(&self) -> AggregatePanelState {
        match self {
            Self::Approved => AggregatePanelState::Approved,
            Self::ChangesRequested { .. } => AggregatePanelState::ChangesRequested,
            Self::FailedClosed { .. } => AggregatePanelState::FailedClosed,
            Self::InProgress { .. } => AggregatePanelState::InProgress,
        }
    }

    /// `None` while the check must stay open.
    pub const fn github_check_conclusion(&self) -> Option<&'static str> {
        match self {
            Self::Approved => Some("success"),
            Self::ChangesRequested { .. } => Some("action_required"),
            Self::FailedClosed { .. } => Some("failure"),
            Self::InProgress { .. } => None,
        }
    }

    pub const fn merge_plan_refusal(&self) -> Option<&'static str> {
        match self {
            Self::Approved => None,
            Self::ChangesRequested { .. } => Some("review-changes-requested"),
            Self::FailedClosed { .. } => Some("review-failed-closed"),
            Self::InProgress { .. } => Some("review-pending"),
        }
    }
}

/// Requested changes outrank a failure, and a failure outranks a review that is still to come. An
/// empty panel fails closed.
pub fn evaluate_panel(
    required: &[RequiredTrackSpec],
    observed: &BTreeMap<String, TrackHeadStatus>,
) -> AggregateDecision {
    if required.is_empty() {
        return AggregateDecision::FailedClosed {
            failed_tracks: vec!["<none>".to_owned()],
        };
    }
    let (mut blocking_tracks, mut failed_tracks, mut pending_tracks) = (vec![], vec![], vec![]);
    for RequiredTrackSpec { reviewer_id, .. } in required {
        let tracks = match observed.get(reviewer_id) {
            Some(TrackHeadStatus::Approved { .. }) => continue,
            Some(TrackHeadStatus::ChangesRequested { .. }) => &mut blocking_tracks,
            Some(TrackHeadStatus::Failed { .. } | TrackHeadStatus::CommentOnly { .. }) => {
                &mut failed_tracks
            }
            Some(TrackHeadStatus::Active { .. } | TrackHeadStatus::Missing) | None => {
                &mut pending_tracks
            }
        };
        tracks.push(reviewer_id.clone());
    }
    if !blocking_tracks.is_empty() {
        AggregateDecision::ChangesRequested { blocking_tracks }
    } else if !failed_tracks.is_empty() {
        AggregateDecision::FailedClosed { failed_tracks }
    } else if !pending_tracks.is_empty() {
        AggregateDecision::InProgress { pending_tracks }
    } else {
        AggregateDecision::Approved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str) -> ReviewerProfile {
        ReviewerProfile {
            reviewer_id: id.to_owned(),
            backend: HarnessKind::Claude,
            model: "opus".to_owned(),
            effort: ReviewerEffort::High,
        }
    }

    fn policy(secondary: &[ReviewerProfile]) -> PanelPolicySnapshot {
        let lines = NonZeroU64::new(400);
        PanelPolicySnapshot::from_profiles(&profile("primary"), secondary, ReviewMode::Auto, lines)
    }

    #[test]
    fn the_policy_revision_follows_the_panel_and_not_the_order_it_is_configured_in() {
        let panel = policy(&[profile("b"), profile("a"), profile("b"), profile("primary")]);
        let ids: Vec<_> = panel
            .tracks
            .iter()
            .map(|t| t.reviewer_id.as_str())
            .collect();
        assert_eq!(ids, ["primary", "a", "b"]);
        assert_eq!(panel, policy(&[profile("a"), profile("b")]));
        assert!(panel.mode.required_concerns.is_empty());

        let (primary, lines) = (profile("primary"), NonZeroU64::new(400));
        let stronger = ReviewerProfile {
            effort: ReviewerEffort::Xhigh,
            ..profile("primary")
        };
        let split = PanelPolicySnapshot::from_profiles(&primary, &[], ReviewMode::Split, lines);
        let concerns = ["correctness", "compatibility"];
        assert_eq!(split.mode.required_concerns, concerns);
        let checked = panel.clone().with_workflow_checklist();
        assert_eq!(checked.tracks, panel.tracks);
        let revisions = HashSet::from([
            checked.policy_rev,
            panel.policy_rev,
            policy(&[profile("a")]).policy_rev,
            policy(&[]).policy_rev,
            split.policy_rev,
            PanelPolicySnapshot::from_profiles(&primary, &[], ReviewMode::Auto, None).policy_rev,
            PanelPolicySnapshot::from_profiles(&stronger, &[], ReviewMode::Auto, lines).policy_rev,
        ]);
        assert_eq!(revisions.len(), 7);
    }

    #[test]
    fn only_workflow_files_and_the_foreman_configuration_are_workflow_policy_files() {
        for (path, expected) in [
            (".github/workflows/ci.yml", true),
            (".github/workflows/nested/notes.md", true),
            (".github/workflows", true),
            (".GitHub/Workflows/CI.YML", true),
            ("./.github//foreman.yml", true),
            (".github/Foreman.yml", true),
            (".github/foreman.yml/other", false),
            (".github/dependabot.yml", false),
            (".github/workflows-old/ci.yml", false),
            ("docs/.github/workflows/ci.yml", false),
            ("src/main.rs", false),
        ] {
            let paths = ["README.md".to_owned(), path.to_owned()];
            assert_eq!(touches_workflow_policy_files(&paths), expected, "{path}");
        }
        assert!(!touches_workflow_policy_files(&[]));
    }

    #[test]
    fn only_an_approval_from_every_required_track_approves() {
        let approved = TrackHeadStatus::Approved {
            round: 1,
            base_sha: "base".to_owned(),
            base_ref_name: "main".to_owned(),
            merge_base_sha: "mb".to_owned(),
        };
        let job_id = "job".to_owned();
        let failed = TrackHeadStatus::Failed {
            job_id: job_id.clone(),
            error_code: None,
        };
        let active = TrackHeadStatus::Active { job_id };
        let changes = TrackHeadStatus::ChangesRequested { round: 1 };
        let comment = TrackHeadStatus::CommentOnly { round: 1 };
        let missing = TrackHeadStatus::Missing;
        let success = ("approved", Some("success"), None);
        let failure = (
            "failed_closed",
            Some("failure"),
            Some("review-failed-closed"),
        );
        let pending = ("in_progress", None, Some("review-pending"));
        let refused = Some("review-changes-requested");
        let blocked = ("changes_requested", Some("action_required"), refused);
        let required = policy(&[profile("second")]).tracks;
        for (one, other, expected) in [
            (&approved, &approved, success),
            (&approved, &failed, failure),
            (&approved, &comment, failure),
            (&active, &failed, failure),
            (&approved, &missing, pending),
            (&approved, &active, pending),
            (&approved, &changes, blocked),
            (&changes, &failed, blocked),
            (&changes, &active, blocked),
        ] {
            for (primary, second) in [(one, other), (other, one)] {
                let observed = [
                    ("primary", primary),
                    ("second", second),
                    ("retired", &changes),
                ]
                .map(|(id, status)| (id.to_owned(), status.clone()));
                let decision = evaluate_panel(&required, &observed.into());
                let (state, conclusion) = (decision.state(), decision.github_check_conclusion());
                let actual = (state.as_str(), conclusion, decision.merge_plan_refusal());
                assert_eq!(actual, expected, "{primary:?} {second:?}");
            }
        }
    }

    #[test]
    fn the_decision_names_the_tracks_that_hold_it_back() {
        let required = policy(&[profile("b"), profile("a")]).tracks;
        assert_eq!(
            evaluate_panel(&required, &BTreeMap::new()),
            AggregateDecision::InProgress {
                pending_tracks: ["primary", "a", "b"].map(str::to_owned).to_vec()
            }
        );
        assert_eq!(
            evaluate_panel(&[], &BTreeMap::new()),
            AggregateDecision::FailedClosed {
                failed_tracks: vec!["<none>".to_owned()]
            }
        );
    }
}
