mod amendments;
mod append;
mod decisions;
mod hold;
mod markers;
mod sections;

pub(crate) use foreman_contract::body::{done_when_items, has_matching_quote, outside_fences};

pub(crate) use amendments::{
    DetectedAmendment, added_amendments, amendment_notices, amendment_refusals,
    has_live_decision_amendment,
};
pub(crate) use append::{
    AppendInput, plan_append_decision, plan_append_question, plan_migrate_question,
};
pub(crate) use decisions::{
    DecideAnswerInput, PlannedBody, plan_decide_answer, recorded_decision_for_date,
    remaining_questions, validate_single_line,
};
pub(crate) use hold::{PlannedHoldBody, plan_hold_body};
pub(crate) use markers::{
    body_revision, branch_issue, decide_marker, format_authority_receipt, intake_marker,
    is_incident_identity, is_incident_repair, is_lowercase_slug, is_question_id,
    parse_incident_markers, with_incident_marker,
};
pub(crate) use sections::{
    format_design_foreman_yaml, line_starts, newline_of, replace_foreman_section, splice,
};

#[cfg(test)]
mod tests;
