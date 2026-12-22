use foreman_contract::body::{
    DecisionOwner, DecisionQuestion, DecisionRecord, FenceIndent, FenceScanner, Heading,
    QuestionState, amendments, heading_matches, headings, normalize_lines, parse_decisions,
};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_protocol::{AuthorityAction, AuthorityBasis, DecideParams};

use super::sections::{decision_offset, insert_decision};
use super::{DetectedAmendment, added_amendments, decide_marker};

pub(super) fn decisions_preserved(
    before: &str,
    after: &str,
    added: &str,
    resolved: Option<&str>,
) -> bool {
    let inserted: Vec<String> = headings(added).into_iter().map(|h| h.text).collect();
    let shape = |text: &str, filter: bool| -> Vec<(usize, String)> {
        headings(text)
            .into_iter()
            .filter(|h| !filter || !inserted.contains(&h.text))
            .map(|h| (h.level, h.text))
            .collect()
    };
    if shape(before, false) != shape(after, true) {
        return false;
    }
    let was = parse_decisions(before);
    let now = parse_decisions(after);
    let q_state = |qs: &[foreman_contract::body::DecisionQuestion]| {
        qs.iter()
            .filter(|q| !inserted.contains(&q.heading))
            .map(|q| {
                let st = if resolved.is_some() && q.id.as_deref() == resolved {
                    None
                } else {
                    Some(q.state)
                };
                (q.heading.clone(), st)
            })
            .collect::<Vec<_>>()
    };
    q_state(&was.questions) == q_state(&now.questions)
        && now.problems.iter().all(|p| {
            was.problems
                .iter()
                .any(|b| b.rule == p.rule && b.message == p.message)
        })
        && now.malformed.iter().all(|m| was.malformed.contains(m))
}

