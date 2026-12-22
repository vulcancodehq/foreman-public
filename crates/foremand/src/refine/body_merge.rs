use super::choices::{is_decision_heading, provenance_lines};
use super::draft::{DraftDecision, ParsedDraft, is_valid_dated_decision_heading};
use super::lane::write_foreman_block;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{line_starts, newline_of, parse_incident_markers, splice};
use foreman_contract::body::{
    Heading, compute_spec_hash, heading_matches, headings, normalize_lines,
};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_protocol::{RefineDecisionCounts, RefineSectionChange};
use std::collections::{BTreeSet, HashSet};

fn decision_identity_key(heading_text: &str) -> Option<(String, Option<String>)> {
    let lower = heading_text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("decision, ") {
        let date = rest.get(..10)?;
        if !is_valid_calendar_date(date) {
            return None;
        }
        let after_open = rest.get(10..)?.strip_prefix(" (")?;
        let (who_raw, tail) = after_open.split_once(')')?;
        let who = who_raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if who.is_empty() {
            return None;
        }
        let has_d_token = who.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
            tok.strip_prefix('d')
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        });
        let title = if has_d_token {
            None
        } else {
            let t = tail
                .strip_prefix(": ")
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .trim_end_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
                .to_owned();
            Some(t)
        };
        return Some((format!("decision|{date}|{who}"), title));
    }
    if let Some(rest) = lower.strip_prefix("decision needed, ") {
        let date = rest.get(..10)?;
        if !is_valid_calendar_date(date) {
            return None;
        }
        let id = rest
            .get(10..)?
            .strip_prefix(" (")
            .and_then(|tokens| tokens.split_once(')'))
            .and_then(|(tokens, _)| tokens.split_once(';'))
            .map(|(id, _)| id.trim())
            .filter(|id| {
                id.strip_prefix('q').is_some_and(|digits| {
                    !digits.is_empty()
                        && !digits.starts_with('0')
                        && digits.bytes().all(|digit| digit.is_ascii_digit())
                })
            })
            .unwrap_or_default();
        return Some((format!("decision needed|{date}|{id}"), None));
    }
    if lower.starts_with("resolved by #") {
        let token = lower
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        return Some((format!("{token}||"), None));
    }
    None
}

fn is_intake_marker_line(line: &str) -> bool {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    trimmed
        .strip_prefix("<!-- foreman-intake: ")
        .and_then(|s| s.strip_suffix(" -->"))
        .is_some_and(foreman_protocol::is_sha256_hex)
}

pub(super) struct MergedDraft {
    pub(super) body: String,
    pub(super) changes: Vec<RefineSectionChange>,
    pub(super) skipped: Vec<String>,
    pub(super) decisions: RefineDecisionCounts,
}

pub(super) fn merge_draft_into_body(
    body: &str,
    draft: &ParsedDraft,
    base: &str,
    refreshed_at: &str,
) -> ForemandResult<Result<MergedDraft, Vec<String>>> {
    let mut edit = BodyEditor::new(body)?;
    let (decisions, skipped) = match new_decisions(&edit.headings, &draft.decisions) {
        Ok(decisions) => decisions,
        Err(findings) => return Ok(Err(findings)),
    };
    let decision_counts = RefineDecisionCounts {
        kept: edit
            .headings
            .iter()
            .filter(|h| h.level >= 3 && is_decision_heading(&h.text))
            .count(),
        added: decisions.len(),
    };
    edit.put_choices(&draft.choices, &decisions);
    if let Some(done_when) = draft.done_when.as_deref() {
        edit.put_done_when(done_when);
    }
    let mut lane = draft.lane.clone();
    edit.put_foreman(&write_foreman_block(
        body,
        lane.clone(),
        base,
        refreshed_at,
    )?);
    lane.spec_hash = Some(compute_spec_hash(&edit.render().0));
    edit.edits.retain(|edit| edit.change.section != "Foreman");
    edit.put_foreman(&write_foreman_block(body, lane, base, refreshed_at)?);
    let (body, changes) = edit.finish();
    Ok(Ok(MergedDraft {
        body,
        changes,
        skipped,
        decisions: decision_counts,
    }))
}

