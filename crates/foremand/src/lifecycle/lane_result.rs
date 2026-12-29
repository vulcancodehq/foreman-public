use std::ops::RangeInclusive;

use foreman_protocol::events::{LaneExitDetails, LaneResultQuestion};
use foreman_protocol::{LaneExitOutcome, WatchEvent};
use foreman_store::{LaneRecord, PullRecord};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::telemetry::GenerationResult;
use crate::core::pr_only::FOUNDER_HAND_BACK;
use crate::harness::NOT_LOGGED_IN_CAUSE;
use crate::workspace_access::LaneResultFile;

pub(crate) const OUTCOMES: &[&str] = &[
    "merged",
    "hand_back",
    "ask_user",
    "not_actionable",
    "failed",
];
pub(crate) const CAUSES: &[&str] = &[
    "base_failure",
    "lane_load",
    "missing_environment",
    "spec_gap",
    "review_finding",
    "founder_step",
    "host_failure",
    "other",
];

pub(super) struct ExitLane<'a> {
    pub(super) repo: &'a str,
    pub(super) issue: u64,
    pub(super) id: Uuid,
    pub(super) pr: Option<u64>,
    pub(super) started_at: Option<i64>,
}

impl<'a> ExitLane<'a> {
    pub(super) fn from_record(lane: &'a LaneRecord, id: Uuid) -> Self {
        Self {
            repo: &lane.repo,
            issue: lane.issue,
            id,
            pr: lane.pr_number,
            started_at: Some(lane.started_at),
        }
    }
}

struct LaneReport {
    outcome: &'static str,
    pr: Option<u64>,
    rounds: Option<u64>,
    followups: Option<u64>,
    cause: Option<&'static str>,
    notes: Option<String>,
    questions: Option<Vec<LaneResultQuestion>>,
    findings: Vec<String>,
}

impl LaneReport {
    fn parse(text: &str, disagreements: &mut Vec<String>) -> Result<Self, &'static str> {
        let value: Map<String, Value> = serde_json::from_str(text).map_err(|_| "JSON object")?;
        let outcome =
            closed_string(value.get("outcome").ok_or("outcome")?, OUTCOMES).ok_or("outcome")?;
        let pr = optional(&value, "pr", positive_number)?;
        let rounds = optional(&value, "rounds", stored_number)?;
        let followups = optional(&value, "followups", |v| {
            let numbers = v.as_array()?;
            numbers
                .iter()
                .all(|n| positive_number(n).is_some())
                .then_some(numbers.len() as u64)
        })?;
        let notes = optional(&value, "notes", |v| {
            Some(v.as_str()?.trim().chars().take(2000).collect::<String>())
        })?
        .filter(|text| !text.is_empty());
        let cause = evidence(
            optional(&value, "cause", |v| closed_string(v, CAUSES)),
            disagreements,
        );
        let findings = evidence(
            optional(&value, "findings", |v| {
                entries(v, 0..=20, |v| bounded_text(v, 500))
            }),
            disagreements,
        )
        .unwrap_or_default();
        let questions = evidence(optional(&value, "questions", questions), disagreements);
        Ok(Self {
            outcome,
            pr,
            rounds,
            followups,
            cause,
            notes,
            questions,
            findings,
        })
    }

    fn record_disagreements(
        &self,
        outcome: &str,
        merge_report_compatible: bool,
        pr: Option<u64>,
        disagreements: &mut Vec<String>,
    ) {
        if self.outcome != outcome && !(merge_report_compatible && self.outcome == "merged") {
            disagreements.push(format!(
                "lane reported outcome {}, resolved {outcome}",
                self.outcome
            ));
        }
        if let Some(number) = self.pr
            && Some(number) != pr
        {
            let observed = pr.map_or_else(|| "none".to_owned(), |p| format!("#{p}"));
            disagreements.push(format!("lane reported PR #{number}, observed {observed}"));
        }
    }
}

fn optional<T>(
    value: &Map<String, Value>,
    field: &'static str,
    parse: impl FnOnce(&Value) -> Option<T>,
) -> Result<Option<T>, &'static str> {
    value.get(field).map(|v| parse(v).ok_or(field)).transpose()
}

