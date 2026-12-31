//! What earlier rounds of a review loop leave for the next one: which findings are still open, what
//! the reviewer model is told about them, and how its answer settles them.

use std::collections::{HashMap, HashSet};

use foreman_protocol::events::RecurrenceGranularity;
use serde::Serialize;
use uuid::Uuid;

use crate::context::clip_middle;
use crate::store::{
    DiscussionActor, DiscussionTurnRecord, FindingCategory, FindingDisposition, FindingResolution,
    FindingSeverity, LoopRound, ReviewFinding, ReviewScope, ReviewVerdict, SettledFinding,
    is_closed_by,
};

pub const MAX_HISTORY_BYTES: usize = 64 * 1024;
const MAX_FIELD_BYTES: usize = 8_000;

/// Enough to name a finding when every other text is left out.
const MIN_TITLE_BYTES: usize = 200;
const MAX_SHOWN_EXCHANGES: usize = 6;
const MAX_CARRIED_BYTES: usize = 4_000;
const MAX_ALL_CARRIED_BYTES: usize = 128 * 1024;

/// How far apart two findings in a file can be and still concern the same code.
const MAX_HOTSPOT_LINES: u32 = 20;

pub const MIN_BLOAT_ROUNDS: u32 = 2;
const MIN_BLOAT_LINES: u64 = 400;
/// Growth that counts as bloat whatever the first size was.
pub const ABSOLUTE_BLOAT_LINES: u64 = 600;

const CARRIED_OVER: &str = "This review did not settle the finding, so it stays open.";

/// A finding that requests changes and that the reviewer has neither closed nor raised again since
/// its last approval.
#[derive(Debug, Clone)]
pub struct OpenFinding<'a> {
    pub round: u32,
    /// What the reviewer model calls the finding.
    pub label: String,
    pub finding: &'a ReviewFinding,
}

/// Qualifies an ID with its round when historical rounds share it.
struct Labels<'a>(HashMap<&'a str, usize>);

impl<'a> Labels<'a> {
    fn new(rounds: &'a [LoopRound]) -> Self {
        let mut uses = HashMap::new();
        for finding in rounds.iter().flat_map(|r| &r.record.findings) {
            *uses.entry(finding.id.as_str()).or_default() += 1;
        }
        Self(uses)
    }

    fn of(&self, round: &LoopRound, finding: &ReviewFinding) -> String {
        if self.0[finding.id.as_str()] > 1 {
            format!("{}/{}", round.record.round, finding.id)
        } else {
            finding.id.clone()
        }
    }
}

/// Finds an open finding by its label, or by an ID that only one of them has.
fn position_of(open: &[OpenFinding<'_>], reference: &str) -> Option<usize> {
    let only = |matches: &dyn Fn(&OpenFinding<'_>) -> bool| {
        let mut found = open.iter().enumerate().filter(|(_, o)| matches(o));
        found
            .next()
            .filter(|_| found.next().is_none())
            .map(|(i, _)| i)
    };
    only(&|o| o.label == reference).or_else(|| only(&|o| o.finding.id == reference))
}

/// A review answer after the daemon made it agree with itself and with the earlier rounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledReview {
    pub verdict: ReviewVerdict,
    /// The answer's own findings, then those that it ignored.
    pub findings: Vec<ReviewFinding>,
    pub ignored: usize,
    pub resolutions: Vec<SettledFinding>,
}

impl SettledReview {
    /// The findings that the reviewer model itself raised.
    pub fn raised_findings(&self) -> &[ReviewFinding] {
        &self.findings[..self.findings.len() - self.ignored]
    }
}

pub fn turns_of<'a>(
    round: &'a LoopRound,
    finding: &'a ReviewFinding,
) -> impl Iterator<Item = &'a DiscussionTurnRecord> {
    round
        .turns
        .iter()
        .filter(move |turn| turn.finding_id == finding.id)
}

fn is_closed(round: &LoopRound, finding: &ReviewFinding) -> bool {
    is_closed_by(turns_of(round, finding))
}

/// The implementer's last argument when the finding called `label` was disputed, as last recorded by
/// `pair respond`. An answer still stands when a later round only carried the finding over.
pub fn disputed_before<'a>(rounds: &'a [LoopRound], label: &str) -> Option<&'a str> {
    let (position, argument) = last_position(rounds, label)?;
    (position == FindingDisposition::Discuss).then_some(argument)
}

/// Whether the implementer's last position on the finding called `label` disputed or deferred it, so
/// that the reviewer's decision answers an argument.
pub fn argued_before(rounds: &[LoopRound], label: &str) -> bool {
    last_position(rounds, label).is_some_and(|(position, _)| {
        matches!(
            position,
            FindingDisposition::Discuss | FindingDisposition::Maintained
        )
    })
}

fn is_carried_over(finding: &ReviewFinding) -> bool {
    finding.body.ends_with(CARRIED_OVER)
}

