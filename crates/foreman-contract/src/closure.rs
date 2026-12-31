use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::body::{
    DecisionRecord, Heading, closure_remediation_carrier, headings, normalize_lines,
    outside_fences, parse_decisions, section, verification_marker,
};
use crate::schema::is_valid_calendar_date;
use crate::snapshot::{Issue, IssueState};

pub const GOAL_CLOSURE_CANDIDATE_LIMIT: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum GoalClosureReview {
    NotNeeded {
        reason: GoalClosureNotNeededReason,
    },
    Owed {
        issues: Vec<u64>,
        context: Vec<u64>,
        reasons: Vec<String>,
    },
    Recorded {
        issues: Vec<u64>,
        records: Vec<u64>,
    },
    Unavailable {
        reason: GoalClosureUnavailableReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum GoalClosureNotNeededReason {
    SingleTarget,
    EpicReview,
    NoTargets,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GoalClosureUnavailableReason {
    Transient {
        detail: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_at: Option<String>,
    },
    Permanent {
        detail: String,
    },
}

impl GoalClosureReview {
    pub fn permanent(detail: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: GoalClosureUnavailableReason::Permanent {
                detail: detail.into(),
            },
        }
    }

    pub fn transient(detail: impl Into<String>, retry_at: Option<String>) -> Self {
        Self::Unavailable {
            reason: GoalClosureUnavailableReason::Transient {
                detail: detail.into(),
                retry_at,
            },
        }
    }
}

pub struct GoalClosureIssue {
    pub issue: Issue,
    pub state: IssueState,
    pub state_reason: Option<String>,
}

impl GoalClosureIssue {
    fn reviewable(&self) -> bool {
        self.state == IssueState::Closed
            && self.state_reason.as_deref() == Some("COMPLETED")
            && self.issue.issue_type.as_deref() != Some("Epic")
    }
}

struct ReviewEvidence<'a> {
    issues: &'a BTreeMap<u64, GoalClosureIssue>,
    missing: BTreeSet<u64>,
}

impl<'a> ReviewEvidence<'a> {
    fn read(&mut self, number: u64) -> Option<&'a GoalClosureIssue> {
        let issue = self.issues.get(&number);
        if issue.is_none() {
            self.missing.insert(number);
        }
        issue
    }

    fn epic_covered(
        &mut self,
        issue: &GoalClosureIssue,
    ) -> Result<Option<bool>, GoalClosureReview> {
        let mut parent = issue.issue.parent;
        for _ in 0..256 {
            let Some(number) = parent else {
                return Ok(Some(false));
            };
            let Some(ancestor) = self.read(number) else {
                return Ok(None);
            };
            if ancestor.issue.issue_type.as_deref() == Some("Epic")
                && (ancestor.state == IssueState::Open
                    || section(&ancestor.issue.body, "Closure review").is_some())
            {
                return Ok(Some(true));
            }
            parent = ancestor.issue.parent;
        }
        parent.is_none().then_some(Some(false)).ok_or_else(|| {
            GoalClosureReview::transient("incomplete or cyclic ancestor chain", None)
        })
    }
}

/// Evaluates selected targets with the evidence on hand. Returns the issue numbers still needed.
pub fn goal_closure_review(
    targets: &[u64],
    issues: &BTreeMap<u64, GoalClosureIssue>,
    today: &str,
) -> Result<GoalClosureReview, BTreeSet<u64>> {
    use GoalClosureNotNeededReason::{EpicReview, NoTargets, SingleTarget};
    let mut evidence = ReviewEvidence {
        issues,
        missing: BTreeSet::new(),
    };
    let targets: Vec<_> = targets
        .iter()
        .filter_map(|number| evidence.read(*number))
        .filter(|issue| issue.reviewable())
        .collect();
    if !evidence.missing.is_empty() {
        return Err(evidence.missing);
    }
    if targets.len() < 2 {
        let reason = if targets.is_empty() {
            NoTargets
        } else {
            SingleTarget
        };
        return Ok(GoalClosureReview::NotNeeded { reason });
    }
    let (mut reviewable, mut context) = (Vec::new(), Vec::new());
    for issue in targets {
        match evidence.epic_covered(issue) {
            Ok(Some(true)) => context.push(issue.issue.number),
            Ok(Some(false)) => reviewable.push(issue),
            Err(unavailable) => return Ok(unavailable),
            Ok(None) => {}
        }
    }
    if !evidence.missing.is_empty() {
        return Err(evidence.missing);
    }
    if reviewable.is_empty() {
        return Ok(GoalClosureReview::NotNeeded { reason: EpicReview });
    }
    evaluate_records(&reviewable, context, &mut evidence, today)
}

