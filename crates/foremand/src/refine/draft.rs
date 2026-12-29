use super::choices::{
    canonicalize_labels, choice_bullets_raw, is_decision_heading, outside_code_spans,
    own_section_text, parse_unordered_bullet, trim_blank_lines,
};
use super::lane::parse_draft_lane;
use super::visual::{declared_scenarios, scenario_elements};
use foreman_contract::body::{
    FenceIndent, FenceLine, FenceScanner, ForemanLane, headings, normalize_lines, parse_decisions,
    section,
};
use foreman_contract::schema::is_valid_calendar_date;
use std::collections::HashMap;

const ALLOWED_DRAFT_SECTIONS: [&str; 5] = [
    "Choices made",
    "Foreman",
    "Done when",
    "Decisions",
    "Open questions",
];

pub(super) const CHOICES_AFTER_DECISION_PREFIXES: [&str; 18] = [
    "Refinement path:",
    "Evidence plan (",
    "Callers:",
    "Usage sketch:",
    "Alternatives:",
    "Selected shape:",
    "Settled by:",
    "Investigation:",
    "Enforcer:",
    "Limit:",
    "Dropped choice:",
    "Done-when coverage:",
    "Empty touches:",
    "New file:",
    "Visual scenario:",
    "Redesign proposal:",
    "Scope rationale:",
    "Commit boundary:",
];

const READ_ONLY_SECTIONS: [&str; 4] = ["Goal", "Why", "Out of scope", "Production effects"];

pub(super) struct DraftReading {
    pub(super) draft: Result<ParsedDraft, Vec<String>>,
    pub(super) design_needed: Vec<String>,
    read_only: Vec<(String, String)>,
}

impl DraftReading {
    /// Names each read-only section whose text differs from the issue's own section.
    pub(super) fn changed_read_only(&self, body: &str) -> Vec<String> {
        let settled = |text: &str| {
            let lines = normalize_lines(text);
            let lines: Vec<_> = lines.iter().map(|line| line.trim_end()).collect();
            trim_blank_lines(&lines.join("\n")).to_owned()
        };
        self.read_only
            .iter()
            .filter(|(name, text)| {
                section(body, name).is_none_or(|live| settled(&live.content) != settled(text))
            })
            .map(|(name, _)| {
                format!("read-only section changed: {name}; remove it or copy it unchanged from the issue")
            })
            .collect()
    }
}

/// Blanks the read-only sections, so line numbers stay, and canonicalizes the labels of the rest.
fn split_read_only(text: &str) -> (String, Vec<(String, String)>) {
    let mut lines = normalize_lines(text);
    let mut sections = headings(text);
    sections.retain(|heading| heading.level <= 2);
    let mut read_only = Vec::new();
    for (index, heading) in sections.iter().enumerate() {
        let end = sections
            .get(index + 1)
            .map_or(lines.len(), |next| next.line);
        let own = &mut lines[heading.line..end];
        match (heading.level, heading.text.as_str()) {
            (2, name) if READ_ONLY_SECTIONS.contains(&name) => {
                read_only.push((name.to_owned(), own[1..].join("\n")));
                own.fill(String::new());
            }
            (2, "Choices made" | "Open questions") => canonicalize_labels(&mut own[1..]),
            _ => {}
        }
    }
    (lines.join("\n"), read_only)
}

pub(super) struct ParsedDraft {
    pub(super) choices: String,
    pub(super) lane: ForemanLane,
    pub(super) done_when: Option<String>,
    pub(super) decisions: Vec<DraftDecision>,
    pub(super) bullets: Vec<String>,
    pub(super) decision_bullets: Vec<String>,
    pub(super) scenarios: Vec<(String, Vec<String>)>,
    pub(super) declared: Vec<String>,
    pub(super) own_choices: String,
    pub(super) has_decisions: bool,
    pub(super) has_open_questions: bool,
}

pub(super) struct DraftDecision {
    pub(super) heading: String,
    pub(super) text: String,
}

pub(super) fn is_valid_dated_decision_heading(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("Decision, ") else {
        return false;
    };
    let Some(date) = rest.get(..10) else {
        return false;
    };
    if !is_valid_calendar_date(date) {
        return false;
    }
    let Some(after_open) = rest.get(10..).and_then(|s| s.strip_prefix(" (")) else {
        return false;
    };
    let Some((who, tail)) = after_open.split_once(')') else {
        return false;
    };
    if who.is_empty() {
        return false;
    }
    tail.is_empty()
        || tail
            .strip_prefix(": ")
            .is_some_and(|s| s.chars().next().is_some_and(|c| !c.is_whitespace()))
}

fn is_valid_draft_decision_heading(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("decision,") {
        return is_valid_dated_decision_heading(text);
    }
    if let Some(rest) = lower.strip_prefix("decision needed, ") {
        return rest.get(..10).is_some_and(is_valid_calendar_date);
    }
    is_decision_heading(text)
}

