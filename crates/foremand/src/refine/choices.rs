use super::draft::CHOICES_AFTER_DECISION_PREFIXES;
use crate::tracker_body::outside_fences;
use foreman_contract::body::{
    FenceIndent, FenceLine, FenceScanner, heading_matches, headings, normalize_lines,
};
use foreman_protocol::refine_measure::unwrap_label;
use foreman_protocol::{
    RefineChoiceChanges, RefineDraftGap, RefineDroppedChoice, RefineGapSection,
};
use std::collections::HashSet;

const OPPOSED_PAIRS: [(&str, &str); 6] = [
    ("start", "end"),
    ("begin", "end"),
    ("before", "after"),
    ("first", "last"),
    ("synchronous", "asynchronous"),
    ("eager", "lazy"),
];

const STOPWORDS: [&str; 29] = [
    "the", "and", "for", "with", "from", "that", "this", "these", "those", "into", "onto", "are",
    "was", "were", "has", "have", "had", "not", "but", "can", "will", "must", "should", "may",
    "its", "our", "their", "then", "than",
];

const DETAIL_LABELS: [&str; 4] = [
    "Rendered element:",
    "Design needed:",
    "narrowed:",
    "post-merge:",
];

pub(super) fn is_decision_heading(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("decision needed,")
        || lower.starts_with("decision,")
        || lower.starts_with("resolved by #")
}

/// Drops blank lines at both ends and trailing space, but keeps the indent of the first line.
pub(super) fn trim_blank_lines(text: &str) -> &str {
    let text = text.trim_end();
    let blank = &text[..text.len() - text.trim_start().len()];
    &text[blank.rfind(['\n', '\r']).map_or(0, |end| end + 1)..]
}

pub(super) fn own_section_text(body: &str, name: &str) -> Option<String> {
    let hs = headings(body);
    let heading = hs
        .iter()
        .find(|h| h.level == 2 && heading_matches(&h.text, name))?;
    let lines = normalize_lines(body);
    let next = hs
        .iter()
        .find(|h| h.line > heading.line && h.level <= 2)
        .map_or(lines.len(), |h| h.line);
    let own_end = hs
        .iter()
        .find(|h| {
            h.line > heading.line && h.line < next && h.level >= 3 && is_decision_heading(&h.text)
        })
        .map_or(next, |h| h.line);
    let own = lines
        .get(heading.line + 1..own_end)
        .unwrap_or(&[])
        .join("\n");
    Some(trim_blank_lines(&own).to_owned())
}