/// The implementer's last recorded position on the finding called `label`, with their last message.
fn last_position<'a>(
    rounds: &'a [LoopRound],
    label: &str,
) -> Option<(FindingDisposition, &'a str)> {
    let (mut label, mut earlier) = (label, rounds);
    loop {
        let labels = Labels::new(earlier);
        let (index, finding) = earlier
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, round)| {
                let mut findings = round.record.findings.iter();
                findings
                    .find(|finding| labels.of(round, finding) == label)
                    .map(|finding| (index, finding))
            })?;
        let answers = || {
            turns_of(&earlier[index], finding)
                .filter(|turn| turn.actor == DiscussionActor::Implementer)
        };
        if let Some(position) = answers().filter_map(|turn| turn.disposition).last() {
            return answers().last().map(|turn| (position, turn.body.as_str()));
        }
        if !is_carried_over(finding) {
            return None;
        }
        label = finding.previous.as_deref()?;
        earlier = &earlier[..index];
    }
}

/// Blocking findings that recur on consecutive whole-PR reviews of different heads.
pub struct Recurrence<'a> {
    pub heads: u32,
    pub findings: Vec<&'a ReviewFinding>,
    /// The loosest match in the closest chain of findings that spans every head.
    pub granularity: RecurrenceGranularity,
}

pub const fn reviews_whole_pr(scope: ReviewScope) -> bool {
    matches!(
        scope,
        ReviewScope::Full | ReviewScope::FollowUp | ReviewScope::NewLoop
    )
}

/// Spells a repository path in one way, without reading the file system. `None` names no file.
pub fn normalized_path(path: &str) -> Option<String> {
    let parts: Vec<_> = path
        .trim()
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A finding of one of the rounds, or of the current review as the round after them.
struct Lineage<'a> {
    round: usize,
    finding: &'a ReviewFinding,
    /// The earlier finding that it raises again. It always has a lower index.
    parent: Option<usize>,
    path: Option<String>,
    withdrawn: bool,
}

impl<'a> Lineage<'a> {
    fn trace(rounds: &'a [LoopRound], settled: Option<&'a SettledReview>) -> Vec<Self> {
        let is_withdrawn = |index: usize, finding: &ReviewFinding| {
            rounds.get(index).is_some_and(|round| {
                let now = settled
                    .into_iter()
                    .flat_map(|settled| &settled.resolutions)
                    .find(|s| s.round == round.record.round && s.finding_id == finding.id);
                let last = turns_of(round, finding)
                    .filter(|turn| turn.actor == DiscussionActor::Reviewer)
                    .last();
                now.map(|s| s.resolution.disposition)
                    .or_else(|| last?.disposition)
                    == Some(FindingDisposition::Withdrawn)
            })
        };
        let mut all: Vec<Self> = Vec::new();
        let mut by_id: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut by_label = HashMap::new();
        let answers = rounds.iter().map(|r| r.record.findings.as_slice());
        let current = settled.map(SettledReview::raised_findings);
        for (round, findings) in answers.chain(current).enumerate() {
            let first = all.len();
            all.extend(findings.iter().map(|finding| {
                let parent = finding.previous.as_deref().and_then(|label| {
                    let only = by_id.get(label).filter(|(uses, _)| *uses == 1);
                    only.map(|(_, index)| *index)
                        .or_else(|| by_label.get(label).copied())
                });
                Self {
                    round,
                    finding,
                    parent,
                    path: finding.path.as_deref().and_then(normalized_path),
                    withdrawn: is_withdrawn(round, finding),
                }
            }));
            let number = rounds.get(round).map_or(0, |r| r.record.round);
            for (offset, finding) in findings.iter().enumerate() {
                let index = first + offset;
                by_id.entry(&finding.id).or_insert((0, index)).0 += 1;
                by_label.insert(format!("{number}/{}", finding.id), index);
            }
        }
        for index in (0..all.len()).rev() {
            if let Some(parent) = all[index].parent.filter(|_| all[index].withdrawn) {
                all[parent].withdrawn = true;
            }
        }
        all
    }

    fn is_active(&self) -> bool {
        self.finding.severity.requests_changes()
            && !is_carried_over(self.finding)
            && !self.withdrawn
    }

    fn shared_place(&self, other: &Self) -> Option<RecurrenceGranularity> {
        use RecurrenceGranularity::{File, Hotspot};
        let lines = self.finding.line.zip(other.finding.line);
        let near = lines.is_some_and(|(line, other)| line.abs_diff(other) <= MAX_HOTSPOT_LINES);
        let same_file = self.path.is_some() && self.path == other.path;
        same_file.then_some(if near { Hotspot } else { File })
    }
}

/// The indices of the completed whole-PR reviews since the last approval.
fn whole_pr_reviews(rounds: &[LoopRound]) -> Vec<usize> {
    let since = rounds
        .iter()
        .rposition(LoopRound::approves)
        .map_or(0, |i| i + 1);
    (since..rounds.len())
        .filter(|&i| rounds[i].completed && reviews_whole_pr(rounds[i].scope))
        .collect()
}

/// How many whole-PR reviews completed since the last approval.
pub fn whole_pr_rounds(rounds: &[LoopRound]) -> u32 {
    u32::try_from(whole_pr_reviews(rounds).len()).unwrap_or(u32::MAX)
}

/// The changed lines at the first completed whole-PR review since the last approval. `None` when no
/// review qualifies, or when that one has no known, positive size.
pub fn initial_lines(rounds: &[LoopRound]) -> Option<u64> {
    let first = *whole_pr_reviews(rounds).first()?;
    rounds[first].changed_lines.filter(|&lines| lines > 0)
}