fn extract_prefixed_numbers(text: &str, prefix: char) -> Vec<u64> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let (pu, pl) = (
        prefix.to_ascii_uppercase() as u8,
        prefix.to_ascii_lowercase() as u8,
    );
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut i = 0;
    while i < b.len() {
        if (i == 0 || !is_word(b[i - 1])) && (b[i] == pu || b[i] == pl) {
            let start = i + 1;
            let mut end = start;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
            if end > start
                && b[start] != b'0'
                && (end == b.len() || !is_word(b[end]))
                && let Ok(n) = text[start..end].parse::<u64>()
            {
                out.push(n);
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

pub(super) fn next_decision_id(body: &str) -> String {
    let mut max_num = 0u64;
    for h in headings(body) {
        if h.text
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case("decision,"))
        {
            max_num = max_num.max(
                extract_prefixed_numbers(&h.text, 'D')
                    .into_iter()
                    .max()
                    .unwrap_or(0),
            );
        }
    }
    for ans in parse_decisions(body).answers {
        if let Some(n) = ans.id.strip_prefix('D').and_then(|s| s.parse::<u64>().ok()) {
            max_num = max_num.max(n);
        }
    }
    format!("D{}", max_num + 1)
}

pub(super) fn next_question_id(body: &str) -> String {
    let max_num = headings(body)
        .into_iter()
        .filter(|h| {
            h.text
                .get(..16)
                .is_some_and(|p| p.eq_ignore_ascii_case("decision needed,"))
        })
        .flat_map(|h| extract_prefixed_numbers(&h.text, 'Q'))
        .max()
        .unwrap_or(0);
    format!("Q{}", max_num + 1)
}

pub(crate) fn remaining_questions(body: &str) -> Vec<String> {
    parse_decisions(body)
        .questions
        .into_iter()
        .filter(|q| q.state != QuestionState::Resolved)
        .map(|q| q.id.unwrap_or(q.heading))
        .collect()
}

pub(crate) fn recorded_decision_for_date(body: &str, date: &str) -> bool {
    is_valid_calendar_date(date)
        && headings(body).into_iter().any(|h| {
            if h.level != 2 && h.level != 3 {
                return false;
            }
            if !h
                .text
                .get(..10)
                .is_some_and(|p| p.eq_ignore_ascii_case("decision, "))
                || h.text.get(10..20) != Some(date)
            {
                return false;
            }
            let Some(after_open) = h.text.get(20..).and_then(|s| s.strip_prefix(" (")) else {
                return false;
            };
            let Some((who, tail)) = after_open.split_once(')') else {
                return false;
            };
            if who.is_empty() {
                return false;
            }
            tail.is_empty()
                || tail.strip_prefix(": ").is_some_and(|summary| {
                    summary.chars().next().is_some_and(|c| !c.is_whitespace())
                })
        })
}

pub(crate) fn validate_single_line(value: &str, flag: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.contains('\n') || value.contains('\r') {
        return Err(format!("{flag} must be one non-empty line"));
    }
    Ok(())
}

pub(super) fn validate_answer_text(summary: &str, text: &str) -> Result<(), String> {
    if summary.trim().is_empty()
        || summary.contains('\n')
        || summary.contains('\r')
        || summary.trim_end().ends_with('#')
    {
        return Err("--summary must be one non-empty line that does not end in #".to_owned());
    }
    let mut fence = FenceScanner::new(FenceIndent::Any);
    for line in normalize_lines(text) {
        let _ = fence.scan(&line);
    }
    if fence.in_fence() {
        return Err("answer examples must end with a closed fence".to_owned());
    }
    if text.trim().is_empty() || !headings(text).is_empty() {
        return Err(
            "answer must be non-empty and contain no ATX heading outside fences".to_owned(),
        );
    }
    Ok(())
}

pub(crate) struct PlannedBody {
    pub body: String,
    pub heading: String,
    pub decision: Option<String>,
    pub present: bool,
}

pub(super) fn single_choices_heading(all: &[Heading]) -> Result<&Heading, String> {
    let choices: Vec<&Heading> = all
        .iter()
        .filter(|h| h.level == 2 && heading_matches(&h.text, "Choices made"))
        .collect();
    if choices.len() != 1 {
        return Err("body needs a single ## Choices made section".to_owned());
    }
    Ok(choices[0])
}

#[derive(Clone, Copy)]
pub(crate) struct DecideAnswerInput<'a> {
    pub repo: &'a str,
    pub params: &'a DecideParams,
}

pub(crate) fn plan_decide_answer(
    body: &str,
    input: DecideAnswerInput<'_>,
    evidence: &str,
    today: &str,
) -> Result<(PlannedBody, Vec<DetectedAmendment>), String> {
    let params = input.params;
    validate_answer_text(&params.summary, &params.body)?;
    let before = parse_decisions(body);
    let question = question_for_answer(&before, params)?;
    let marker = decide_marker(input);
    let (plan, amends) = if let Some(pos) = body.find(&marker) {
        existing_answer(body, &before, question, pos)?
    } else {
        let plan = insert_answer(
            body,
            question,
            params,
            today,
            answer_lines(params, evidence, marker),
        )?;
        let amends = added_amendments(body, &plan.body);
        (plan, amends)
    };
    if !amends.is_empty()
        && !matches!(
            params.basis,
            AuthorityBasis::Founder
                | AuthorityBasis::Action {
                    action: AuthorityAction::ScopeAmendment
                }
        )
    {
        return Err(
            "scope-amendment-unauthorized: amending answer requires --action scope-amendment"
                .to_owned(),
        );
    }
    Ok((plan, amends))
}

fn question_for_answer<'a>(
    before: &'a DecisionRecord,
    params: &DecideParams,
) -> Result<&'a DecisionQuestion, String> {
    let mut matches = before
        .questions
        .iter()
        .filter(|q| q.id.as_deref() == Some(params.question.as_str()));
    let question = matches
        .next()
        .ok_or_else(|| "question absent; migrate: assign an identity and link it".to_owned())?;
    if matches.next().is_some() {
        return Err("duplicated question ID".to_owned());
    }
    if let AuthorityBasis::Action { action } = params.basis
        && question.owner == Some(DecisionOwner::Founder)
        && question.parked_class.as_deref() != Some(action.as_str())
    {
        return Err("founder-owned question needs the founder".to_owned());
    }
    Ok(question)
}