pub(super) fn outside_code_spans(text: &str) -> String {
    let mut fenced = FenceScanner::new(FenceIndent::CommonMark);
    let without_fences = normalize_lines(text)
        .into_iter()
        .map(|l| {
            if fenced.is_fenced(&l) {
                String::new()
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut runs: Vec<(usize, usize)> = Vec::new();
    let bytes = without_fences.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            runs.push((start, i - start));
        } else {
            i += 1;
        }
    }

    let mut visible = String::with_capacity(without_fences.len());
    let mut from = 0;
    let mut idx = 0;
    while idx < runs.len() {
        let (start, len) = runs[idx];
        if let Some(close_pos) = runs
            .iter()
            .enumerate()
            .skip(idx + 1)
            .find(|&(_, &(_, l))| l == len)
            .map(|(p, _)| p)
        {
            if let Some(seg) = without_fences.get(from..start) {
                visible.push_str(seg);
            }
            from = runs[close_pos].0 + runs[close_pos].1;
            idx = close_pos + 1;
        } else {
            idx += 1;
        }
    }
    if let Some(tail) = without_fences.get(from..) {
        visible.push_str(tail);
    }
    visible
}

pub(super) fn choice_bullets_raw(text: &str) -> Vec<String> {
    let mut bullets: Vec<String> = Vec::new();
    let mut indent: Option<usize> = None;
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    for line in normalize_lines(text) {
        if fenced.is_fenced(&line) {
            if let Some(last) = bullets.last_mut() {
                last.push('\n');
                last.push_str(&line);
            }
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("### Decision") || trimmed.starts_with("### Resolved by") {
            break;
        }
        if let Some((ind, content)) = parse_unordered_bullet(&line) {
            if indent.is_none() {
                indent = Some(ind);
            }
            if indent == Some(ind) {
                bullets.push(content.to_owned());
                continue;
            }
        }
        if let Some(last) = bullets.last_mut()
            && !line.trim().is_empty()
            && let Some(ind) = indent
        {
            let line_ind = line.len() - line.trim_start().len();
            if line_ind > ind {
                last.push('\n');
                last.push_str(&line);
            }
        }
    }
    bullets
}

pub(super) fn parse_unordered_bullet(line: &str) -> Option<(usize, &str)> {
    let ind = line
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let rest = line.get(ind..)?;
    let first = rest.as_bytes().first().copied()?;
    if !matches!(first, b'-' | b'*' | b'+') {
        return None;
    }
    let after = rest.get(1..)?;
    let ws = after
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((ind, after.get(ws..)?))
}

fn canonical_label(text: &str) -> Option<String> {
    let plain = unwrap_label(text);
    let is_item = |label: &str| {
        let number = label.strip_prefix("Item ");
        number.is_some_and(|number| number.parse::<usize>().is_ok())
    };
    if let Some((label, value)) = plain.split_once(':')
        && (label == "Dropped choice" || is_item(label))
    {
        let value = value.trim_start();
        let value = canonical_label(value).unwrap_or_else(|| value.to_owned());
        return Some(format!("{label}: {value}").trim_end().to_owned());
    }
    CHOICES_AFTER_DECISION_PREFIXES
        .iter()
        .chain(&DETAIL_LABELS)
        .any(|label| plain.starts_with(label))
        .then_some(plain)
}

/// Removes emphasis and code marks around the labels that apply and later readers of the body match.
pub(super) fn canonicalize_labels(lines: &mut [String]) {
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    for line in lines {
        if fenced.is_fenced(line) {
            continue;
        }
        let content = parse_unordered_bullet(line).map_or(line.trim_start(), |(_, text)| text);
        if let Some(label) = canonical_label(content) {
            let start = line.len() - content.len();
            line.replace_range(start.., &label);
        }
    }
}

fn is_provenance_line(line: &str) -> bool {
    line.starts_with("Source:") || line.starts_with("Filed on ")
}

pub(super) fn provenance_lines(text: &str) -> impl Iterator<Item = String> {
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    normalize_lines(text)
        .into_iter()
        .filter(move |line| !fenced.is_fenced(line) && is_provenance_line(line))
}

fn collapsed_bullets(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut indent: Option<usize> = None;
    let mut current: Vec<String> = Vec::new();
    let mut blank = false;
    let mut fenced = FenceScanner::new(FenceIndent::Any);

    let finish =
        |current: &mut Vec<String>, result: &mut Vec<String>, seen: &mut HashSet<String>| {
            let value = current
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !value.is_empty() && seen.insert(value.clone()) {
                result.push(value);
            }
            current.clear();
        };

    for line in normalize_lines(text) {
        let was_in = fenced.in_fence();
        let state = fenced.scan(&line);
        if was_in || state != FenceLine::Outside {
            if state == FenceLine::Open && blank {
                let line_ind = line.len() - line.trim_start().len();
                if indent.is_some_and(|i| line_ind <= i) {
                    finish(&mut current, &mut result, &mut seen);
                }
            }
            if !current.is_empty() {
                current.push(line);
            }
            continue;
        }
        if let Some((ind, content)) = parse_unordered_bullet(&line) {
            if indent.is_none() {
                indent = Some(ind);
            }
            if indent == Some(ind) {
                finish(&mut current, &mut result, &mut seen);
                current.push(content.to_owned());
                blank = false;
                continue;
            }
        }
        let is_blank = line.trim().is_empty();
        if !current.is_empty() {
            let trimmed = line.trim();
            let is_heading = line.starts_with('#')
                && line.bytes().take_while(|&b| b == b'#').count() <= 6
                && line
                    .as_bytes()
                    .get(line.bytes().take_while(|&b| b == b'#').count())
                    .is_some_and(|&b| b == b' ' || b == b'\t');
            let line_ind = line.len() - line.trim_start().len();
            if is_heading
                || is_provenance_line(&line)
                || (blank && !trimmed.is_empty() && indent.is_some_and(|i| line_ind <= i))
            {
                finish(&mut current, &mut result, &mut seen);
            } else {
                current.push(line);
            }
        }
        blank = is_blank;
    }
    finish(&mut current, &mut result, &mut seen);
    result
}

/// The recorded choices, without the coverage map that each draft replaces.
pub(super) fn existing_choices(section: &str) -> Vec<String> {
    let mut lines = normalize_lines(section);
    canonicalize_labels(&mut lines);
    let mut bullets = collapsed_bullets(&lines.join("\n"));
    bullets.retain(|text| !text.starts_with("Done-when coverage:"));
    bullets
}

pub(super) fn classify_choices(existing: &str, draft: &str) -> (RefineChoiceChanges, Vec<String>) {
    let before = existing_choices(existing);
    let after = collapsed_bullets(draft);
    let after_set: HashSet<&str> = after.iter().map(String::as_str).collect();
    let kept: Vec<String> = before
        .iter()
        .filter(|t| after_set.contains(t.as_str()))
        .cloned()
        .collect();
    let kept_set: HashSet<&str> = kept.iter().map(String::as_str).collect();

    let mut dropped = Vec::new();
    let mut declarations: HashSet<String> = HashSet::new();
    let mut missing = Vec::new();

    for text in &before {
        if kept_set.contains(text.as_str()) {
            continue;
        }
        let prefix = format!("Dropped choice: {text}");
        let mut declared = false;
        for candidate in &after {
            let Some(suffix) = candidate.strip_prefix(&prefix) else {
                continue;
            };
            let reason = suffix.strip_prefix(". Reason: ").or_else(|| {
                text.ends_with('.')
                    .then(|| suffix.strip_prefix(" Reason: "))
                    .flatten()
            });
            let Some(reason_text) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
                continue;
            };
            if !declared {
                dropped.push(RefineDroppedChoice {
                    text: text.clone(),
                    reason: reason_text.to_owned(),
                });
            }
            declared = true;
            declarations.insert(candidate.clone());
        }
        if !declared {
            missing.push(text.clone());
        }
    }

    let added = after
        .into_iter()
        .filter(|t| !kept_set.contains(t.as_str()) && !declarations.contains(t))
        .collect();

    (
        RefineChoiceChanges {
            kept,
            dropped,
            added,
        },
        missing,
    )
}

fn normalized_words(text: &str) -> Vec<String> {
    let clean = outside_fences(text).to_lowercase().replace('`', "");
    clean
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn opposed_bigrams(kept: &str, added: &str) -> bool {
    let tokens = normalized_words(kept);
    let other = normalized_words(added);
    let bigrams: HashSet<(&str, &str)> = other
        .windows(2)
        .map(|w| (w[0].as_str(), w[1].as_str()))
        .collect();
    for (i, qual) in tokens.iter().enumerate() {
        let opposites: Vec<&str> = OPPOSED_PAIRS
            .iter()
            .filter_map(|&(a, b)| {
                if qual == a {
                    Some(b)
                } else if qual == b {
                    Some(a)
                } else {
                    None
                }
            })
            .collect();
        for opp in opposites {
            for offset in [-1isize, 1isize] {
                let Ok(anchor_idx) = usize::try_from(i as isize + offset) else {
                    continue;
                };
                let Some(anchor) = tokens.get(anchor_idx) else {
                    continue;
                };
                if anchor.chars().count() < 3
                    || !anchor.chars().all(char::is_alphabetic)
                    || STOPWORDS.contains(&anchor.as_str())
                {
                    continue;
                }
                let (kept_bi, added_bi) = if offset == -1 {
                    ((anchor.as_str(), qual.as_str()), (anchor.as_str(), opp))
                } else {
                    ((qual.as_str(), anchor.as_str()), (opp, anchor.as_str()))
                };
                if bigrams.contains(&added_bi) && !bigrams.contains(&kept_bi) {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn contradiction_gaps(choices: &RefineChoiceChanges) -> Vec<RefineDraftGap> {
    let mut out = Vec::new();
    for kept in &choices.kept {
        for added in &choices.added {
            if opposed_bigrams(kept, added) {
                let kept_preview: String = kept.chars().take(100).collect();
                let added_preview: String = added.chars().take(100).collect();
                out.push(RefineDraftGap {
                    section: RefineGapSection::ChoicesMade,
                    rule: "choice-contradiction".to_owned(),
                    message: format!(
                        "Kept choice \"{kept_preview}\" conflicts with added choice \"{added_preview}\"; drop the kept Choice with a reason or resolve the conflict"
                    ),
                });
            }
        }
    }
    out
}
