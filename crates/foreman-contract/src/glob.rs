//! Path glob matching backed by `globset` with Foreman contract semantics:
//! bounded pre-normalization brace expansion `{a,b}`, separator normalization
//! (`//`, interior `/./`), non-empty trailing `/**`, character classes `[abc]`/`[!a-z]`,
//! backslash escapes, and leading-dot exclusion unless explicitly matched.

use globset::{GlobBuilder, GlobMatcher};

const MAX_BRACE_EXPANSIONS: usize = 256;
const MAX_BRACE_DEPTH: usize = 32;

/// Returns whether `path` matches `pattern`: `*`, `?`, and character classes stay
/// within a single `/` path segment; `**` matches across non-dot `/` segments
/// (with trailing `/**` requiring at least one non-empty descendant segment); and
/// dot-prefixed path segments require an explicit leading `.`, `\.`, or `[.]` in the pattern.
pub fn matches_glob(path: &str, pattern: &str) -> bool {
    let Some(expanded) = expand_braces(pattern) else {
        return false;
    };
    let mut compiled = Vec::with_capacity(expanded.len());
    for pat in &expanded {
        let Some(branch) = compile_branch(pat) else {
            return false;
        };
        compiled.push(branch);
    }
    let path_segs = normalize_segments(path);
    compiled
        .iter()
        .any(|pat_segs| match_segments(&path_segs, pat_segs))
}

enum SegMatcher<'a> {
    GlobStar,
    Literal(&'a str),
    AnyNonDot,
    Glob {
        matcher: GlobMatcher,
        allows_dot: bool,
    },
}

fn compile_branch(pattern: &str) -> Option<Vec<SegMatcher<'_>>> {
    normalize_segments(pattern)
        .into_iter()
        .map(compile_segment)
        .collect()
}

fn compile_segment(seg: &str) -> Option<SegMatcher<'_>> {
    if seg == "**" {
        return Some(SegMatcher::GlobStar);
    }
    if seg == "*" {
        return Some(SegMatcher::AnyNonDot);
    }
    if !seg.contains(['*', '?', '[', '{', '}', '\\']) {
        return Some(SegMatcher::Literal(seg));
    }
    let matcher = GlobBuilder::new(seg)
        .literal_separator(true)
        .backslash_escape(true)
        .empty_alternates(true)
        .build()
        .ok()?
        .compile_matcher();
    Some(SegMatcher::Glob {
        matcher,
        allows_dot: segment_allows_leading_dot(seg),
    })
}

fn normalize_segments(input: &str) -> Vec<&str> {
    let has_leading_slash = input.starts_with('/');
    let mut out = Vec::new();
    if has_leading_slash {
        out.push("");
    }
    for (idx, seg) in input.split('/').enumerate() {
        if seg.is_empty() || (seg == "." && (idx > 0 || has_leading_slash)) {
            continue;
        }
        out.push(seg);
    }
    if input.ends_with('/') && out.len() > usize::from(has_leading_slash) {
        out.push("");
    }
    out
}

