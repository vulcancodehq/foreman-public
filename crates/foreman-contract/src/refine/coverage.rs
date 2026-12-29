use super::choices::parse_unordered_bullet;
use crate::body::{
    ForemanLane, amendment_units, done_when_items, find_scope_receipt, has_amendment_language,
    has_matching_quote, is_live_decision, outside_fences,
};
use foreman_protocol::{RefineDraftGap, RefineGapSection};
use std::collections::BTreeMap;

fn is_atx_heading_line(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && line
            .as_bytes()
            .get(hashes)
            .is_some_and(|&b| b == b' ' || b == b'\t')
}

fn normalized_ws_lower(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn valid_narrowing(item: &str, value: &str) -> bool {
    let Some(after_narrow) = value.strip_prefix("narrowed:") else {
        return false;
    };
    let text = after_narrow.trim_start();
    let Some(open_ch) = text.chars().next() else {
        return false;
    };
    if !matches!(open_ch, '"' | '\u{201c}') {
        return false;
    }
    let content_start = open_ch.len_utf8();
    let requirement = normalized_ws_lower(item);
    let longest_end = text
        .char_indices()
        .filter(|&(idx, c)| idx >= content_start && matches!(c, '"' | '\u{201d}'))
        .filter_map(|(close_idx, close_ch)| {
            let quoted = normalized_ws_lower(text.get(content_start..close_idx)?);
            (quoted.split(' ').count() >= 4 && requirement.contains(&quoted))
                .then_some(close_idx + close_ch.len_utf8())
        })
        .max();
    let Some(quote_end) = longest_end else {
        return false;
    };
    let Some(tail) = text.get(quote_end..) else {
        return false;
    };
    tail.chars().next().is_some_and(char::is_whitespace) && !tail.trim().is_empty()
}

pub fn coverage_gaps(
    done_source_body: &str,
    choices: &str,
    lane: &ForemanLane,
    live_issue_body: &str,
) -> Vec<RefineDraftGap> {
    let done = done_when_items(done_source_body);
    let choices = outside_fences(choices);
    let lines: Vec<_> = choices.lines().collect();
    let boundaries = lines
        .iter()
        .position(|line| is_atx_heading_line(line))
        .unwrap_or(lines.len());
    let (own, subsections) = lines.split_at(boundaries);
    let (map_count, rows) = coverage_rows(own);
    let mut gaps = map_gaps(map_count, &rows, subsections, done.len());
    for (index, item) in done.iter().enumerate() {
        let number = index + 1;
        let Some(values) = rows
            .get(&number)
            .filter(|rows| rows.iter().all(|r| !r.is_empty()))
        else {
            gaps.push(RefineDraftGap {
                section: RefineGapSection::DoneWhen,
                rule: "done-when-unmapped".to_owned(),
                message: format!("Item {number}: {item}: missing Done-when coverage"),
            });
            continue;
        };
        gaps.extend(
            values
                .iter()
                .filter_map(|value| row_gap(number, item, value, lane, live_issue_body)),
        );
    }
    gaps
}

type CoverageRows = BTreeMap<usize, Vec<String>>;

fn coverage_rows(lines: &[&str]) -> (usize, CoverageRows) {
    let indent = lines
        .iter()
        .find_map(|line| parse_unordered_bullet(line).map(|(i, _)| i))
        .unwrap_or(0);
    let mut maps = 0;
    let mut active = false;
    let mut item = None;
    let mut rows = CoverageRows::new();
    for line in lines {
        let text = line.trim();
        if let Some((_, content)) = parse_unordered_bullet(line).filter(|(i, _)| *i == indent) {
            active = content.trim() == "Done-when coverage:";
            maps += usize::from(active);
            item = None;
        } else if !text.is_empty() && line.len() - line.trim_start().len() <= indent {
            active = false;
        } else if active && !text.starts_with("Authority:") && !text.is_empty() {
            if let Some((number, value)) = coverage_item(line) {
                rows.entry(number).or_default().push(value.to_owned());
                item = Some(number);
            } else if let Some(row) = item
                .and_then(|number| rows.get_mut(&number))
                .and_then(|values| values.last_mut())
            {
                if !row.is_empty() {
                    row.push(' ');
                }
                row.push_str(text);
            }
        }
    }
    (maps, rows)
}

fn coverage_item(line: &str) -> Option<(usize, &str)> {
    if !line.starts_with([' ', '\t']) {
        return None;
    }
    let (_, content) = parse_unordered_bullet(line)?;
    let (number, value) = content.strip_prefix("Item ")?.split_once(':')?;
    Some((number.parse().ok()?, value.trim()))
}

fn map_gaps(
    count: usize,
    rows: &CoverageRows,
    subsections: &[&str],
    done: usize,
) -> Vec<RefineDraftGap> {
    let mut gaps = Vec::new();
    if count > 1 {
        gaps.push(invalid_coverage(
            "use one Done-when coverage bullet".to_owned(),
        ));
    }
    if subsections.iter().any(|line| {
        parse_unordered_bullet(line)
            .is_some_and(|(_, content)| content.starts_with("Done-when coverage:"))
    }) {
        gaps.push(invalid_coverage(
            "Done-when coverage must precede every Choices made subsection".to_owned(),
        ));
    }
    for (&number, values) in rows {
        if !(1..=done).contains(&number) {
            gaps.push(invalid_coverage(format!(
                "Item {number} does not exist in Done when"
            )));
        }
        if values.len() > 1 {
            gaps.push(invalid_coverage(format!(
                "Item {number} has more than one coverage row"
            )));
        }
    }
    gaps
}

fn invalid_coverage(message: String) -> RefineDraftGap {
    RefineDraftGap {
        section: RefineGapSection::ChoicesMade,
        rule: "done-when-coverage-invalid".to_owned(),
        message,
    }
}

fn row_gap(
    number: usize,
    item: &str,
    value: &str,
    lane: &ForemanLane,
    body: &str,
) -> Option<RefineDraftGap> {
    if value.starts_with("narrowed:") && !valid_narrowing(item, value) {
        return Some(invalid_coverage(format!(
            "Item {number}: narrowed coverage needs a matching quote of at least four words and a reason"
        )));
    }
    let target = value.strip_prefix("post-merge:")?.trim();
    let message = if let Some(coordinator) = target.strip_prefix("coordinator ") {
        let decision = coordinator_decision(coordinator);
        if decision.is_some_and(|dec| has_live_decision_amendment(body, dec, item)) {
            return None;
        }
        let label = decision.unwrap_or(value);
        format!(
            "Item {number}: {label} needs non-blank coordinator work and a live, active scope-amendment Decision quoting this item with a scope-amendment receipt"
        )
    } else {
        let target = target
            .strip_prefix('`')
            .and_then(|s| s.strip_suffix('`'))
            .unwrap_or(target);
        if lane
            .run_surface
            .as_deref()
            .is_some_and(|s| s != "none" && s == target)
            || lane.performance.iter().flatten().any(|o| o.id == target)
        {
            return None;
        }
        let label = if target.is_empty() { "(blank)" } else { target };
        format!(
            "Item {number}: post-merge target {label} must name lane.run_surface or a lane.performance obligation id"
        )
    };
    Some(RefineDraftGap {
        section: RefineGapSection::ChoicesMade,
        rule: "done-when-post-merge-unbacked".to_owned(),
        message,
    })
}

fn coordinator_decision(text: &str) -> Option<&str> {
    let (decision, work) = text.split_once(':')?;
    let decision = decision.trim();
    let digits = decision.strip_prefix('D')?;
    (!work.trim().is_empty()
        && !digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then_some(decision)
}

pub fn has_live_decision_amendment(body: &str, decision_id: &str, item: &str) -> bool {
    is_live_decision(body, decision_id)
        && amendment_units(body).into_iter().any(|unit| {
            unit.id.as_deref() == Some(decision_id)
                && has_amendment_language(&unit.text)
                && has_matching_quote(item, &unit.text)
                && find_scope_receipt(&unit).is_some()
        })
}
