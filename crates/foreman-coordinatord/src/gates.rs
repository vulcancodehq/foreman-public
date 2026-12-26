//! Paths and schema changes that only the founder may accept.

use foreman_contract::config::{ForemanConfig, VisualQaPolicy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateHit {
    /// UI, shared or acceptance paths, which this host cannot check visually.
    Visual,
    Migration,
}

/// The gates that a list of paths reaches, each judged apart from the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateHits {
    pub visual: bool,
    pub migration: bool,
}

impl GateHits {
    const fn worst(self) -> Option<GateHit> {
        if self.visual {
            Some(GateHit::Visual)
        } else if self.migration {
            Some(GateHit::Migration)
        } else {
            None
        }
    }
}

fn file_of(entry: &str) -> &str {
    entry.split_once('#').map_or(entry, |(path, _)| path)
}

fn visual_globs(policy: &VisualQaPolicy) -> Vec<String> {
    let generated = || policy.generated_acceptance.iter().flatten();
    let recipes = policy
        .ui_paths
        .iter()
        .flat_map(|area| &area.recipes)
        .chain(
            policy
                .shared_paths
                .iter()
                .flat_map(|shared| &shared.affects),
        )
        .chain(generated().flat_map(|entry| &entry.recipes))
        .flat_map(|recipe| {
            let path = file_of(recipe).trim_end_matches('/');
            [path.to_owned(), format!("{path}/**")]
        });
    policy
        .ui_paths
        .iter()
        .flat_map(|area| &area.paths)
        .chain(policy.shared_paths.iter().flat_map(|shared| &shared.paths))
        .chain(generated().map(|entry| &entry.path))
        .cloned()
        .chain([format!("{}/**", policy.scenario_dir.trim_end_matches('/'))])
        .chain(recipes)
        .collect()
}

const MAX_ALTERNATIVES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Glyph {
    Any,
    One,
    Is(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Deep,
    Name(Vec<Glyph>),
}

type PathPattern = Vec<Segment>;

fn overlaps<T>(
    left: &[T],
    right: &[T],
    spans: impl Fn(&T) -> bool,
    meets: impl Fn(&T, &T) -> bool,
) -> bool {
    let mut below = vec![false; right.len() + 1];
    for i in (0..=left.len()).rev() {
        let mut row = vec![false; right.len() + 1];
        for j in (0..=right.len()).rev() {
            row[j] = match (left.get(i), right.get(j)) {
                (None, None) => true,
                (Some(item), other) if spans(item) => below[j] || (other.is_some() && row[j + 1]),
                (item, Some(other)) if spans(other) => row[j + 1] || (item.is_some() && below[j]),
                (Some(item), Some(other)) => meets(item, other) && below[j + 1],
                _ => false,
            };
        }
        below = row;
    }
    below[0]
}

fn may_name_one_file(left: &PathPattern, right: &PathPattern) -> bool {
    overlaps(
        left,
        right,
        |segment| *segment == Segment::Deep,
        |left, right| match (left, right) {
            (Segment::Name(left), Segment::Name(right)) => overlaps(
                left,
                right,
                |glyph| *glyph == Glyph::Any,
                |left, right| left == right || [left, right].contains(&&Glyph::One),
            ),
            _ => true,
        },
    )
}

fn names_of(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|name| !matches!(*name, "" | "."))
        .collect()
}

/// One spelling for each file that a touch names, or `None` if it names no file. An absolute path
/// or a path with `..` never equals a plain repository path.
pub fn touched_file(touch: &str) -> Option<String> {
    let file = file_of(touch).trim();
    let names = names_of(file).join("/");
    match (file.starts_with('/'), names.is_empty()) {
        _ if file.is_empty() => None,
        (true, _) => Some(format!("/{names}")),
        (false, true) => Some(".".to_owned()),
        (false, false) => Some(names),
    }
}

fn segments(path: &str) -> Option<Vec<&str>> {
    let names = names_of(path);
    let is_inside = !path.starts_with('/') && !names.is_empty() && !names.contains(&"..");
    is_inside.then_some(names)
}

fn literal(path: &str) -> Option<PathPattern> {
    let name = |name: &str| Segment::Name(name.chars().map(Glyph::Is).collect());
    let mut pattern: PathPattern = segments(path)?.into_iter().map(name).collect();
    if path.ends_with('/') {
        pattern.push(Segment::Deep);
    }
    Some(pattern)
}