fn evaluate_records(
    targets: &[&GoalClosureIssue],
    context: Vec<u64>,
    evidence: &mut ReviewEvidence<'_>,
    today: &str,
) -> Result<GoalClosureReview, BTreeSet<u64>> {
    let mut carriers = BTreeMap::new();
    let (mut owed, mut records, mut reasons) = (Vec::new(), BTreeSet::new(), Vec::new());
    for target in targets {
        let issue = &target.issue;
        if let Some(number) = closure_remediation_carrier(&issue.body) {
            let Some(carrier) = evidence.read(number) else {
                continue;
            };
            if carrier_links_remediation(carrier, issue.number, evidence, today) {
                records.insert(number);
                continue;
            }
        }
        let headings = headings(&issue.body);
        if !headings.iter().any(is_goal_review_heading) {
            owed.push(issue.number);
            continue;
        }
        let pointer = goal_records(&issue.body, &headings, &parse_decisions(&issue.body))
            .next()
            .and_then(|record| record.pointer);
        let number = pointer.unwrap_or(issue.number);
        let Some(carrier) = evidence.read(number) else {
            continue;
        };
        let (covers, invalid) = carriers
            .entry(number)
            .or_insert_with(|| carrier_reasons(carrier, evidence, today));
        if invalid.is_empty() && covers.contains(&issue.number) {
            records.insert(number);
        } else {
            owed.push(issue.number);
            reasons.extend(
                invalid
                    .iter()
                    .map(|reason| format!("#{}: {reason}", issue.number)),
            );
            if pointer.is_some() && !covers.contains(&issue.number) {
                reasons.push(format!(
                    "#{}: carrier #{number} does not cover #{}",
                    issue.number, issue.number
                ));
            }
        }
    }
    if !evidence.missing.is_empty() {
        return Err(std::mem::take(&mut evidence.missing));
    }
    Ok(if owed.is_empty() {
        GoalClosureReview::Recorded {
            issues: targets.iter().map(|issue| issue.issue.number).collect(),
            records: records.into_iter().collect(),
        }
    } else {
        GoalClosureReview::Owed {
            issues: owed,
            context,
            reasons,
        }
    })
}

struct GoalRecord {
    covers: Vec<u64>,
    pointer: Option<u64>,
    no_gaps: bool,
    items: Vec<String>,
}

fn is_goal_review_heading(heading: &Heading) -> bool {
    static_regex!(r"(?i)\):\s*goal\s+closure\s+review$").is_match(&heading.text)
}

/// Coordinator goal closure reviews with a unique Decision id, latest first.
fn goal_records<'a>(
    body: &'a str,
    headings: &'a [Heading],
    decisions: &'a DecisionRecord,
) -> impl Iterator<Item = GoalRecord> + 'a {
    let answers = &decisions.answers;
    headings
        .iter()
        .rev()
        .filter(|heading| is_goal_review_heading(heading))
        .filter(|heading| {
            answers.iter().any(|answer| {
                answer.heading == heading.text
                    && answer.who == "coordinator"
                    && answers.iter().filter(|other| other.id == answer.id).count() == 1
            })
        })
        .map(|heading| goal_record(&decision_prose(body, headings, heading)))
}

fn goal_record(prose: &str) -> GoalRecord {
    let (mut rows, items) = review_rows(prose);
    rows.retain(|row| !static_regex!(r"^<!-- foreman-append: [a-f0-9]{64} -->$").is_match(row));
    let pointer = match rows.as_slice() {
        [row] => row
            .strip_prefix("See ")
            .and_then(|row| row.strip_suffix('.'))
            .and_then(issue_reference),
        _ => None,
    };
    let mut covers = rows.iter().filter(|row| row.starts_with("Covers:"));
    let covers = covers
        .next()
        .filter(|_| covers.next().is_none())
        .and_then(|row| {
            static_regex!(r"^Covers: (#[1-9][0-9]*(?:, #[1-9][0-9]*)*)\.$").captures(row)
        })
        .map_or_else(Vec::new, |matched| {
            matched[1].split(", ").filter_map(issue_reference).collect()
        });
    GoalRecord {
        covers,
        pointer,
        no_gaps: rows.contains(&"No gaps found."),
        items,
    }
}

