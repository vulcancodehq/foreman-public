use std::collections::{BTreeMap, HashSet};

use foreman_protocol::is_sha40;
use serde::{Deserialize, Serialize};

use crate::body::{FenceIndent, FenceScanner, normalize_lines};
use crate::config::ForemanConfig;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceRepeat {
    #[default]
    EveryHead,
    OncePerPr,
}

impl EvidenceRepeat {
    pub fn from_config(config: &ForemanConfig) -> Self {
        match config
            .pair
            .as_ref()
            .and_then(|pair| pair.evidence_repeat.as_deref())
        {
            Some("once-per-pr") => Self::OncePerPr,
            _ => Self::EveryHead,
        }
    }

    fn applies(self, sha: &str, head: &str) -> bool {
        self == Self::OncePerPr || sha.eq_ignore_ascii_case(head)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail,
}

#[derive(Default)]
struct CommandResults<'a> {
    latest: Option<(usize, Outcome)>,
    passes: Vec<&'a str>,
}

/// Returns one reason per unresolved evidence command in command order (§7).
pub fn failure_reasons(body: Option<&str>, head: &str, repeat: EvidenceRepeat) -> Vec<String> {
    let Some(body) = body else {
        return Vec::new();
    };
    let mut fences = FenceScanner::new(FenceIndent::CommonMark);
    let lines: Vec<_> = normalize_lines(body)
        .into_iter()
        .filter(|line| !fences.is_fenced(line))
        .collect();
    let section = checks_section(&lines);
    let mut results = BTreeMap::<_, CommandResults<'_>>::new();
    for (index, line) in section.iter().enumerate() {
        let Some((outcome, sha, command)) = parse_result(line) else {
            continue;
        };
        let result = results.entry(command).or_default();
        if repeat.applies(sha, head) {
            result.latest = Some((index, outcome));
            if outcome == Outcome::Pass {
                result.passes.push(sha);
            }
        }
    }
    let covered: HashSet<_> = section
        .iter()
        .enumerate()
        .filter_map(|(index, line)| coverage_target((index, line), &results, head, repeat))
        .collect();
    results
        .into_iter()
        .filter(|&(command, ref result)| {
            matches!(result.latest, Some((_, Outcome::Fail))) && !covered.contains(command)
        })
        .map(|(command, _)| format!("evidence result failed: {command}"))
        .collect()
}

fn checks_section(lines: &[String]) -> &[String] {
    let Some(start) = lines
        .iter()
        .position(|line| line.trim_end() == "## Checks")
        .or_else(|| {
            lines
                .iter()
                .position(|line| line.trim_end() == "## Verification")
        })
    else {
        return &[];
    };
    let tail = &lines[start + 1..];
    let end = tail
        .iter()
        .position(|line| line.starts_with("## ") || line.starts_with("# "))
        .unwrap_or(tail.len());
    &tail[..end]
}

fn parse_result(line: &str) -> Option<(Outcome, &str, &str)> {
    let (outcome, rest) = line.strip_prefix("Evidence result: ")?.split_once(' ')?;
    let outcome = match outcome {
        "pass" => Outcome::Pass,
        "fail" => Outcome::Fail,
        _ => return None,
    };
    let (sha, command) = sha_and_command(rest)?;
    Some((outcome, sha, command))
}

fn sha_and_command(text: &str) -> Option<(&str, &str)> {
    let (sha, command) = text.split_once(' ')?;
    let command = command.trim();
    (is_sha40(sha) && !command.is_empty()).then_some((sha, command))
}

fn coverage_target<'a>(
    (index, line): (usize, &'a str),
    results: &BTreeMap<&str, CommandResults<'_>>,
    head: &str,
    repeat: EvidenceRepeat,
) -> Option<&'a str> {
    let (sha, text) = sha_and_command(line.strip_prefix("Evidence covers: ")?)?;
    if !repeat.applies(sha, head) {
        return None;
    }
    let (covering, covered) = recorded_pair(text, results)?;
    let (failed_at, Outcome::Fail) = results.get(covered)?.latest? else {
        return None;
    };
    let covering = results.get(covering)?;
    (failed_at < index
        && matches!(covering.latest, Some((_, Outcome::Pass)))
        && covering
            .passes
            .iter()
            .any(|pass| pass.eq_ignore_ascii_case(sha)))
    .then_some(covered)
}