fn evidence<T>(
    result: Result<Option<T>, &'static str>,
    disagreements: &mut Vec<String>,
) -> Option<T> {
    result.unwrap_or_else(|field| {
        disagreements.push(format!("invalid {field} in lane result"));
        None
    })
}

fn closed_string(value: &Value, choices: &[&'static str]) -> Option<&'static str> {
    let text = value.as_str()?;
    choices.iter().copied().find(|choice| *choice == text)
}

/// Accepts only what an SQLite integer can hold.
fn stored_number(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&n| i64::try_from(n).is_ok())
}

fn positive_number(value: &Value) -> Option<u64> {
    stored_number(value).filter(|&n| n > 0)
}

fn bounded_text(value: &Value, max: usize) -> Option<String> {
    let value = value.as_str()?.trim();
    (!value.is_empty() && value.chars().count() <= max).then(|| value.to_owned())
}

fn entries<T>(
    value: &Value,
    count: RangeInclusive<usize>,
    entry: impl FnMut(&Value) -> Option<T>,
) -> Option<Vec<T>> {
    let values = value.as_array()?;
    if !count.contains(&values.len()) {
        return None;
    }
    values.iter().map(entry).collect()
}

fn questions(value: &Value) -> Option<Vec<LaneResultQuestion>> {
    entries(value, 0..=3, |q| {
        Some(LaneResultQuestion {
            owner: q.get("owner")?.as_str()?.parse().ok()?,
            question: bounded_text(q.get("question")?, 1000)?,
            options: entries(q.get("options")?, 2..=6, |v| bounded_text(v, 300))?,
            recommendation: bounded_text(q.get("recommendation")?, 1000)?,
        })
    })
}

/// The report that a lane left, with what in it was unreadable.
pub(super) struct ReadReport {
    report: Option<LaneReport>,
    disagreements: Vec<String>,
}

impl ReadReport {
    pub(super) fn read(file: LaneResultFile) -> Self {
        let mut disagreements = Vec::new();
        let report = match file {
            LaneResultFile::Absent => None,
            LaneResultFile::Invalid(error) => {
                disagreements.push(error.to_string());
                None
            }
            LaneResultFile::Present(text) => LaneReport::parse(&text, &mut disagreements)
                .map_err(|field| disagreements.push(format!("invalid {field} in lane result")))
                .ok(),
        };
        Self {
            report,
            disagreements,
        }
    }

    pub(super) fn pr(&self) -> Option<u64> {
        self.report.as_ref()?.pr
    }

    pub(super) fn findings(&self) -> &[String] {
        self.report.as_ref().map_or(&[], |r| &r.findings)
    }

    pub(super) fn dispute_pulls(&mut self, issue: u64, candidates: &[u64]) {
        let numbers: Vec<_> = candidates.iter().map(|pr| format!("#{pr}")).collect();
        self.disagreements.push(format!(
            "several open PRs name issue #{issue} and the lane recorded none: {}",
            numbers.join(", ")
        ));
    }
}

pub(super) struct ResolvedExit {
    outcome: &'static str,
    pr: Option<u64>,
    cause: Option<&'static str>,
    report: Option<LaneReport>,
    disagreements: Vec<String>,
    ended_cleanly: bool,
}

fn observed_cause(exit: LaneExitOutcome, process_cause: &str) -> Option<&'static str> {
    match exit {
        LaneExitOutcome::Signaled { signal } if signal == libc::SIGKILL => Some("killed"),
        _ if process_cause == "stopped" => Some("stopped"),
        _ if process_cause.contains(NOT_LOGGED_IN_CAUSE) => Some(NOT_LOGGED_IN_CAUSE),
        _ => None,
    }
}

fn reported_cause(
    report: Option<&LaneReport>,
    outcome: &str,
    left_to_founder: bool,
) -> Option<&'static str> {
    let reported = report.and_then(|r| r.cause);
    if !left_to_founder || outcome != "hand_back" {
        return reported;
    }
    reported
        .filter(|_| report.is_some_and(|r| r.outcome == outcome))
        .or(Some("founder_step"))
}

fn escape_markers(text: &str) -> String {
    text.replace("<!-- foreman-", "&lt;!-- foreman-")
}