fn new_decisions(
    headings: &[Heading],
    draft: &[DraftDecision],
) -> Result<(Vec<String>, Vec<String>), Vec<String>> {
    let mut headings_seen: HashSet<_> = headings.iter().map(|h| h.text.as_str()).collect();
    let existing: HashSet<_> = headings
        .iter()
        .filter(|heading| heading.level >= 3 && is_decision_heading(&heading.text))
        .filter_map(|heading| decision_identity_key(&heading.text))
        .collect();
    let mut append = Vec::new();
    let mut skipped = Vec::new();
    let mut findings = Vec::new();
    for entry in draft {
        let heading = entry.heading.as_str();
        if decision_identity_key(heading).is_some_and(|key| existing.contains(&key))
            || !headings_seen.insert(heading)
        {
            skipped.push(heading.to_owned());
        } else if is_valid_dated_decision_heading(heading) {
            append.push(entry.text.clone());
        } else {
            findings.push(format!(
                "Decision subsection cannot be added by refine --apply: {heading}"
            ));
        }
    }
    if findings.is_empty() {
        Ok((append, skipped))
    } else {
        Err(findings)
    }
}

struct SectionBounds {
    heading: usize,
    content: usize,
    end: usize,
    own_end: usize,
}

struct PendingEdit {
    span: std::ops::Range<usize>,
    change: RefineSectionChange,
}

struct BodyEditor<'a> {
    body: &'a str,
    headings: Vec<Heading>,
    starts: Vec<usize>,
    eol: &'static str,
    edits: Vec<PendingEdit>,
}

impl<'a> BodyEditor<'a> {
    fn new(body: &'a str) -> ForemandResult<Self> {
        let headings = headings(body);
        for name in ["Choices made", "Foreman"] {
            if headings
                .iter()
                .filter(|h| h.level == 2 && heading_matches(&h.text, name))
                .count()
                > 1
            {
                return Err(ForemandError::Plan(format!("ambiguous {name} sections")));
            }
        }
        Ok(Self {
            body,
            headings,
            starts: line_starts(body),
            eol: newline_of(body),
            edits: Vec::new(),
        })
    }

    fn bounds(&self, name: &str) -> Option<SectionBounds> {
        let at = |line: usize| self.starts.get(line).copied().unwrap_or(self.body.len());
        let index = self
            .headings
            .iter()
            .position(|h| h.level == 2 && heading_matches(&h.text, name))?;
        let heading = &self.headings[index];
        let subheads = &self.headings[index + 1..];
        let end = subheads
            .iter()
            .find(|h| h.level <= 2)
            .map_or(self.body.len(), |h| at(h.line));
        let own_end = subheads
            .iter()
            .take_while(|h| h.level > 2)
            .find(|h| is_decision_heading(&h.text))
            .map_or(end, |h| at(h.line));
        Some(SectionBounds {
            heading: at(heading.line),
            content: at(heading.line + 1),
            end,
            own_end,
        })
    }

    fn paragraph(&self, text: &str) -> String {
        let eol = self.eol;
        let normalized = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', eol);
        format!("{normalized}{eol}{eol}")
    }

    fn put_choices(&mut self, choices: &str, decisions: &[String]) {
        let eol = self.eol;
        let choices = choices.trim();
        let decisions: String = decisions
            .iter()
            .map(|decision| self.paragraph(decision))
            .collect();
        if let Some(bounds) = self.bounds("Choices made") {
            let existing = &self.body[bounds.content..bounds.own_end];
            let choices = self.paragraph(&retain_provenance(existing, choices));
            self.put("Choices made", bounds.content..bounds.own_end, choices);
            if !decisions.is_empty() {
                self.put("Decisions", bounds.end..bounds.end, decisions);
            }
        } else {
            let choices = self.paragraph(choices);
            let at = self
                .bounds("Foreman")
                .or_else(|| self.bounds("Context"))
                .map_or(self.body.len(), |b| b.heading);
            self.put(
                "Choices made",
                at..at,
                format!("## Choices made{eol}{choices}{decisions}"),
            );
        }
    }

    fn put_done_when(&mut self, done: &str) {
        if let Some(bounds) = self.bounds("Done when")
            && self.body[bounds.content..bounds.own_end].trim() != done.trim()
        {
            self.put(
                "Done when",
                bounds.content..bounds.own_end,
                self.paragraph(done.trim()),
            );
        }
    }

