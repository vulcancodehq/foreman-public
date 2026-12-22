use foreman_contract::body::{Heading, headings, normalize_lines, parse_decisions, parse_holds};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{DecisionAuthor, QuestionOwner, is_sha256_hex};
use serde_json::json;

use super::decisions::{
    decisions_preserved, next_decision_id, next_question_id, single_choices_heading,
    validate_answer_text,
};
use super::sections::{decision_offset, heading_range, insert_decision};
use super::{PlannedBody, is_question_id, newline_of, splice};

#[derive(Clone, Copy)]
pub(crate) struct AppendInput<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub text: &'a str,
    pub today: &'a str,
}

pub(crate) fn plan_append_decision(
    body: &str,
    input: AppendInput<'_>,
    by: DecisionAuthor,
    summary: Option<&str>,
) -> Result<PlannedBody, String> {
    validate_append_decision(summary, input.text)?;
    let marker = append_marker(input, "decision", by.as_str(), summary, None);
    let all = headings(body);
    if let Some(prev) = marked_heading(body, &all, &marker) {
        let prev = prev?;
        let decision = parse_decisions(body)
            .answers
            .into_iter()
            .find(|a| a.heading == prev.text)
            .ok_or_else(invalid_marker)?;
        return Ok(PlannedBody {
            body: body.to_owned(),
            heading: format!("{} {}", "#".repeat(prev.level), prev.text),
            decision: Some(decision.id),
            present: true,
        });
    }

    let id = next_decision_id(body);
    let today = input.today;
    let heading = match summary {
        Some(s) => format!("### Decision, {today} ({}; {id}): {s}", by.as_str()),
        None => format!("### Decision, {today} ({}; {id})", by.as_str()),
    };
    finish_append(
        body,
        &all,
        heading,
        &[input.text.to_owned(), String::new(), marker],
        Some(id),
    )
}