fn match_segments(path_segs: &[&str], pat_segs: &[SegMatcher<'_>]) -> bool {
    let mut reachable = vec![false; path_segs.len() + 1];
    reachable[0] = true;
    for (pi, pat) in pat_segs.iter().enumerate() {
        let mut next = vec![false; path_segs.len() + 1];
        if matches!(pat, SegMatcher::GlobStar) {
            let trailing_after_prefix = pi > 0 && pi + 1 == pat_segs.len();
            for start in 0..=path_segs.len() {
                if !reachable[start] {
                    continue;
                }
                if !trailing_after_prefix {
                    next[start] = true;
                }
                let mut saw_non_empty = false;
                for (end, &seg) in path_segs.iter().enumerate().skip(start) {
                    if seg.starts_with('.') {
                        break;
                    }
                    saw_non_empty |= !seg.is_empty();
                    if !trailing_after_prefix || saw_non_empty {
                        next[end + 1] = true;
                    }
                }
            }
        } else {
            for (si, &seg) in path_segs.iter().enumerate() {
                if reachable[si] && match_segment(seg, pat) {
                    next[si + 1] = true;
                }
            }
        }
        reachable = next;
        if !reachable.iter().any(|&r| r) {
            return false;
        }
    }
    reachable[path_segs.len()]
}

fn match_segment(seg: &str, pat: &SegMatcher<'_>) -> bool {
    if seg.is_empty() {
        return matches!(pat, SegMatcher::Literal(""));
    }
    match pat {
        SegMatcher::GlobStar => false,
        SegMatcher::Literal(lit) => seg == *lit,
        SegMatcher::AnyNonDot => !seg.starts_with('.'),
        SegMatcher::Glob {
            matcher,
            allows_dot,
        } => (!seg.starts_with('.') || *allows_dot) && matcher.is_match(seg),
    }
}

/// Parses a `globset`-compatible `[...]` character class starting at `start` (`b[start] == b'['`).
/// Returns `(next_byte_after_closing_bracket, allows_leading_dot)` or `None` if unclosed.
/// Mirrors `globset::Parser::parse_class`: no `\` escaping inside `[...]`, leading `]` or `-`
/// is literal, POSIX classes `[:name:]` are only recognized outside ranges, and chained ranges
/// `a-b-c` overwrite the prior range end rather than emitting a standalone literal.
fn parse_class(b: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut i = start + 1;
    let negated = b.get(i).is_some_and(|&c| c == b'!' || c == b'^');
    if negated {
        i += 1;
    }
    let mut first = true;
    let mut in_range = false;
    let mut explicit_dots: Vec<bool> = Vec::new();
    while i < b.len() {
        match b[i] {
            b']' if !first => {
                return Some((i + 1, !negated && explicit_dots.into_iter().any(|d| d)));
            }
            b']' => {
                explicit_dots.push(false);
                i += 1;
            }
            b'-' if first => {
                explicit_dots.push(false);
                i += 1;
            }
            b'-' if in_range => {
                if let Some(last) = explicit_dots.last_mut() {
                    *last = false;
                }
                in_range = false;
                i += 1;
            }
            b'-' => {
                in_range = true;
                i += 1;
            }
            b'[' if !in_range => {
                if let Some(next) = skip_posix_class(b, i) {
                    explicit_dots.push(false);
                    i = next;
                } else {
                    explicit_dots.push(false);
                    i += 1;
                }
            }
            c => {
                if in_range {
                    if let Some(last) = explicit_dots.last_mut() {
                        *last = false;
                    }
                    in_range = false;
                } else {
                    explicit_dots.push(c == b'.');
                }
                i += 1;
            }
        }
        first = false;
    }
    None
}

fn skip_posix_class(b: &[u8], start: usize) -> Option<usize> {
    if b.get(start) != Some(&b'[') || b.get(start + 1) != Some(&b':') {
        return None;
    }
    let mut j = start + 2;
    let name_start = j;
    while j < b.len() && b[j].is_ascii_lowercase() && j - name_start < 8 {
        j += 1;
    }
    if b.get(j) != Some(&b':') || b.get(j + 1) != Some(&b']') {
        return None;
    }
    let valid = matches!(
        &b[name_start..j],
        b"alnum"
            | b"alpha"
            | b"blank"
            | b"cntrl"
            | b"digit"
            | b"graph"
            | b"lower"
            | b"print"
            | b"punct"
            | b"space"
            | b"upper"
            | b"xdigit"
    );
    valid.then_some(j + 2)
}

fn segment_allows_leading_dot(pat: &str) -> bool {
    if pat.starts_with('.') || pat.starts_with(r"\.") {
        return true;
    }
    pat.starts_with('[') && parse_class(pat.as_bytes(), 0).is_some_and(|(_, dot)| dot)
}

/// Validates brace/class balance & nesting depth, then expands all comma brace alternations
/// `{a,b}` up to [`MAX_BRACE_EXPANSIONS`], failing closed (`None`) on invalid syntax or cap hit.
fn expand_braces(pattern: &str) -> Option<Vec<String>> {
    validate_syntax(pattern)?;
    let mut pending = vec![pattern.to_owned()];
    let mut expanded = Vec::new();
    while let Some(cur) = pending.pop() {
        let Some((open, close, parts)) = find_comma_brace(&cur) else {
            expanded.push(escape_single_braces(&cur));
            continue;
        };
        if expanded.len() + pending.len() + parts.len() > MAX_BRACE_EXPANSIONS {
            return None;
        }
        let (prefix, suffix) = (&cur[..open], &cur[close + 1..]);
        for part in parts.into_iter().rev() {
            pending.push(format!("{prefix}{part}{suffix}"));
        }
    }
    Some(expanded)
}

fn validate_syntax(pattern: &str) -> Option<()> {
    let b = pattern.as_bytes();
    let (mut i, mut depth) = (0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => i = parse_class(b, i)?.0,
            b'{' => {
                depth += 1;
                if depth > MAX_BRACE_DEPTH {
                    return None;
                }
                i += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (depth == 0).then_some(())
}

fn find_comma_brace(s: &str) -> Option<(usize, usize, Vec<&str>)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => i = parse_class(b, i)?.0,
            b'{' => {
                let (mut depth, mut j, mut start) = (1usize, i + 1, i + 1);
                let mut parts = Vec::new();
                while j < b.len() {
                    match b[j] {
                        b'\\' => {
                            j += 2;
                            continue;
                        }
                        b'[' => {
                            j = parse_class(b, j)?.0;
                            continue;
                        }
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                parts.push(&s[start..j]);
                                if parts.len() > 1 {
                                    return Some((i, j, parts));
                                }
                                break;
                            }
                        }
                        b',' if depth == 1 => {
                            parts.push(&s[start..j]);
                            start = j + 1;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Escapes any remaining single-branch `{...}` braces outside `[...]` so they match literally.
fn escape_single_braces(s: &str) -> String {
    if !s.contains(['{', '}']) {
        return s.to_owned();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 4);
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                out.push('\\');
                i += 1;
                if let Some(ch) = s[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            b'[' => {
                let end = parse_class(b, i).map(|(e, _)| e).unwrap_or(b.len());
                out.push_str(&s[i..end]);
                i = end;
            }
            b'{' | b'}' => {
                out.push('\\');
                out.push(b[i] as char);
                i += 1;
            }
            _ => {
                let Some(ch) = s[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::matches_glob;

    #[test]
    fn glob_matching_table() {
        let cases: &[(&str, &str, bool)] = &[
            ("src/shared.ts", "src/shared.ts", true),
            ("src/other.ts", "src/shared.ts", false),
            ("app/data.json", "app/**", true),
            ("app/sub/data.json", "app/**", true),
            ("app", "app/**", false),
            ("app/", "app/**", false),
            ("other/data.json", "app/**", false),
            ("migrations/001.sql", "migrations/*.sql", true),
            ("migrations/sub/001.sql", "migrations/*.sql", false),
            ("src/a/b.ts", "src/**/*.ts", true),
            ("src/b.ts", "src/**/*.ts", true),
            ("bar.ts", "**/bar.ts", true),
            ("src/foo/bar.ts", "**/bar.ts", true),
            ("src/a.ts", "src/?.ts", true),
            ("src/ab.ts", "src/?.ts", false),
            ("app/", "app/*", false),
            ("app/", "app/**/*", false),
            ("/", "*", false),
            ("/a", "*/a", false),
            ("e2e/a.json", "e2e/{a,b}.json", true),
            ("e2e/b.json", "e2e/{a,b}.json", true),
            ("e2e/c.json", "e2e/{a,b}.json", false),
            ("src/a/one.ts", "src/{a,{b,c}}/**", true),
            ("src/c/one.ts", "src/{a,{b,c}}/**", true),
            ("src/d/one.ts", "src/{a,{b,c}}/**", false),
            ("src/ui/app.ts", "{src/ui,packages/web}/**/*.ts", true),
            (
                "packages/web/sub/x.ts",
                "{src/ui,packages/web}/**/*.ts",
                true,
            ),
            ("a/c/d", "a/{b,c/d}", true),
            ("x/y/foo.ts", "{**,bar}/foo.ts", true),
            (".hidden/foo.ts", "{**,bar}/foo.ts", false),
            ("foo.ts", "foo{,.test}.ts", true),
            ("foo.test.ts", "foo{,.test}.ts", true),
            ("foo.spec.ts", "foo{,.test}.ts", false),
            ("src/{a}.ts", "src/{a}.ts", true),
            ("src/a.ts", "src/{a}.ts", false),
            ("src/a}b.ts", "src/a}b.ts", false),
            ("src/a}b.ts", "src/*a}b.ts", false),
            ("src/foo.ts", "src/[fg]oo.ts", true),
            ("src/hoo.ts", "src/[!fg]oo.ts", true),
            ("src/foo.ts", "src/[!fg]oo.ts", false),
            (".env", "[[:digit:].]env", true),
            (".env", "[[:punct:]]env", false),
            (".env", "[[:graph:]]env", false),
            (".env", "[[:print:]]env", false),
            (".a", r"{[a\],.a}", true),
            (r"\", r"{[a\],.a}", true),
            (".github/visual-companion.json", "**/*.json", false),
            (".github/visual-companion.json", ".github/*.json", true),
            (".github/visual-companion.json", "**/.github/*.json", true),
            (
                ".github/visual-companion.json",
                "{.github,src}/*.json",
                true,
            ),
            ("a/.hidden/x.json", "**/*.json", false),
            ("a/.hidden.json", "**/*.json", false),
            ("a/.hidden.json", "a/*.json", false),
            ("a/.hidden.json", "a/.*.json", true),
            ("app/.env", "app/**", false),
            (".env", "*", false),
            (".env", "*.env", false),
            (".env", "?env", false),
            (".env", "[!a]env", false),
            (".env", "[--/]env", false),
            (".foo.json", r"[ -\]*.json", false),
            (".env", "[ -/-.]env", false),
            (".env", "[.]env", true),
            (".env", "[.-]env", true),
            (".env", "[-.]env", true),
            (".env", r"\.env", true),
            (".foo", "{.env,*}", false),
            (".env", "{.env,*}", true),
            (".a", "{[],.a}", false),
            (".a", "{.a,[z-a]}", false),
            ("a", "{a,[z-a]}", false),
            ("migrations/001.sql", "migrations//*.sql", true),
            ("migrations/001.sql", "migrations/./*.sql", true),
            ("migrations//001.sql", "migrations/*.sql", true),
            ("migrations/./001.sql", "migrations/*.sql", true),
            ("a/b.sql", "a/././b.sql", true),
            ("/a/b.sql", "/a//b.sql", true),
            ("a/b.sql", "/a/b.sql", false),
            ("./migrations/001.sql", "migrations/*.sql", false),
            ("./migrations/001.sql", "./migrations/*.sql", true),
            ("src/a*b.ts", r"src/a\*b.ts", true),
            ("src/axb.ts", r"src/a\*b.ts", false),
            ("e2e/{a,b}.json", r"e2e/\{a,b\}.json", true),
            ("é{a}", r"\é{a}", true),
            ("src/a.ts", "src/[unclosed", false),
        ];

        for &(path, pattern, expected) in cases {
            assert_eq!(
                matches_glob(path, pattern),
                expected,
                "path={path:?} pattern={pattern:?}"
            );
        }

        let exp_bomb = "{,}".repeat(30);
        assert!(!matches_glob("", &exp_bomb));
        assert!(!matches_glob(".env", &format!("{exp_bomb}.env")));
        let deep_nest = format!("{}.env{}", "{".repeat(128), "}".repeat(128));
        assert!(!matches_glob(".env", &deep_nest));
    }
}