pub(super) fn parse_draft(text: &str, design_enabled: bool) -> DraftReading {
    let mut findings: Vec<_> = unclosed_section_fence(text).into_iter().collect();
    let (text, read_only) = split_read_only(text);
    let (draft, design_needed) = parse_editable(&text, design_enabled, &mut findings);
    DraftReading {
        draft: draft.ok_or(findings),
        design_needed,
        read_only,
    }
}

fn parse_editable(
    text: &str,
    design_enabled: bool,
    findings: &mut Vec<String>,
) -> (Option<ParsedDraft>, Vec<String>) {
    findings.extend(validate_sections(text));
    let choices_sec = section(text, "Choices made");
    let choices_content = choices_sec.as_ref().map_or("", |s| &s.content);
    if choices_content.trim().is_empty() {
        findings.push("missing or empty Choices made".to_owned());
    }
    let foreman_sec = section(text, "Foreman");
    let lane = match foreman_sec.as_ref().map(|s| parse_draft_lane(&s.content)) {
        Some(Ok(lane)) => Some(lane),
        Some(Err(message)) => {
            findings.push(message);
            None
        }
        None => {
            findings.push("missing Foreman".to_owned());
            findings.push("Foreman needs one yaml fence".to_owned());
            None
        }
    };
    if lane.as_ref().is_some_and(|lane| lane.touches.is_empty())
        && !choice_bullets_raw(choices_content).iter().any(|b| {
            b.strip_prefix("Empty touches:")
                .is_some_and(|r| !r.trim().is_empty())
        })
    {
        findings.push("empty touches needs a Choices made bullet starting `Empty touches:` that explains why the lane edits no file".to_owned());
    }

    let questions_sec = section(text, "Open questions");
    let questions = questions_sec.as_ref().map_or("", |s| &s.content);
    let (questions, design_needed) = split_questions(questions, design_enabled);
    if !matches!(
        questions.trim().to_ascii_lowercase().as_str(),
        "" | "none" | "none."
    ) {
        findings.push(open_question_finding());
    }

    let decision_sec = section(text, "Decisions");
    let (choices_text, mut all_decisions) = split_choices(choices_content, findings);
    all_decisions.extend(draft_decisions(
        text,
        decision_sec.as_ref().map(|s| s.content.as_str()),
        findings,
    ));

    let Some(lane) = lane.filter(|_| findings.is_empty()) else {
        return (None, design_needed);
    };
    let joined = std::iter::once(choices_text.as_str())
        .chain(all_decisions.iter().map(|decision| decision.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let joined_no_dec_heads = normalize_lines(&joined)
        .into_iter()
        .filter(|l| !(l.starts_with("### Decision") || l.starts_with("### Resolved by")))
        .collect::<Vec<_>>()
        .join("\n");

    let draft = ParsedDraft {
        bullets: choice_bullets_raw(&choices_text),
        decision_bullets: choice_bullets_raw(&joined_no_dec_heads),
        scenarios: scenario_elements(&joined),
        declared: declared_scenarios(text),
        own_choices: own_section_text(text, "Choices made").unwrap_or_default(),
        choices: choices_text,
        lane,
        done_when: section(text, "Done when").map(|s| trim_blank_lines(&s.content).to_owned()),
        decisions: all_decisions,
        has_decisions: decision_sec.is_some(),
        has_open_questions: questions_sec.is_some(),
    };
    (Some(draft), design_needed)
}

fn unclosed_section_fence(text: &str) -> Option<String> {
    let mut scan = FenceScanner::new(FenceIndent::Any);
    let mut opening: Option<(usize, String, bool)> = None;
    for (idx, line) in normalize_lines(text).iter().enumerate() {
        match scan.scan(line) {
            FenceLine::Open => opening = Some((idx + 1, line.trim().to_owned(), false)),
            FenceLine::Close => opening = None,
            FenceLine::Inside => {
                if let Some((_, _, ref mut hides)) = opening
                    && let Some(rest) = line.strip_prefix("## ")
                {
                    let name = rest.trim().trim_end_matches('#').trim();
                    if ALLOWED_DRAFT_SECTIONS.contains(&name) {
                        *hides = true;
                    }
                }
            }
            FenceLine::Outside => {}
        }
    }
    if let Some((line_no, fence_text, true)) = opening {
        return Some(format!(
            "draft has an unclosed fence at line {line_no} ({fence_text}); close it and apply again"
        ));
    }

    None
}

fn validate_sections(text: &str) -> Vec<String> {
    let mut findings = Vec::new();
    let hs = headings(text);
    let prose = outside_code_spans(text);
    for entity in ["&lt;", "&gt;", "&amp;"] {
        if prose.contains(entity) {
            findings.push(format!(
                "draft contains HTML-escaped {entity} outside code; unescape the draft and apply again"
            ));
        }
    }

    let level2: Vec<&foreman_contract::body::Heading> =
        hs.iter().filter(|h| h.level == 2).collect();
    let mut sec_counts: HashMap<&str, usize> = HashMap::new();
    for h in &level2 {
        *sec_counts.entry(h.text.as_str()).or_insert(0) += 1;
        if !ALLOWED_DRAFT_SECTIONS.contains(&h.text.as_str()) {
            findings.push(format!("unknown section: {}", h.text));
        }
    }
    for (name, count) in &sec_counts {
        if *count > 1 {
            findings.push(format!("duplicate section: {name}"));
        }
    }

    findings
}

fn split_questions(text: &str, design_enabled: bool) -> (String, Vec<String>) {
    let mut design_needed = Vec::new();
    let questions_filtered = if design_enabled {
        normalize_lines(text)
            .into_iter()
            .filter(|line| {
                let t = line.trim();
                let stripped = parse_unordered_bullet(t).map_or(t, |(_, c)| c);
                if let Some(rest) = stripped.strip_prefix("Design needed:") {
                    let item = rest.trim();
                    if !item.is_empty() {
                        design_needed.push(item.to_owned());
                        return false;
                    }
                }
                true
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_owned()
    };
    (questions_filtered, design_needed)
}

fn open_question_finding() -> String {
    "open questions: record a `### Decision needed, YYYY-MM-DD` and add `needs: decision`"
        .to_owned()
}

fn draft_decisions(
    text: &str,
    decisions: Option<&str>,
    findings: &mut Vec<String>,
) -> Vec<DraftDecision> {
    let parsed_decs = parse_decisions(text);
    if parsed_decs
        .questions
        .iter()
        .any(|q| q.state != foreman_contract::body::QuestionState::Resolved)
    {
        findings.push(open_question_finding());
    }
    if !parsed_decs.malformed.is_empty() {
        findings.push(format!(
            "malformed decision heading: {}",
            parsed_decs.malformed.join(", ")
        ));
    }

    let Some(text) = decisions else {
        return Vec::new();
    };
    let decision_heads: Vec<_> = headings(text)
        .into_iter()
        .filter(|h| h.level == 3)
        .collect();
    if decision_heads.is_empty()
        || decision_heads
            .iter()
            .any(|h| !is_valid_draft_decision_heading(&h.text))
    {
        findings.push("Decisions needs dated Decision or recorded decision headings".to_owned());
    }

    let decisions_lines = normalize_lines(text);
    decision_heads
        .iter()
        .enumerate()
        .map(|(idx, h)| {
            let end = decision_heads
                .get(idx + 1)
                .map_or(decisions_lines.len(), |n| n.line);
            DraftDecision {
                heading: h.text.clone(),
                text: decisions_lines
                    .get(h.line..end)
                    .unwrap_or(&[])
                    .join("\n")
                    .trim()
                    .to_owned(),
            }
        })
        .collect()
}

fn split_choices(text: &str, findings: &mut Vec<String>) -> (String, Vec<DraftDecision>) {
    let choices_lines = normalize_lines(text);
    let choices_heads = headings(text);
    let nested_spans: Vec<_> = choices_heads
        .iter()
        .filter(|h| h.level >= 3 && is_decision_heading(&h.text))
        .map(|h| {
            let end = choices_heads
                .iter()
                .find(|n| n.line > h.line && (n.level <= h.level || is_decision_heading(&n.text)))
                .map_or(choices_lines.len(), |n| n.line);
            (h, end)
        })
        .collect();

    let choices_text: Vec<_> = choices_lines
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            !nested_spans
                .iter()
                .any(|&(heading, end)| *idx >= heading.line && *idx < end)
        })
        .map(|(_, l)| l.as_str())
        .collect();
    let choices_text = trim_blank_lines(&choices_text.join("\n")).to_owned();

    let nested_decisions: Vec<_> = nested_spans
        .iter()
        .map(|&(heading, end)| DraftDecision {
            heading: heading.text.clone(),
            text: choices_lines
                .get(heading.line..end)
                .unwrap_or(&[])
                .join("\n")
                .trim()
                .to_owned(),
        })
        .collect();

    for nd in &nested_decisions {
        let mut f = FenceScanner::new(FenceIndent::Any);
        for line in normalize_lines(&nd.text) {
            if f.is_fenced(&line) {
                continue;
            }
            if let Some((0, rest)) = parse_unordered_bullet(&line)
                && CHOICES_AFTER_DECISION_PREFIXES
                    .iter()
                    .any(|p| rest.starts_with(p))
            {
                findings.push(
                    "choices-after-decision: place new Choices bullets before the first dated subsection in Choices made".to_owned(),
                );
                break;
            }
        }
    }

    (choices_text, nested_decisions)
}