fn recorded_pair<'a>(
    text: &'a str,
    results: &BTreeMap<&str, CommandResults<'_>>,
) -> Option<(&'a str, &'a str)> {
    let mut pairs = text.match_indices("=>").filter_map(|(index, _)| {
        let covering = text[..index].strip_suffix(' ')?.trim();
        let covered = text[index + 2..].strip_prefix(' ')?.trim();
        (results.contains_key(covering) && results.contains_key(covered))
            .then_some((covering, covered))
    });
    let pair = pairs.next()?;
    (pair.0 != pair.1 && pairs.next().is_none()).then_some(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const RED: &str = "evidence result failed: red";
    const AFTER: &str = "evidence result failed: after";

    #[test]
    fn reads_only_the_first_visible_evidence_section() {
        let fail = format!("Evidence result: fail {HEAD} red");
        let pass = format!("Evidence result: pass {HEAD} red");
        let repeat = EvidenceRepeat::default();
        assert!(failure_reasons(None, HEAD, repeat).is_empty());
        for (body, fails) in [
            (format!("## Checks   \r\n### Regression\r\n{fail}"), true),
            (format!("## Verification\n{fail}"), true),
            (format!("## Verification\n{fail}\n## Checks"), false),
            (format!("## Checks\n{pass}\n## Checks\n{fail}"), false),
            (format!("## Checks\n{pass}\n## Verification\n{fail}"), false),
            (
                format!("```md\n## Checks\n```\n## Verification\n{fail}"),
                true,
            ),
            (format!("## Checks\n~~~md\n{fail}\n~~~"), false),
            (
                format!("## Checks\n{fail}\n~~~~md\n~~~\n{pass}\n~~~~"),
                true,
            ),
            (format!("## Checks\n{fail}\n~~~md\n{pass}"), true),
            (format!("{fail}\n## Checks\n## Notes\n{fail}"), false),
            (format!("## Checks\n# Notes\n{fail}"), false),
            (
                format!("## Checks (draft)\n{fail}\n## checks\n{fail}"),
                false,
            ),
            (format!("## Checks\n- {fail}\n> {fail}\n`{fail}`"), false),
            ("## Checks\nTests passed".to_owned(), false),
        ] {
            let expected: &[_] = if fails { &[RED] } else { &[] };
            assert_eq!(
                failure_reasons(Some(&body), HEAD, repeat),
                expected,
                "{body}"
            );
        }
    }

    #[test]
    fn takes_the_latest_applicable_result_per_trimmed_command() {
        let fail = format!("Evidence result: fail {HEAD} red");
        let pass = format!(
            "Evidence result: pass {}   red  ",
            HEAD.to_ascii_uppercase()
        );
        let old_fail = format!("Evidence result: fail {OLD} red");
        let old_pass = format!("Evidence result: pass {OLD} red");
        let red: &[_] = &[RED];
        let clear: &[_] = &[];
        for (text, every, once) in [
            (fail.clone(), red, red),
            (old_fail.clone(), clear, red),
            (format!("{fail}\n{old_pass}"), red, clear),
            (format!("{old_fail}\n{pass}"), clear, clear),
            (format!("{fail}\n{pass}"), clear, clear),
            (format!("{pass}\n{old_fail}"), clear, red),
            (format!("{pass}\n{fail}"), red, red),
            (
                format!("{fail}\nEvidence result: fail {HEAD} after\n{fail}"),
                &[AFTER, RED],
                &[AFTER, RED],
            ),
            (
                format!(
                    "Evidence result: fail {} red\nEvidence result: fail 1234567 red\nEvidence result: FAIL {HEAD} red\nEvidence result: fail {HEAD}  \nEvidence result:fail {HEAD} red",
                    "z".repeat(40)
                ),
                clear,
                clear,
            ),
        ] {
            assert_under_policies(&text, every, once);
        }
    }

    #[test]
    fn coverage_requires_a_matching_pass_and_follows_the_latest_failure() {
        let fail = format!("Evidence result: fail {HEAD} red");
        let pass = format!("Evidence result: pass {HEAD} after");
        let cover = format!(
            "Evidence covers: {}   after   =>   red  ",
            HEAD.to_ascii_uppercase()
        );
        let covered = format!("{fail}\n{pass}\n{cover}");
        let old_pass = format!("Evidence result: pass {OLD} after");
        let old_cover = format!("Evidence covers: {OLD} after => red");
        let after_fail = format!("Evidence result: fail {HEAD} after");
        let red: &[_] = &[RED];
        let both: &[_] = &[AFTER, RED];
        let clear: &[_] = &[];
        for (text, every, once) in [
            (covered.clone(), clear, clear),
            (format!("{fail}\n{cover}\n{pass}"), clear, clear),
            (format!("{fail}\n{pass}"), red, red),
            (format!("{fail}\n{old_pass}\n{cover}"), red, red),
            (format!("{fail}\n{pass}\n{old_cover}"), red, red),
            (format!("{fail}\n{old_pass}\n{old_cover}"), red, clear),
            (
                format!("{fail}\n{old_pass}\n{old_cover}\n{pass}"),
                red,
                clear,
            ),
            (format!("{cover}\n{fail}\n{pass}"), red, red),
            (format!("{covered}\n{fail}"), red, red),
            (format!("{covered}\n{fail}\n{cover}"), clear, clear),
            (format!("{covered}\n{after_fail}"), both, both),
            (format!("{covered}\n{after_fail}\n{pass}"), clear, clear),
            (
                format!("{covered}\nEvidence result: fail {OLD} red"),
                clear,
                red,
            ),
            (
                format!("{covered}\nEvidence result: fail {OLD} after"),
                clear,
                both,
            ),
            (
                format!(
                    "Evidence result: pass {OLD} red\n{fail}\nEvidence covers: {OLD} red => red"
                ),
                red,
                red,
            ),
            (format!("{fail}\n{pass}\n~~~md\n{cover}\n~~~"), red, red),
            (format!("{fail}\n~~~md\n{pass}\n~~~\n{cover}"), red, red),
            (format!("{fail}\n{pass}\n## Notes\n{cover}"), red, red),
            (format!("{fail}\n{pass}\n- {cover}"), red, red),
            (
                format!("{fail}\n{pass}\nEvidence covers: 0123456 after => red"),
                red,
                red,
            ),
            (
                format!(
                    "{fail}\n{pass}\nEvidence covers: {} after => red",
                    "z".repeat(40)
                ),
                red,
                red,
            ),
        ] {
            assert_under_policies(&text, every, once);
        }
    }

    #[test]
    fn coverage_resolves_literal_arrows_using_recorded_commands() {
        for (covering, covered) in [
            ("after", "red => => more"),
            ("after => more", "red"),
            ("after => more", "red => more"),
        ] {
            let text = format!(
                "Evidence result: fail {HEAD} {covered}\nEvidence result: pass {HEAD} {covering}\nEvidence covers: {HEAD} {covering} => {covered}"
            );
            assert_under_policies(&text, &[], &[]);
        }

        let ambiguous = format!(
            "Evidence result: fail {HEAD} test => red\nEvidence result: fail {HEAD} red\nEvidence result: pass {HEAD} after\nEvidence result: pass {HEAD} after => test\nEvidence covers: {HEAD} after => test => red"
        );
        let expected = [RED, "evidence result failed: test => red"];
        assert_under_policies(&ambiguous, &expected, &expected);
        assert_under_policies(
            &ambiguous.replace(
                &format!("pass {HEAD} after => test"),
                &format!("pass {OLD} after => test"),
            ),
            &expected,
            &expected,
        );
    }

    fn assert_under_policies(text: &str, every: &[&str], once: &[&str]) {
        let body = format!("## Checks\n{text}");
        for (repeat, expected) in [
            (EvidenceRepeat::EveryHead, every),
            (EvidenceRepeat::OncePerPr, once),
        ] {
            assert_eq!(
                failure_reasons(Some(&body), HEAD, repeat),
                expected,
                "{repeat:?}: {text}"
            );
        }
    }
}
