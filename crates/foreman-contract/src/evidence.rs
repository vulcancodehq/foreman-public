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

/// Returns one reason per unresolved evidence command in command order, then the
/// [`self_probe_reasons`] (§7).
pub fn failure_reasons(body: Option<&str>, head: &str, repeat: EvidenceRepeat) -> Vec<String> {
    let Some(body) = body else {
        return Vec::new();
    };
    let lines = visible_lines(body);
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
        .chain(self_probe_reasons(Some(body)))
        .collect()
}

pub const MAX_SELF_PROBES: usize = 3;

/// A failure path that the author reports having probed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfProbe {
    pub invariant: String,
    pub interruption: String,
    pub observed: String,
}

/// Returns the optional `Self-probe:` entries (§7), or why they are refused.
pub fn parse_self_probes(body: Option<&str>) -> Result<Vec<SelfProbe>, Vec<String>> {
    let lines = visible_lines(body.unwrap_or_default());
    let entries: Vec<_> = checks_section(&lines)
        .iter()
        .filter_map(|line| line.strip_prefix("Self-probe:"))
        .map(str::trim)
        .collect();
    let mut probes = Vec::new();
    let mut reasons = Vec::new();
    for entry in &entries {
        let parts: Vec<_> = entry.split("->").map(str::trim).collect();
        match parts[..] {
            [invariant, interruption, observed]
                if ![invariant, interruption, observed].contains(&"") =>
            {
                probes.push(SelfProbe {
                    invariant: invariant.to_owned(),
                    interruption: interruption.to_owned(),
                    observed: observed.to_owned(),
                });
            }
            _ => reasons.push(format!(
                "self-probe malformed: expected exactly `<invariant> -> <test and interruption point> -> <observed result>`, got `{entry}`"
            )),
        }
    }
    if entries.len() > MAX_SELF_PROBES {
        reasons.push(format!(
            "self-probe limit exceeded: {} `Self-probe:` lines, at most {MAX_SELF_PROBES} allowed",
            entries.len()
        ));
    }
    if reasons.is_empty() {
        Ok(probes)
    } else {
        Err(reasons)
    }
}

/// Returns why the `Self-probe:` entries are refused; a body without entries has no reasons.
pub fn self_probe_reasons(body: Option<&str>) -> Vec<String> {
    parse_self_probes(body).err().unwrap_or_default()
}

/// A pull request commit, as the red-commit gate reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCommit {
    pub sha: String,
    pub parent_count: usize,
    /// The paths changed from the only parent, or `None` when they were not read.
    pub paths: Option<Vec<String>>,
}

/// Returns the lowercase, possibly abbreviated SHA of the first `Red commit:` marker (§7).
///
/// `Ok(None)` means that nothing needs verification. `Err` is a refusal reason.
pub fn red_commit(body: Option<&str>, required: bool) -> Result<Option<String>, String> {
    let lines = visible_lines(body.unwrap_or_default());
    let marker = static_regex!(r"(?i)^Red commit:(.*)$");
    let Some(value) = checks_section(&lines)
        .iter()
        .find_map(|line| Some(marker.captures(line)?.get(1)?.as_str().trim()))
    else {
        return if required {
            Err("red commit required: no `Red commit:` line in the PR's `## Checks` section (legacy `## Verification` when Checks is absent)".to_owned())
        } else {
            Ok(None)
        };
    };
    if !static_regex!(r"(?i)^[0-9a-f]{7,40}$").is_match(value) {
        return Err(
            "red commit required: the first `Red commit:` line must hold only a 7 to 40 digit hex commit SHA"
                .to_owned(),
        );
    }
    Ok(Some(value.to_ascii_lowercase()))
}

