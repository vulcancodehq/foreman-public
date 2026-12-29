//! Symbol and Markdown section locators plus release-only diff detection.

use std::collections::BTreeSet;

use regex::Regex;
use serde_json::Value;

use crate::body::{FenceIndent, FenceScanner, normalize_lines};
use crate::config::ForemanConfig;

/// Result of locating a symbol declaration or Markdown section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocatedDeclaration {
    Found(String),
    Absent,
    Unlocatable,
}

/// Returns whether `path` is a JS/TS file scannable for top-level declarations.
pub fn is_scannable(path: &str) -> bool {
    static_regex!(r"\.(?:[cm]?[jt]s|[jt]sx)$").is_match(path)
}

/// Returns whether `path` is a Markdown file scannable for section anchors.
pub fn is_markdown(path: &str) -> bool {
    static_regex!(r"(?i)\.(?:md|markdown)$").is_match(path)
}

/// Returns the sorted paths whose text can affect lane freshness.
pub fn symbol_paths<'a>(
    entries: impl IntoIterator<Item = &'a str>,
    config: Option<&ForemanConfig>,
) -> Vec<String> {
    entries
        .into_iter()
        .filter(|entry| !config.is_some_and(|cfg| cfg.is_soft_doc_touch(entry)))
        .filter_map(|entry| {
            let (path, symbol) = entry
                .split_once('#')
                .map_or((entry, None), |(path, symbol)| (path, Some(symbol)));
            (matches!(path, "CHANGELOG.md" | "package.json")
                || (symbol.is_some_and(|symbol| !symbol.is_empty())
                    && (is_scannable(path) || is_markdown(path))))
            .then_some(path)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn package_without_version(text: &str) -> Option<Value> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object_mut()?;
    obj.remove("version");
    Some(value)
}

fn inserted_one_block(base: &str, main: &str) -> bool {
    let before: Vec<&str> = base.split('\n').collect();
    let after: Vec<&str> = main.split('\n').collect();
    if after.len() <= before.len() {
        return false;
    }
    let added = after.len() - before.len();
    for split in 0..=before.len() {
        if before[..split] == after[..split] && before[split..] == after[split + added..] {
            return true;
        }
    }
    false
}

/// Returns true when a change to `CHANGELOG.md` or `package.json` is release-automation-only.
pub fn release_only_change(file: &str, base: Option<&str>, main: Option<&str>) -> bool {
    let (Some(b), Some(m)) = (base, main) else {
        return false;
    };
    if file == "CHANGELOG.md" {
        return inserted_one_block(b, m);
    }
    if file == "package.json" {
        return match (package_without_version(b), package_without_version(m)) {
            (Some(before), Some(after)) => before == after,
            _ => false,
        };
    }
    false
}

fn is_regex_before(ch: char) -> bool {
    matches!(
        ch,
        ',' | '('
            | '='
            | ':'
            | '['
            | '!'
            | '&'
            | '|'
            | '?'
            | '{'
            | '}'
            | ';'
            | '+'
            | '-'
            | '*'
            | '%'
            | '<'
            | '>'
            | '~'
            | '^'
    )
}

fn is_regex_word(word: &str) -> bool {
    matches!(
        word,
        "return" | "typeof" | "case" | "in" | "of" | "void" | "yield" | "await"
    )
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ScanMode {
    #[default]
    Code,
    Block,
    Template,
}

#[derive(Default)]
struct TopLevelScanner {
    depths: Vec<char>,
    interpolations: Vec<usize>,
    mode: ScanMode,
}

impl TopLevelScanner {
    fn at_top_level(&self) -> bool {
        self.mode == ScanMode::Code && self.depths.is_empty()
    }

    fn scan_line(&mut self, line: &str) -> Option<()> {
        let chars: Vec<char> = line.chars().collect();
        let mut previous = None;
        let mut word = String::new();
        let mut i = 0;
        while let Some(&ch) = chars.get(i) {
            let next = chars.get(i + 1).copied();
            i = match self.mode {
                ScanMode::Code => self.scan_code(&chars, i, &mut previous, &mut word)?,
                ScanMode::Block if ch == '*' && next == Some('/') => {
                    self.mode = ScanMode::Code;
                    i + 2
                }
                ScanMode::Block => i + 1,
                ScanMode::Template => i + self.scan_template(ch, next, &mut previous),
            };
        }
        Some(())
    }

    fn scan_template(
        &mut self,
        ch: char,
        next: Option<char>,
        previous: &mut Option<char>,
    ) -> usize {
        match ch {
            '\\' => 2,
            '`' => {
                self.mode = ScanMode::Code;
                *previous = Some('`');
                1
            }
            '$' if next == Some('{') => {
                self.interpolations.push(self.depths.len());
                self.depths.push('{');
                self.mode = ScanMode::Code;
                2
            }
            _ => 1,
        }
    }

    fn scan_code(
        &mut self,
        chars: &[char],
        i: usize,
        previous: &mut Option<char>,
        word: &mut String,
    ) -> Option<usize> {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();
        match ch {
            '/' if next == Some('/') => return Some(chars.len()),
            '/' if next == Some('*') => {
                self.mode = ScanMode::Block;
                return Some(i + 2);
            }
            '\'' | '"' => {
                *previous = Some(ch);
                word.clear();
                return Some(skip_literal(chars, i + 1, ch));
            }
            '`' => {
                self.mode = ScanMode::Template;
                word.clear();
                return Some(i + 1);
            }
            '/' if previous.is_none()
                || previous.is_some_and(is_regex_before)
                || is_regex_word(word) =>
            {
                *previous = Some('/');
                word.clear();
                return Some(skip_literal(chars, i + 1, '/'));
            }
            _ => self.update_depth(ch)?,
        }
        if !ch.is_whitespace() {
            if !previous.is_some_and(is_ident_char) || !is_ident_char(ch) {
                word.clear();
            }
            if is_ident_char(ch) {
                word.push(ch);
            }
            *previous = Some(ch);
        }
        Some(i + 1)
    }

    fn update_depth(&mut self, ch: char) -> Option<()> {
        let expected = match ch {
            '{' | '[' | '(' => {
                self.depths.push(ch);
                return Some(());
            }
            '}' => '{',
            ']' => '[',
            ')' => '(',
            _ => return Some(()),
        };
        if self.depths.pop() != Some(expected) {
            return None;
        }
        if ch == '}' && self.interpolations.last().copied() == Some(self.depths.len()) {
            self.interpolations.pop();
            self.mode = ScanMode::Template;
        }
        Some(())
    }
}

fn skip_literal(chars: &[char], mut i: usize, delimiter: char) -> usize {
    let mut bracket = false;
    while let Some(&ch) = chars.get(i) {
        match ch {
            '\\' => {
                i += 2;
                continue;
            }
            '[' if delimiter == '/' => bracket = true,
            ']' if delimiter == '/' => bracket = false,
            c if c == delimiter && !bracket => break,
            _ => {}
        }
        i += 1;
    }
    i + 1
}

fn top_level_lines(lines: &[String]) -> Option<Vec<usize>> {
    let mut starts = Vec::new();
    let mut scanner = TopLevelScanner::default();
    for (line_number, line) in lines.iter().enumerate() {
        if scanner.at_top_level()
            && let Some(first) = line.chars().next()
            && !first.is_whitespace()
            && !matches!(first, '}' | ']' | ')')
        {
            starts.push(line_number);
        }
        scanner.scan_line(line)?;
    }
    (scanner.at_top_level() && scanner.interpolations.is_empty()).then_some(starts)
}

fn contains_identifier(source: &str, symbol: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = source[start..].find(symbol) {
        let abs = start + pos;
        let end = abs + symbol.len();
        let left_ok = source[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let right_ok = source[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Locates a top-level JS/TS declaration by identifier name.
pub fn locate_declaration(source: &str, symbol: &str) -> LocatedDeclaration {
    if !static_regex!(r"^[A-Za-z_$][A-Za-z0-9_$]*$").is_match(symbol) {
        return LocatedDeclaration::Unlocatable;
    }
    if !contains_identifier(source, symbol) {
        return LocatedDeclaration::Absent;
    }
    let lines = normalize_lines(source);
    let Some(starts) = top_level_lines(&lines) else {
        return LocatedDeclaration::Unlocatable;
    };
    let escaped = regex::escape(symbol);
    let Ok(decl_re) = Regex::new(&format!(
        r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\s*\*?|class|interface|type|enum|const\s+enum|const|let|var|namespace)\s+{escaped}"
    )) else {
        return LocatedDeclaration::Unlocatable;
    };

    let mut matches = Vec::new();
    for (idx, &start) in starts.iter().enumerate() {
        let line = &lines[start];
        let Some(m) = decl_re.find(line) else {
            continue;
        };
        if line[m.end()..].chars().next().is_some_and(is_ident_char) {
            continue;
        }
        let end = starts.get(idx + 1).copied().unwrap_or(lines.len());
        let mut extent: Vec<&str> = lines[start..end].iter().map(String::as_str).collect();
        while extent.last().is_some_and(|l| l.trim().is_empty()) {
            extent.pop();
        }
        matches.push(extent.join("\n"));
    }

    if matches.is_empty() {
        LocatedDeclaration::Unlocatable
    } else {
        LocatedDeclaration::Found(matches.join("\n"))
    }
}

fn heading_slug(text: &str) -> String {
    let stripped = static_regex!(r"!?\[([^\]]*)\]\([^)]*\)")
        .replace_all(text, "$1")
        .to_lowercase();
    static_regex!(r"[^\p{L}\p{M}\p{N}_ -]")
        .replace_all(&stripped, "")
        .replace(' ', "-")
}

/// Locates a unique Markdown section by GitHub heading slug anchor.
pub fn locate_section(source: &str, anchor: &str) -> LocatedDeclaration {
    let heading_re = static_regex!(r"^ {0,3}(#{1,6})(?:[ \t]+(.*)|$)");
    let trail_hash = static_regex!(r"[ \t]+#+[ \t]*$");

    let lines = normalize_lines(source);
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    let mut fenced = FenceScanner::new(FenceIndent::CommonMark);
    let mut comment = false;

    for (line_idx, raw) in lines.iter().enumerate() {
        if fenced.in_fence() {
            fenced.scan(raw);
            continue;
        }
        if comment {
            if raw.contains("-->") {
                comment = false;
            }
            continue;
        }
        let lead_spaces = raw.bytes().take_while(|&b| b == b' ').count();
        if lead_spaces <= 3 && raw[lead_spaces..].starts_with("<!--") {
            comment = !raw.contains("-->");
            continue;
        }
        if fenced.is_fenced(raw) {
            continue;
        }
        if let Some(caps) = heading_re.captures(raw) {
            let level = caps[1].len();
            let raw_text = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let cleaned = trail_hash.replace(raw_text, "");
            headings.push((line_idx, level, heading_slug(cleaned.trim())));
        }
    }

    let matched: Vec<(usize, usize)> = headings
        .iter()
        .filter(|(_, _, a)| a == anchor)
        .map(|&(line, level, _)| (line, level))
        .collect();
    if matched.len() != 1 {
        return LocatedDeclaration::Unlocatable;
    }
    let (start_line, level) = matched[0];
    let next_line = headings
        .iter()
        .find(|&&(line, l, _)| line > start_line && l <= level)
        .map(|&(line, _, _)| line)
        .unwrap_or(lines.len());
    let mut extent: Vec<&str> = lines[start_line..next_line]
        .iter()
        .map(String::as_str)
        .collect();
    while extent.last().is_some_and(|l| l.trim().is_empty()) {
        extent.pop();
    }
    LocatedDeclaration::Found(extent.join("\n"))
}

/// Returns whether `source` names `anchor`: a unique Markdown section, a top-level JS/TS
/// declaration, or, in any other language, every identifier in the anchor.
pub fn names_anchor(path: &str, source: &str, anchor: &str) -> bool {
    let located = if is_markdown(path) {
        locate_section(source, anchor)
    } else if is_scannable(path) {
        locate_declaration(source, anchor)
    } else {
        let mut names = anchor
            .split(|c| !is_ident_char(c))
            .filter(|name| !name.is_empty())
            .peekable();
        return names.peek().is_some() && names.all(|name| contains_identifier(source, name));
    };
    matches!(located, LocatedDeclaration::Found(_))
}

#[cfg(test)]
#[test]
fn names_anchor_reads_each_language_without_claiming_a_parse() {
    let rust = "impl Store {\n    pub fn open_all() {}\n}\n";
    for (path, source, anchor, expected) in [
        ("src/store.rs", rust, "open_all", true),
        ("src/store.rs", rust, "Store::open_all", true),
        ("src/store.rs", rust, "open", false),
        ("src/store.rs", rust, "::", false),
        (
            "store.go",
            "func (s *Store) Open() {}\n",
            "Store.Open",
            true,
        ),
        ("a.ts", "export const one = 1;\n", "one", true),
        ("a.ts", "export const one = 1;\n", "two", false),
        ("a.md", "# Set up\n", "set-up", true),
        ("a.md", "# Set up\n", "setup", false),
    ] {
        assert_eq!(
            names_anchor(path, source, anchor),
            expected,
            "{path}#{anchor}"
        );
    }
}

#[cfg(test)]
#[test]
fn symbol_paths_selects_watched_files_that_need_text() {
    let config = crate::config::parse_config(
        "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge: {required_checks: [CI]}\nlanes: {soft_doc_touches: ['docs/soft.md#log']}\n",
    )
    .unwrap();
    let entries = [
        "src/module.ts#one",
        "docs/guide.MD#start",
        "docs/soft.md#log",
        "package.json",
        "src/module.ts#two",
        "src/whole.ts",
        "docs/whole.md",
        "src/unsupported.rs#symbol",
        "CHANGELOG.md",
        "nested/package.json",
    ];
    assert_eq!(
        symbol_paths(entries, Some(&config)),
        [
            "CHANGELOG.md",
            "docs/guide.MD",
            "package.json",
            "src/module.ts"
        ]
    );
}