fn existing_answer(
    body: &str,
    record: &DecisionRecord,
    question: &DecisionQuestion,
    marker_pos: usize,
) -> Result<(PlannedBody, Vec<DetectedAmendment>), String> {
    let marker_line = normalize_lines(&body[..marker_pos]).len().saturating_sub(1);
    let all = headings(body);
    let found = all.iter().rfind(|h| h.line < marker_line).and_then(|h| {
        record
            .answers
            .iter()
            .find(|a| {
                a.heading == h.text
                    && a.answers.first() == question.id.as_ref()
                    && a.answers.len() == 1
            })
            .map(|a| (h, a))
    });
    let Some((heading, answer)) = found.filter(|_| question.state == QuestionState::Resolved)
    else {
        return Err("idempotency marker does not identify a resolved answer".to_owned());
    };
    let amends = amendments(body)
        .into_iter()
        .filter(|a| a.unit.id.as_deref() == Some(answer.id.as_str()))
        .map(DetectedAmendment::from)
        .collect();
    Ok((
        PlannedBody {
            body: body.to_owned(),
            heading: format!("{} {}", "#".repeat(heading.level), answer.heading),
            decision: Some(answer.id.clone()),
            present: true,
        },
        amends,
    ))
}

fn insert_answer(
    body: &str,
    question: &DecisionQuestion,
    params: &DecideParams,
    today: &str,
    lines: Vec<String>,
) -> Result<PlannedBody, String> {
    if question.state != QuestionState::Open {
        return Err(
            "question already resolved or ambiguous; migrate: assign an identity and link it"
                .to_owned(),
        );
    }
    let all = headings(body);
    let h = all
        .iter()
        .find(|h| h.text == question.heading)
        .ok_or_else(|| "question heading missing".to_owned())?;
    let dec_id = next_decision_id(body);
    let who = if matches!(params.basis, AuthorityBasis::Founder) {
        "founder"
    } else {
        "coordinator"
    };
    let heading = format!(
        "{} Decision, {today} ({who}; {dec_id}; answers {}): {}",
        "#".repeat(h.level),
        params.question,
        params.summary
    );
    let candidate = insert_decision(body, decision_offset(body, h, true), &heading, &lines);
    if !resolves_question(&candidate, &params.question, &dec_id)
        || !decisions_preserved(body, &candidate, &heading, Some(&params.question))
    {
        return Err(
            "post-condition guard: answer changes unrelated questions or introduces decision problems"
                .to_owned(),
        );
    }
    Ok(PlannedBody {
        body: candidate,
        heading,
        decision: Some(dec_id),
        present: false,
    })
}

fn answer_lines(params: &DecideParams, evidence: &str, marker: String) -> Vec<String> {
    let mut lines = vec![params.body.clone(), String::new(), evidence.to_owned()];
    if matches!(
        params.basis,
        AuthorityBasis::Action {
            action: AuthorityAction::MainRevert
        }
    ) && let Some(reland) = params.reland
    {
        lines.push(format!("Reland: #{reland}"));
    }
    lines.push(marker);
    lines
}

fn resolves_question(candidate: &str, question: &str, decision_id: &str) -> bool {
    let after = parse_decisions(candidate);
    let mut added = after.answers.iter().filter(|a| a.id == decision_id);
    added.next().is_some_and(|a| a.answers == [question])
        && added.next().is_none()
        && after
            .questions
            .iter()
            .find(|q| q.id.as_deref() == Some(question))
            .is_some_and(|q| q.state == QuestionState::Resolved)
}