/// Compares the review that `rounds` does not hold yet with the ones since the last approval.
/// Reviews of one head in a row count once. Findings that a review only carried over, or that the
/// reviewer withdrew, never count, but the ones that they raise again are still traced.
pub fn recurring_findings<'a>(
    rounds: &'a [LoopRound],
    scope: ReviewScope,
    head: &str,
    settled: &'a SettledReview,
) -> Option<Recurrence<'a>> {
    if !reviews_whole_pr(scope) {
        return None;
    }
    let all = Lineage::trace(rounds, Some(settled));
    trace_recurrence(
        rounds,
        &all,
        &whole_pr_reviews(rounds),
        (head, &[rounds.len()]),
    )
}

/// The heads on which the blocking findings of the latest completed whole-PR review recurred.
fn prior_oscillation_heads(rounds: &[LoopRound]) -> Option<u32> {
    let reviews = whole_pr_reviews(rounds);
    let head_of = |index: usize| rounds[index].record.head_sha.as_str();
    let head = head_of(*reviews.last()?);
    let newest = reviews
        .iter()
        .rposition(|&i| !head_of(i).eq_ignore_ascii_case(head))
        .map_or(0, |i| i + 1);
    let (older, newest) = reviews.split_at(newest);
    let all = Lineage::trace(rounds, None);
    trace_recurrence(rounds, &all, older, (head, newest)).map(|found| found.heads)
}

/// Follows the active findings of the `newest` reviews, all of one head, back through `compared`.
fn trace_recurrence<'a>(
    rounds: &[LoopRound],
    all: &[Lineage<'a>],
    compared: &[usize],
    (head, newest): (&str, &[usize]),
) -> Option<Recurrence<'a>> {
    if head.is_empty() {
        return None;
    }
    let head_of = |index: usize| rounds[index].record.head_sha.as_str();
    let active_in = |wanted: &[usize]| -> Vec<usize> {
        let found = all.iter().enumerate();
        found
            .filter(|(_, f)| f.is_active() && wanted.contains(&f.round))
            .map(|(index, _)| index)
            .collect()
    };
    let start = |index| (index, RecurrenceGranularity::Lineage);
    let mut newer: HashMap<_, _> = active_in(newest).into_iter().map(start).collect();
    let mut heads = vec![head];
    let mut recurrence: Option<Recurrence<'a>> = None;
    let same_head = |a: &usize, b: &usize| head_of(*a).eq_ignore_ascii_case(head_of(*b));
    for group in compared.chunk_by(same_head).rev() {
        let head = head_of(group[0]);
        if head.is_empty() || heads.iter().any(|seen| seen.eq_ignore_ascii_case(head)) {
            break;
        }
        let older = active_in(group);
        let mut reached: HashMap<usize, RecurrenceGranularity> = HashMap::new();
        let mut recurring = Vec::new();
        for (&new, &so_far) in &newer {
            let raised = std::iter::successors(all[new].parent, |&i| all[i].parent)
                .filter(|i| older.binary_search(i).is_ok())
                .map(|old| (old, RecurrenceGranularity::Lineage));
            let nearby = older
                .iter()
                .filter_map(|&old| Some((old, all[new].shared_place(&all[old])?)));
            let mut recurs = false;
            for (old, step) in raised.chain(nearby) {
                let chain = so_far.max(step);
                let closest = reached.entry(old).or_insert(chain);
                *closest = chain.min(*closest);
                recurs = true;
            }
            if recurs {
                recurring.push(new);
            }
        }
        let Some(&granularity) = reached.values().min() else {
            break;
        };
        heads.push(head);
        let streak = recurrence.get_or_insert_with(|| {
            recurring.sort_unstable();
            Recurrence {
                heads: 0,
                findings: recurring.iter().map(|&new| all[new].finding).collect(),
                granularity,
            }
        });
        streak.heads = u32::try_from(heads.len()).unwrap_or(u32::MAX);
        streak.granularity = granularity;
        newer = reached;
    }
    recurrence
}

/// Why the next review should look for a shared cause across the whole diff. Counts only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundaryAuditContext {
    pub prior_oscillation_heads: Option<u32>,
    pub initial_lines: Option<u64>,
    pub current_lines: u64,
    /// Completed whole-PR reviews since the last approval.
    pub prior_whole_rounds: u32,
}

impl BoundaryAuditContext {
    /// Due when the latest whole-PR review already saw blocking findings recur, or when the PR
    /// ballooned over at least two of them.
    pub fn due(rounds: &[LoopRound], current_lines: u64) -> Option<Self> {
        let context = Self {
            prior_oscillation_heads: prior_oscillation_heads(rounds),
            initial_lines: initial_lines(rounds),
            current_lines,
            prior_whole_rounds: whole_pr_rounds(rounds),
        };
        (context.prior_oscillation_heads.is_some() || context.is_bloated()).then_some(context)
    }

    fn is_bloated(&self) -> bool {
        self.prior_whole_rounds >= MIN_BLOAT_ROUNDS
            && self.initial_lines.is_some_and(|initial| {
                let growth = self.current_lines.saturating_sub(initial);
                let ballooned = u128::from(self.current_lines) * 2 >= u128::from(initial) * 3;
                growth >= ABSOLUTE_BLOAT_LINES || (ballooned && growth >= MIN_BLOAT_LINES)
            })
    }
}