impl ResolvedExit {
    pub(super) fn resolve(
        read: ReadReport,
        exit: LaneExitOutcome,
        process_cause: &str,
        pull: Option<&PullRecord>,
        ready_for_founder: bool,
    ) -> Self {
        let pr = pull.map(|p| p.number);
        let merged = pull.is_some_and(|p| p.state.eq_ignore_ascii_case("merged"));
        let foreman_cause = observed_cause(exit, process_cause);
        let armed = pull.is_some_and(|p| p.state.eq_ignore_ascii_case("open") && p.auto_merge);
        let ReadReport {
            report,
            mut disagreements,
        } = read;
        let ended_cleanly = matches!(
            exit,
            LaneExitOutcome::Exited { code: 0 } | LaneExitOutcome::Unknown
        );
        let left_to_founder = ready_for_founder && ended_cleanly;
        let outcome = match (foreman_cause, report.as_ref().map(|r| r.outcome)) {
            _ if merged => "completed",
            (Some(NOT_LOGGED_IN_CAUSE), _) => "failed",
            (Some(cause), _) => cause,
            _ if armed => "exited_with_pr",
            (_, None | Some("merged")) if left_to_founder => "hand_back",
            (_, Some("merged")) if pr.is_none() => "failed",
            (_, Some(outcome)) if outcome != "merged" => outcome,
            _ if pr.is_some() => "exited_with_pr",
            _ => match exit {
                LaneExitOutcome::Signaled { .. } => "signaled",
                LaneExitOutcome::Exited { .. } | LaneExitOutcome::Unknown => "failed",
            },
        };
        let cause = if merged {
            None
        } else {
            foreman_cause.or_else(|| reported_cause(report.as_ref(), outcome, left_to_founder))
        };
        if let Some(report) = &report {
            let merge_report_compatible = merged || (armed && outcome == "exited_with_pr");
            report.record_disagreements(outcome, merge_report_compatible, pr, &mut disagreements);
        }
        Self {
            outcome,
            pr,
            cause,
            report,
            disagreements,
            ended_cleanly,
        }
    }

    pub(super) fn pr(&self) -> Option<u64> {
        self.pr
    }

    pub(super) fn mark_binding_rejected(&mut self, exit: LaneExitOutcome) {
        if matches!(self.outcome, "exited_with_pr" | "hand_back") {
            let next = match exit {
                LaneExitOutcome::Signaled { .. } => "signaled",
                _ => "failed",
            };
            self.outcome = next;
            if let Some(report) = &self.report
                && report.outcome != next
            {
                self.disagreements.push(format!(
                    "lane reported outcome {}, resolved {next}",
                    report.outcome
                ));
            }
        }
    }

    /// Describes the live generation of `lane`, which ended with `exit_cause`.
    pub(super) fn telemetry(&self, lane: &ExitLane<'_>, exit_cause: &str) -> GenerationResult {
        let report = self.report.as_ref();
        GenerationResult {
            outcome: self.outcome.parse().ok(),
            exit_cause: exit_cause.to_owned(),
            rounds_reported: report.and_then(|r| r.rounds),
            followups_count: report.and_then(|r| r.followups),
            found_pr: lane.pr.is_none() && self.pr.is_some(),
            lane_reported: report.is_some(),
        }
    }

    /// The cause to store. In PR-only mode it says whether the lane [hands back](Self::hands_back).
    pub(super) fn exit_cause(&self, process_cause: String, pr_only: bool) -> String {
        if pr_only && self.hands_back() {
            return format!("{process_cause}: {FOUNDER_HAND_BACK}");
        }
        if self
            .report
            .as_ref()
            .is_none_or(|r| r.outcome != self.outcome)
            || self.cause == Some(NOT_LOGGED_IN_CAUSE)
        {
            return process_cause;
        }
        let outcome = self.outcome;
        match self.cause {
            Some(cause) => format!("{process_cause}: {outcome} ({cause})"),
            None => format!("{process_cause}: {outcome}"),
        }
    }

    /// Whether the lane left nothing but a merge to the founder: it ended cleanly, asked nothing, and
    /// GitHub confirms what it reported.
    pub(super) fn hands_back(&self) -> bool {
        self.outcome == "hand_back"
            && self.cause == Some("founder_step")
            && self.ended_cleanly
            && self.disagreements.is_empty()
            && self.questions().is_empty()
    }

