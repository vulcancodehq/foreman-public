use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::read_regular_file_bounded;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK};
use serde::Serialize;

use super::resolve_cwd;

const MAX_CHECK_FILE_BYTES: usize = 2 * 1024 * 1024;

fn git_diff(cwd: &Path, args: &[&str]) -> Result<Vec<CommentMatch>, CliError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args(["diff", "--unified=0", "--no-color"])
        .args(args)
        .arg("--");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&k);
        }
    }
    let output = cmd
        .output()
        .map_err(|e| CliError::runtime(format!("failed to execute git: {e}")))?;
    if !output.status.success() {
        return Err(CliError::runtime(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(detect_comments_in_diff(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

#[derive(Debug, Args)]
pub struct CommentCheckArgs {
    /// Compare `<REF>...HEAD` via `git diff --unified=0`.
    #[arg(long, value_name = "REF", conflicts_with_all = ["staged", "files"])]
    pub base: Option<String>,
    /// Inspect staged changes (`git diff --cached --unified=0`).
    #[arg(long, conflicts_with_all = ["base", "files"])]
    pub staged: bool,
    /// Inspect specific local files directly instead of a git diff.
    #[arg(long = "files", value_name = "PATH", num_args = 1.., conflicts_with_all = ["base", "staged"])]
    pub files: Vec<PathBuf>,
    /// Working directory for git diff or relative file lookup (default: current directory).
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommentMatch {
    pub file: String,
    pub line: usize,
    pub text: String,
    pub rule: &'static str,
}

#[derive(Debug, Serialize)]
struct CommentCheckOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    mode: &'static str,
    matches: Vec<CommentMatch>,
}

fn is_prose_file(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    [".md", ".mdx", ".markdown", ".rst", ".txt", ".adoc"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn is_comment_line(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("//")
        || (trimmed.starts_with('#') && !trimmed.starts_with("#!"))
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("<!--")
        || trimmed.starts_with("--")
        || trimmed.starts_with(';')
}

fn is_exception_comment(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "eslint-disable",
        "oxlint-disable",
        "@ts-expect-error",
        "@ts-ignore",
        "prettier-ignore",
        "biome-ignore",
        "noqa",
        "type: ignore",
        "istanbul ignore",
        "c8 ignore",
        "nolint",
        "rubocop:disable",
        "spdx-license-identifier",
        "copyright",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_digits(text: &str) -> Option<&str> {
    let remaining = text.trim_start_matches(|c: char| c.is_ascii_digit());
    (remaining.len() < text.len()).then_some(remaining)
}

fn matches_numbered_finding(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("finding").any(|(start, word)| {
        (start == 0 || !is_word_byte(lower.as_bytes()[start - 1]))
            && has_finding_number(&lower[start + word.len()..])
    })
}

fn has_finding_number(tail: &str) -> bool {
    let number = tail.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if number.len() == tail.len() {
        return false;
    }
    let Some(mut remaining) = strip_digits(number.strip_prefix('#').unwrap_or(number)) else {
        return false;
    };
    while let Some(next) = remaining.strip_prefix('.').and_then(strip_digits) {
        remaining = next;
    }
    !remaining
        .as_bytes()
        .first()
        .copied()
        .is_some_and(is_word_byte)
}

fn attribution_words(text: &str) -> Vec<Option<&str>> {
    let bytes = text.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !is_word_byte(bytes[i]) {
            if !bytes[i].is_ascii_whitespace() {
                words.push(None);
            }
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_word_byte(bytes[i]) {
            i += 1;
        }
        if i > start {
            words.push(Some(&text[start..i]));
        }
    }
    words
}

fn without_article<'a>(words: &'a [Option<&str>]) -> &'a [Option<&'a str>] {
    if let [Some("the"), rest @ ..] = words {
        rest
    } else {
        words
    }
}

fn matches_reviewer_attribution(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let words = attribution_words(&lower);
    (0..words.len()).any(|start| match &words[start..] {
        [Some("review"), Some("feedback"), ..] | [Some("addressed"), Some("review"), ..] => true,
        [Some("per" | "after" | "addressing"), rest @ ..] => matches!(
            without_article(rest),
            [
                Some("pair" | "pr" | "code"),
                Some("review" | "reviewer"),
                ..
            ]
        ),
        [
            Some("as"),
            Some("requested" | "suggested"),
            Some("by"),
            rest @ ..,
        ] => {
            matches!(without_article(rest), [Some("review" | "reviewer"), ..])
        }
        _ => false,
    })
}

fn check_comment_line(file: &str, line: usize, text: &str, out: &mut Vec<CommentMatch>) {
    if is_prose_file(file) || !is_comment_line(text) || is_exception_comment(text) {
        return;
    }
    if matches_numbered_finding(text) {
        out.push(CommentMatch {
            file: file.to_owned(),
            line,
            text: text.to_owned(),
            rule: "numbered-finding",
        });
    }
    if matches_reviewer_attribution(text) {
        out.push(CommentMatch {
            file: file.to_owned(),
            line,
            text: text.to_owned(),
            rule: "reviewer-attribution",
        });
    }
}

fn unescape_git_quoted_path(quoted_inner: &str) -> String {
    let bytes = quoted_inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if i + 3 < bytes.len()
                && (b'0'..=b'7').contains(&bytes[i + 1])
                && (b'0'..=b'7').contains(&bytes[i + 2])
                && (b'0'..=b'7').contains(&bytes[i + 3])
            {
                let oct = ((bytes[i + 1] - b'0') << 6)
                    | ((bytes[i + 2] - b'0') << 3)
                    | (bytes[i + 3] - b'0');
                out.push(oct);
                i += 4;
                continue;
            }
            let mapped = match bytes[i + 1] {
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => 10,
                b'r' => 13,
                b't' => 9,
                b'v' => 11,
                other => other,
            };
            out.push(mapped);
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_hunk_new_start(entry: &str) -> Option<usize> {
    let rest = entry.strip_prefix("@@ ")?;
    let plus_idx = rest.find(" +")?;
    let after_plus = &rest[plus_idx + 2..];
    let digit_len = after_plus
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_len == 0 {
        return None;
    }
    after_plus[..digit_len].parse::<usize>().ok()
}

/// Scans unified diff output for reviewer-attribution or numbered-finding code comments.
pub fn detect_comments_in_diff(diff: &str) -> Vec<CommentMatch> {
    let mut matches = Vec::new();
    let mut file: Option<String> = None;
    let mut line: usize = 0;
    let mut in_hunk = false;

    for entry in diff.split('\n') {
        if entry.starts_with("diff --git ") {
            file = None;
            in_hunk = false;
        } else if !in_hunk && let Some(rest) = entry.strip_prefix("+++ b/") {
            file = Some(rest.trim_end_matches('\t').to_owned());
        } else if !in_hunk && entry.starts_with("+++ \"b/") {
            let trimmed = entry.trim_end_matches('\t');
            if let Some(inner) = trimmed
                .strip_prefix("+++ \"")
                .and_then(|s| s.strip_suffix('"'))
            {
                let decoded = unescape_git_quoted_path(inner);
                file = Some(decoded.strip_prefix("b/").unwrap_or(&decoded).to_owned());
            }
        } else if entry.starts_with("@@ ") {
            if let Some(start) = parse_hunk_new_start(entry) {
                line = start;
                in_hunk = true;
            }
        } else if let Some(text) = entry.strip_prefix('+')
            && let Some(ref f) = file
        {
            check_comment_line(f, line, text, &mut matches);
            line += 1;
        } else if entry.starts_with(' ') {
            line += 1;
        }
    }

    matches
}

fn validate_git_base_rev(flag: &str, raw: &str) -> Result<(), CliError> {
    if raw.is_empty()
        || raw.len() > 256
        || raw.starts_with('-')
        || raw.contains("..")
        || raw.contains("@{")
        || !raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b'^')
        })
    {
        return Err(CliError::usage(format!(
            "invalid git revision in {flag}: {raw:?}"
        )));
    }
    Ok(())
}

fn check_files(cwd: &Path, files: &[PathBuf]) -> Result<Vec<CommentMatch>, CliError> {
    let mut found = Vec::new();
    for raw_path in files {
        let full = cwd.join(raw_path);
        let bytes = read_regular_file_bounded(&full, MAX_CHECK_FILE_BYTES)
            .map_err(|e| CliError::usage(format!("cannot read {}: {e}", full.display())))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| CliError::usage(format!("{} is not valid UTF-8", full.display())))?;
        let display_file = raw_path.display().to_string();
        for (idx, line_text) in text.lines().enumerate() {
            check_comment_line(&display_file, idx + 1, line_text, &mut found);
        }
    }
    Ok(found)
}

pub fn run_comment_check(json_mode: bool, args: &CommentCheckArgs) -> Result<i32, CliError> {
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let (mode, base, matches) = if !args.files.is_empty() {
        ("files", None, check_files(&cwd, &args.files)?)
    } else if args.staged {
        ("staged", None, git_diff(&cwd, &["--cached"])?)
    } else if let Some(ref base) = args.base {
        validate_git_base_rev("--base", base)?;
        let range = format!("{base}...HEAD");
        ("base", Some(base.clone()), git_diff(&cwd, &[&range])?)
    } else {
        ("working-tree", None, git_diff(&cwd, &[])?)
    };

    let has_matches = !matches.is_empty();
    let payload = CommentCheckOutput {
        base,
        mode,
        matches,
    };

    emit_result(json_mode, &payload, || {
        if payload.matches.is_empty() {
            write_stdout_line("pair comment-check: ok (0 findings)")
        } else {
            for m in &payload.matches {
                write_stdout_line(&format!("{}:{}: [{}] {}", m.file, m.line, m.rule, m.text))?;
            }
            Ok(())
        }
    })?;

    Ok(if has_matches { EXIT_FINDINGS } else { EXIT_OK })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_check_detects_findings_and_attribution_and_skips_exceptions_and_prose() {
        let diff = "\
diff --git a/src/app.rs b/src/app.rs
--- a/src/app.rs
+++ b/src/app.rs
@@ -1,0 +1,7 @@
+// Fixed finding #2.1 by clamping timeout
+// Per Pair review, retry once
+// eslint-disable-next-line no-console (finding #3)
+// Normal explanation comment
+let x = \"finding #99 inside code string\";
+#!/usr/bin/env bash
+// Review, feedback and after the code-review run
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,0 +1,1 @@
+// Per Pair review, documented finding #1
";
        let matches = detect_comments_in_diff(diff);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].file, "src/app.rs");
        assert_eq!(matches[0].line, 1);
        assert_eq!(matches[0].rule, "numbered-finding");
        assert_eq!(matches[1].file, "src/app.rs");
        assert_eq!(matches[1].line, 2);
        assert_eq!(matches[1].rule, "reviewer-attribution");
    }
}
