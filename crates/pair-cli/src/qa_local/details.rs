use serde_json::Value;

use super::{ScenarioFinding, push_finding};

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn parse_width(digits: &str) -> Option<i64> {
    if !(3..=4).contains(&digits.len()) {
        return None;
    }
    digits.parse().ok().filter(|w| (320..=7680).contains(w))
}

fn has_width_unit(suffix: &str) -> bool {
    ["px", "wide", "x"].into_iter().any(|unit| {
        suffix.strip_prefix(unit).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| !is_word_char(c) || (unit == "x" && c.is_ascii_digit()))
        })
    })
}

fn width_with_unit(tail: &str) -> Option<i64> {
    let suffix = tail.trim_start_matches(|c: char| c.is_ascii_digit());
    let width = parse_width(&tail[..tail.len() - suffix.len()])?;
    has_width_unit(suffix.trim_start_matches(|c: char| c.is_ascii_whitespace())).then_some(width)
}

fn mismatched_widths(detail: &str, words: &[&str], declared: i64) -> Vec<String> {
    let with_unit = detail
        .match_indices(|c: char| c.is_ascii_digit())
        .filter(|&(start, _)| start == 0 || !is_word_char(char::from(detail.as_bytes()[start - 1])))
        .filter_map(|(start, _)| width_with_unit(&detail[start..]));
    let with_keyword = words.windows(2).filter_map(|pair| match pair {
        [
            "at" | "below" | "above" | "under" | "over" | "width" | "viewport",
            digits,
        ] if digits.bytes().all(|b| b.is_ascii_digit()) => parse_width(digits),
        _ => None,
    });
    let mut mismatched = Vec::new();
    for width in with_unit.chain(with_keyword).filter(|&w| w != declared) {
        if !mismatched.contains(&width) {
            mismatched.push(width);
        }
    }
    mismatched.into_iter().map(|w| w.to_string()).collect()
}

fn font_dependencies(detail: &str, words: &[&str]) -> impl Iterator<Item = &'static str> {
    let tokens: Vec<_> = detail.split_whitespace().collect();
    let uninstalled = tokens.windows(3).any(|w| {
        w[0].trim_start_matches(|c| !is_word_char(c)) == "without"
            && w[2].trim_end_matches(|c| !is_word_char(c)) == "installed"
    });
    let font_context = |descriptor| {
        words
            .windows(2)
            .any(|w| matches!(w, [first, "font" | "fonts"] if *first == descriptor))
    };
    let cites_fonts = detail.contains("rendered-fonts");
    [
        (uninstalled, "an uninstalled font"),
        (font_context("installed"), "an installed font"),
        (font_context("fallback"), "a fallback font"),
    ]
    .into_iter()
    .filter_map(move |(present, phrase)| (present && !cites_fonts).then_some(phrase))
}

fn environment_dependencies(words: &[&str]) -> impl Iterator<Item = &'static str> {
    let windows = words.windows(2).any(|w| {
        matches!(
            w,
            ["on" | "under" | "using" | "in", "windows"]
                | [
                    "windows",
                    "machine" | "host" | "desktop" | "laptop" | "runner" | "version"
                ]
        )
    }) || words
        .windows(3)
        .any(|w| matches!(w, ["on" | "under" | "using" | "in", "a", "windows"]));
    [
        (words.contains(&"offline"), "an offline state"),
        (
            words
                .windows(2)
                .any(|w| matches!(w, ["network", "condition" | "conditions"])),
            "a network condition",
        ),
        (
            words.windows(2).any(|w| w == ["slow", "network"]),
            "a slow network",
        ),
        (
            words.iter().any(|w| matches!(*w, "macos" | "linux")),
            "an operating system",
        ),
        (windows, "an operating system"),
    ]
    .into_iter()
    .filter_map(|(present, phrase)| present.then_some(phrase))
}

fn causes(detail: &str, declared: Option<i64>) -> Vec<String> {
    let lower = detail.to_ascii_lowercase();
    let words: Vec<_> = lower
        .split(|c| !is_word_char(c))
        .filter(|w| !w.is_empty())
        .collect();
    let mut causes = Vec::new();
    if let Some(width) = declared {
        let mismatched = mismatched_widths(&lower, &words, width);
        if !mismatched.is_empty() {
            causes.push(format!(
                "names width {}, but the declared viewport is {width}",
                mismatched.join(", ")
            ));
        }
    }
    causes.extend(
        font_dependencies(&lower, &words)
            .chain(environment_dependencies(&words))
            .map(|phrase| format!("depends on {phrase}, which the replay evidence cannot capture")),
    );
    causes
}

pub(super) fn validate(declaration: &Value, out: &mut Vec<ScenarioFinding>) {
    let Some(details) = declaration
        .pointer("/acceptance/details")
        .and_then(Value::as_array)
    else {
        return;
    };
    let declared_width = declaration
        .pointer("/viewport/width")
        .and_then(Value::as_i64);
    for (idx, detail) in details
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.as_str().map(|s| (i, s)))
    {
        let causes = causes(detail, declared_width);
        if !causes.is_empty() {
            push_finding(
                out,
                "unverifiable_detail",
                &format!("/acceptance/details/{idx}"),
                format!(
                    "Acceptance detail {} {}; rewrite it so the replay evidence can decide it.",
                    serde_json::to_string(detail).unwrap_or_default(),
                    causes.join("; ")
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn scenario_details_refuse_width_and_environment_mismatches() {
        let rows = [
            ("At 800 px, cover the width.", true),
            ("The layout is 1440x900.", false),
            ("The layout is 1440PX.", false),
            ("Show layout above 768 px.", false),
            ("Render 2 glyphs and show item id_1280px.", true),
            ("Render without Inter installed.", false),
            ("Render without Inter installed; cite rendered-fonts.", true),
            ("Center both windows on the screen.", true),
            ("Run on a Windows machine.", false),
            ("Handles a slow network.", false),
        ];
        for (detail, accepted) in rows {
            let mut findings = Vec::new();
            validate(
                &json!({"viewport":{"width":800},"acceptance":{"details":[detail]}}),
                &mut findings,
            );
            assert_eq!(findings.is_empty(), accepted, "{detail}");
        }
    }
}
