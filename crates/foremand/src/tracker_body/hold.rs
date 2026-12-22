use foreman_contract::body::{QuestionState, headings, parse_decisions, parse_holds};

use crate::refine::update_current_spec_hash;

use super::decisions::{decisions_preserved, next_decision_id, single_choices_heading};
use super::sections::{decision_offset, insert_decision};
use super::validate_single_line;

pub(crate) struct PlannedHoldBody {
    pub body: String,
    pub decision: Option<String>,
    pub heading: Option<String>,
    pub reason: Option<String>,
    pub present: bool,
}

pub(crate) fn plan_hold_body(
    body: &str,
    until: u64,
    reason: &str,
    today: &str,
) -> Result<PlannedHoldBody, String> {
    validate_single_line(reason, "--reason")?;
    let all = headings(body);
    let choices = single_choices_heading(&all)?;
    if parse_decisions(body)
        .questions
        .iter()
        .any(|q| q.id.is_none() && q.state != QuestionState::Resolved)
    {
        return Err(
            "open or ambiguous legacy question; answer or migrate it before recording a hold"
                .to_owned(),
        );
    }
    if let Some(existing) = parse_holds(body).into_iter().find(|h| h.until == until) {
        let heading = all
            .iter()
            .find(|h| {
                parse_holds(&format!("{} {}", "#".repeat(h.level), h.text))
                    .into_iter()
                    .any(|hold| hold.until == until && hold.id == existing.id)
            })
            .map(|h| format!("{} {}", "#".repeat(h.level), h.text));
        return Ok(PlannedHoldBody {
            body: body.to_owned(),
            decision: existing.id,
            heading,
            reason: existing.reason,
            present: true,
        });
    }
    let dec_id = next_decision_id(body);
    let heading = format!("### Decision, {today} (coordinator; {dec_id}): hold until #{until}");
    let candidate = insert_decision(
        body,
        decision_offset(body, choices, false),
        &heading,
        &[format!("Reason: {reason}")],
    );
    if parse_decisions(&candidate)
        .answers
        .iter()
        .filter(|a| a.id == dec_id)
        .count()
        != 1
        || !decisions_preserved(body, &candidate, &heading, None)
    {
        return Err(
            "post-condition guard: hold changes unrelated headings or introduces decision problems"
                .to_owned(),
        );
    }
    Ok(PlannedHoldBody {
        body: update_current_spec_hash(body, candidate).map_err(|error| error.to_string())?,
        decision: Some(dec_id),
        heading: Some(heading),
        reason: Some(reason.to_owned()),
        present: false,
    })
}