fn decision_prose(body: &str, headings: &[Heading], heading: &Heading) -> String {
    let lines = normalize_lines(body);
    let end = headings
        .iter()
        .find(|next| next.line > heading.line && next.level <= heading.level)
        .map_or(lines.len(), |next| next.line);
    outside_fences(&lines[heading.line + 1..end].join("\n"))
}

/// How many items of each gated kind a closure review lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosureItemCounts {
    pub product_gaps: u64,
    pub production_items: u64,
}

impl ClosureItemCounts {
    fn of(items: &[String]) -> Self {
        let count = |wanted: &str| {
            let kinds = items.iter().filter_map(|item| item_resolution(item));
            kinds.filter(|(kind, _)| *kind == wanted).count() as u64
        };
        Self {
            product_gaps: count("product"),
            production_items: count("production"),
        }
    }
}

/// Counts the items of an Epic's `## Closure review`, or returns `None` without one.
pub fn epic_review_counts(body: &str) -> Option<ClosureItemCounts> {
    let review = section(body, "Closure review")?;
    let prose = outside_fences(&review.content);
    Some(ClosureItemCounts::of(&review_rows(&prose).1))
}

/// Returns the number of issues that the goal closure review under `heading` covers, with its
/// item counts. Returns `None` for a pointer to another carrier, or if the body of `carrier` alone
/// makes the review invalid.
pub fn goal_review_counts(
    carrier: u64,
    body: &str,
    heading: &str,
    today: &str,
) -> Option<(u64, ClosureItemCounts)> {
    let headings = headings(body);
    let text = heading.trim_start_matches('#').trim();
    let heading = headings
        .iter()
        .rfind(|found| found.text == text && is_goal_review_heading(found))?;
    let answers = parse_decisions(body).answers;
    let mut answers = answers.iter().filter(|answer| answer.heading == text);
    if !answers.any(|answer| answer.who == "coordinator") {
        return None;
    }
    let record = goal_record(&decision_prose(body, &headings, heading));
    let valid = record.covers.contains(&carrier)
        && record_body_reasons(body, &record, today, |_, _, _| Vec::new()).is_empty();
    let covered = record.covers.len() as u64;
    valid.then(|| (covered, ClosureItemCounts::of(&record.items)))
}

/// Remediation evidence recorded in an issue's closure reviews.
pub struct ClosureRemediations {
    /// Issues that resolve `product:` items in any recorded Epic or goal closure review.
    pub issues: BTreeSet<u64>,
    /// The issue that carries the goal closure review when this one only points to it.
    pub carrier: Option<u64>,
}

pub fn closure_remediations(body: &str) -> ClosureRemediations {
    let headings = headings(body);
    let issues = section(body, "Closure review")
        .map(|review| outside_fences(&review.content))
        .into_iter()
        .chain(
            headings
                .iter()
                .filter(|heading| is_goal_review_heading(heading))
                .map(|heading| decision_prose(body, &headings, heading)),
        )
        .flat_map(|prose| review_rows(&prose).1)
        .filter_map(|item| product_link(&item))
        .collect();
    ClosureRemediations {
        issues,
        carrier: goal_records(body, &headings, &parse_decisions(body))
            .next()
            .and_then(|record| record.pointer),
    }
}

fn issue_reference(value: &str) -> Option<u64> {
    let digits = value.strip_prefix('#')?;
    digits
        .starts_with(|c| matches!(c, '1'..='9'))
        .then_some(())?;
    digits
        .parse::<u64>()
        .ok()
        .filter(|&n| n <= 9_007_199_254_740_991)
}

fn carrier_reasons(
    carrier: &GoalClosureIssue,
    evidence: &mut ReviewEvidence<'_>,
    today: &str,
) -> (Vec<u64>, Vec<String>) {
    let issue = &carrier.issue;
    let headings = headings(&issue.body);
    let decisions = parse_decisions(&issue.body);
    let Some(record) = goal_records(&issue.body, &headings, &decisions).next() else {
        return (Vec::new(), vec!["no goal closure review recorded".into()]);
    };
    let reasons = record_reasons(carrier, &record, evidence, today);
    (record.covers, reasons)
}

/// Whether a goal closure review on `carrier` that is valid by itself links `remediation`.
fn carrier_links_remediation(
    carrier: &GoalClosureIssue,
    remediation: u64,
    evidence: &mut ReviewEvidence<'_>,
    today: &str,
) -> bool {
    let body = &carrier.issue.body;
    goal_records(body, &headings(body), &parse_decisions(body)).any(|record| {
        let mut links = record.items.iter().filter_map(|item| product_link(item));
        links.any(|link| link == remediation)
            && record_reasons(carrier, &record, evidence, today).is_empty()
    })
}

