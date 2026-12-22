use std::collections::HashSet;

use foreman_contract::body::{
    Amendment, AmendmentUnit, AmendmentUnitKind, amendment_units, find_scope_receipt,
    has_amendment_language, is_live_decision, matching_amendments, normalized_ws_lower,
};
use foreman_protocol::{AuthorityCheckResult, AuthorityDecisionKind, TrackerFounderNotice};

use super::{done_when_items, format_authority_receipt, has_matching_quote};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetectedAmendment {
    pub item: String,
    pub unit_id: Option<String>,
    pub is_decision: bool,
    pub receipt: Option<String>,
    malformed_receipt: bool,
}

impl DetectedAmendment {
    fn new(item: String, unit: Option<&AmendmentUnit>, receipt: Option<String>) -> Self {
        let is_decision = unit.is_some_and(|u| u.kind() == AmendmentUnitKind::Decision);
        let malformed_receipt = is_decision
            && receipt.is_none()
            && unit.is_some_and(|u| {
                u.text.lines().map(str::trim_start).any(|line| {
                    line.starts_with("Authority:") && line != "Authority: founder in session"
                })
            });
        Self {
            item,
            unit_id: unit.and_then(|u| u.id.clone()),
            is_decision,
            receipt,
            malformed_receipt,
        }
    }
}

impl From<Amendment> for DetectedAmendment {
    fn from(amendment: Amendment) -> Self {
        Self::new(amendment.item, Some(&amendment.unit), amendment.receipt)
    }
}

pub(crate) fn has_live_decision_amendment(body: &str, decision_id: &str, item: &str) -> bool {
    is_live_decision(body, decision_id)
        && amendment_units(body).into_iter().any(|unit| {
            unit.id.as_deref() == Some(decision_id)
                && has_amendment_language(&unit.text)
                && has_matching_quote(item, &unit.text)
                && find_scope_receipt(&unit).is_some()
        })
}

pub(crate) fn added_amendments(before: &str, after: &str) -> Vec<DetectedAmendment> {
    let existing: HashSet<_> = amendment_units(before)
        .into_iter()
        .map(|unit| normalized_ws_lower(&unit.text))
        .collect();
    let added: Vec<_> = amendment_units(after)
        .into_iter()
        .filter(|unit| !existing.contains(&normalized_ws_lower(&unit.text)))
        .collect();
    let current = done_when_items(before);
    let after_items = done_when_items(after);
    let retained: HashSet<_> = after_items
        .iter()
        .map(|item| normalized_ws_lower(item))
        .collect();
    let mut found: Vec<_> = matching_amendments(&current, &after_items, &added)
        .into_iter()
        .map(DetectedAmendment::from)
        .collect();
    let decision = added
        .iter()
        .filter(|u| u.kind() == AmendmentUnitKind::Decision)
        .map(|u| (u, find_scope_receipt(u)))
        .reduce(|first, next| {
            if first.1.is_none() && next.1.is_some() {
                next
            } else {
                first
            }
        });

    for item in current {
        let norm = normalized_ws_lower(&item);
        if !retained.contains(&norm)
            && !found
                .iter()
                .any(|a| a.is_decision && normalized_ws_lower(&a.item) == norm)
        {
            let (unit, receipt) = decision
                .as_ref()
                .map_or((None, None), |(u, r)| (Some(*u), r.clone()));
            found.push(DetectedAmendment::new(item, unit, receipt));
        }
    }
    found
}

/// Fail-closed authority verification for every detected scope amendment:
/// requires a `scope-amendment` receipt, an allowed authority decision, and an
/// exact receipt match against `format_authority_receipt(check)`. Never trusts
/// unauthenticated body text such as `Authority: founder in session`.
pub(crate) fn amendment_refusals(
    found: &[DetectedAmendment],
    authority: Option<&AuthorityCheckResult>,
) -> Vec<String> {
    let expected_receipt = authority
        .filter(|c| c.decision == AuthorityDecisionKind::Allow)
        .map(format_authority_receipt);
    found
        .iter()
        .filter_map(|a| {
            let Some(actual_receipt) = a.receipt.as_deref() else {
                if a.malformed_receipt {
                    return Some(format!(
                        "scope-amendment-malformed-receipt: amendment on {:?} has an invalid Authority line; expected a scope-amendment grant receipt",
                        a.item
                    ));
                }
                return Some(format!(
                    "scope-amendment-missing-receipt: amendment on {:?} requires an Authority: scope-amendment receipt",
                    a.item
                ));
            };
            match authority {
                None => Some("scope-amendment-unauthorized: no authority check".to_owned()),
                Some(c) if c.decision != AuthorityDecisionKind::Allow => Some(format!(
                    "scope-amendment-unauthorized: {}",
                    c.reasons
                        .iter()
                        .map(|r| r.reason.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                Some(_) if expected_receipt.as_deref() != Some(actual_receipt) => Some(format!(
                    "scope-amendment-stale-receipt: amendment on {:?} does not match the active scope-amendment authority receipt",
                    a.item
                )),
                Some(_) => None,
            }
        })
        .collect()
}

pub(crate) fn amendment_notices(
    repo: &str,
    issue: u64,
    found: &[DetectedAmendment],
) -> Vec<TrackerFounderNotice> {
    found
        .iter()
        .enumerate()
        .map(|(idx, a)| TrackerFounderNotice {
            key: format!(
                "scope-amendment:{repo}#{issue}:{}:{idx}",
                a.unit_id.as_deref().unwrap_or("edit")
            ),
            message: format!("{repo}#{issue}: scope amendment recorded for {:?}", a.item),
        })
        .collect()
}