    fn questions(&self) -> &[LaneResultQuestion] {
        let report = self.report.as_ref();
        report
            .and_then(|r| r.questions.as_deref())
            .unwrap_or_default()
    }

    pub(super) fn notes(&self) -> Option<String> {
        let notes = self.report.as_ref()?.notes.as_deref()?;
        Some(escape_markers(notes))
    }

    pub(super) fn notice_message(&self, issue: u64) -> Option<String> {
        let report = self.report.as_ref();
        let questions = self.questions();
        let failed_with_details = report
            .is_some_and(|r| r.outcome == "failed" && (r.cause.is_some() || r.notes.is_some()));
        if questions.is_empty()
            && self.disagreements.is_empty()
            && !failed_with_details
            && !matches!(self.outcome, "hand_back" | "ask_user" | "not_actionable")
        {
            return None;
        }
        let mut lines = vec![format!("Lane result for issue #{issue}: {}", self.outcome)];
        if let Some(cause) = self.cause {
            lines.push(format!("Cause: {cause}"));
        }
        if let Some(notes) = report.and_then(|r| r.notes.as_deref()) {
            lines.push(format!("Notes: {notes}"));
        }
        for q in questions {
            lines.push(format!("Question for {}: {}", q.owner, q.question));
            lines.extend(q.options.iter().map(|option| format!("- {option}")));
            lines.push(format!("Recommendation: {}", q.recommendation));
        }
        lines.extend(
            self.disagreements
                .iter()
                .map(|reason| format!("Disagreement: {reason}")),
        );
        Some(escape_markers(&lines.join("\n")))
    }