fn record_reasons(
    carrier: &GoalClosureIssue,
    record: &GoalRecord,
    evidence: &mut ReviewEvidence<'_>,
    today: &str,
) -> Vec<String> {
    let issue = &carrier.issue;
    let mut reasons = Vec::new();
    if !record.covers.contains(&issue.number) {
        reasons.push("carrier requires a Covers: line including itself".into());
    }
    if !carrier.reviewable() {
        reasons.push("carrier is not a reviewed completed target".into());
    }
    let check_link = |kind: &str, index, number| {
        if kind == "product" {
            return Vec::new();
        }
        evidence.read(number).map_or_else(Vec::new, |target| {
            let linked = ClosureSubIssue {
                number,
                body: &target.issue.body,
                labels: &target.issue.labels,
                state_reason: target.state_reason.as_deref(),
            };
            let required = "a local issue carrying needs: human or the foreman-verification marker";
            check_verification(index, number, &[linked], required)
        })
    };
    reasons.extend(record_body_reasons(&issue.body, record, today, check_link));
    reasons
}

/// Checks a goal review against its carrier's body, and leaves linked issues to `check_link`.
fn record_body_reasons(
    body: &str,
    record: &GoalRecord,
    today: &str,
    mut check_link: impl FnMut(&str, usize, u64) -> Vec<String>,
) -> Vec<String> {
    let decisions = parse_decisions(body);
    let mut reasons = Vec::new();
    if headings(body)
        .iter()
        .filter(|h| h.level == 2 && static_regex!(r"(?i)^choices made\b").is_match(&h.text))
        .count()
        != 1
    {
        reasons.push("carrier requires one Choices made section".into());
    }
    if record.items.is_empty() && !record.no_gaps {
        reasons.push("closure review has no items or No gaps found.".into());
    }
    let items = record.items.iter().enumerate();
    reasons.extend(
        items.flat_map(|(idx, item)| {
            item_reasons(idx + 1, item, today, &decisions, &mut check_link)
        }),
    );
    reasons
}

pub struct ClosureReviewInput<'a> {
    pub body: &'a str,
    pub sub_issues: &'a [ClosureSubIssue<'a>],
    pub today: &'a str,
    pub product_links: ProductLinks,
}

/// Evidence available for an Epic's `product:` links, which must name completed direct sub-issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductLinks {
    /// The Epic is already closed, so its recorded links stand unchecked.
    Historical,
    /// Cached sub-issues may lack a state reason; the live close checks it.
    Cached,
    Live,
}

pub struct ClosureSubIssue<'a> {
    pub number: u64,
    pub body: &'a str,
    pub labels: &'a [String],
    pub state_reason: Option<&'a str>,
}

pub fn closure_review_reasons(input: ClosureReviewInput<'_>) -> Vec<String> {
    let Some(review) = section(input.body, "Closure review") else {
        return vec!["no closure review recorded".to_owned()];
    };
    let prose = outside_fences(&review.content);
    let (rows, items) = review_rows(&prose);
    let mut reasons = Vec::new();
    let mut reviewed = rows
        .iter()
        .copied()
        .filter(|r| r.starts_with("Reviewed ") || *r == "Reviewed");
    let date = reviewed
        .next()
        .and_then(|r| r.strip_prefix("Reviewed "))
        .and_then(|r| r.strip_suffix('.'))
        .filter(|d| is_valid_calendar_date(d));
    if date.is_none() || reviewed.next().is_some() {
        reasons.push("closure review requires one Reviewed YYYY-MM-DD. line".to_owned());
    } else if date.is_some_and(|d| d > input.today) {
        reasons.push("closure review Reviewed date is in the future".to_owned());
    }
    if items.is_empty() && !rows.contains(&"No gaps found.") {
        reasons.push("closure review has no items or No gaps found.".to_owned());
    }
    let decisions = parse_decisions(input.body);
    reasons.extend(items.iter().enumerate().flat_map(|(idx, item)| {
        item_reasons(
            idx + 1,
            item,
            input.today,
            &decisions,
            |kind, index, number| {
                if kind == "product" {
                    return check_product(index, number, input.sub_issues, input.product_links);
                }
                let required = "an epic verification sub-issue";
                check_verification(index, number, input.sub_issues, required)
            },
        )
    }));
    reasons
}