pub fn open_findings(rounds: &[LoopRound]) -> Vec<OpenFinding<'_>> {
    let labels = Labels::new(rounds);
    let mut open: Vec<OpenFinding<'_>> = Vec::new();
    for round in rounds {
        if round.approves() {
            open.clear();
            continue;
        }
        let findings = &round.record.findings;
        let raised: HashSet<usize> = findings
            .iter()
            .filter_map(|f| position_of(&open, f.previous.as_deref()?))
            .collect();
        let mut index = 0..;
        open.retain(|_| index.next().is_some_and(|i| !raised.contains(&i)));
        open.extend(
            findings
                .iter()
                .filter(|finding| finding.severity.requests_changes() && !is_closed(round, finding))
                .map(|finding| OpenFinding {
                    round: round.record.round,
                    label: labels.of(round, finding),
                    finding,
                }),
        );
    }
    open
}

/// Numbers the findings, records which open findings the answer closes, and gives the verdict that
/// the findings call for: changes for any `medium` or more severe finding, and otherwise an
/// approval, with `low` findings as advisories. A divergence is at least `medium`, and a finding
/// that is raised again keeps at least its earlier severity. An open finding that requests changes
/// and that the answer ignores is carried over, so silence cannot approve it.
pub fn settle_review(
    round: u32,
    mut findings: Vec<ReviewFinding>,
    resolutions: Vec<FindingResolution>,
    open: &[OpenFinding<'_>],
) -> SettledReview {
    let mut answered = HashSet::new();
    let mut take = |reference: &str| {
        let index = position_of(open, reference)?;
        answered.insert(index).then(|| &open[index])
    };
    for finding in &mut findings {
        let raised = finding
            .previous
            .take()
            .and_then(|reference| take(&reference));
        if let Some(open) = raised {
            finding.previous = Some(open.label.clone());
            finding.severity = finding.severity.max(open.finding.severity);
        }
    }
    let resolutions = resolutions
        .into_iter()
        .filter_map(|resolution| {
            take(&resolution.finding).map(|open| SettledFinding {
                round: open.round,
                finding_id: open.finding.id.clone(),
                resolution: FindingResolution {
                    finding: open.label.clone(),
                    ..resolution
                },
                turn_id: Uuid::new_v4().to_string(),
            })
        })
        .collect();
    let ignored: Vec<_> = open
        .iter()
        .enumerate()
        .filter(|(index, open)| {
            !answered.contains(index) && open.finding.severity.requests_changes()
        })
        .map(|(_, open)| open)
        .collect();
    let ignored_count = ignored.len();
    let max_body = MAX_CARRIED_BYTES.min(MAX_ALL_CARRIED_BYTES / ignored.len().max(1));
    findings.extend(ignored.into_iter().map(|open| ReviewFinding {
        previous: Some(open.label.clone()),
        line: None,
        body: format!(
            "{}\n\n{CARRIED_OVER}",
            clip_middle(
                open.finding.body.trim_end_matches(CARRIED_OVER).trim_end(),
                max_body
            )
        ),
        ..open.finding.clone()
    }));
    for (index, finding) in findings.iter_mut().enumerate() {
        finding.id = format!("{round}.{}", index + 1);
        if finding.category == FindingCategory::Divergence {
            finding.severity = finding.severity.max(FindingSeverity::Medium);
        }
    }
    SettledReview {
        verdict: if findings.iter().any(|f| f.severity.requests_changes()) {
            ReviewVerdict::RequestChanges
        } else {
            ReviewVerdict::Approve
        },
        findings,
        ignored: ignored_count,
        resolutions,
    }
}

#[derive(Serialize)]
struct HistoryView<'a> {
    rounds: Vec<RoundView<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_findings: usize,
}

#[derive(Serialize)]
struct RoundView<'a> {
    round: u32,
    scope: &'static str,
    head: &'a str,
    verdict: String,
    findings: Vec<FindingView<'a>>,
}

#[derive(Serialize)]
struct FindingView<'a> {
    id: String,
    status: &'static str,
    severity: &'static str,
    category: &'static str,
    previous: Option<&'a str>,
    path: Option<String>,
    line: Option<u32>,
    title: String,
    body: String,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_earlier_exchanges: usize,
    exchanges: Vec<ExchangeView>,
}

#[derive(Serialize)]
struct ExchangeView {
    from: &'static str,
    position: Option<&'static str>,
    message: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Implementers and reviewers share one stored vocabulary. These are the words that `pair respond`
/// and the rubric use for it.
fn position(actor: DiscussionActor, disposition: FindingDisposition) -> &'static str {
    match (actor, disposition) {
        (DiscussionActor::Implementer, FindingDisposition::Fix) => "accepted",
        (DiscussionActor::Implementer, FindingDisposition::Discuss) => "disputed",
        (DiscussionActor::Implementer, FindingDisposition::Resolved) => "fixed",
        (DiscussionActor::Implementer, FindingDisposition::Maintained) => "deferred",
        (_, other) => other.as_str(),
    }
}