/// Returns why `red`, from [`red_commit`], is not a test-only commit that precedes every
/// non-test commit. `history` runs from base to head; `None` means it could not be read in full.
pub fn red_commit_reasons(red: &str, history: Option<&[PrCommit]>) -> Vec<String> {
    let refuse = |why: &str| vec![format!("red commit required: {why}")];
    let Some(history) = history else {
        return refuse("could not read the complete PR commit history");
    };
    let mut matches = history
        .iter()
        .enumerate()
        .filter(|(_, commit)| commit.sha.starts_with(red));
    let (Some((index, commit)), None) = (matches.next(), matches.next()) else {
        return refuse("red commit is absent from PR history or cannot be resolved unambiguously");
    };
    if commit.parent_count > 1 {
        return refuse("red commit is a merge commit");
    }
    let mut reasons = Vec::new();
    match commit.paths.as_deref() {
        None => return refuse("could not read the paths of the red commit"),
        Some([]) => reasons.extend(refuse("red commit changes no files")),
        Some(paths) if !only_test_paths(paths) => {
            reasons.extend(refuse("red commit touches a non-test path"));
        }
        Some(_) => {}
    }
    for earlier in history[..index].iter().filter(|c| c.parent_count <= 1) {
        match earlier.paths.as_deref() {
            None => {
                reasons.extend(refuse(
                    "could not read the paths of a commit before the red commit",
                ));
                break;
            }
            Some(paths) if !only_test_paths(paths) => {
                reasons.extend(refuse(
                    "a commit before the red commit touches a non-test path",
                ));
                break;
            }
            Some(_) => {}
        }
    }
    reasons
}

fn only_test_paths(paths: &[String]) -> bool {
    paths.iter().all(|path| {
        let mut directories = path.split('/');
        let file = directories.next_back().unwrap_or_default();
        directories.any(|directory| {
            matches!(
                directory,
                "test" | "tests" | "__tests__" | "fixtures" | "__fixtures__" | "__mocks__"
            )
        }) || static_regex!(r"(?s)^(?:.*\.(?:test|spec)\..*|.*_tests?\..*|test_.*|tests\.rs)$")
            .is_match(file)
    })
}

/// What the `## Screens` section of a pull request must hold (§7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScreensRequirement {
    #[default]
    NotRequired,
    Required,
    /// Every closing issue's scenario is a regression check; the value lists their declared paths.
    RegressionOnly(Vec<String>),
}

/// Returns why the `## Screens` section does not satisfy `requirement` for `repo` (§7).
pub fn screens_reasons(
    body: Option<&str>,
    repo: &str,
    requirement: &ScreensRequirement,
) -> Vec<String> {
    let scenarios = match requirement {
        ScreensRequirement::NotRequired => return Vec::new(),
        ScreensRequirement::Required => None,
        ScreensRequirement::RegressionOnly(scenarios) => Some(scenarios),
    };
    let lines = visible_lines(body.unwrap_or_default());
    let mut label = "";
    let mut counted = false;
    let mut reasons = Vec::new();
    for line in section(&lines, "## Screens").unwrap_or_default() {
        if line.trim().is_empty() {
            continue;
        }
        let above = std::mem::replace(&mut label, label_text(line));
        if let Some(image) = standalone_image(line).and_then(|url| counted_image(url, repo)) {
            counted = true;
            let (labelled, hint) = match scenarios {
                None => (!above.is_empty(), ""),
                Some(scenarios) => (
                    names_regression_check(above, scenarios)
                        && !above.contains("**Before**")
                        && !above.contains("**After**"),
                    " starting **Regression check**, followed by the scenario path and viewport, and no Before or After label",
                ),
            };
            if !labelled {
                reasons.push(format!(
                    "UI PR `## Screens` image {image} needs a visible label line directly above it{hint}"
                ));
            }
        } else if line.contains("![")
            && let Some(image) = line
                .split(|c: char| c.is_whitespace() || "()<>".contains(c))
                .find_map(|word| counted_image(word, repo))
        {
            reasons.push(format!(
                "UI PR `## Screens` image {image} must be the only text on its line, without indentation"
            ));
        }
    }
    if scenarios.is_none() && !counted {
        return vec![format!(
            "UI PR requires `## Screens` with at least one Markdown image, alone on its line, using https://github.com/{repo}/blob/<40-hex commit sha>/<branch>/<file>?raw=true"
        )];
    }
    reasons
}

fn standalone_image(line: &str) -> Option<&str> {
    let image = static_regex!(
        r#"^!\[(?:[^\[\]`\\<]|`[^`]+`|\\.)*\]\([ \t]*([^\s()<>\\]+)(?:[ \t]+(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|\((?:[^()\\]|\\.)*\)))?[ \t]*\)\s*$"#
    );
    Some(image.captures(line)?.get(1)?.as_str())
}