fn review_rows(content: &str) -> (Vec<&str>, Vec<String>) {
    let marker = static_regex!(r"^(?:[-*+]|[0-9]+[.)])\s+");
    let mut rows = Vec::new();
    let mut items: Vec<String> = Vec::new();
    let mut continuing = false;
    for line in content.lines().filter(|l| !l.trim().is_empty()) {
        if line.starts_with([' ', '\t'])
            && continuing
            && let Some(item) = items.last_mut()
        {
            item.push(' ');
            item.push_str(line.trim());
            continue;
        }
        let trimmed = line.trim();
        let item = marker
            .find(trimmed)
            .map(|m| trimmed[m.end()..].trim_start());
        continuing = item.is_some();
        items.extend(item.map(str::to_owned));
        rows.push(trimmed);
    }
    (rows, items)
}

fn item_resolution(item: &str) -> Option<(&str, &str)> {
    let (kind, rest) = item.split_once(':')?;
    let resolution = rest
        .match_indices("Resolved:")
        .find_map(|(pos, _)| {
            let before = &rest[..pos];
            (!before.trim().is_empty() && before.ends_with(char::is_whitespace))
                .then(|| rest[pos + "Resolved:".len()..].trim())
        })
        .unwrap_or("");
    Some((kind, resolution))
}