fn segment(text: &str) -> Segment {
    if text == "**" {
        return Segment::Deep;
    }
    let mut glyphs = Vec::new();
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        glyphs.push(match c {
            '*' => Glyph::Any,
            '?' => Glyph::One,
            '\\' => Glyph::Is(rest.next().unwrap_or(c)),
            '[' => {
                let class = rest.as_str();
                let end = class.char_indices().skip(1).find(|(_, c)| *c == ']');
                if let Some((end, _)) = end {
                    rest = class[end + 1..].chars();
                    Glyph::One
                } else {
                    Glyph::Is(c)
                }
            }
            c => Glyph::Is(c),
        });
    }
    Segment::Name(glyphs)
}

fn alternatives(glob: &str) -> Result<Option<Vec<String>>, ()> {
    let mut open: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut escaped = false;
    for (at, c) in glob.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match c {
            '\\' => escaped = true,
            '{' => open.push((at, Vec::new())),
            ',' => {
                if let Some((_, commas)) = open.last_mut() {
                    commas.push(at);
                }
            }
            '}' => {
                let (start, commas) = open.pop().ok_or(())?;
                if commas.is_empty() {
                    continue;
                }
                let starts = std::iter::once(start).chain(commas.iter().copied());
                let ends = commas.iter().copied().chain([at]);
                let (before, after) = (&glob[..start], &glob[at + 1..]);
                let split = starts
                    .zip(ends)
                    .map(|(from, to)| format!("{before}{}{after}", &glob[from + 1..to]));
                return Ok(Some(split.collect()));
            }
            _ => {}
        }
    }
    if open.is_empty() { Ok(None) } else { Err(()) }
}

fn patterns(glob: &str) -> Option<Vec<PathPattern>> {
    let mut pending = vec![glob.to_owned()];
    let mut patterns = Vec::new();
    while let Some(next) = pending.pop() {
        if let Some(split) = alternatives(&next).ok()? {
            pending.extend(split);
        } else {
            let mut pattern: PathPattern = segments(&next)?.into_iter().map(segment).collect();
            if next.ends_with('/') {
                pattern.push(Segment::Deep);
            }
            patterns.push(pattern);
        }
        if pending.len() + patterns.len() > MAX_ALTERNATIVES {
            return None;
        }
    }
    Some(patterns)
}

fn compile(globs: &[String]) -> Vec<PathPattern> {
    globs
        .iter()
        .flat_map(|glob| patterns(glob).unwrap_or_else(|| vec![vec![Segment::Deep]]))
        .collect()
}

pub struct ChangeGate {
    visual: Vec<PathPattern>,
    migrations: Vec<PathPattern>,
}

impl ChangeGate {
    pub fn new(config: &ForemanConfig, migrations: &[String]) -> Self {
        let mut visual = vec![".github/foreman.yml".to_owned()];
        visual.extend(config.visual_qa.iter().flat_map(visual_globs));
        Self {
            visual: compile(&visual),
            migrations: compile(migrations),
        }
    }

    /// Checks declared touches: a path, a directory or a glob, each with an optional `#symbol`.
    pub fn check<'a>(&self, touches: impl IntoIterator<Item = &'a str>) -> Option<GateHit> {
        self.hits(touches).worst()
    }

    /// Checks declared touches as [`Self::check`] does, but reports both gates.
    pub fn hits<'a>(&self, touches: impl IntoIterator<Item = &'a str>) -> GateHits {
        self.judge(touches.into_iter().map(|touch| {
            let path = file_of(touch);
            let mut named = patterns(path)?;
            named.push(literal(path)?);
            Some(named)
        }))
    }

    /// Checks the exact names of changed files.
    pub fn check_files<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Option<GateHit> {
        self.judge(names.into_iter().map(|name| Some(vec![literal(name)?])))
            .worst()
    }

    fn judge(&self, entries: impl Iterator<Item = Option<Vec<PathPattern>>>) -> GateHits {
        let hits = |globs: &[PathPattern], named: &[PathPattern]| {
            named
                .iter()
                .any(|name| globs.iter().any(|glob| may_name_one_file(name, glob)))
        };
        let mut found = GateHits::default();
        for entry in entries {
            if let Some(named) = entry {
                found.visual |= hits(&self.visual, &named);
                found.migration |= hits(&self.migrations, &named);
            } else {
                found.visual = true;
            }
        }
        found
    }
}

const DDL_VERBS: [&str; 3] = ["CREATE", "ALTER", "DROP"];
const DDL_TARGETS: [&str; 11] = [
    "TABLE",
    "INDEX",
    "VIEW",
    "COLUMN",
    "SCHEMA",
    "TYPE",
    "TRIGGER",
    "FUNCTION",
    "PROCEDURE",
    "SEQUENCE",
    "EXTENSION",
];
const DDL_WINDOW: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    DollarQuote(&'a str),
    Semicolon,
    Separator,
    Symbol,
    RemovedLine,
    HunkStart,
}