    fn put_foreman(&mut self, fence: &str) {
        let eol = self.eol;
        if let Some(bounds) = self.bounds("Foreman") {
            self.put("Foreman", bounds.content..bounds.end, self.paragraph(fence));
        } else {
            let normalized = self.paragraph(fence);
            let at = self.body.len();
            let fence = &normalized[..normalized.len() - eol.len()];
            self.put("Foreman", at..at, format!("{eol}## Foreman{eol}{fence}"));
        }
    }

    fn put(&mut self, section: &str, span: std::ops::Range<usize>, text: String) {
        let eol = self.eol;
        let before = &self.body[span.clone()];
        let cleaned = strip_intake(&text);
        let mut after = retain_incidents(before, cleaned, eol);
        if span.start > 0
            && span.is_empty()
            && !matches!(
                self.body.as_bytes().get(span.start - 1),
                Some(b'\n' | b'\r')
            )
        {
            after.insert_str(0, eol);
        }
        if before != after {
            self.edits.push(PendingEdit {
                span,
                change: RefineSectionChange {
                    section: section.to_owned(),
                    before: before.to_owned(),
                    after,
                },
            });
        }
    }

    fn render(&mut self) -> (String, Option<RefineSectionChange>) {
        self.edits.sort_by_key(|edit| {
            let rank = match edit.change.section.as_str() {
                "Choices made" => 1,
                "Decisions" => 2,
                "Foreman" => 3,
                _ => 0,
            };
            std::cmp::Reverse((edit.span.start, edit.span.end, rank))
        });
        let mut body = self.body.to_owned();
        for edit in &self.edits {
            body = splice(&body, edit.span.start, edit.span.end, &edit.change.after);
        }
        let markers = restore_intake(self.body, &mut body, self.eol);
        (body, markers)
    }

    fn finish(mut self) -> (String, Vec<RefineSectionChange>) {
        let (body, markers) = self.render();
        let changes = self
            .edits
            .into_iter()
            .rev()
            .map(|edit| edit.change)
            .chain(markers)
            .collect();
        (body, changes)
    }
}

fn retain_provenance(before: &str, after: &str) -> String {
    let mut present: HashSet<_> = provenance_lines(after)
        .map(|line| line.trim_end().to_owned())
        .collect();
    let missing: Vec<_> = provenance_lines(before)
        .filter(|line| present.insert(line.trim_end().to_owned()))
        .collect();
    if missing.is_empty() {
        after.to_owned()
    } else if after.trim().is_empty() {
        missing.join("\n")
    } else {
        format!("{after}\n\n{}", missing.join("\n"))
    }
}

fn retain_incidents(before: &str, after: String, eol: &str) -> String {
    let retained: HashSet<_> = parse_incident_markers(&after)
        .into_iter()
        .map(|marker| (marker.key, marker.fingerprint))
        .collect();
    let missing: Vec<_> = parse_incident_markers(before)
        .into_iter()
        .filter(|m| !retained.contains(&(m.key.clone(), m.fingerprint.clone())))
        .map(|m| {
            format!(
                "<!-- foreman-incident: key={} fingerprint={} -->",
                m.key, m.fingerprint
            )
        })
        .collect();
    if missing.is_empty() {
        after
    } else {
        format!(
            "{}{eol}{eol}{}{eol}{eol}",
            after.trim_end(),
            missing.join(eol)
        )
    }
}

fn strip_intake(body: &str) -> String {
    let mut starts = line_starts(body);
    starts.push(body.len());
    starts
        .windows(2)
        .map(|span| &body[span[0]..span[1]])
        .filter(|line| !is_intake_marker_line(line))
        .collect()
}

fn restore_intake(old: &str, body: &mut String, eol: &str) -> Option<RefineSectionChange> {
    let mut seen = BTreeSet::new();
    let original: Vec<_> = normalize_lines(old)
        .into_iter()
        .filter(|line| is_intake_marker_line(line) && seen.insert(line.clone()))
        .collect();
    if original.is_empty() {
        return None;
    }
    let retained: Vec<_> = normalize_lines(body)
        .into_iter()
        .filter(|line| is_intake_marker_line(line))
        .collect();
    if original
        .iter()
        .all(|m| retained.iter().filter(|r| *r == m).count() == 1)
    {
        return None;
    }

    let after = format!("{}{eol}", original.join(eol));
    let cleaned = strip_intake(body);
    *body = format!("{}{eol}{eol}{after}", cleaned.trim_end());
    Some(RefineSectionChange {
        section: "Intake markers".to_owned(),
        before: retained.join(eol),
        after,
    })
}

