//! Turns the comments of the anchor into admissions, cancellations and results.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use foreman_contract::check::{CheckHistory, IssueComment};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::CheckAnomaly;
use serde::Deserialize as _;
use serde_json::json;

use super::probe::Spec;
use crate::error::{CoordError, CoordResult};
use crate::scope::CheckAuthority;
use crate::state::{
    AcceptedResult, AdmittedCheck, CheckLedger, Disposition, NewCheck, ScanUpdate, SeenComment,
};

pub(super) fn parse_time(raw: &str) -> CoordResult<DateTime<Utc>> {
    raw.parse()
        .map_err(|_| CoordError::answer("the observations issue", "a malformed time"))
}

/// The whole second at or after `at`.
fn ceil_secs(at: DateTime<Utc>) -> i64 {
    at.timestamp() + i64::from(at.timestamp_subsec_nanos() > 0)
}

/// The schedule comment as it was admitted, whatever GitHub holds now.
fn admitted_comment(check: &AdmittedCheck) -> CoordResult<IssueComment> {
    serde_json::from_value(json!({
        "id": check.comment_id,
        "body": check.marker,
        "updated_at": DateTime::<Utc>::UNIX_EPOCH,
        "performed_via_github_app": null,
    }))
    .map_err(|error| CoordError::answer("the check store", error))
}

fn flag(comment_id: u64, check_id: Option<&str>, reason: impl Into<String>) -> CheckAnomaly {
    CheckAnomaly {
        comment_id,
        check_id: check_id.map(str::to_owned),
        reason: reason.into(),
    }
}

struct Scan<'a> {
    authority: &'a CheckAuthority<'a>,
    ledger: &'a CheckLedger,
    bodies: BTreeMap<u64, IssueComment>,
    update: ScanUpdate,
}

impl Scan<'_> {
    /// Keeps the comments that may still have an effect, and flags the others that were edited.
    fn take(&mut self, comments: Vec<IssueComment>) {
        for comment in comments {
            let id = comment.id.get();
            self.update.watermark = self.update.watermark.max(Some(comment.updated_at));
            let known = self.ledger.seen.get(&id);
            if let Some(known) = known.filter(|known| known.disposition.is_final()) {
                if known.sha256 != sha256_hex(comment.body.as_bytes()) {
                    let reason = "the comment was edited after it took effect";
                    self.update.anomalies.push(flag(id, None, reason));
                    self.update.seen.push(SeenComment {
                        updated_at: comment.updated_at,
                        disposition: Disposition::EditIgnored,
                        ..known.clone()
                    });
                    continue;
                }
                if known.disposition == Disposition::Admitted {
                    continue;
                }
            }
            self.bodies.insert(id, comment);
        }
    }

    fn saw(&mut self, comment_id: u64, disposition: Disposition) {
        let Some(comment) = self.bodies.get(&comment_id) else {
            return;
        };
        let sha256 = sha256_hex(comment.body.as_bytes());
        let known = self.ledger.seen.get(&comment_id);
        if known.is_some_and(|known| known.sha256 == sha256 && known.disposition == disposition) {
            return;
        }
        self.update.seen.push(SeenComment {
            id: comment_id,
            updated_at: comment.updated_at,
            sha256,
            disposition,
        });
    }

    fn new_check(&self, comment_id: u64) -> Result<NewCheck, String> {
        let comment = self.bodies.get(&comment_id);
        let signed = self
            .authority
            .admit(comment.map_or("", |comment| &comment.body))?;
        Spec::deserialize(&signed.schedule.spec).map_err(|error| error.to_string())?;
        let time = |raw: &str| parse_time(raw).map_err(|error| error.to_string());
        Ok(NewCheck {
            comment_id,
            not_before: ceil_secs(time(&signed.schedule.not_before)?),
            deadline: time(&signed.schedule.deadline)?.timestamp(),
            signed,
        })
    }

    fn derive(&mut self, history: CheckHistory) {
        let admitted: BTreeSet<_> = self.ledger.admitted.iter().map(|c| &c.check_id).collect();
        for anomaly in history.anomalies {
            let is_trusted = anomaly.check_id.is_some();
            let disposition = if is_trusted {
                Disposition::DuplicateIgnored
            } else {
                Disposition::Anomaly
            };
            if !history
                .unmatched_cancels
                .values()
                .any(|id| *id == anomaly.comment_id)
            {
                self.saw(anomaly.comment_id, disposition);
                self.update.anomalies.push(anomaly);
            }
        }
        for check in history.checks {
            let check_id = check.summary.check_id;
            let comment_id = check.schedule_comment_id;
            if !admitted.contains(&check_id) {
                match self.new_check(comment_id) {
                    Ok(new) => {
                        self.saw(comment_id, Disposition::Admitted);
                        self.update.admissions.push(new);
                    }
                    Err(reason) => {
                        self.saw(comment_id, Disposition::Anomaly);
                        let anomaly = flag(comment_id, Some(&check_id), reason);
                        self.update.anomalies.push(anomaly);
                        continue;
                    }
                }
            }
            if let Some(comment_id) = check.cancel_comment_id {
                self.saw(comment_id, Disposition::Cancelled);
                self.update.cancellations.push((check_id, comment_id));
            } else if let (Some(comment_id), Some(result), Some(verdict)) =
                (check.result_comment_id, check.result, check.summary.verdict)
            {
                self.saw(comment_id, Disposition::ResultSeen);
                self.update.results.push(AcceptedResult {
                    check_id,
                    comment_id,
                    verdict,
                    result,
                });
            }
        }
        for (check_id, comment_id) in history.unmatched_cancels {
            self.saw(comment_id, Disposition::Cancelled);
            self.update.cancellations.push((check_id, comment_id));
        }
    }

    fn flag_deleted(&mut self, present: &BTreeSet<u64>) {
        for check in self.ledger.admitted.iter().filter(|check| check.is_pending) {
            if !present.contains(&check.comment_id) {
                let reason = "the schedule comment of a pending check was deleted";
                let anomaly = flag(check.comment_id, Some(&check.check_id), reason);
                self.update.anomalies.push(anomaly);
            }
        }
    }
}

/// Folds new comments onto the admitted schedules, whose terms never change.
pub(super) fn reconcile(
    authority: &CheckAuthority<'_>,
    ledger: &CheckLedger,
    (comments, is_full): (Vec<IssueComment>, bool),
    app_id: u64,
) -> CoordResult<ScanUpdate> {
    let cursor = ledger.cursor.as_ref();
    let cursor = cursor.filter(|cursor| cursor.anchor == Some(authority.anchor));
    let mut scan = Scan {
        authority,
        ledger,
        bodies: BTreeMap::new(),
        update: ScanUpdate {
            is_full,
            watermark: cursor.and_then(|cursor| cursor.watermark),
            ..ScanUpdate::default()
        },
    };
    let present: BTreeSet<_> = comments.iter().map(|comment| comment.id.get()).collect();
    scan.take(comments);
    let admitted = ledger.admitted.iter().map(admitted_comment);
    let mut folded = admitted.collect::<CoordResult<Vec<_>>>()?;
    folded.extend(scan.bodies.values().cloned());
    scan.derive(authority.fold(&folded, app_id));
    if is_full {
        scan.flag_deleted(&present);
    }
    Ok(scan.update)
}