    pub(super) fn event(self, lane: &ExitLane<'_>, exit: LaneExitOutcome, now: i64) -> WatchEvent {
        let (notes, questions) = self.report.map_or((None, None), |r| (r.notes, r.questions));
        WatchEvent::LaneExited {
            repo: lane.repo.to_owned(),
            issue: lane.issue,
            attempt_id: lane.id,
            exit,
            ts_unix: now,
            outcome: Some(self.outcome.to_owned()),
            pr: self.pr,
            details: Box::new(LaneExitDetails {
                cause: self.cause.map(str::to_owned),
                notes,
                questions,
                disagreements: (!self.disagreements.is_empty()).then_some(self.disagreements),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_access::LaneResultFileError;
    use foreman_store::test_support::make_pull;
    use serde_json::json;

    const EXITED: LaneExitOutcome = LaneExitOutcome::Exited { code: 0 };

    #[test]
    fn validates_report_fields_without_losing_valid_evidence() {
        let question = json!({
            "owner": "investigation", "question": "é".repeat(1000),
            "recommendation": "é".repeat(1000), "options": vec!["é".repeat(300); 6]
        });
        let full = json!({
            "outcome": "hand_back", "pr": 1, "rounds": 0, "followups": [2],
            "cause": "spec_gap", "notes": format!(" {} ", "é".repeat(2001)),
            "findings": vec![format!(" {} ", "é".repeat(500)); 20],
            "questions": vec![question.clone(); 3]
        });
        let mut disagreements = Vec::new();
        let report = LaneReport::parse(&full.to_string(), &mut disagreements).unwrap();
        assert!(disagreements.is_empty());
        assert_eq!(report.notes.unwrap(), "é".repeat(2000));
        assert_eq!(report.findings, vec!["é".repeat(500); 20]);
        assert_eq!(report.questions.unwrap().len(), 3);
        for (field, bad) in [
            ("cause", json!("unsupported")),
            ("cause", json!(false)),
            ("findings", json!(vec!["finding"; 21])),
            ("findings", json!(["é".repeat(501)])),
            ("findings", json!(["valid", " "])),
            ("questions", json!(vec![question.clone(); 4])),
        ] {
            let mut input = full.clone();
            input[field] = bad;
            let mut disagreements = Vec::new();
            let report = LaneReport::parse(&input.to_string(), &mut disagreements).unwrap();
            assert_eq!(disagreements, [format!("invalid {field} in lane result")]);
            assert_eq!((report.outcome, report.pr), ("hand_back", Some(1)));
            assert_eq!(report.cause.is_none(), field == "cause");
            assert_eq!(report.findings.is_empty(), field == "findings");
            assert_eq!(report.questions.is_none(), field == "questions");
        }
        for (field, value) in [
            ("options", json!(vec!["opt"; 7])),
            ("options", json!(["one"])),
            ("options", json!(["one", "é".repeat(301)])),
            ("question", json!("é".repeat(1001))),
            ("recommendation", json!(" ")),
            ("owner", json!("unknown")),
        ] {
            let mut changed = question.clone();
            changed[field] = value;
            assert!(questions(&json!([changed])).is_none(), "{field}");
        }
    }

    #[test]
    fn unreadable_reports_without_a_pull_request_fail_and_produce_notice() {
        for text in [
            "[]",
            "{}",
            r#"{"outcome":"completed"}"#,
            r#"{"outcome":"parked_armed","pr":12}"#,
            r#"{"outcome":"auto_parked"}"#,
            r#"{"outcome":"ask_user","notes":1}"#,
            r#"{"outcome":"ask_user","pr":0}"#,
            r#"{"outcome":"ask_user","rounds":-1}"#,
            r#"{"outcome":"ask_user","followups":[1,0]}"#,
            r#"{"outcome":"ask_user","pr":9223372036854775808}"#,
            r#"{"outcome":"ask_user","rounds":9223372036854775808}"#,
            r#"{"outcome":"ask_user","followups":9223372036854775808}"#,
            r#"{"outcome":"ask_user","followups":[9223372036854775808]}"#,
        ] {
            assert!(LaneReport::parse(text, &mut Vec::new()).is_err(), "{text}");
        }
        for rounds in [0, 3, i64::MAX as u64] {
            let text = json!({"outcome": "ask_user", "rounds": rounds}).to_string();
            let report = LaneReport::parse(&text, &mut Vec::new()).ok().unwrap();
            assert_eq!(report.rounds, Some(rounds));
        }
        for file in [
            LaneResultFile::Present("{".to_owned()),
            LaneResultFile::Invalid(LaneResultFileError::Oversize),
        ] {
            let exit =
                ResolvedExit::resolve(ReadReport::read(file), EXITED, "exited(0)", None, false);
            assert_eq!(exit.outcome, "failed");
            assert_eq!(exit.disagreements.len(), 1);
            assert!(exit.notice_message(1).is_some());
        }
        let missing = ResolvedExit::resolve(
            ReadReport::read(LaneResultFile::Absent),
            EXITED,
            "exited(0)",
            None,
            false,
        );
        assert_eq!(missing.outcome, "failed");
        assert!(missing.disagreements.is_empty() && missing.notice_message(1).is_none());
    }

    #[test]
    fn an_approved_unarmed_pull_defaults_to_a_founder_hand_back() {
        let pull = make_pull("acme/app", 1, "head", "base");
        let failed = LaneExitOutcome::Exited { code: 1 };
        for (report, exit, cause, outcome, resolved, hands_back) in [
            (
                None,
                EXITED,
                "exited(0)",
                "hand_back",
                Some("founder_step"),
                true,
            ),
            (
                None,
                LaneExitOutcome::Unknown,
                "exited_during_restart",
                "hand_back",
                Some("founder_step"),
                true,
            ),
            (
                Some(json!({"outcome": "hand_back"})),
                EXITED,
                "exited(0)",
                "hand_back",
                Some("founder_step"),
                true,
            ),
            (
                Some(json!({"outcome": "merged", "cause": "other"})),
                EXITED,
                "exited(0)",
                "hand_back",
                Some("founder_step"),
                false,
            ),
            (
                Some(json!({"outcome": "hand_back", "cause": "spec_gap"})),
                EXITED,
                "exited(0)",
                "hand_back",
                Some("spec_gap"),
                false,
            ),
            (
                Some(json!({"outcome": "ask_user"})),
                EXITED,
                "exited(0)",
                "ask_user",
                None,
                false,
            ),
            (None, failed, "exited(1)", "exited_with_pr", None, false),
            (
                None,
                LaneExitOutcome::Unknown,
                "stopped",
                "stopped",
                Some("stopped"),
                false,
            ),
            (
                Some(json!({"outcome": "ask_user", "cause": "founder_step"})),
                EXITED,
                "exited(0)",
                "ask_user",
                Some("founder_step"),
                false,
            ),
            (
                Some(json!({"outcome": "hand_back", "cause": "founder_step"})),
                failed,
                "exited(1)",
                "hand_back",
                Some("founder_step"),
                false,
            ),
            (
                Some(json!({"outcome": "hand_back", "cause": "founder_step", "pr": 2})),
                EXITED,
                "exited(0)",
                "hand_back",
                Some("founder_step"),
                false,
            ),
        ] {
            let file = report.as_ref().map_or(LaneResultFile::Absent, |report| {
                LaneResultFile::Present(report.to_string())
            });
            let end = ResolvedExit::resolve(ReadReport::read(file), exit, cause, Some(&pull), true);
            assert_eq!(
                (end.outcome, end.cause),
                (outcome, resolved),
                "{report:?} {cause}"
            );
            assert_eq!(end.hands_back(), hands_back, "{report:?} {cause}");
            for (pr_only, marked) in [(true, hands_back), (false, false)] {
                let stored = end.exit_cause(cause.to_owned(), pr_only);
                assert_eq!(stored.ends_with(FOUNDER_HAND_BACK), marked, "{stored}");
            }
        }
    }

    #[test]
    fn resolves_report_against_github_and_foreman_evidence() {
        let mut armed = make_pull("acme/app", 1, "head", "base");
        armed.auto_merge = true;
        let mut unarmed = armed.clone();
        unarmed.auto_merge = false;
        let mut merged = armed.clone();
        merged.state = "merged".to_owned();
        for (reported, pull, outcome, conflicts) in [
            ("hand_back", Some(&merged), "completed", true),
            ("merged", Some(&merged), "completed", false),
            ("hand_back", Some(&armed), "exited_with_pr", true),
            ("merged", Some(&armed), "exited_with_pr", false),
            ("hand_back", Some(&unarmed), "hand_back", false),
            ("merged", Some(&unarmed), "exited_with_pr", true),
            ("merged", None, "failed", true),
            ("ask_user", None, "ask_user", false),
            ("not_actionable", None, "not_actionable", false),
            ("failed", None, "failed", false),
        ] {
            let file = LaneResultFile::Present(
                json!({"outcome": reported, "cause": "spec_gap"}).to_string(),
            );
            let exit =
                ResolvedExit::resolve(ReadReport::read(file), EXITED, "exited(0)", pull, false);
            assert_eq!(exit.outcome, outcome);
            assert_eq!(exit.cause, (outcome != "completed").then_some("spec_gap"));
            assert_eq!(exit.disagreements.len(), usize::from(conflicts));
            assert_eq!(exit.pr, pull.map(|p| p.number));
            if reported == "merged" && !conflicts {
                assert!(exit.notice_message(1).is_none());
            }
        }
        let killed = LaneExitOutcome::Signaled {
            signal: libc::SIGKILL,
        };
        let no_login = "not_logged_in: exited(0)";
        for (process, process_cause, outcome, cause) in [
            (EXITED, "stopped", "stopped", "stopped"),
            (EXITED, no_login, "failed", NOT_LOGGED_IN_CAUSE),
            (killed, "signaled(9)", "killed", "killed"),
        ] {
            let report = r#"{"outcome":"ask_user","cause":"spec_gap","pr":2}"#;
            for pull in [None, Some(&armed)] {
                let file = LaneResultFile::Present(report.to_owned());
                let exit = ResolvedExit::resolve(
                    ReadReport::read(file),
                    process,
                    process_cause,
                    pull,
                    false,
                );
                assert_eq!(
                    (exit.outcome, exit.cause, exit.pr),
                    (outcome, Some(cause), pull.map(|p| p.number))
                );
                assert_eq!(
                    exit.exit_cause(process_cause.to_owned(), true),
                    process_cause
                );
                assert!(
                    exit.disagreements
                        .iter()
                        .any(|message| message.contains("PR #2"))
                );
            }
        }
    }
}