fn next_token(text: &str) -> (Token<'_>, usize) {
    let word_length = |text: &str| {
        text.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(text.len())
    };
    let word = word_length(text);
    if word > 0 {
        return (Token::Word(&text[..word]), word);
    }
    if let Some(rest) = text.strip_prefix('$') {
        let tag = rest
            .split(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        let is_quote = rest[tag.len()..].starts_with('$');
        if is_quote && !tag.starts_with(|c: char| c.is_ascii_digit()) {
            return (Token::DollarQuote(tag), tag.len() + 2);
        }
    }
    let symbol = text.chars().next().map_or(1, char::len_utf8);
    let token = match &text[..symbol] {
        ";" => Token::Semicolon,
        "(" | ")" | "," | "=" => Token::Separator,
        _ => Token::Symbol,
    };
    (token, symbol)
}

/// The tokens of the new text and the places of removed lines, each with whether it is a change.
fn tokens_of(patch: &str) -> Vec<(Token<'_>, bool)> {
    let mut tokens = Vec::new();
    for line in patch.lines() {
        let Some((kind, mut text)) = line.split_at_checked(1) else {
            continue;
        };
        match kind {
            "@" => tokens.push((Token::HunkStart, false)),
            "-" if !text.trim().is_empty() => tokens.push((Token::RemovedLine, true)),
            "+" | " " => loop {
                text = text.trim_start();
                if text.is_empty() {
                    break;
                }
                let (token, length) = next_token(text);
                tokens.push((token, kind == "+"));
                text = &text[length..];
            },
            _ => {}
        }
    }
    tokens
}

fn opens_ddl(tokens: &[(Token<'_>, bool)]) -> bool {
    let mut words = tokens
        .iter()
        .map(|(token, _)| *token)
        .filter(|token| !matches!(token, Token::Symbol | Token::RemovedLine))
        .map_while(|token| match token {
            Token::Word(word) => Some(word),
            _ => None,
        });
    let is_one_of = |word: &str, known: &[&str]| known.iter().any(|k| k.eq_ignore_ascii_case(word));
    match words.next() {
        Some(verb) if verb.eq_ignore_ascii_case("TRUNCATE") => words.next().is_some(),
        Some(verb) if is_one_of(verb, &DDL_VERBS) => words
            .take(DDL_WINDOW)
            .any(|word| is_one_of(word, &DDL_TARGETS)),
        _ => false,
    }
}

/// Whether a unified diff adds or removes anything inside a schema statement of the new text. A
/// statement lasts until a `;` outside a dollar-quoted body, or until its hunk ends.
pub fn changes_ddl(patch: &str) -> bool {
    let tokens = tokens_of(patch);
    let (mut inside, mut quote) = (false, None);
    for (at, &(token, changed)) in tokens.iter().enumerate() {
        inside |= matches!(token, Token::Word(_)) && opens_ddl(&tokens[at..]);
        if inside && changed {
            return true;
        }
        match token {
            Token::HunkStart => (inside, quote) = (false, None),
            Token::Semicolon if quote.is_none() => inside = false,
            Token::DollarQuote(tag) if inside => match quote {
                None => quote = Some(tag),
                Some(open) if open == tag => quote = None,
                Some(_) => {}
            },
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use foreman_contract::config::parse_config;

    fn gate() -> ChangeGate {
        let config = parse_config(
            "contract: 2\nareas: [web]\nmerge: { required_checks: [check] }\nvisual_qa:\n  scenario_dir: qa/scenarios\n  ui_paths:\n    - paths: ['web/app/**']\n      recipes: ['skills/verify-web#home']\n  shared_paths:\n    - paths: ['web/lib/theme.ts']\n      affects: ['skills/verify-web#home']\n  generated_acceptance:\n    - path: e2e/seed-display.json\n      recipes: ['skills/only-acceptance#home']\n",
        )
        .unwrap();
        ChangeGate::new(
            &config,
            &["**/migrations/**".to_owned(), "**/*.sql".to_owned()],
        )
    }

    #[test]
    fn only_backend_paths_pass_the_gate() {
        use GateHit::{Migration, Visual};
        for (entry, expected) in [
            ("engine/internal/query.go", None),
            ("web/lib/queries.ts#listApps", None),
            ("e2e/seed-display.json", Some(Visual)),
            ("web/app/page.tsx#Page", Some(Visual)),
            ("web/app/", Some(Visual)),
            ("web/**", Some(Visual)),
            ("web/lib/theme.ts", Some(Visual)),
            ("qa/scenarios/home.json", Some(Visual)),
            ("skills/verify-web/checks.json", Some(Visual)),
            (".github/foreman.yml", Some(Visual)),
            ("db/migrations/0042_index.ts", Some(Migration)),
            ("./e2e/seed-display.json", Some(Visual)),
            ("e2e//./seed-display.json", Some(Visual)),
            ("web/lib/../app/page.tsx", Some(Visual)),
            ("/web/server/listing.ts", Some(Visual)),
            (".", Some(Visual)),
            ("skills/only-acceptance", Some(Visual)),
            ("skills/only-acceptance/checks.json", Some(Visual)),
            ("web/{app,server}/*.ts", Some(Visual)),
            ("web/{app", Some(Visual)),
            ("web/a[pq]p/[id]/page.tsx", Some(Visual)),
            ("web/server/*.ts", None),
            ("web/server/{a,b}.ts", None),
            ("web/server/[id].ts", None),
            ("packages/platform/migrations/*.sql", Some(Migration)),
            ("db/**/*.sql", Some(Migration)),
            ("db/**", Some(Migration)),
        ] {
            assert_eq!(gate().check([entry]), expected, "{entry}");
        }
        assert_eq!(
            gate().check_files(["a#b/migrations/1.ts"]),
            Some(Migration),
            "a file name has no symbol"
        );
        assert_eq!(gate().check_files(["web/server/[id].ts"]), None);
        assert_eq!(gate().check(["{,}".repeat(40).as_str()]), Some(Visual));
        assert_eq!(
            gate().check(["db/migrations/1.sql", "e2e/seed-display.json"]),
            Some(Visual)
        );
    }

    #[test]
    fn a_change_inside_a_schema_statement_is_found() {
        for (patch, expected) in [
            (
                "+  await sql`create unique index concurrently a on b`",
                true,
            ),
            ("+ALTER TABLE apps ADD COLUMN x int", true),
            ("-DROP TABLE apps\n+select 1", false),
            (" CREATE TABLE apps ()", false),
            ("+const created = table.index", false),
            ("@@ -0,0 +1,2 @@\n+CREATE UNIQUE\n+INDEX x ON t(c)", true),
            ("+ALTER\n+  TABLE apps", true),
            ("+CREATE UNIQUE\n-VIEW\n+INDEX x ON t(c)", true),
            ("-DROP\n+CREATE\n INDEX x ON t(c)", true),
            ("+DROP\n@@ -9 +9 @@\n+TABLE", false),
            (
                " CREATE INDEX idx\n-ON apps (name);\n+ON apps (price);",
                true,
            ),
            (
                " CREATE INDEX idx\n ON apps (name)\n-WHERE active;\n ;",
                true,
            ),
            (" CREATE INDEX idx ON apps (name);\n-a()\n+b()", false),
            (" CREATE INDEX idx ON apps (name)\n+b()", true),
            (" CREATE INDEX idx\n@@ -9 +9 @@\n+b()", false),
            (
                " CREATE FUNCTION f() RETURNS int AS $$\n BEGIN; x;\n+ y;\n END $$;",
                true,
            ),
            (
                " CREATE FUNCTION f() RETURNS int AS $b$ x; $$ $b$;\n+const y = 1;",
                false,
            ),
            (
                " CREATE FUNCTION f() RETURNS int AS $café$\n SELECT 1;\n-SELECT 2;\n+SELECT 3;\n $café$ LANGUAGE SQL;",
                true,
            ),
            (
                " CREATE FUNCTION f() RETURNS int AS $é1$ x; $é1$;\n+const y = 1;",
                false,
            ),
            (
                "--- obsolete note\n--- second note\n CREATE INDEX idx ON apps (price);",
                false,
            ),
            ("-a()\n (\n CREATE INDEX idx ON apps (price);", false),
            (" CREATE INDEX idx\n--- note\n ON apps (price);", true),
            (" const a = 1;\n-let b = `${a}`;\n+let b = `é${a}$`;", false),
            (" TRUNCATE\n   apps\n+  CASCADE;", true),
            ("+await sql`TRUNCATE apps`;", true),
            ("+TRUNCATE\n+  TABLE apps", true),
            ("+const short = truncate(name, 20)", false),
            ("+create extension if not exists x", true),
            ("+ALTER TYPE mood ADD VALUE 'x'", true),
            ("+CREATE SCHEMA audit", true),
            ("+CREATE OR REPLACE FUNCTION f() RETURNS int", true),
            ("+CREATE TRIGGER t AFTER INSERT ON apps", true),
            (
                "+export function create() {\n+}\n+function next() {}",
                false,
            ),
        ] {
            assert_eq!(changes_ddl(patch), expected, "{patch}");
        }
    }
}
