use crate::body::{FenceIndent, FenceScanner};

/// Returns sorted, unique issue numbers from local GitHub closing keywords outside code and comments.
pub fn extract_closing_issues(body: &str) -> Vec<u64> {
    let lower = strip_markdown_code_and_comments(body).to_ascii_lowercase();
    let closing_ref = static_regex!(
        r"(?:closes?|closed|fix|fixes|fixed|resolves?|resolved)(?::[ \t]*|[ \t]+)#[0-9]+"
    );
    let mut issues = Vec::new();
    for reference in closing_ref.find_iter(&lower) {
        let word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        if reference.start() > 0 {
            let prev = lower.as_bytes()[reference.start() - 1];
            if word_byte(prev) || prev == b'/' {
                continue;
            }
        }
        if lower
            .as_bytes()
            .get(reference.end())
            .is_some_and(|&b| word_byte(b))
        {
            continue;
        }
        issues.extend(
            reference
                .as_str()
                .split_once('#')
                .and_then(|(_, digits)| digits.parse::<u64>().ok())
                .filter(|&n| n > 0),
        );
    }
    issues.sort_unstable();
    issues.dedup();
    issues
}

fn strip_markdown_code_and_comments(input: &str) -> String {
    let mut no_fences = String::with_capacity(input.len());
    let mut fences = FenceScanner::new(FenceIndent::Any);
    for line in input.lines() {
        if !fences.is_fenced(line) {
            no_fences.push_str(line);
        }
        no_fences.push('\n');
    }

    let mut out = String::with_capacity(no_fences.len());
    let mut rest = no_fences.as_str();
    while let Some(ch) = rest.chars().next() {
        if let Some(comment) = rest.strip_prefix("<!--") {
            let Some((_, after)) = comment.split_once("-->") else {
                break;
            };
            rest = after;
            out.push(' ');
        } else if ch == '`' {
            rest = after_backtick_span(rest);
            out.push(' ');
        } else {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn after_backtick_span(opening: &str) -> &str {
    let content = opening.trim_start_matches('`');
    let ticks = opening.len() - content.len();
    let mut remaining = content;
    while let Some(next) = remaining.find('`') {
        let run = &remaining[next..];
        remaining = run.trim_start_matches('`');
        if run.len() - remaining.len() == ticks {
            return remaining;
        }
    }
    content
}

#[cfg(test)]
mod tests {
    use super::extract_closing_issues;

    #[test]
    fn closing_keywords_extract_sorted_unique_local_issues() {
        for (body, expected) in [
            (
                "FIX #3, Closed:#2, Fixes #1, resolves #2, close #3",
                &[1, 2, 3][..],
            ),
            ("éFixed\t#4, resolved #005, resolve #8", &[4, 5, 8]),
            (
                "````\n```\nFixes #6\n````\n~~~\nclose #7\n~~~\nCloses #1",
                &[1],
            ),
            (
                "``fixes #3 ` resolves #4`` <!-- closes #5 -->, fixes #9",
                &[9],
            ),
            ("` Closes #1 <!-- fixes #2", &[1]),
            (
                "x/close #4 _fixes #5 discloses #6 resolve owner/repo#7",
                &[],
            ),
            (
                "closes#4 fixes #5a resolved #6_ close #0 fix #18446744073709551616",
                &[],
            ),
        ] {
            assert_eq!(extract_closing_issues(body), expected, "{body}");
        }
    }
}