fn validate_append_decision(summary: Option<&str>, text: &str) -> Result<(), String> {
    validate_answer_text(summary.unwrap_or("append"), text)?;
    if summary.is_some_and(|s| {
        s.to_ascii_lowercase()
            .strip_prefix("hold until #")
            .is_some_and(|r| matches!(r.as_bytes().first(), Some(b'1'..=b'9')))
    }) {
        return Err("use foreman hold to record a hold".to_owned());
    }
    let lines = normalize_lines(text);
    for rest in lines
        .iter()
        .filter_map(|line| line.strip_prefix("Authority: grant "))
    {
        for (action, extra) in [
            ("product-choice", " and its founder notice"),
            ("recovery-followup", ""),
            ("main-revert", ""),
        ] {
            if rest
                .split_once(&format!(", action {action}, decision "))
                .is_some_and(|(_, tail)| is_sha256_hex(tail))
            {
                return Err(format!(
                    "use decide --action {action} to record the ruling{extra}"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn plan_append_question(
    body: &str,
    input: AppendInput<'_>,
    owner: QuestionOwner,
    parked_class: Option<&str>,
) -> Result<PlannedBody, String> {
    validate_answer_text("append", input.text)?;
    let marker = append_marker(input, "question", owner.as_str(), None, parked_class);
    let all = headings(body);
    if let Some(prev) = marked_heading(body, &all, &marker) {
        let prev = prev?;
        if !parse_decisions(body)
            .questions
            .iter()
            .any(|q| q.heading == prev.text)
        {
            return Err(invalid_marker());
        }
        return Ok(PlannedBody {
            body: body.to_owned(),
            heading: format!("{} {}", "#".repeat(prev.level), prev.text),
            decision: None,
            present: true,
        });
    }

    let heading = format!(
        "### Decision needed, {} ({}; {})",
        input.today,
        next_question_id(body),
        owner.as_str()
    );
    let mut lines = vec![input.text.to_owned(), String::new()];
    if let Some(cls) = parked_class {
        lines.push(format!("<!-- foreman-parked: {cls} -->"));
    }
    lines.push(marker);
    finish_append(body, &all, heading, &lines, None)
}

fn invalid_marker() -> String {
    "idempotency marker does not identify a decision section".to_owned()
}

fn marked_heading<'a>(
    body: &str,
    headings: &'a [Heading],
    marker: &str,
) -> Option<Result<&'a Heading, String>> {
    let line = normalize_lines(body).iter().position(|l| l == marker)?;
    Some(
        headings
            .iter()
            .rfind(|h| h.line < line)
            .ok_or_else(invalid_marker),
    )
}

fn finish_append(
    body: &str,
    all: &[Heading],
    heading: String,
    lines: &[String],
    decision: Option<String>,
) -> Result<PlannedBody, String> {
    let choices = single_choices_heading(all)?;
    let candidate = insert_decision(body, decision_offset(body, choices, true), &heading, lines);
    if !decisions_preserved(body, &candidate, &heading, None)
        || parse_holds(&candidate) != parse_holds(body)
    {
        return Err(
            "post-condition guard: unrelated questions or decisions changed; use --migrate-question for legacy questions"
                .to_owned(),
        );
    }
    Ok(PlannedBody {
        body: candidate,
        heading,
        decision,
        present: false,
    })
}

fn append_marker(
    input: AppendInput<'_>,
    kind: &str,
    actor_or_owner: &str,
    summary: Option<&str>,
    parked_class: Option<&str>,
) -> String {
    let mut id = vec![
        json!(input.repo.to_ascii_lowercase()),
        json!(input.issue),
        json!(kind),
        json!(actor_or_owner),
        json!(summary),
        json!(input.text),
    ];
    if let Some(p) = parked_class {
        id.push(json!(p));
    }
    let encoded = serde_json::Value::Array(id).to_string();
    format!(
        "<!-- foreman-append: {} -->",
        sha256_hex(encoded.as_bytes())
    )
}

fn contains_word_ci(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    !n.is_empty()
        && h.len() >= n.len()
        && (0..=h.len() - n.len()).any(|i| {
            (i == 0 || !is_word(h[i - 1]))
                && (i + n.len() == h.len() || !is_word(h[i + n.len()]))
                && h[i..i + n.len()].eq_ignore_ascii_case(n)
        })
}

pub(crate) fn plan_migrate_question(
    body: &str,
    target_heading: &str,
    question_id: &str,
    owner: QuestionOwner,
) -> Result<PlannedBody, String> {
    let all = headings(body);
    let before = parse_decisions(body);
    let matches: Vec<&Heading> = all
        .iter()
        .filter(|h| {
            let r = heading_range(body, h);
            body[r.heading_start..r.start].trim_end_matches(['\r', '\n']) == target_heading
        })
        .collect();
    if matches.len() != 1 {
        return Err("--migrate-question must name exactly one existing heading".to_owned());
    }
    let h = matches[0];
    let question = before
        .questions
        .iter()
        .find(|q| q.heading == h.text)
        .ok_or_else(|| "--migrate-question needs a dated Decision needed heading".to_owned())?;
    if question.id.is_some() {
        return Err("question already conforms".to_owned());
    }
    let Some(prefix) = h.text.get(..17) else {
        return Err("--migrate-question needs a dated Decision needed heading".to_owned());
    };
    let Some(date) = h.text.get(17..27) else {
        return Err("--migrate-question needs a dated Decision needed heading".to_owned());
    };
    if !prefix.eq_ignore_ascii_case("decision needed, ") || !is_valid_calendar_date(date) {
        return Err("--migrate-question needs a dated Decision needed heading".to_owned());
    }
    if !is_question_id(question_id) || contains_word_ci(body, question_id) {
        return Err("question identity is invalid or already used".to_owned());
    }
    let nl = newline_of(body);
    let new_heading = format!(
        "### Decision needed, {date} ({question_id}; {})",
        owner.as_str()
    );
    let range = heading_range(body, h);
    let old = &body[range.heading_start..range.start];
    let suffix = if old.ends_with("\r\n") {
        "\r\n"
    } else if old.ends_with('\n') {
        "\n"
    } else if old.ends_with('\r') {
        "\r"
    } else {
        ""
    };
    let free = h.text.get(27..).unwrap_or("").trim();
    let replacement = if free.is_empty() {
        format!("{new_heading}{suffix}")
    } else {
        format!("{new_heading}{nl}{free}{suffix}")
    };
    let candidate = splice(body, range.heading_start, range.start, &replacement);
    let after = parse_decisions(&candidate);
    let migrated_ok = after
        .questions
        .iter()
        .any(|q| q.id.as_deref() == Some(question_id) && q.owner == Some(owner));
    let new_problems = after.problems.iter().any(|p| {
        !before
            .problems
            .iter()
            .any(|b| b.rule == p.rule && b.message == p.message)
    });
    if !migrated_ok || new_problems {
        return Err("post-condition guard: migration introduces decision problems".to_owned());
    }
    Ok(PlannedBody {
        body: candidate,
        heading: new_heading,
        decision: None,
        present: false,
    })
}
