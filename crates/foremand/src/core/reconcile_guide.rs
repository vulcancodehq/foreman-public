use foreman_protocol::{LaneResumeReason, NoticeKind};

use super::{ReconcileAction, ReconcileActionEntry};

const STUCK_LANE_GUIDE: &str = "references/playbook-stuck-lane-ladder.md#stuck-lane-ladder";

pub(crate) fn reconcile_action_entry(repo: &str, action: ReconcileAction) -> ReconcileActionEntry {
    let (guide, command) = match &action {
        ReconcileAction::VerifyMergedPr { .. } => (
            "references/post-merge-checks.md#post-merge-checks",
            Some(format!("foreman verify {repo} --json")),
        ),
        ReconcileAction::WakeConflict { issue, .. } => {
            wake_guide(repo, *issue, LaneResumeReason::Conflict)
        }
        ReconcileAction::WakeCheckFailed { issue, .. } => {
            wake_guide(repo, *issue, LaneResumeReason::CheckFailed)
        }
        ReconcileAction::WakeReviewChangesRequested { issue, .. } => {
            wake_guide(repo, *issue, LaneResumeReason::ReviewChangesRequested)
        }
        ReconcileAction::InspectStalledLane { .. } => (STUCK_LANE_GUIDE, None),
        ReconcileAction::ReviewNotice { kind, .. } => {
            let guide = match kind {
                NoticeKind::Info | NoticeKind::Warning => {
                    "references/playbook-running-lane-notices.md#running-lane-notices"
                }
                NoticeKind::ActionRequired => {
                    "references/durable-writes-founder-notification.md#founder-notification"
                }
                NoticeKind::Stall => STUCK_LANE_GUIDE,
                NoticeKind::Health | NoticeKind::Release => {
                    "references/playbook-main-incident.md#main-incident"
                }
                NoticeKind::RateLimit => "references/event-rate-limit-alert.md#rate_limit_alert",
            };
            (guide, None)
        }
    };
    ReconcileActionEntry {
        action,
        guide: Some(guide.to_owned()),
        command,
    }
}

fn wake_guide(
    repo: &str,
    issue: Option<u64>,
    reason: LaneResumeReason,
) -> (&'static str, Option<String>) {
    (
        STUCK_LANE_GUIDE,
        issue.map(|issue| {
            format!("foreman resume {repo} {issue} --reason {reason} --dry-run --json")
        }),
    )
}