/// The text with which `line` labels an image below it, or an empty string.
fn label_text(line: &str) -> &str {
    let heading = static_regex!(r"^ {0,3}#{1,6}(?:\s|$)").is_match(line);
    let text =
        static_regex!(r"<[^<>]*>|&nbsp;|[\u{200B}-\u{200F}\u{2060}\u{FEFF}]").replace_all(line, "");
    let structural = static_regex!(r"^(?:[-*_=|:+\s]*|[>\s]*)$").is_match(&text);
    let splits_code_span = line.matches('`').count() % 2 == 1;
    if heading || structural || splits_code_span || line.contains("![") {
        ""
    } else {
        line.trim()
    }
}

fn counted_image<'a>(destination: &'a str, repo: &str) -> Option<&'a str> {
    let parts = static_regex!(
        r"^https://github\.com/([^/]+/[^/]+)/blob/[0-9a-f]{40}/((?:(?:[A-Za-z0-9._~!$&'*+,;=:@-]|%[0-9A-Fa-f]{2})+/)+(?:[A-Za-z0-9._~!$&'*+,;=:@-]|%[0-9A-Fa-f]{2})+)\?raw=true$"
    )
    .captures(destination)?;
    let path = parts.get(2)?.as_str();
    let traverses = path.split('/').any(|segment| {
        matches!(
            segment.to_ascii_lowercase().replace("%2e", ".").as_str(),
            "." | ".."
        )
    });
    (parts[1].eq_ignore_ascii_case(repo) && !traverses).then_some(path)
}

fn names_regression_check(label: &str, scenarios: &[String]) -> bool {
    let separated = |text: &str| {
        text.starts_with([' ', '\t']).then(|| {
            let text = text.trim_start();
            text.strip_prefix(['·', '|', ':', '—', '-'])
                .unwrap_or(text)
                .trim()
                .to_owned()
        })
    };
    let Some(detail) = label
        .strip_prefix("**Regression check**")
        .and_then(separated)
    else {
        return false;
    };
    scenarios.iter().any(|path| {
        [path.clone(), format!("`{path}`")].iter().any(|token| {
            detail
                .strip_prefix(token.as_str())
                .and_then(separated)
                .is_some_and(|viewport| !viewport.is_empty())
        })
    })
}

const FENCED: &str = "```";

/// The body's lines, unchanged unless hidden: a line of a closed HTML comment that starts a line
/// is empty, and a line of a fenced block is [`FENCED`].
fn visible_lines(body: &str) -> Vec<String> {
    let comment = static_regex!(r"^ {0,3}<!--");
    let mut fences = FenceScanner::new(FenceIndent::CommonMark);
    let mut lines = normalize_lines(body);
    let last_close = lines.iter().rposition(|line| line.contains("-->"));
    let mut index = 0;
    while index < lines.len() {
        if !fences.in_fence() && comment.is_match(&lines[index]) {
            if last_close.is_some_and(|last| index <= last)
                && let Some(length) = lines[index..].iter().position(|line| line.contains("-->"))
            {
                lines[index..=index + length].fill(String::new());
                index += length;
            }
        } else if fences.is_fenced(&lines[index]) {
            FENCED.clone_into(&mut lines[index]);
        }
        index += 1;
    }
    lines
}

fn checks_section(lines: &[String]) -> &[String] {
    section(lines, "## Checks")
        .or_else(|| section(lines, "## Verification"))
        .unwrap_or_default()
}