#[cfg(test)]
mod tests {
    use super::super::draft::{ParsedDraft, parse_draft};
    use super::merge_draft_into_body;
    use crate::error::{ForemandError, ForemandResult};
    use foreman_contract::body::{normalize_lines, section};

    const FOREMAN_FENCE: &str = "~~~yaml\nlane:\n  base: aaaa111\n  refreshed_at: 2025-10-01T00:00:00Z\n  touches: [src/query.rs]\n~~~";
    const BASE: &str = "aaaa111";
    const REFRESHED_AT: &str = "2025-10-01T00:00:00Z";
    const CHOICE: &str = "- Keep the existing workload.";
    const DECISION: &str = "### Decision, 2025-10-01 (founder): Use the existing workload";

    fn draft_with_decision() -> ParsedDraft {
        let draft = format!(
            "## Choices made\n{CHOICE}\n\n## Foreman\n{FOREMAN_FENCE}\n\n## Decisions\n{DECISION}\nKeep the current gate.\n"
        );
        parse_draft(&draft, false).0.unwrap()
    }

    #[test]
    fn empty_choices_are_filled_before_appended_decisions() {
        let draft = draft_with_decision();
        for tail in ["".to_owned(), format!("## Foreman\n{FOREMAN_FENCE}\n")] {
            let body = format!("## Goal\nMeasure the query.\n\n## Choices made\n{tail}");
            let merged = merge_draft_into_body(&body, &draft, BASE, REFRESHED_AT)
                .unwrap()
                .unwrap();
            let choices = section(&merged.body, "Choices made").unwrap();
            let choice_at = choices.content.find(CHOICE).unwrap();
            let decision_at = choices.content.find(DECISION).unwrap();
            assert!(choice_at < decision_at, "{}", choices.content);
        }
    }

    #[test]
    fn choices_preserve_omitted_provenance_once() -> ForemandResult<()> {
        let source = "Source: synthetic tracker #42";
        let filed = "Filed on 2026-01-02 at the founder's request";
        let padded = format!("{source}  ");
        for (before, draft_provenance, empty) in [
            (source, "", false),
            (source, source, false),
            (padded.as_str(), source, false),
            (source, "", true),
        ] {
            let body = format!(
                "## Choices made\r\n{CHOICE}\r\n\r\n{before}\r\n{filed}\r\n\r\n~~~text\r\nSource: fenced example\r\n~~~\r\n"
            );
            let draft = format!(
                "## Choices made\n{CHOICE}\n\n{draft_provenance}\n\n## Foreman\n{FOREMAN_FENCE}"
            );
            let (draft, _) = parse_draft(&draft, false);
            let mut draft = draft.map_err(|findings| ForemandError::Plan(findings.join(", ")))?;
            if empty {
                draft.choices.clear();
            }
            let merged = merge_draft_into_body(&body, &draft, BASE, REFRESHED_AT)?.unwrap();
            let lines = normalize_lines(&merged.body);
            for provenance in [source, filed] {
                assert_eq!(
                    lines
                        .iter()
                        .filter(|line| line.trim_end() == provenance)
                        .count(),
                    1
                );
            }
            if empty {
                assert!(
                    merged
                        .body
                        .starts_with(&format!("## Choices made\r\n{source}"))
                );
            }
            assert!(!merged.body.contains("Source: fenced example"));
        }
        Ok(())
    }

    #[test]
    fn restoring_intake_keeps_one_of_each_marker_on_mixed_line_endings() {
        let draft = draft_with_decision();
        let keep = format!("<!-- foreman-intake: {} -->", "a".repeat(64));
        let moved = format!("<!-- foreman-intake: {} -->", "b".repeat(64));
        for ending in ["\n", "\r", "\r\n"] {
            let body = format!(
                "## Goal\r\nMeasure the query.\n{keep}{ending}Context remains.\r\n\r\n## Choices made\r\n{moved}\r\n"
            );
            let merged = merge_draft_into_body(&body, &draft, BASE, REFRESHED_AT)
                .unwrap()
                .unwrap();
            let lines = normalize_lines(&merged.body);
            for marker in [&keep, &moved] {
                assert_eq!(
                    lines.iter().filter(|line| *line == marker).count(),
                    1,
                    "{ending:?}: {}",
                    merged.body
                );
            }
        }
    }
}