fn linked_issue(resolution: &str) -> Option<u64> {
    resolution
        .strip_prefix('#')
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn product_link(item: &str) -> Option<u64> {
    let (kind, resolution) = item_resolution(item)?;
    linked_issue(resolution).filter(|_| kind == "product")
}

fn item_reasons(
    index: usize,
    item: &str,
    today: &str,
    decisions: &DecisionRecord,
    check_link: impl FnOnce(&str, usize, u64) -> Vec<String>,
) -> Vec<String> {
    let (kind, resolution) = match item_resolution(item) {
        Some(("foreman", _)) => return Vec::new(),
        Some(pair @ ("product" | "production", _)) => pair,
        _ => return vec![format!("closure review item {index} has unknown kind")],
    };
    if let Some(num) = linked_issue(resolution) {
        return check_link(kind, index, num);
    }
    if match kind {
        "product" => founder_accepted(resolution, decisions),
        _ => resolution
            .strip_prefix("observed ")
            .and_then(|s| s.split_once(char::is_whitespace))
            .is_some_and(|(d, tail)| {
                is_valid_calendar_date(d) && d <= today && !tail.trim().is_empty()
            }),
    } {
        Vec::new()
    } else {
        vec![format!("closure review {kind} item {index} is unresolved")]
    }
}

fn founder_accepted(resolution: &str, decisions: &DecisionRecord) -> bool {
    let Some(id) = resolution.strip_prefix("accepted ") else {
        return false;
    };
    let mut matches = decisions.answers.iter().filter(|a| a.id == id);
    matches.next().is_some_and(|a| a.who == "founder")
        && matches.next().is_none()
        && !decisions
            .answers
            .iter()
            .any(|a| a.supersedes.iter().any(|s| s == id))
}

fn check_product(
    index: usize,
    num: u64,
    subs: &[ClosureSubIssue<'_>],
    links: ProductLinks,
) -> Vec<String> {
    if links == ProductLinks::Historical {
        return Vec::new();
    }
    let Some(sub) = subs.iter().find(|sub| sub.number == num) else {
        return vec![format!(
            "closure review product item {index} requires #{num} to be a direct sub-issue"
        )];
    };
    let completed = sub
        .state_reason
        .map_or(links == ProductLinks::Cached, |reason| {
            reason.eq_ignore_ascii_case("COMPLETED")
        });
    if completed {
        Vec::new()
    } else {
        vec![format!(
            "closure review product item {index} requires #{num} closed as completed"
        )]
    }
}

fn check_verification(
    index: usize,
    num: u64,
    subs: &[ClosureSubIssue<'_>],
    required: &str,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut matching = subs.iter().filter(|c| c.number == num);
    if !matching.clone().any(|c| {
        verification_marker(c.body).is_some()
            || c.labels
                .iter()
                .any(|l| l.eq_ignore_ascii_case("needs: human"))
    }) {
        reasons.push(format!(
            "closure review production item {index} requires {required}"
        ));
    }
    if matching.any(|c| {
        c.state_reason
            .is_some_and(|r| r.eq_ignore_ascii_case("NOT_PLANNED"))
    }) {
        reasons.push(format!(
            "closure review production item {index} requires verification not closed as not planned"
        ));
    }
    reasons
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goal::{Expression, Goal, GoalInput, offline_goal_closure_review, resolve_goal};
    use crate::planner::{GoalOutcome, PlanInputs, plan_snapshot};
    use crate::schema::validate_command_result;
    use crate::snapshot::parse_fixture_snapshot_yaml;
    use serde_json::json;

    #[test]
    fn recorded_decision_for_date_and_closure_review_edge_cases() {
        let labels = ["Needs: Human".to_owned()];
        let reviewed = "Reviewed 2026-04-12.";
        let complete = "COMPLETED";
        let verification = "1) production: verify deploy\n  Resolved: #9";
        for (review, evidence, state_reason, valid) in [
            (reviewed, "- production: Resolved: #9", complete, false),
            (reviewed, verification, "not_planned", false),
            (reviewed, verification, complete, true),
            ("Reviewed 2026-04-13.", "No gaps found.", complete, false),
            ("Reviewed 2026-02-29.", "No gaps found.", complete, false),
            (reviewed, "```\nNo gaps found.\n```", complete, false),
        ] {
            let body = format!("## Closure review\n\n{review}\n{evidence}\n");
            let reasons = closure_review_reasons(ClosureReviewInput {
                body: &body,
                sub_issues: &[ClosureSubIssue {
                    number: 9,
                    body: "",
                    labels: &labels,
                    state_reason: Some(state_reason),
                }],
                today: "2026-04-12",
                product_links: ProductLinks::Live,
            });
            assert_eq!(reasons.is_empty(), valid, "{body}\n{reasons:?}");
        }
    }

    fn closed_issue(
        number: u64,
        body: &str,
        reason: &str,
    ) -> Result<GoalClosureIssue, serde_json::Error> {
        Ok(GoalClosureIssue {
            issue: serde_json::from_value(json!({
                "number": number, "body": body, "title": format!("Issue {number}"),
                "type": "Task", "labels": [], "subIssues": [], "blockedBy": []
            }))?,
            state: IssueState::Closed,
            state_reason: Some(reason.into()),
        })
    }

    #[test]
    fn completed_targets_need_valid_carrier_and_sibling_records()
    -> Result<(), Box<dyn std::error::Error>> {
        let carrier = "## Choices made\n### Decision, 2026-04-12 (coordinator; D1): Goal  CLOSURE review\nCovers: #2, #3.\nNo gaps found.";
        let sibling = "## Choices made\n### Decision, 2026-04-12 (coordinator; D1): goal closure review\nSee #2.";
        let later = format!(
            "{carrier}\n### Decision, 2026-04-12 (coordinator; D2): goal closure review\nCovers: #3.\nNo gaps found."
        );
        let invalid = "carrier requires a Covers: line including itself";
        for (carrier, sibling, epic_review, closure, expected) in [
            (
                "",
                "",
                true,
                ["NOT_PLANNED", "DUPLICATE", "NOT_PLANNED"],
                json!({ "status": "not-needed", "reason": "no-targets" }),
            ),
            (
                "",
                "",
                true,
                ["COMPLETED", "NOT_PLANNED", "DUPLICATE"],
                json!({ "status": "not-needed", "reason": "single-target" }),
            ),
            (
                "",
                "",
                true,
                ["COMPLETED"; 3],
                json!({ "status": "owed", "issues": [2, 3], "context": [4], "reasons": [] }),
            ),
            (
                "",
                "",
                false,
                ["COMPLETED"; 3],
                json!({ "status": "owed", "issues": [2, 3, 4], "context": [], "reasons": [] }),
            ),
            (
                carrier,
                sibling,
                true,
                ["COMPLETED"; 3],
                json!({ "status": "recorded", "issues": [2, 3], "records": [2] }),
            ),
            (
                &later,
                sibling,
                true,
                ["COMPLETED"; 3],
                json!({ "status": "owed", "issues": [2, 3], "context": [4], "reasons": [format!("#2: {invalid}"), format!("#3: {invalid}")] }),
            ),
        ] {
            let mut third = closed_issue(4, "", closure[2])?;
            third.issue.parent = Some(8);
            let mut epic = closed_issue(
                8,
                if epic_review { "## Closure review" } else { "" },
                "COMPLETED",
            )?;
            epic.issue.issue_type = Some("Epic".into());
            let evidence = BTreeMap::from([
                (2, closed_issue(2, carrier, closure[0])?),
                (3, closed_issue(3, sibling, closure[1])?),
                (4, third),
                (8, epic),
            ]);
            let review = goal_closure_review(&[2, 3, 4], &evidence, "2026-04-12")
                .map_err(|missing| format!("missing evidence: {missing:?}"))?;
            let json = serde_json::to_value(review)?;
            assert_eq!(json, expected);
            validate_command_result("GoalClosureReview", &json)?;
        }
        Ok(())
    }

    #[test]
    fn completed_remediation_is_recorded_only_by_its_reviewed_carrier()
    -> Result<(), Box<dyn std::error::Error>> {
        let review = |who: &str, id: &str, rows: &str| {
            format!("### Decision, 2026-04-12 ({who}; {id}): goal closure review\n{rows}\n")
        };
        let gap = "- product: gap. Resolved: #5";
        let choices = "## Choices made\n".to_owned();
        let linked = review("coordinator", "D1", &format!("Covers: #2, #3.\n{gap}"));
        let uncovered = review("coordinator", "D1", gap);
        let founder = linked.replace("coordinator", "founder");
        let later = review("coordinator", "D2", "Covers: #2, #3.\nNo gaps found.");
        let epic = format!("## Closure review\nReviewed 2026-04-12.\n{gap}\n");
        let sibling = choices.clone() + &review("coordinator", "D1", "See #2.");
        let marker = crate::body::closure_remediation_marker(2);
        for (carrier, owed) in [
            ([choices.as_str(), &linked, ""], &[][..]),
            ([&choices, &linked, &later], &[]),
            ([&choices, &later, ""], &[5]),
            ([&choices, &uncovered, &later], &[5]),
            ([&choices, &founder, &later], &[5]),
            ([&choices, &later, &epic], &[5]),
            ([&linked, "", ""], &[2, 3, 5]),
        ] {
            let carrier = carrier.concat();
            let evidence = BTreeMap::from([
                (2, closed_issue(2, &carrier, "COMPLETED")?),
                (3, closed_issue(3, &sibling, "COMPLETED")?),
                (5, closed_issue(5, &marker, "COMPLETED")?),
            ]);
            let review = goal_closure_review(&[2, 3, 5], &evidence, "2026-04-12")
                .map_err(|missing| format!("missing evidence: {missing:?}"))?;
            let matches = match &review {
                GoalClosureReview::Recorded { issues, records } => {
                    owed.is_empty() && *issues == [2, 3, 5] && *records == [2]
                }
                GoalClosureReview::Owed { issues, .. } => !owed.is_empty() && issues == owed,
                _ => false,
            };
            assert!(matches, "{carrier}: {review:?}");
        }
        Ok(())
    }

    #[test]
    fn goal_and_epic_reviews_resolve_production_items_alike()
    -> Result<(), Box<dyn std::error::Error>> {
        let marker = "<!-- foreman-verification: issue=2 pr=7 -->";
        let items = "- foreman: note\n- production: verify deploy. Resolved: #9";
        let carrier = format!(
            "## Choices made\n### Decision, 2026-04-12 (coordinator; D1): goal closure review\nCovers: #2, #3.\n{items}"
        );
        let sibling = "## Choices made\n### Decision, 2026-04-12 (coordinator; D1): goal closure review\nSee #2.";
        let epic = format!("## Closure review\n\nReviewed 2026-04-12.\n{items}\n");
        let epic_reasons = |sub_issues: &[ClosureSubIssue<'_>]| {
            closure_review_reasons(ClosureReviewInput {
                body: &epic,
                sub_issues,
                today: "2026-04-12",
                product_links: ProductLinks::Live,
            })
        };
        let names_item = |reasons: &[String]| reasons.iter().any(|r| r.contains("item 2"));
        let mut evidence = BTreeMap::from([
            (2, closed_issue(2, &carrier, "COMPLETED")?),
            (3, closed_issue(3, sibling, "COMPLETED")?),
        ]);
        assert_eq!(
            goal_closure_review(&[2, 3], &evidence, "2026-04-12"),
            Err(BTreeSet::from([9]))
        );
        for (body, label, state_reason, accepted) in [
            (marker, None, "COMPLETED", true),
            (marker, Some("needs: human"), "COMPLETED", true),
            ("", Some("Needs: Human"), "COMPLETED", true),
            (marker, None, "NOT_PLANNED", false),
            (marker, None, "not_planned", false),
            ("", Some("needs: human"), "NOT_PLANNED", false),
            ("", Some("needs: human"), "not_planned", false),
            ("", None, "COMPLETED", false),
            ("", None, "NOT_PLANNED", false),
        ] {
            let case = format!("{body:?} {label:?} {state_reason}");
            let mut target = closed_issue(9, body, state_reason)?;
            target.issue.labels = label.into_iter().map(str::to_owned).collect();
            let epic_reasons = epic_reasons(&[ClosureSubIssue {
                number: 9,
                body,
                labels: &target.issue.labels,
                state_reason: Some(state_reason),
            }]);
            evidence.insert(9, target);
            let review = goal_closure_review(&[2, 3], &evidence, "2026-04-12")
                .map_err(|missing| format!("missing evidence: {missing:?}"))?;
            validate_command_result("GoalClosureReview", &serde_json::to_value(&review)?)?;
            if accepted {
                let recorded = GoalClosureReview::Recorded {
                    issues: vec![2, 3],
                    records: vec![2],
                };
                assert_eq!(review, recorded, "{case}");
                assert!(epic_reasons.is_empty(), "{case}: {epic_reasons:?}");
            } else {
                assert!(
                    matches!(&review, GoalClosureReview::Owed { issues, reasons, .. }
                        if issues == &[2, 3] && names_item(reasons)),
                    "{case}: {review:?}"
                );
                assert!(names_item(&epic_reasons), "{case}: {epic_reasons:?}");
            }
        }
        for state_reasons in [["COMPLETED", "NOT_PLANNED"], ["NOT_PLANNED", "COMPLETED"]] {
            let duplicates = state_reasons.map(|state_reason| ClosureSubIssue {
                number: 9,
                body: marker,
                labels: &[],
                state_reason: Some(state_reason),
            });
            let reasons = epic_reasons(&duplicates);
            assert!(names_item(&reasons), "{state_reasons:?}: {reasons:?}");
        }
        Ok(())
    }

    #[test]
    fn offline_review_and_pending_verification_have_schema_exact_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let reason = |detail| json!({"status":"unavailable", "reason":{"kind":"permanent", "detail":detail}});
        let mut snapshot = parse_fixture_snapshot_yaml(
            "config: |\n  contract: 2\n  areas: [app]\n  control_issue: 1\n  merge:\n    required_checks: [Pair review]\nsnapshot:\n  requiredChecks: [Pair review]\n  issues: [{number: 1}]\n",
        )?;
        snapshot.goal_issues = Some(
            (2..=3)
                .map(|number| {
                    closed_issue(number, "", "COMPLETED").map(|issue| crate::snapshot::GoalIssue {
                        issue: issue.issue,
                        state: issue.state,
                        closing_pulls: None,
                    })
                })
                .collect::<Result<_, _>>()?,
        );
        for (select, expected) in [
            (
                Expression::Issue(2),
                json!({"status":"not-needed","reason":"single-target"}),
            ),
            (
                Expression::Any(vec![Expression::Issue(2), Expression::Issue(3)]),
                reason("offline"),
            ),
            (Expression::Type("Task".into()), reason("offline")),
            (
                Expression::Not(Box::new(Expression::Type("Task".into()))),
                reason("unbounded-expression"),
            ),
        ] {
            let goal = GoalInput {
                goal: Goal { version: 1, select },
            };
            let result = serde_json::to_value(offline_goal_closure_review(&snapshot, &goal))?;
            assert_eq!(result, expected);
            validate_command_result("GoalClosureReview", &result)?;
        }
        let goal = GoalInput {
            goal: Goal {
                version: 1,
                select: Expression::Issue(2),
            },
        };
        let mut inputs = PlanInputs::new("2026-04-12");
        inputs.scope = Some(resolve_goal(&snapshot, &goal)?);
        let mut plan = plan_snapshot(&snapshot, &inputs)?;
        assert_eq!(
            plan.goal.as_ref().map(|goal| goal.outcome),
            Some(GoalOutcome::Completed)
        );
        plan.apply_goal_verification(&snapshot, |_| Some(false));
        let waiting = serde_json::to_value(&plan.goal)?;
        assert_eq!(waiting["remaining"][0]["verified"], false);
        assert_eq!(waiting["outcome"], "waiting");
        assert!(waiting.get("closure_review").is_none());
        validate_command_result("GoalProgress", &waiting)?;
        Ok(())
    }
}