fn finding_view<'a>(
    id: String,
    finding: &'a ReviewFinding,
    turns: impl Iterator<Item = &'a DiscussionTurnRecord>,
    is_open: bool,
    limit: usize,
) -> FindingView<'a> {
    let clip = |text: &str| clip_middle(text, limit).into_owned();
    let turns: Vec<_> = turns.collect();
    let omitted = turns.len().saturating_sub(MAX_SHOWN_EXCHANGES);
    FindingView {
        id,
        status: if is_open { "open" } else { "settled" },
        severity: finding.severity.as_str(),
        category: finding.category.as_str(),
        previous: finding.previous.as_deref(),
        path: finding.path.as_deref().map(clip),
        line: finding.line,
        title: clip_middle(&finding.title, limit.max(MIN_TITLE_BYTES)).into_owned(),
        body: clip(&finding.body),
        omitted_earlier_exchanges: omitted,
        exchanges: turns[omitted..]
            .iter()
            .map(|turn| ExchangeView {
                from: turn.actor.as_str(),
                position: turn.disposition.map(|d| position(turn.actor, d)),
                message: clip(&turn.body),
            })
            .collect(),
    }
}

/// The JSON the reviewer model reads about earlier rounds. Long texts are shortened first, then
/// settled findings are left out, and open ones last.
pub fn render_history(rounds: &[LoopRound]) -> String {
    let open: HashSet<*const ReviewFinding> = open_findings(rounds)
        .iter()
        .map(|o| std::ptr::from_ref(o.finding))
        .collect();
    let labels = Labels::new(rounds);
    let is_open = |finding: &ReviewFinding| open.contains(&std::ptr::from_ref(finding));
    let newest_first = || rounds.iter().rev().flat_map(|r| &r.record.findings);
    let ranked: Vec<*const ReviewFinding> = newest_first()
        .filter(|f| is_open(f))
        .chain(newest_first().filter(|f| !is_open(f)))
        .map(std::ptr::from_ref)
        .collect();
    let (mut limit, mut kept) = (MAX_FIELD_BYTES, ranked.len());
    loop {
        let shown: HashSet<_> = ranked[..kept].iter().copied().collect();
        let view = HistoryView {
            rounds: rounds
                .iter()
                .map(|round| RoundView {
                    round: round.record.round,
                    scope: round.scope.as_str(),
                    head: &round.record.head_sha,
                    verdict: match (round.completed, round.posted) {
                        (true, _) => round.record.verdict.as_str().to_owned(),
                        (false, true) => {
                            format!(
                                "{}, but its job did not finish",
                                round.record.verdict.as_str()
                            )
                        }
                        (false, false) => "publication was interrupted".to_owned(),
                    },
                    findings: round
                        .record
                        .findings
                        .iter()
                        .filter(|f| shown.contains(&std::ptr::from_ref(*f)))
                        .map(|f| {
                            let id = labels.of(round, f);
                            finding_view(id, f, turns_of(round, f), is_open(f), limit)
                        })
                        .collect(),
                })
                .filter(|round: &RoundView<'_>| !round.findings.is_empty())
                .collect(),
            omitted_findings: ranked.len() - kept,
        };
        let text = serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".to_owned());
        if text.len() <= MAX_HISTORY_BYTES || kept == 0 {
            return text;
        }
        if limit > 0 {
            limit = limit * 3 / 4;
        } else {
            kept = kept * 3 / 4;
        }
    }
}

/// The JSON a discussion turn reads about its finding and the exchanges so far.
pub fn render_finding(finding: &ReviewFinding, turns: &[DiscussionTurnRecord]) -> String {
    let mut limit = MAX_FIELD_BYTES;
    loop {
        let view = finding_view(finding.id.clone(), finding, turns.iter(), true, limit);
        let text = serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".to_owned());
        if text.len() <= MAX_HISTORY_BYTES || limit == 0 {
            return text;
        }
        limit = limit * 3 / 4;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::{ReviewRoundRecord, ReviewScope};
    use serde_json::Value;

    pub(crate) fn finding(
        id: &str,
        severity: FindingSeverity,
        previous: Option<&str>,
    ) -> ReviewFinding {
        ReviewFinding {
            id: id.to_owned(),
            severity,
            category: FindingCategory::Defect,
            path: Some("src/lib.rs".to_owned()),
            line: Some(3),
            title: format!("title {id}"),
            body: format!("body {id}"),
            previous: previous.map(str::to_owned),
        }
    }

    pub(crate) fn turn(
        finding: &str,
        actor: DiscussionActor,
        disposition: FindingDisposition,
        body: &str,
    ) -> DiscussionTurnRecord {
        DiscussionTurnRecord {
            discussion_id: String::new(),
            loop_id: String::new(),
            round: 1,
            finding_id: finding.to_owned(),
            exchange_index: 1,
            actor,
            body: body.to_owned(),
            disposition: Some(disposition),
            created_at: 0,
        }
    }

    pub(crate) fn round(
        number: u32,
        verdict: ReviewVerdict,
        findings: Vec<ReviewFinding>,
        turns: Vec<DiscussionTurnRecord>,
    ) -> LoopRound {
        LoopRound {
            record: ReviewRoundRecord {
                loop_id: String::new(),
                round: number,
                job_id: String::new(),
                head_sha: format!("head{number}"),
                base_sha: String::new(),
                base_ref_name: "main".to_owned(),
                merge_base_sha: String::new(),
                verdict,
                findings,
                review_url: None,
                session_id: None,
                created_at: 0,
            },
            scope: ReviewScope::Full,
            completed: true,
            posted: true,
            changed_lines: None,
            turns,
        }
    }

    #[test]
    fn a_finding_stays_open_until_the_reviewer_closes_it_or_raises_it_again() {
        use DiscussionActor::{Implementer, Reviewer};
        use FindingDisposition::{Maintained, Resolved, Withdrawn};
        use FindingSeverity::{High, Low};
        let first = |turns| {
            let findings = ["1.1", "1.2"].map(|id| finding(id, High, None));
            round(1, ReviewVerdict::RequestChanges, findings.into(), turns)
        };
        let again = round(
            2,
            ReviewVerdict::RequestChanges,
            vec![finding("2.1", High, Some("1.1"))],
            vec![],
        );
        let approval = round(3, ReviewVerdict::Approve, vec![], vec![]);
        let interrupted = LoopRound {
            completed: false,
            ..approval.clone()
        };
        let contradictory = round(
            1,
            ReviewVerdict::Approve,
            vec![finding("1.1", High, None)],
            vec![],
        );
        let chosen = |previous| {
            let legacy = vec![finding("2.1", High, None)];
            let next = [("2.1", None), ("2.2", previous)];
            let next = next.map(|(id, previous)| finding(id, High, previous));
            vec![
                round(1, ReviewVerdict::RequestChanges, legacy, vec![]),
                round(2, ReviewVerdict::RequestChanges, next.into(), vec![]),
            ]
        };
        for (name, rounds, open) in [
            ("unanswered", vec![first(vec![])], vec!["1.1", "1.2"]),
            (
                "fix claimed by the implementer",
                vec![first(vec![turn("1.1", Implementer, Resolved, "r")])],
                vec!["1.1", "1.2"],
            ),
            (
                "closed, and maintained",
                vec![first(vec![
                    turn("1.1", Reviewer, Maintained, "r"),
                    turn("1.1", Reviewer, Withdrawn, "r"),
                    turn("1.2", Reviewer, Maintained, "r"),
                ])],
                vec!["1.2"],
            ),
            (
                "raised again",
                vec![first(vec![]), again.clone()],
                vec!["1.2", "2.1"],
            ),
            (
                "approved",
                vec![first(vec![]), again.clone(), approval.clone()],
                vec![],
            ),
            (
                "interrupted approval",
                vec![first(vec![]), interrupted],
                vec!["1.1", "1.2"],
            ),
            ("contradictory approval", vec![contradictory], vec!["1.1"]),
            (
                "low beside a blocking finding",
                vec![round(
                    1,
                    ReviewVerdict::RequestChanges,
                    vec![finding("1.1", Low, None), finding("1.2", High, None)],
                    vec![],
                )],
                vec!["1.2"],
            ),
            ("colliding ID", chosen(None), vec!["1/2.1", "2/2.1", "2.2"]),
            (
                "colliding ID raised again",
                chosen(Some("2.1")),
                vec!["2/2.1", "2.2"],
            ),
            (
                "raised after an approval",
                vec![approval, again],
                vec!["2.1"],
            ),
        ] {
            let ids: Vec<_> = open_findings(&rounds)
                .iter()
                .map(|o| o.label.clone())
                .collect();
            assert_eq!(ids, open, "{name}");
        }
    }

    #[test]
    fn the_verdict_follows_the_severity_of_the_findings_and_the_open_ones() {
        use FindingDisposition::Resolved;
        use FindingSeverity::{Blocker, High, Low, Medium};
        use ReviewVerdict::{Approve, RequestChanges};
        let divergence = |severity| ReviewFinding {
            category: FindingCategory::Divergence,
            ..finding("", severity, None)
        };
        let new = |severity| finding("", severity, None);
        let again = |id, severity| finding("", severity, Some(id));
        let (high, low) = (finding("1.1", High, None), finding("1.2", Low, None));
        for (name, findings, closed, open, settled, previous, severities) in [
            ("none", vec![], vec![], vec![], Approve, vec![], vec![]),
            (
                "medium",
                vec![new(Low), new(Medium)],
                vec![],
                vec![],
                RequestChanges,
                vec![None, None],
                vec![Low, Medium],
            ),
            (
                "blocker",
                vec![new(Blocker)],
                vec![],
                vec![],
                RequestChanges,
                vec![None],
                vec![Blocker],
            ),
            (
                "low only",
                vec![new(Low), new(Low)],
                vec![],
                vec![],
                Approve,
                vec![None, None],
                vec![Low, Low],
            ),
            (
                "divergence",
                vec![divergence(Low)],
                vec![],
                vec![],
                RequestChanges,
                vec![None],
                vec![Medium],
            ),
            (
                "all closed",
                vec![],
                vec!["1.1", "1.2"],
                vec![&high, &low],
                Approve,
                vec![],
                vec![],
            ),
            (
                "ignored",
                vec![],
                vec!["1.2", "9.9"],
                vec![&high, &low],
                RequestChanges,
                vec![Some("1.1")],
                vec![High],
            ),
            (
                "ignored low",
                vec![],
                vec!["1.1"],
                vec![&high, &low],
                Approve,
                vec![],
                vec![],
            ),
            (
                "raised again",
                vec![again("1.1", Blocker)],
                vec!["1.1"],
                vec![&high],
                RequestChanges,
                vec![Some("1.1")],
                vec![Blocker],
            ),
            (
                "raised again as low",
                vec![again("1.1", Low)],
                vec![],
                vec![&high],
                RequestChanges,
                vec![Some("1.1")],
                vec![High],
            ),
            (
                "unknown previous",
                vec![again("7.7", Low)],
                vec!["1.1"],
                vec![&high],
                Approve,
                vec![None],
                vec![Low],
            ),
        ] {
            let open: Vec<_> = open
                .into_iter()
                .map(|finding| OpenFinding {
                    round: 1,
                    label: finding.id.clone(),
                    finding,
                })
                .collect();
            let resolutions = closed.iter().map(|id| FindingResolution {
                finding: (*id).to_owned(),
                disposition: Resolved,
                reply: String::new(),
            });
            let got = settle_review(3, findings, resolutions.collect(), &open);
            assert_eq!(got.verdict, settled, "{name}");
            let got_severities: Vec<_> = got.findings.iter().map(|f| f.severity).collect();
            assert_eq!(got_severities, severities, "{name}");
            let ids: Vec<_> = got.findings.iter().map(|f| f.id.as_str()).collect();
            assert_eq!(ids, ["3.1", "3.2"][..ids.len()], "{name}");
            let raised: Vec<_> = got.findings.iter().map(|f| f.previous.as_deref()).collect();
            assert_eq!(raised, previous, "{name}");
            let recorded = got.resolutions.iter().all(|r| {
                !raised.contains(&Some(r.resolution.finding.as_str()))
                    && r.resolution.finding != "9.9"
            });
            assert!(recorded, "{name}");
        }
    }

    #[test]
    fn history_names_every_open_finding_before_it_drops_any() {
        use DiscussionActor::{Implementer, Reviewer};
        use FindingDisposition::{Discuss, Withdrawn};
        let long = "\"é\n".repeat(700);
        let rounds = |count: usize| {
            let findings = (0..count).map(|n| ReviewFinding {
                body: long.clone(),
                ..finding(&format!("1.{n}"), FindingSeverity::High, None)
            });
            let turns = vec![
                turn("1.0", Implementer, Discuss, &long),
                turn("1.0", Reviewer, Withdrawn, "right"),
            ];
            vec![round(
                1,
                ReviewVerdict::RequestChanges,
                findings.collect(),
                turns,
            )]
        };
        for (count, complete) in [(2, true), (60, true), (500, false)] {
            let text = render_history(&rounds(count));
            assert!(text.len() <= MAX_HISTORY_BYTES, "{count} findings");
            let shown: Value = serde_json::from_str(&text).unwrap();
            let findings = shown["rounds"][0]["findings"].as_array().unwrap();
            assert_eq!(findings.len() == count, complete, "{count} findings");
            let omitted = shown["omitted_findings"].as_u64().unwrap_or(0) as usize;
            assert_eq!(findings.len() + omitted, count);
            if complete {
                assert_eq!(findings[0]["status"], "settled");
                assert_eq!(findings[0]["exchanges"][0]["position"], "disputed");
                assert_eq!(findings[0]["exchanges"][1]["position"], "withdrawn");
            }
            assert_eq!(findings[1]["status"], "open");
        }
    }

    #[test]
    fn a_boundary_audit_is_due_after_a_prior_recurrence_or_a_ballooning_pr() {
        use DiscussionActor::Reviewer;
        use FindingDisposition::Withdrawn;
        let raised = |number: u32, line, lines| {
            let finding = ReviewFinding {
                line: Some(line),
                ..finding(&format!("{number}.1"), FindingSeverity::High, None)
            };
            LoopRound {
                changed_lines: Some(lines),
                ..round(number, ReviewVerdict::RequestChanges, vec![finding], vec![])
            }
        };
        let elsewhere = |mut round: LoopRound| {
            round.record.findings[0].path = Some("src/other.rs".to_owned());
            round
        };
        let apart = |lines| vec![raised(1, 100, lines), elsewhere(raised(2, 900, lines))];
        let recurring = || vec![raised(1, 3, 10), raised(2, 4, 10)];
        let and = |mut rounds: Vec<LoopRound>, more: Vec<LoopRound>| {
            rounds.extend(more);
            rounds
        };
        let scoped = |scope, round| LoopRound { scope, ..round };
        let unfinished = |round| LoopRound {
            completed: false,
            ..round
        };
        let approval = || round(3, ReviewVerdict::Approve, vec![], vec![]);
        let on_head2 = |mut round: LoopRound| {
            round.record.head_sha = "HEAD2".to_owned();
            round
        };
        let mut withdrawn = recurring();
        withdrawn[1].turns = vec![turn("2.1", Reviewer, Withdrawn, "right")];
        let mut unsized_first = apart(1_000);
        unsized_first[0].changed_lines = None;
        let one = || vec![raised(1, 100, 1_000)];
        let odd = apart(1_001);
        for (name, rounds, lines, expected) in [
            ("no earlier round", vec![], 9_000, None),
            ("recurring", recurring(), 10, Some((Some(2), 2))),
            (
                "recurring on three heads",
                and(recurring(), vec![raised(3, 5, 10)]),
                10,
                Some((Some(3), 3)),
            ),
            (
                "the recurring head reviewed again",
                and(recurring(), vec![on_head2(raised(3, 5, 10))]),
                10,
                Some((Some(2), 3)),
            ),
            (
                "one head reviewed twice",
                vec![raised(2, 3, 10), on_head2(raised(3, 3, 10))],
                10,
                None,
            ),
            (
                "the latest review ended the recurrence",
                and(recurring(), vec![elsewhere(raised(3, 900, 10))]),
                10,
                None,
            ),
            ("withdrawn since", withdrawn, 10, None),
            (
                "only an unfinished review recurred",
                vec![raised(1, 3, 10), unfinished(raised(2, 3, 10))],
                10,
                None,
            ),
            (
                "scoped and unfinished reviews after it",
                and(
                    recurring(),
                    vec![
                        scoped(ReviewScope::CiFix, raised(3, 900, 10)),
                        unfinished(raised(4, 900, 10)),
                    ],
                ),
                10,
                Some((Some(2), 2)),
            ),
            (
                "approved since",
                and(recurring(), vec![approval()]),
                9_000,
                None,
            ),
            ("bloat", apart(1_000), 1_500, Some((None, 2))),
            ("below 1.5 times", apart(1_000), 1_499, None),
            ("PR #2189", apart(2_170), 2_849, Some((None, 2))),
            ("600 lines", apart(5_000), 5_600, Some((None, 2))),
            ("599 lines", apart(5_000), 5_599, None),
            ("odd size below 1.5 times", odd.clone(), 1_501, None),
            ("odd size at 1.5 times", odd, 1_502, Some((None, 2))),
            ("400 lines", apart(100), 500, Some((None, 2))),
            ("399 lines", apart(100), 499, None),
            ("shrunk", apart(1_000), 10, None),
            ("one earlier review", one(), 9_000, None),
            (
                "one eligible review among several rounds",
                and(
                    one(),
                    vec![
                        unfinished(raised(2, 900, 1_000)),
                        scoped(ReviewScope::Rebase, raised(3, 500, 1_000)),
                    ],
                ),
                9_000,
                None,
            ),
            ("unknown first size", unsized_first, 9_000, None),
            ("no first size", apart(0), 9_000, None),
            ("largest size", apart(u64::MAX), u64::MAX, None),
            ("overflow", apart(u64::MAX - 400), u64::MAX, None),
            ("largest bloat", apart(400), u64::MAX, Some((None, 2))),
        ] {
            let got = BoundaryAuditContext::due(&rounds, lines).map(|audit| {
                assert_eq!(audit.current_lines, lines, "{name}");
                assert_eq!(audit.initial_lines, initial_lines(&rounds), "{name}");
                (audit.prior_oscillation_heads, audit.prior_whole_rounds)
            });
            assert_eq!(got, expected, "{name}");
        }
    }

    #[test]
    fn many_answers_cannot_push_a_finding_out_of_the_prompt() {
        let finding = finding("1.1", FindingSeverity::High, None);
        let turns: Vec<_> = (0..10_000)
            .map(|n| {
                let text = format!("answer {n}");
                turn(
                    "1.1",
                    DiscussionActor::Implementer,
                    FindingDisposition::Discuss,
                    &text,
                )
            })
            .collect();
        let discussed = render_finding(&finding, &turns);
        let history = render_history(&[round(
            1,
            ReviewVerdict::RequestChanges,
            vec![finding],
            turns,
        )]);
        for text in [&discussed, &history] {
            assert!(text.len() <= MAX_HISTORY_BYTES);
            assert!(text.contains("title 1.1") && text.contains("answer 9999"));
            assert!(!text.contains("answer 1\""));
        }
    }

    #[test]
    fn the_order_of_an_answer_does_not_decide_what_an_ambiguous_reference_means() {
        let legacy = |number| {
            let findings = vec![finding("F1", FindingSeverity::High, None)];
            round(number, ReviewVerdict::RequestChanges, findings, vec![])
        };
        let rounds = [legacy(1), legacy(2)];
        let open = open_findings(&rounds);
        for (references, verdict, closed) in [
            (["1/F1", "F1"], ReviewVerdict::RequestChanges, vec![1]),
            (["F1", "1/F1"], ReviewVerdict::RequestChanges, vec![1]),
            (["2/F1", "1/F1"], ReviewVerdict::Approve, vec![2, 1]),
        ] {
            let resolutions = references.map(|id| FindingResolution {
                finding: id.to_owned(),
                disposition: FindingDisposition::Resolved,
                reply: String::new(),
            });
            let got = settle_review(3, vec![], resolutions.into(), &open);
            assert_eq!(got.verdict, verdict, "{references:?}");
            let stored = got.resolutions.iter().map(|r| {
                assert_eq!(r.finding_id, "F1");
                assert_eq!(r.resolution.finding, format!("{}/F1", r.round));
                r.round
            });
            assert_eq!(stored.collect::<Vec<_>>(), closed, "{references:?}");
        }
    }

    #[test]
    fn interrupted_rounds_are_named_and_empty_ones_take_no_space() {
        let unpublished = |number| LoopRound {
            completed: false,
            posted: false,
            ..round(number, ReviewVerdict::Approve, vec![], vec![])
        };
        let mut rounds: Vec<_> = (2..7_000).map(unpublished).collect();
        rounds[0].record.findings = vec![finding("2.1", FindingSeverity::High, None)];
        let shown: Value = serde_json::from_str(&render_history(&rounds)).unwrap();
        assert_eq!(shown["rounds"].as_array().unwrap().len(), 1);
        let interrupted = shown["rounds"][0]["verdict"].clone();
        rounds[0].posted = true;
        let shown: Value = serde_json::from_str(&render_history(&rounds[..1])).unwrap();
        let unchecked = shown["rounds"][0]["verdict"].clone();
        assert!(!interrupted.to_string().contains("approve"));
        assert!(unchecked.to_string().contains("approve") && unchecked != "approve");
    }
}