fn section<'a>(lines: &'a [String], heading: &str) -> Option<&'a [String]> {
    let start = lines.iter().position(|line| line.trim_end() == heading)?;
    let tail = &lines[start + 1..];
    let end = tail
        .iter()
        .position(|line| line.starts_with("## ") || line.starts_with("# "))
        .unwrap_or(tail.len());
    Some(&tail[..end])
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
            (format!("## Checks\n<!--\n{fail}\n-->"), false),
            (format!("## Checks\n{fail}\n<!--\n{pass}\n-->"), true),
            (format!("## Checks\nQuotes `<!--`\n{fail}\n-->"), true),
            (format!("## Checks\n<!-- open\n{fail}"), true),
            (
                format!("## Checks\n{fail}\n<!-- template\n{pass}\n<!-- end -->"),
                true,
            ),
            (
                format!("## Checks\n{fail}\n<!-- a -->\n<!-- b\n<!--\n{pass}\n-->\n<!-- open"),
                true,
            ),
            (
                format!("## Checks\n<!-- template\n{fail}\n<!-- end -->\n{pass}"),
                false,
            ),
            (format!("## Checks\n<!-- a\n-->\n<!-- open\n{fail}"), true),
            (format!("## What\n- ~~~\n\n## Checks\n{fail}"), true),
            (
                format!("## What\n<pre>\n<!--\n</pre>\n## Checks\n{fail}"),
                true,
            ),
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

        let commented = format!(
            "Evidence result: fail {HEAD} grep '<!--x-->' a\nEvidence result: pass {HEAD} grep '' a"
        );
        let expected = ["evidence result failed: grep '<!--x-->' a"];
        assert_under_policies(&commented, &expected, &expected);
        assert_under_policies(
            &format!(
                "{commented}\nEvidence result: pass {HEAD} all <!--y-->\nEvidence covers: {HEAD} all <!--y--> => grep '<!--x-->' a"
            ),
            &[],
            &[],
        );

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

    #[test]
    fn self_probes_are_optional_bounded_and_have_three_parts() {
        let probe = "Self-probe: one owner -> lease test, killed before commit -> lease released";
        let bad = "self-probe malformed:";
        let limit = "self-probe limit exceeded:";
        let probes = |count| vec![probe; count].join("\n");
        for (checks, valid, refusals) in [
            ("Tests passed".to_owned(), 0, vec![]),
            (probes(1), 1, vec![]),
            (probes(3), 3, vec![]),
            (probes(4), 0, vec![limit]),
            ("Self-probe:".to_owned(), 0, vec![bad]),
            ("Self-probe: a -> b".to_owned(), 0, vec![bad]),
            ("Self-probe: -> b -> c".to_owned(), 0, vec![bad]),
            ("Self-probe: a ->  -> c".to_owned(), 0, vec![bad]),
            ("Self-probe: a -> b ->".to_owned(), 0, vec![bad]),
            ("Self-probe: a -> b -> c -> d".to_owned(), 0, vec![bad]),
            (format!("{probe}\nSelf-probe: a"), 0, vec![bad]),
            (format!("{}\nSelf-probe: a", probes(3)), 0, vec![bad, limit]),
            ("```\nSelf-probe: a\n```".to_owned(), 0, vec![]),
            ("<!--\nSelf-probe: a\n-->".to_owned(), 0, vec![]),
            ("- Self-probe: a".to_owned(), 0, vec![]),
            ("## Notes\nSelf-probe: a".to_owned(), 0, vec![]),
        ] {
            let body = format!("## Checks\n{checks}");
            let parsed = parse_self_probes(Some(&body)).unwrap_or_default();
            assert_eq!(parsed.len(), valid, "{body}");
            let reasons = failure_reasons(Some(&body), HEAD, EvidenceRepeat::default());
            assert_eq!(reasons.len(), refusals.len(), "{body}: {reasons:?}");
            for (reason, prefix) in reasons.iter().zip(refusals) {
                assert!(reason.starts_with(prefix), "{body}: {reason}");
            }
        }
        assert_eq!(
            parse_self_probes(Some(&format!("## Checks\n{probe}"))),
            Ok(vec![SelfProbe {
                invariant: "one owner".to_owned(),
                interruption: "lease test, killed before commit".to_owned(),
                observed: "lease released".to_owned(),
            }])
        );
    }

    #[test]
    fn red_commit_reads_the_first_visible_marker() {
        let missing = "no `Red commit:` line";
        let malformed = "must hold only a 7 to 40 digit hex commit SHA";
        for (body, optional, required) in [
            ("", Ok(None), Err(missing)),
            ("Red commit: abcdef0", Ok(None), Err(missing)),
            ("## Checks\n- Red commit: abcdef0", Ok(None), Err(missing)),
            (
                "## Checks\n```md\nRed commit: abcdef0\n```",
                Ok(None),
                Err(missing),
            ),
            (
                "## Checks\n## Verification\nRed commit: abcdef0",
                Ok(None),
                Err(missing),
            ),
            (
                "## Verification\nRed commit: abcdef0",
                Ok(Some("abcdef0")),
                Ok(Some("abcdef0")),
            ),
            (
                "## Checks\r\nRed commit: ABCDEF0  \r\nRed commit: 1234567",
                Ok(Some("abcdef0")),
                Ok(Some("abcdef0")),
            ),
            (
                "## Checks\n<!--\nRed commit: <sha>\n-->\nRed commit: abcdef0",
                Ok(Some("abcdef0")),
                Ok(Some("abcdef0")),
            ),
            (
                "## Checks\n<!-- template\nRed commit: 1234567\n<!-- end -->\nRed commit: abcdef0",
                Ok(Some("abcdef0")),
                Ok(Some("abcdef0")),
            ),
            (
                "## Checks\n<!--\nRed commit: abcdef0\n-->",
                Ok(None),
                Err(missing),
            ),
            (
                "## Checks\nQuotes `<!--` here\nRed commit: abcdef0\n<!-- meta -->",
                Ok(Some("abcdef0")),
                Ok(Some("abcdef0")),
            ),
            (
                "## Checks\nRed commit: abcdef",
                Err(malformed),
                Err(malformed),
            ),
            (
                "## Checks\nRed commit: pending\nRed commit: abcdef0",
                Err(malformed),
                Err(malformed),
            ),
        ] {
            for (needed, expected) in [(false, optional), (true, required)] {
                match (red_commit(Some(body), needed), expected) {
                    (Ok(found), Ok(sha)) => assert_eq!(found.as_deref(), sha, "{body}"),
                    (Err(reason), Err(part)) => assert!(reason.contains(part), "{body}: {reason}"),
                    (found, _) => panic!("{body}: {found:?}"),
                }
            }
        }
        assert!(red_commit(None, true).is_err());
    }

    #[test]
    fn red_commit_is_test_only_and_precedes_every_non_test_commit() {
        const TEST: &[&str] = &["tests/a.rs"];
        const CODE: &[&str] = &["src/lib.rs"];
        let commit = |digit: &str, parent_count, paths: Option<&[&str]>| PrCommit {
            sha: digit.repeat(40),
            parent_count,
            paths: paths.map(|paths| paths.iter().map(|&path| path.to_owned()).collect()),
        };
        let red = |paths: &[&str]| commit("a", 1, Some(paths));
        let fix = commit("b", 1, Some(CODE));
        let earlier = "a commit before the red commit touches a non-test path";
        let absent = "absent from PR history or cannot be resolved unambiguously";
        let non_test = "red commit touches a non-test path";
        for (name, history, expected) in [
            ("red then fix", vec![red(TEST), fix.clone()], None),
            (
                "earlier test commit",
                vec![commit("c", 1, Some(TEST)), red(TEST), fix.clone()],
                None,
            ),
            (
                "merge before red",
                vec![commit("c", 2, Some(CODE)), red(TEST), fix.clone()],
                None,
            ),
            (
                "merge between red and fix",
                vec![red(TEST), commit("c", 2, None), fix.clone()],
                None,
            ),
            (
                "unread later commit",
                vec![red(TEST), commit("b", 1, None)],
                None,
            ),
            (
                "fix before red",
                vec![fix.clone(), red(TEST)],
                Some(earlier),
            ),
            (
                "fix inside red",
                vec![red(&["tests/a.rs", "src/lib.rs"])],
                Some(non_test),
            ),
            ("empty red", vec![red(&[])], Some("changes no files")),
            (
                "merge as red",
                vec![commit("a", 2, Some(TEST))],
                Some("is a merge commit"),
            ),
            ("unknown red", vec![fix.clone()], Some(absent)),
            ("ambiguous red", vec![red(TEST), red(TEST)], Some(absent)),
            (
                "unread red",
                vec![commit("a", 1, None)],
                Some("could not read the paths of the red commit"),
            ),
            (
                "unread earlier commit",
                vec![commit("c", 1, None), red(TEST)],
                Some("could not read the paths of a commit before"),
            ),
        ] {
            let reasons = red_commit_reasons("aaaaaaa", Some(&history));
            assert_eq!(reasons.len(), usize::from(expected.is_some()), "{name}");
            if let Some(expected) = expected {
                assert!(reasons[0].contains(expected), "{name}: {reasons:?}");
            }
        }
        assert_eq!(red_commit_reasons("aaaaaaa", None).len(), 1);

        for (path, test_only) in [
            ("crates/app/tests/data/a.bin", true),
            ("web/__tests__/view.tsx", true),
            ("src/view.spec.ts", true),
            ("pkg/store_test.go", true),
            ("src/service/panel_tests.rs", true),
            ("src/scheduler/tests.rs", true),
            ("tools/test_store.py", true),
            ("tests", false),
            ("src/contest.rs", false),
            ("latest/view.ts", false),
        ] {
            let history = [red(&[path])];
            let reasons = red_commit_reasons("aaaaaaa", Some(&history));
            assert_eq!(reasons.is_empty(), test_only, "{path}");
        }
    }

    #[test]
    fn screens_count_only_pinned_labelled_images_of_the_repository() {
        let sha = "a".repeat(40);
        let url =
            format!("https://github.com/acme/app/blob/{sha}/fix/x/before%20view.png?raw=true");
        let image = format!("![Before]({url})");
        let screens = |text: &str| format!("## Screens\n**Before** · main · 1440 px\n\n{text}");
        let swapped = |from: &str, to: &str| screens(&image.replace(from, to));
        let titled = |title: &str| image.replace("true)", &format!("true {title})"));
        let labelled = |label: &str| format!("## Screens\n{label}\n\n{image}");
        let form = "https://github.com/acme/app/blob/<40-hex commit sha>/<branch>/<file>?raw=true";
        let alone = "must be the only text on its line";
        let label = "image fix/x/before%20view.png needs a visible label line directly above it";
        for (body, expected) in [
            (screens(&image), None),
            (swapped("acme/app", "ACME/App"), None),
            (swapped("true)", "true \"Before view\")"), None),
            (
                screens(&format!("![Other](topic/a.png) {image}")),
                Some(form),
            ),
            (String::new(), Some(form)),
            ("## Screens\nPending".to_owned(), Some(form)),
            (format!("## What\n{image}\n## Screens\n"), Some(form)),
            (format!("## Screens\n## Notes\n{image}"), Some(form)),
            (screens(&format!("```md\n{image}\n```")), Some(form)),
            (format!("~~~\n{}\n~~~", screens(&image)), Some(form)),
            (format!("<!--\n{}\n-->", screens(&image)), Some(form)),
            (screens(&format!("<!-- {image}")), Some(form)),
            (swapped("acme/app", "acme/other"), Some(form)),
            (swapped(&sha, &"A".repeat(40)), Some(form)),
            (swapped(&sha, "aaaaaaa"), Some(form)),
            (swapped(&sha, "pr-pictures"), Some(form)),
            (swapped("fix/x/", ""), Some(form)),
            (swapped("fix/x/", "fix/%2E%2e/"), Some(form)),
            (swapped("fix/x/", "fix//"), Some(form)),
            (swapped("%20", " "), Some(form)),
            (swapped("%20", "%2"), Some(form)),
            (swapped("%20", "é"), Some(form)),
            (swapped("?raw=true", ""), Some(form)),
            (swapped("https:", "http:"), Some(form)),
            (format!("## Screens\n{image}"), Some(label)),
            (labelled("<!-- Before -->"), Some(label)),
            (labelled("![Before](topic/a.png)"), Some(label)),
            (format!("## Screens\n**Before** {image}"), Some(form)),
            (screens(&format!("{image}\n{image}")), Some(label)),
            (screens(&format!("{image} {image}")), Some(form)),
            (
                screens(&format!("{image}\n\n**After**\n{image} {image}")),
                Some(alone),
            ),
            (
                screens(&format!("![![x]({url})](https://example.com/a.png)")),
                Some(form),
            ),
            (labelled("Before, main at 1440 px"), None),
            (labelled("Shows `home` at 1440 px"), None),
            (labelled("### Before"), Some(label)),
            (labelled("📱 → 🖥️"), None),
            (labelled("<b>→</b>"), None),
            (labelled("---"), Some(label)),
            (labelled("**Before**\n\n* * *"), Some(label)),
            (labelled("___"), Some(label)),
            (labelled("Before\n==="), Some(label)),
            (labelled("| --- | :-: |"), Some(label)),
            (labelled(">"), Some(label)),
            (labelled("<br>"), Some(label)),
            (labelled("<div>"), Some(label)),
            (labelled("&nbsp;"), Some(label)),
            (labelled("\u{200B}"), Some(label)),
            (
                format!("<!--\n{}\n<!-- end -->", screens(&image)),
                Some(form),
            ),
            (
                screens(&format!("{image}\n\n**After** · fix · 1440 px\n{image}")),
                None,
            ),
            (screens(&titled("\"Home (1440 px)\"")), None),
            (screens(&titled("'Home (1440 px)'")), None),
            (screens(&titled("(Home)")), None),
            (
                screens(&format!("{}\n{image}", titled("\"Home (1440 px)\""))),
                Some(label),
            ),
            (screens(&format!("{image} trailing")), Some(form)),
            (
                screens(&format!("![Other](topic/a(b.png) text\n{image}")),
                Some(label),
            ),
            (screens(&titled("garbage")), Some(form)),
            (screens(&titled("\"Home\" garbage")), Some(form)),
            (screens(&titled("\"Home")), Some(form)),
            (screens(&format!("`{image}`")), Some(form)),
            (screens(&format!("``a ` {image}``")), Some(form)),
            (screens(&format!("`open\n{image}\nclose`")), Some(label)),
            (screens(&format!("` {image}")), Some(form)),
            (screens(&format!("\\{image}")), Some(form)),
            (screens(&format!("\\\\{image}")), Some(form)),
            (screens(&format!("    {image}")), Some(form)),
            (screens(&format!("> ~~~\n> {image}\n> ~~~")), Some(form)),
            (screens(&format!("- ~~~\n  {image}\n  ~~~")), Some(form)),
            (screens(&format!("- ~~~\n~~~md\n{image}")), Some(form)),
            (screens(&format!("<div>\n{image}\n</div>")), Some(label)),
            (screens(&format!("<pre>\n\n{image}\n</pre>")), Some(label)),
            (
                screens(&format!("<details>\n\n**After**\n{image}\n</details>")),
                None,
            ),
            (labelled("**Before**\n```\ncode\n```"), Some(label)),
            (labelled("**Before**\n~~~\ncode\n~~~"), Some(label)),
            (labelled("**Before**\n\n---"), Some(label)),
            (labelled("**Before**\n<!--\nnote\n-->"), None),
            (
                format!(
                    "## What\nFix `<!--` marker handling.\n\n{}\n\n## Checks\n<!-- meta -->\n",
                    screens(&image)
                ),
                None,
            ),
            (
                format!(
                    "## What\nHandle <!-- in prose.\n\n```\n<!--\n```\n## Checks\n<!-- meta -->\n{}",
                    screens(&image)
                ),
                None,
            ),
            (format!("<!-- open\n\n{}", screens(&image)), None),
        ] {
            let reasons = screens_reasons(Some(&body), "acme/app", &ScreensRequirement::Required);
            assert_eq!(reasons.len(), usize::from(expected.is_some()), "{body}");
            if let Some(expected) = expected {
                assert!(reasons[0].contains(expected), "{body}: {reasons:?}");
            }
            assert!(
                screens_reasons(Some(&body), "acme/app", &ScreensRequirement::NotRequired)
                    .is_empty()
            );
        }

        let regression = ScreensRequirement::RegressionOnly(vec!["qa/home.json".to_owned()]);
        let valid = "**Regression check** · qa/home.json · 1440 px";
        for (body, accepted) in [
            (String::new(), true),
            ("## Screens\n![Other](topic/a.png)".to_owned(), true),
            (labelled(valid), true),
            (
                labelled("**Regression check** · `qa/home.json` · 1440 px"),
                true,
            ),
            (labelled("**Before** · main · 1440 px"), false),
            (labelled("**After** · main · 1440 px"), false),
            (labelled(&format!("{valid} **Before**")), false),
            (format!("## Screens\n{valid}\n**After** {image}"), false),
            (labelled("**Regression check** · 1440 px"), false),
            (labelled("**Regression check** · qa/home.json"), false),
            (labelled("**Regression check** · qa/home.json ·"), false),
            (
                labelled("**Regression check** · qa/other.json · 1440 px"),
                false,
            ),
            (
                labelled("**Regression check** · qa/home.json5 · 1440 px"),
                false,
            ),
            (format!("{}\n\n{image}", labelled(valid)), false),
            (format!("{} {image}", labelled(valid)), false),
            (format!("{}\n\n{valid}\n{image}", labelled(valid)), true),
            (labelled(&format!("{valid}\n~~~\ncode\n~~~")), false),
            (labelled(&format!("{valid}\n```\ncode\n```")), false),
        ] {
            let reasons = screens_reasons(Some(&body), "acme/app", &regression);
            assert_eq!(reasons.is_empty(), accepted, "{body}: {reasons:?}");
        }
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
