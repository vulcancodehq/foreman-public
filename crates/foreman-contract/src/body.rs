//! Issue body parsing: ATX headings, sections, fenced blocks, task lists,
//! `## Foreman` YAML block, decision records, holds, prose dependencies,
//! scope amendments, and verification markers (contract §3, §6).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::yaml_to_json;
use crate::schema::validate_foreman_block;
use crate::sha256::sha256_hex;

/// Splits LF, CRLF and CR lines, preserving a trailing empty line.
pub fn normalize_lines(body: &str) -> Vec<String> {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    normalized.split('\n').map(str::to_owned).collect()
}

/// Classification of a line relative to a fenced code block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceLine {
    Outside,
    Open,
    Inside,
    Close,
}

/// Indentation rule for fenced code blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceIndent {
    Any,
    CommonMark,
}

/// Stateful line-by-line fenced code block scanner.
#[derive(Debug, Clone)]
pub struct FenceScanner {
    indent: FenceIndent,
    fence: Option<String>,
}

impl FenceScanner {
    pub fn new(indent: FenceIndent) -> Self {
        Self {
            indent,
            fence: None,
        }
    }

    pub fn in_fence(&self) -> bool {
        self.fence.is_some()
    }

    pub fn scan(&mut self, line: &str) -> FenceLine {
        let opening = match self.indent {
            FenceIndent::Any => static_regex!(r"^\s*(`{3,}|~{3,})"),
            FenceIndent::CommonMark => static_regex!(r"^ {0,3}(`{3,}|~{3,})"),
        };
        let caps = opening.captures(line);
        let run = caps.as_ref().and_then(|c| c.get(1)).map(|m| m.as_str());
        let Some(current) = self.fence.as_deref() else {
            let Some(r) = run else {
                return FenceLine::Outside;
            };
            if self.indent == FenceIndent::CommonMark
                && r.starts_with('`')
                && let Some(full) = caps.as_ref().and_then(|c| c.get(0))
                && line[full.end()..].contains('`')
            {
                return FenceLine::Outside;
            }
            self.fence = Some(r.to_owned());
            return FenceLine::Open;
        };

        if let Some(r) = run
            && r.as_bytes()[0] == current.as_bytes()[0]
            && r.len() >= current.len()
        {
            let closes = match self.indent {
                FenceIndent::Any => line.trim() == r,
                FenceIndent::CommonMark => {
                    static_regex!(r"^ {0,3}(`{3,}|~{3,})[ \t]*$").is_match(line)
                }
            };
            if closes {
                self.fence = None;
                return FenceLine::Close;
            }
        }
        FenceLine::Inside
    }

    /// Returns true when the line is part of a fenced block (including delimiters).
    pub fn is_fenced(&mut self, line: &str) -> bool {
        self.scan(line) != FenceLine::Outside
    }
}

/// ATX heading parsed from a Markdown body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub level: usize,
    pub text: String,
    pub line: usize,
}

/// A level-2 Markdown section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub heading: Heading,
    pub content: String,
}

fn section_end(all: &[Heading], heading: &Heading, total_lines: usize) -> usize {
    all.iter()
        .find(|next| next.line > heading.line && next.level <= heading.level)
        .map(|next| next.line)
        .unwrap_or(total_lines)
}

fn own_before_subhead(content: &str) -> &str {
    match static_regex!(r"(?m)^#{1,6}\s").find(content) {
        Some(m) => &content[..m.start()],
        None => content,
    }
}

/// Extracts all ATX headings outside fenced code blocks.
pub fn headings(body: &str) -> Vec<Heading> {
    headings_from_lines(&normalize_lines(body))
}

fn headings_from_lines(lines: &[String]) -> Vec<Heading> {
    let re = static_regex!(r"^(#{1,6})\s+(.*?)\s*#*\s*$");
    let mut result = Vec::new();
    let mut tracker = FenceScanner::new(FenceIndent::Any);
    for (line_idx, raw) in lines.iter().enumerate() {
        if tracker.is_fenced(raw) {
            continue;
        }
        if let Some(caps) = re.captures(raw) {
            let level = caps[1].len();
            let text = caps[2].trim().to_owned();
            result.push(Heading {
                level,
                text,
                line: line_idx,
            });
        }
    }
    result
}

/// True when `text` equals `name` (case-insensitive) or starts with `name` followed
/// by a non-alphanumeric ASCII character.
pub fn heading_matches(text: &str, name: &str) -> bool {
    let t = text.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    if t == n {
        return true;
    }
    if let Some(rest) = t.strip_prefix(&n) {
        return match rest.chars().next() {
            Some(c) => !c.is_ascii_alphanumeric(),
            None => true,
        };
    }
    false
}

fn section_heading<'a>(headings: &'a [Heading], name: &str) -> Option<&'a Heading> {
    headings
        .iter()
        .find(|h| h.level == 2 && heading_matches(&h.text, name))
}

/// Extracts the level-2 section named `name`, running until the next heading of level <= 2.
pub fn section(body: &str, name: &str) -> Option<Section> {
    let rows = normalize_lines(body);
    let all = headings_from_lines(&rows);
    let heading = section_heading(&all, name)?;
    let end = section_end(&all, heading, rows.len());
    let content = rows[heading.line + 1..end].join("\n");
    Some(Section {
        heading: heading.clone(),
        content,
    })
}

/// Digests the four specification sections, ignoring task completion and Foreman metadata (§6.2).
pub fn compute_spec_hash(body: &str) -> String {
    let rows = normalize_lines(body);
    let all = headings_from_lines(&rows);
    let mut framed = String::new();
    for name in ["Goal", "Done when", "Out of scope", "Choices made"] {
        let content = section_heading(&all, name)
            .map(|heading| {
                let end = section_end(&all, heading, rows.len());
                canonical_spec_section(&rows[heading.line + 1..end], name == "Done when")
            })
            .unwrap_or_default();
        let content = content.trim();
        framed.push_str(&content.len().to_string());
        framed.push(':');
        framed.push_str(content);
    }
    sha256_hex(framed.as_bytes())
}

fn canonical_spec_section(lines: &[String], normalize_tasks: bool) -> String {
    let metadata = static_regex!(r"^<!-- foreman-[a-z]+(?:-[a-z]+)*:.*-->$");
    let task = static_regex!(r"^([ \t]*)[-*+][ \t]+\[[ xX]\]([ \t]|$)");
    let mut fences = FenceScanner::new(FenceIndent::Any);
    lines
        .iter()
        .filter_map(|line| {
            let line = line.as_str();
            match (!fences.is_fenced(line), normalize_tasks) {
                (true, _) if metadata.is_match(line.trim()) => None,
                (true, true) => Some(task.replace(line, "${1}- [ ]${2}")),
                _ => Some(Cow::Borrowed(line)),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Counts Markdown task-list items (`- [ ] ...` / `- [x] ...`).
pub fn task_list_items(content: &str) -> usize {
    let re = static_regex!(r"^\s*[-*+]\s+\[[ xX]\]\s+");
    content.split('\n').filter(|l| re.is_match(l)).count()
}

/// Extracts the first ` ```yaml ` / ` ```yml ` / `~~~yaml` / `~~~yml` fenced block from `content`.
pub fn yaml_fence(content: &str) -> Option<String> {
    let open_re = static_regex!(r"^\s*(```|~~~)\s*ya?ml\b");
    let rows = normalize_lines(content);
    for (idx, line) in rows.iter().enumerate() {
        let Some(caps) = open_re.captures(line) else {
            continue;
        };
        let delim = &caps[1];
        for (end_idx, close_line) in rows.iter().enumerate().skip(idx + 1) {
            if close_line.trim() == delim {
                let mut body = rows[idx + 1..end_idx].join("\n");
                if end_idx > idx + 1 {
                    body.push('\n');
                }
                return Some(body);
            }
        }
    }
    None
}

/// Performance baseline declaration inside a lane obligation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceBaseline {
    pub value: f64,
    pub bound: String,
    pub environment: String,
    pub at: String,
    pub source: String,
}

/// Staged verification declaration on a performance obligation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PerformanceStaged {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub grant: Option<String>,
}

/// Post-merge confirmation declaration on a performance obligation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PerformanceConfirm {
    #[serde(default)]
    pub activation: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub window_days: Option<u64>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub on_fail: Option<String>,
    #[serde(default)]
    pub gates: Option<Vec<u64>>,
}

/// Performance obligation inside a `## Foreman` lane spec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceObligation {
    pub id: String,
    pub workload: String,
    pub input_class: String,
    pub purpose: String,
    #[serde(default)]
    pub supports: Option<String>,
    pub baseline: PerformanceBaseline,
    #[serde(default)]
    pub budget: Option<f64>,
    #[serde(default)]
    pub improvement: Option<f64>,
    pub environment: String,
    pub pre_arm: String,
    #[serde(default)]
    pub staged: Option<PerformanceStaged>,
    #[serde(default)]
    pub confirm: Option<PerformanceConfirm>,
}

/// Lane specification inside `## Foreman`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForemanLane {
    pub base: String,
    pub refreshed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    pub touches: Vec<String>,
    #[serde(default)]
    pub reads: Option<Vec<String>>,
    #[serde(default)]
    pub resources: Option<Vec<String>>,
    #[serde(default)]
    pub run_surface: Option<String>,
    #[serde(default)]
    pub performance: Option<Vec<PerformanceObligation>>,
}

/// Design target declaration inside `## Foreman`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignRef {
    #[serde(rename = "for")]
    pub product: u64,
}

/// Parsed and validated `## Foreman` block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForemanBlock {
    #[serde(default)]
    pub not_before: Option<String>,
    #[serde(default)]
    pub deadline: Option<String>,
    #[serde(default)]
    pub design: Option<DesignRef>,
    #[serde(default)]
    pub lane: Option<ForemanLane>,
}

/// Reason a `## Foreman` block is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsentSection {
    Missing,
    WithoutFence,
}

/// Reason a `## Foreman` block failed parsing or schema validation.
#[derive(Debug, Clone, PartialEq)]
pub enum ForemanBlockProblem {
    Yaml { message: String },
    Schema { value: Value, message: String },
}

/// Discriminated result of reading an issue's `## Foreman` block.
#[derive(Debug, Clone, PartialEq)]
pub enum ForemanBlockRead {
    Absent {
        section: AbsentSection,
    },
    Invalid {
        fence: String,
        design: Option<u64>,
        problem: ForemanBlockProblem,
    },
    Valid {
        fence: String,
        block: ForemanBlock,
    },
}

fn declared_design(value: &Value) -> Option<u64> {
    let design = value.as_object()?.get("design")?;
    let candidate = serde_json::json!({ "design": design });
    if validate_foreman_block(&candidate).is_ok() {
        design.get("for").and_then(Value::as_u64)
    } else {
        None
    }
}

/// Reads and validates an issue body's `## Foreman` block (contract §6.2).
pub fn read_foreman_block(body: &str) -> ForemanBlockRead {
    read_block(body, |_| {})
}

/// Like [`read_foreman_block`], for a draft: `lane.refreshed_at` may be absent, because applying
/// the draft sets it. An absent one reads as the Unix epoch.
pub fn read_draft_foreman_block(draft: &str) -> ForemanBlockRead {
    read_block(draft, |value| {
        if let Some(lane) = value.get_mut("lane").and_then(Value::as_object_mut) {
            lane.entry("refreshed_at")
                .or_insert_with(|| "1970-01-01T00:00:00Z".into());
        }
    })
}

fn read_block(body: &str, complete: impl FnOnce(&mut Value)) -> ForemanBlockRead {
    let Some(foreman) = section(body, "Foreman") else {
        return ForemanBlockRead::Absent {
            section: AbsentSection::Missing,
        };
    };
    let Some(fence) = yaml_fence(&foreman.content) else {
        return ForemanBlockRead::Absent {
            section: AbsentSection::WithoutFence,
        };
    };
    let raw: serde_yaml_ng::Value = match serde_yaml_ng::from_str(&fence) {
        Ok(v) => v,
        Err(err) => {
            let full = err.to_string();
            let first_line = full.lines().next().unwrap_or("invalid YAML").to_owned();
            return ForemanBlockRead::Invalid {
                fence,
                design: None,
                problem: ForemanBlockProblem::Yaml {
                    message: first_line,
                },
            };
        }
    };
    let mut value = match yaml_to_json(raw) {
        Ok(v) => v,
        Err(message) => {
            return ForemanBlockRead::Invalid {
                fence,
                design: None,
                problem: ForemanBlockProblem::Yaml { message },
            };
        }
    };
    complete(&mut value);
    match validate_foreman_block(&value) {
        Ok(()) => match serde_json::from_value::<ForemanBlock>(value.clone()) {
            Ok(block) => ForemanBlockRead::Valid { fence, block },
            Err(err) => ForemanBlockRead::Invalid {
                fence,
                design: declared_design(&value),
                problem: ForemanBlockProblem::Schema {
                    value,
                    message: err.to_string(),
                },
            },
        },
        Err(message) => ForemanBlockRead::Invalid {
            fence,
            design: declared_design(&value),
            problem: ForemanBlockProblem::Schema { value, message },
        },
    }
}

/// Returns the validated `## Foreman` block, or `None` if absent/invalid.
pub fn valid_foreman_block(body: &str) -> Option<ForemanBlock> {
    match read_foreman_block(body) {
        ForemanBlockRead::Valid { block, .. } => Some(block),
        _ => None,
    }
}

pub use foreman_protocol::QuestionOwner as DecisionOwner;

/// Resolution state of a decision question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionState {
    Open,
    Resolved,
    Ambiguous,
}

/// Parsed `Decision needed` question heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionQuestion {
    pub id: Option<String>,
    pub owner: Option<DecisionOwner>,
    pub parked_class: Option<String>,
    pub source: Option<String>,
    pub heading: String,
    pub state: QuestionState,
    pub missing: String,
}

/// Parsed `Decision` answer heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionAnswer {
    pub id: String,
    pub who: String,
    pub action_class: Option<String>,
    pub source: Option<String>,
    pub heading: String,
    pub answers: Vec<String>,
    pub supersedes: Vec<String>,
}

/// Problem kind emitted by `parse_decisions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionProblemRule {
    DecisionIdDuplicate,
    DecisionLinkInvalid,
    DecisionOwnerMismatch,
    DecisionUnidentified,
}

/// Individual problem in a decision record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionProblem {
    pub rule: DecisionProblemRule,
    pub message: String,
}

/// Full parsed decision record for an issue body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRecord {
    pub questions: Vec<DecisionQuestion>,
    pub answers: Vec<DecisionAnswer>,
    pub problems: Vec<DecisionProblem>,
    pub malformed: Vec<String>,
}

fn decision_form_re() -> &'static Regex {
    static_regex!(r"(?i)^decision, \d{4}-\d{2}-\d{2} \([^)]+\)(?:: \S.*)?$")
}

fn is_decision_needed_heading(text: &str) -> bool {
    static_regex!(r"(?i)^decision needed\b").is_match(text)
}

fn is_decision_heading(text: &str) -> bool {
    static_regex!(r"(?i)^decision\b").is_match(text)
        && !static_regex!(r"(?i)^decision\s+needed\b").is_match(text)
}

fn decision_answer_captures(heading: &Heading) -> Option<Captures<'_>> {
    let answer_form = static_regex!(
        r"(?i)^decision, \d{4}-\d{2}-\d{2} \(([^;()]+); (D[1-9]\d*)(?:; answers (Q[1-9]\d*(?:, Q[1-9]\d*)*))?(?:; supersedes (D[1-9]\d*(?:, D[1-9]\d*)*))?(?:; source: ([^\s;)#]+#D-\d+))?\)(?:: \S.*)?$"
    );
    if matches!(heading.level, 2 | 3) {
        answer_form
            .captures(&heading.text)
            .filter(|caps| !caps[1].trim().is_empty())
    } else {
        None
    }
}

fn authorized(question: &DecisionQuestion, answer: &DecisionAnswer) -> bool {
    let owner = question.owner;
    let who = answer.who.as_str();
    owner == Some(DecisionOwner::Investigation)
        || who == "founder"
        || (owner == Some(DecisionOwner::Founder)
            && who == "coordinator"
            && question.parked_class.is_some()
            && question.parked_class == answer.action_class)
        || (owner == Some(DecisionOwner::Coordinator) && (who == "coordinator" || who == "foreman"))
}

fn reaches<'a>(by_id: &HashMap<&str, &'a DecisionAnswer>, from: &'a str, target: &str) -> bool {
    let mut pending = vec![from];
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == target {
            return true;
        }
        if seen.insert(id)
            && let Some(answer) = by_id.get(id)
        {
            pending.extend(answer.supersedes.iter().map(String::as_str));
        }
    }
    false
}

/// Parses all decision questions, answers, links, and malformations in `body`.
pub fn parse_decisions(body: &str) -> DecisionRecord {
    decision_history(body).0
}

fn decision_history(body: &str) -> (DecisionRecord, HashSet<String>) {
    let all = headings(body);
    let rows = normalize_lines(body);
    let mut record = DecisionRecord {
        questions: Vec::new(),
        answers: Vec::new(),
        problems: Vec::new(),
        malformed: Vec::new(),
    };
    for heading in &all {
        let end = section_end(&all, heading, rows.len());
        let content = outside_fences(&rows[heading.line + 1..end].join("\n"));
        if is_decision_needed_heading(&heading.text) {
            let (question, malformed) = read_question(heading, &all, &content);
            if malformed {
                record.malformed.push(heading.text.clone());
            }
            if question.state == QuestionState::Ambiguous {
                record.problems.push(DecisionProblem {
                    rule: DecisionProblemRule::DecisionUnidentified,
                    message: format!(
                        "{}: migration: link the later Decision to this question",
                        heading.text
                    ),
                });
            }
            record.questions.push(question);
        } else if is_decision_heading(&heading.text) {
            if let Some(caps) = decision_answer_captures(heading) {
                record.answers.push(read_answer(heading, caps, &content));
            } else if malformed_answer(&heading.text) {
                record.malformed.push(heading.text.clone());
            }
        }
    }

    let duplicates = duplicate_decision_ids(&record.questions, &record.answers);
    record
        .problems
        .extend(duplicates.iter().map(|id| DecisionProblem {
            rule: DecisionProblemRule::DecisionIdDuplicate,
            message: format!("duplicate identity {id}"),
        }));
    let duplicates = duplicates.into_iter().collect();
    let live_ids = live_decision_ids(
        &record.answers,
        &record.questions,
        &duplicates,
        &mut record.problems,
    );
    resolve_questions(
        &mut record.questions,
        &record.answers,
        &duplicates,
        &live_ids,
        &mut record.problems,
    );
    (record, live_ids)
}

fn read_question(heading: &Heading, all: &[Heading], content: &str) -> (DecisionQuestion, bool) {
    let question_form = static_regex!(
        r"(?i)^decision needed, \d{4}-\d{2}-\d{2} \((Q[1-9]\d*); (founder|coordinator|investigation)(?:; source: ([^\s;)#]+#Q-\d+))?\)$"
    );
    let legacy_form = static_regex!(r"(?i)^decision needed, \d{4}-\d{2}-\d{2}$");
    let parked_re = static_regex!(r"(?m)^<!-- foreman-parked: ([a-z][a-z-]*) -->$");
    let caps = if matches!(heading.level, 2 | 3) {
        question_form.captures(&heading.text)
    } else {
        None
    };
    let id = caps.as_ref().map(|c| c[1].to_ascii_uppercase());
    let owner = caps
        .as_ref()
        .map(|c| match c[2].to_ascii_lowercase().as_str() {
            "coordinator" => DecisionOwner::Coordinator,
            "investigation" => DecisionOwner::Investigation,
            _ => DecisionOwner::Founder,
        });
    let source = caps
        .as_ref()
        .and_then(|c| c.get(3))
        .map(|m| m.as_str().to_owned());
    let ambiguous = caps.is_none()
        && all
            .iter()
            .any(|later| later.line > heading.line && is_decision_heading(&later.text));
    let malformed = caps.is_none() && !legacy_form.is_match(&heading.text);
    let parked_class = parked_re.captures(content).map(|c| c[1].to_owned());
    let missing = if ambiguous {
        "migration: link the later Decision to this question"
    } else {
        match owner {
            Some(DecisionOwner::Coordinator) => "coordinator ruling",
            Some(DecisionOwner::Investigation) => "investigation result",
            _ => "founder answer",
        }
    };
    (
        DecisionQuestion {
            id,
            owner,
            parked_class,
            source,
            heading: heading.text.clone(),
            state: if ambiguous {
                QuestionState::Ambiguous
            } else {
                QuestionState::Open
            },
            missing: missing.to_owned(),
        },
        malformed,
    )
}

fn read_answer(heading: &Heading, caps: Captures<'_>, content: &str) -> DecisionAnswer {
    let authority_re = static_regex!(
        r"(?m)^Authority: grant [a-z0-9]+(?:-[a-z0-9]+)* revision [1-9]\d*, action ([a-z][a-z-]*), decision [a-f0-9]{64}$"
    );
    let ids = |index| {
        caps.get(index)
            .map(|m| {
                m.as_str()
                    .split(", ")
                    .map(str::to_ascii_uppercase)
                    .collect()
            })
            .unwrap_or_default()
    };
    DecisionAnswer {
        id: caps[2].to_ascii_uppercase(),
        who: caps[1].trim().to_ascii_lowercase(),
        action_class: authority_re.captures(content).map(|c| c[1].to_owned()),
        source: caps.get(5).map(|m| m.as_str().to_owned()),
        heading: heading.text.clone(),
        answers: ids(3),
        supersedes: ids(4),
    }
}

fn malformed_answer(heading: &str) -> bool {
    let paren_content = static_regex!(r"(?i)^decision, \d{4}-\d{2}-\d{2} \(([^)]*)\)");
    let malformed_semi =
        static_regex!(r"(?i);\s*(?:D[0-9-]|D(?:;|$)|answers\b|supersedes\b|source:)");
    let inside = paren_content
        .captures(heading)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    !decision_form_re().is_match(heading) || malformed_semi.is_match(inside)
}

fn duplicate_decision_ids(
    questions: &[DecisionQuestion],
    answers: &[DecisionAnswer],
) -> Vec<String> {
    let mut count = BTreeMap::<_, usize>::new();
    let question_ids = questions.iter().flat_map(|q| q.id.iter().chain(&q.source));
    let answer_ids = answers
        .iter()
        .flat_map(|a| std::iter::once(&a.id).chain(&a.source));
    for id in question_ids.chain(answer_ids) {
        *count.entry(id).or_default() += 1;
    }
    count
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(id, _)| id.clone())
        .collect()
}

fn live_decision_ids(
    answers: &[DecisionAnswer],
    questions: &[DecisionQuestion],
    duplicates: &HashSet<String>,
    problems: &mut Vec<DecisionProblem>,
) -> HashSet<String> {
    let by_id: HashMap<_, _> = answers.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut invalid: HashSet<String> = HashSet::new();

    for answer in answers {
        for qid in &answer.answers {
            if !questions
                .iter()
                .any(|q| q.id.as_deref() == Some(qid.as_str()))
            {
                invalid.insert(answer.id.clone());
                problems.push(DecisionProblem {
                    rule: DecisionProblemRule::DecisionLinkInvalid,
                    message: format!("{}: answers unknown {qid}", answer.id),
                });
            }
        }
        for sid in &answer.supersedes {
            if !by_id.contains_key(sid.as_str()) {
                invalid.insert(answer.id.clone());
                problems.push(DecisionProblem {
                    rule: DecisionProblemRule::DecisionLinkInvalid,
                    message: format!("{}: supersedes unknown {sid}", answer.id),
                });
            } else if reaches(&by_id, sid, &answer.id) {
                invalid.insert(answer.id.clone());
                problems.push(DecisionProblem {
                    rule: DecisionProblemRule::DecisionLinkInvalid,
                    message: format!("{}: supersession cycle through {sid}", answer.id),
                });
            }
        }
    }

    let valid = || {
        answers
            .iter()
            .filter(|a| !invalid.contains(&a.id) && !duplicates.contains(&a.id))
    };
    let superseded: HashSet<_> = valid()
        .flat_map(|a| a.supersedes.iter().map(String::as_str))
        .collect();
    valid()
        .filter(|a| !superseded.contains(a.id.as_str()))
        .map(|a| a.id.clone())
        .collect()
}

fn resolve_questions(
    questions: &mut [DecisionQuestion],
    answers: &[DecisionAnswer],
    duplicates: &HashSet<String>,
    live_ids: &HashSet<String>,
    problems: &mut Vec<DecisionProblem>,
) {
    for question in questions {
        let Some(ref qid) = question.id else {
            continue;
        };
        let Some(owner) = question.owner else {
            continue;
        };
        let linked: Vec<&DecisionAnswer> = answers
            .iter()
            .filter(|a| a.answers.iter().any(|x| x == qid))
            .collect();
        for answer in &linked {
            if !authorized(question, answer) {
                let msg = format!(
                    "{qid}: {} ({}) lacks {} authority",
                    answer.id,
                    answer.who,
                    owner.as_str()
                );
                problems.push(DecisionProblem {
                    rule: DecisionProblemRule::DecisionOwnerMismatch,
                    message: msg.clone(),
                });
                question.missing.push_str("; ");
                question.missing.push_str(&msg);
            }
        }
        if duplicates.contains(qid) {
            question
                .missing
                .push_str(&format!("; duplicate identity {qid}"));
        } else if linked
            .iter()
            .any(|a| authorized(question, a) && live_ids.contains(&a.id))
        {
            question.state = QuestionState::Resolved;
            question.missing.clear();
        }
    }
}

/// Finds all `#N` issue references in `text` not immediately preceded by an alphanumeric,
/// underscore, or `/` character.
pub fn issue_hash_references(text: &str) -> Vec<u64> {
    let re = static_regex!(r"#(\d+)\b");
    let mut found = Vec::new();
    for caps in re.captures_iter(text) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        let preceded_by_word_or_slash = text[..m.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/');
        if !preceded_by_word_or_slash && let Ok(n) = caps[1].parse::<u64>() {
            found.push(n);
        }
    }
    found
}

/// Extracts issue numbers named as prose dependencies (`depends on #N`, `blocked by #N`,
/// and `#N` in the own text of a `## Depends on` section).
pub fn prose_dependencies(body: &str) -> Vec<u64> {
    let inline_re =
        static_regex!(r"(?i)\b(?:depends on|blocked by)\s+((?:#\d+(?:\s*(?:,|and|&)\s*)?)+)");
    let num_re = static_regex!(r"#(\d+)");

    let mut found = HashSet::new();
    for caps in inline_re.captures_iter(body) {
        for num_cap in num_re.captures_iter(&caps[1]) {
            if let Ok(n) = num_cap[1].parse::<u64>() {
                found.insert(n);
            }
        }
    }
    if let Some(depends_on) = section(body, "Depends on") {
        for n in issue_hash_references(own_before_subhead(&depends_on.content)) {
            found.insert(n);
        }
    }
    let mut out: Vec<u64> = found.into_iter().collect();
    out.sort_unstable();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmendmentUnitKind {
    Decision,
    Choice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmendmentScope {
    All,
    /// A one-based Done-when item with the parent Choices bullet's receipt.
    CoverageRow {
        number: usize,
        receipt: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmendmentUnit {
    kind: AmendmentUnitKind,
    pub heading: Option<String>,
    pub id: Option<String>,
    pub text: String,
    scope: AmendmentScope,
}

impl AmendmentUnit {
    pub fn kind(&self) -> AmendmentUnitKind {
        self.kind
    }

    pub fn scope(&self) -> &AmendmentScope {
        &self.scope
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Amendment {
    pub item: String,
    pub unit: AmendmentUnit,
    pub receipt: Option<String>,
}

/// Collapses whitespace and lowercases text for scope-amendment comparisons.
pub fn normalized_ws_lower(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Blanks fenced code blocks and their delimiters, preserving normalized line indices.
pub fn outside_fences(body: &str) -> String {
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    normalize_lines(body)
        .into_iter()
        .map(|line| {
            if fenced.is_fenced(&line) {
                String::new()
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Anchor line that the configured `observations_issue` must carry to be exempt from backlog work.
pub const OBSERVATIONS_ISSUE_MARKER: &str = "<!-- foreman: observations issue -->";

/// Returns whether `body` has a line outside fenced code that is exactly
/// [`OBSERVATIONS_ISSUE_MARKER`].
pub fn has_observations_issue_marker(body: &str) -> bool {
    has_marker_line(body, OBSERVATIONS_ISSUE_MARKER)
}

/// Returns whether `body` has a line outside fenced code that is exactly `marker`.
pub fn has_marker_line(body: &str, marker: &str) -> bool {
    let mut fences = FenceScanner::new(FenceIndent::CommonMark);
    normalize_lines(body)
        .iter()
        .any(|line| !fences.is_fenced(line) && line == marker)
}

/// Renders the marker of the one issue filed for the failure of the check `check_id`.
pub fn check_dedup_marker(check_id: &str) -> String {
    format!("<!-- foreman-check-dedup:{check_id} -->")
}

/// Renders the marker of a Bug that reports the failure `failure_key`.
pub fn check_failure_key_marker(failure_key: &str) -> String {
    format!("<!-- foreman-check-failure-key:{failure_key} -->")
}

/// Returns the sorted, unique repository-relative `docs/rfcs/**/*.md` paths cited outside
/// fenced code. A leading `./`, `#fragment` and `?query` are dropped; URLs, paths under
/// another root, traversal and globs are ignored.
pub fn extract_rfc_paths(body: &str) -> Vec<String> {
    let citation = static_regex!(
        r#"(?:^|[\s(\[<"'`|])(\*{1,3}|_{1,3})?(?:\./)?(docs/rfcs/[^\s()\]<>"'`|,;:#?]+)"#
    );
    let mut paths = BTreeSet::new();
    for line in lines_outside_nested_fences(body) {
        for caps in citation.captures_iter(&line) {
            let emphasis = caps.get(1).and_then(|m| m.as_str().chars().next());
            let path = caps[2].trim_end_matches(|c| matches!(c, '.' | '!') || Some(c) == emphasis);
            if is_rfc_path(path) {
                paths.insert(path.to_owned());
            }
        }
    }
    paths.into_iter().collect()
}

enum MarkdownContainer {
    Quote,
    Indent(usize),
}

impl MarkdownContainer {
    fn strip<'a>(&self, line: &'a str) -> Option<&'a str> {
        match self {
            Self::Quote => strip_quote_marker(line),
            Self::Indent(_) if line.trim().is_empty() => Some(""),
            Self::Indent(width) => (leading_spaces(line) >= *width).then(|| &line[*width..]),
        }
    }

    fn open(line: &str) -> Option<(Self, &str)> {
        if let Some(rest) = strip_quote_marker(line) {
            return Some((Self::Quote, rest));
        }
        let marker = static_regex!(r"^ *(?:[-*+]|[0-9]{1,9}[.)])(?: |$)").find(line)?;
        let rest = &line[marker.end()..];
        let padding = match leading_spaces(rest) {
            spaces @ 0..=3 => spaces,
            _ => 0,
        };
        Some((Self::Indent(marker.end() + padding), &rest[padding..]))
    }
}

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn strip_quote_marker(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(' ').strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn expand_tabs(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut column = 0;
    for c in line.chars() {
        let width = if c == '\t' { 4 - column % 4 } else { 1 };
        if c == '\t' {
            out.extend(std::iter::repeat_n(' ', width));
        } else {
            out.push(c);
        }
        column += width;
    }
    out
}

fn lines_outside_nested_fences(body: &str) -> Vec<String> {
    let mut containers: Vec<MarkdownContainer> = Vec::new();
    let mut fence = FenceScanner::new(FenceIndent::CommonMark);
    let mut outside = Vec::new();
    for line in normalize_lines(body) {
        let line = expand_tabs(&line);
        let mut rest = line.as_str();
        let mut continued = 0;
        while let Some(inner) = containers.get(continued).and_then(|c| c.strip(rest)) {
            rest = inner;
            continued += 1;
        }
        if continued < containers.len() {
            containers.truncate(continued);
            fence = FenceScanner::new(FenceIndent::CommonMark);
        }
        if fence.in_fence() {
            fence.scan(rest);
            continue;
        }
        while let Some((container, inner)) = MarkdownContainer::open(rest) {
            containers.push(container);
            rest = inner;
        }
        match fence.scan(rest.trim_start_matches(' ')) {
            FenceLine::Outside => outside.push(rest.to_owned()),
            _ if leading_spaces(rest) > 3 => {
                containers.push(MarkdownContainer::Indent(leading_spaces(rest)));
            }
            _ => {}
        }
    }
    outside
}

fn is_rfc_path(path: &str) -> bool {
    path.strip_prefix("docs/rfcs/")
        .and_then(|relative| relative.strip_suffix(".md"))
        .is_some_and(|stem| {
            stem.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
        })
}

fn first_non_ws_index(line: &str) -> Option<usize> {
    line.char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, _)| i)
}

fn continues_list(line: &str, blank: bool, indent: usize) -> bool {
    let Some(pos) = first_non_ws_index(line) else {
        return false;
    };
    !blank || pos > indent
}

/// Splits a list at the indentation of its first marker and keeps continuation lines.
pub fn list_items(text: &str) -> Vec<String> {
    let marker_re = static_regex!(r"^[ \t]*(?:[-*+]|\d+[.)])\s+.+$");
    let mut result: Vec<String> = Vec::new();
    let mut current: Option<Vec<String>> = None;
    let mut indent: Option<usize> = None;
    let mut blank = false;
    for line in text.split('\n') {
        let is_marker = marker_re.is_match(line);
        let line_indent = first_non_ws_index(line);
        if is_marker && indent.is_none() {
            indent = line_indent;
        }
        if is_marker && line_indent == indent {
            current = Some(vec![line.to_owned()]);
            result.push(line.to_owned());
        } else if let Some(ref mut cur) = current
            && let Some(ind) = indent
            && continues_list(line, blank, ind)
        {
            cur.push(line.to_owned());
            if let Some(last) = result.last_mut() {
                *last = cur.join("\n");
            }
        } else if !line.trim().is_empty() {
            current = None;
        }
        blank = line.trim().is_empty();
    }
    result
}

/// Returns the own `## Done when` items, ignoring fences and normalizing checkbox state.
pub fn done_when_items(body: &str) -> Vec<String> {
    let lead_marker = static_regex!(r"^[ \t]*(?:[-*+]|\d+[.)])\s+");
    let lead_check = static_regex!(r"^\[[ xX]\]\s+");
    let nested_check = static_regex!(r"(?m)^([ \t]*(?:[-*+]|\d+[.)])\s+)\[[ xX]\]");

    let clean = outside_fences(body);
    let content = section(&clean, "Done when")
        .map(|s| s.content)
        .unwrap_or_default();

    list_items(own_before_subhead(&content))
        .into_iter()
        .map(|text| {
            let s = lead_marker.replace(&text, "");
            let s = lead_check.replace(&s, "");
            let s = nested_check.replace_all(&s, "${1}[ ]");
            s.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .collect()
}

/// Finds a syntactically valid scope-amendment grant receipt, including inherited receipts.
pub fn find_scope_receipt(unit: &AmendmentUnit) -> Option<String> {
    if let AmendmentScope::CoverageRow { ref receipt, .. } = unit.scope {
        return receipt.clone();
    }
    const PAT: &str = r"Authority: grant [a-z0-9]+(?:-[a-z0-9]+)* revision [1-9]\d*, action scope-amendment, decision [a-f0-9]{64}";
    match unit.kind {
        AmendmentUnitKind::Choice => {
            for m in static_regex!(PAT).find_iter(&unit.text) {
                let next_is_hex = unit.text[m.end()..]
                    .chars()
                    .next()
                    .is_some_and(|c| matches!(c, 'a'..='f' | '0'..='9'));
                if !next_is_hex {
                    return Some(m.as_str().to_owned());
                }
            }
            None
        }
        AmendmentUnitKind::Decision => static_regex!(concat!(
            r"(?m)^",
            r"Authority: grant [a-z0-9]+(?:-[a-z0-9]+)* revision [1-9]\d*, action scope-amendment, decision [a-f0-9]{64}",
            "$"
        ))
        .find(&unit.text)
        .map(|m| m.as_str().to_owned()),
    }
}

fn choice_units(text: String) -> Vec<AmendmentUnit> {
    let cov_hdr = static_regex!(r"^[ \t]*(?:[-*+]|\d+[.)])[ \t]+Done-when coverage:[ \t]*$");
    let auth_line = static_regex!(r"^\s*Authority:");
    let item_line = static_regex!(r"^\s+[-*+][ \t]+Item (\d+):[ \t]*(.*)$");

    let unit = AmendmentUnit {
        kind: AmendmentUnitKind::Choice,
        heading: None,
        id: None,
        text: text.clone(),
        scope: AmendmentScope::All,
    };
    let first_line = text.split('\n').next().unwrap_or("");
    if !cov_hdr.is_match(first_line) {
        return vec![unit];
    }
    let parent_receipt = find_scope_receipt(&unit);
    let mut result = Vec::new();
    let mut current: Option<(usize, Vec<String>)> = None;

    for line in text.split('\n').skip(1) {
        if auth_line.is_match(line) {
            continue;
        }
        if let Some(caps) = item_line.captures(line) {
            if let Some((number, lines)) = current.take() {
                result.push(AmendmentUnit {
                    kind: AmendmentUnitKind::Choice,
                    heading: None,
                    id: None,
                    text: lines.join("\n").trim().to_owned(),
                    scope: AmendmentScope::CoverageRow {
                        number,
                        receipt: parent_receipt.clone(),
                    },
                });
            }
            if let Ok(num) = caps[1].parse::<usize>() {
                current = Some((num, vec![line.to_owned()]));
            }
        } else if let Some((_, ref mut lines)) = current {
            lines.push(line.to_owned());
        }
    }
    if let Some((number, lines)) = current {
        result.push(AmendmentUnit {
            kind: AmendmentUnitKind::Choice,
            heading: None,
            id: None,
            text: lines.join("\n").trim().to_owned(),
            scope: AmendmentScope::CoverageRow {
                number,
                receipt: parent_receipt,
            },
        });
    }
    result
}

/// Extracts candidate Decision and Choices units with fenced examples removed.
pub fn amendment_units(body: &str) -> Vec<AmendmentUnit> {
    let dec_span = decision_form_re();
    let heading_split = static_regex!(r"(?m)^#{1,6}\s+.*$");

    let clean = outside_fences(body);
    let all = headings(&clean);
    let rows: Vec<&str> = clean.split('\n').collect();

    let spans: Vec<(&Heading, usize)> = all
        .iter()
        .filter(|h| dec_span.is_match(&h.text) || is_decision_needed_heading(&h.text))
        .map(|h| (h, section_end(&all, h, rows.len())))
        .collect();

    let mut out = Vec::new();
    for (h, end) in &spans {
        if is_decision_needed_heading(&h.text) {
            continue;
        }
        let id = decision_answer_captures(h).map(|caps| caps[2].to_ascii_uppercase());
        out.push(AmendmentUnit {
            kind: AmendmentUnitKind::Decision,
            heading: Some(h.text.clone()),
            id,
            text: rows[h.line..*end].join("\n").trim().to_owned(),
            scope: AmendmentScope::All,
        });
    }

    if let Some(heading) = all
        .iter()
        .find(|h| h.level == 2 && heading_matches(&h.text, "Choices made"))
    {
        let end = section_end(&all, heading, rows.len());
        let choice_text = (heading.line + 1..end)
            .map(|index| {
                if spans.iter().any(|(h, end)| (h.line..*end).contains(&index)) {
                    ""
                } else {
                    rows[index]
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        for chunk in heading_split.split(&choice_text) {
            for item in list_items(chunk) {
                out.extend(choice_units(item));
            }
        }
    }

    out
}

/// Matches a quote of at least four words against the item, ignoring case and whitespace.
pub fn has_matching_quote(item: &str, text: &str) -> bool {
    let openings: Vec<(usize, char)> = text
        .char_indices()
        .filter(|&(_, c)| c == '"' || c == '\u{201c}')
        .collect();
    let closings: Vec<(usize, char)> = text
        .char_indices()
        .filter(|&(_, c)| c == '"' || c == '\u{201d}')
        .collect();
    let requirement = normalized_ws_lower(item);
    for &(open_idx, open_ch) in &openings {
        let content_start = open_idx + open_ch.len_utf8();
        for &(close_idx, _) in &closings {
            if close_idx <= open_idx {
                continue;
            }
            let quote = normalized_ws_lower(&text[content_start..close_idx]);
            if quote.split(' ').count() >= 4 && requirement.contains(&quote) {
                return true;
            }
        }
    }
    false
}

/// Matches the scope-amendment vocabulary used to select units for quote matching.
pub fn has_amendment_language(text: &str) -> bool {
    static_regex!(
        r"(?i)clarif|defer|narrow|subtract|partial|partly|out of this lane|out of scope|outside this issue|no longer|instead of"
    )
    .is_match(text)
}

/// Detects `## Done when` scope amendments declared in decisions or `## Choices made`.
pub fn amendments(body: &str) -> Vec<Amendment> {
    let current_items = done_when_items(body);
    matching_amendments(&current_items, &current_items, &amendment_units(body))
}

/// Matches candidate units against the requirements they amend.
/// Coverage rows are numbered against the body containing the candidate units.
pub fn matching_amendments(
    current_items: &[String],
    numbered_items: &[String],
    candidates: &[AmendmentUnit],
) -> Vec<Amendment> {
    let mut out = Vec::new();

    for unit in candidates {
        if !has_amendment_language(&unit.text) {
            continue;
        }
        let scoped: Vec<&String> = match unit.scope {
            AmendmentScope::CoverageRow { number, .. } => {
                let target = number
                    .checked_sub(1)
                    .and_then(|idx| numbered_items.get(idx))
                    .map(|s| normalized_ws_lower(s))
                    .unwrap_or_default();
                current_items
                    .iter()
                    .filter(|item| normalized_ws_lower(item) == target)
                    .collect()
            }
            AmendmentScope::All => current_items.iter().collect(),
        };
        let receipt = find_scope_receipt(unit);
        for item in scoped {
            if has_matching_quote(item, &unit.text) {
                out.push(Amendment {
                    item: item.clone(),
                    unit: unit.clone(),
                    receipt: receipt.clone(),
                });
            }
        }
    }
    out
}

/// Checks whether a decision's identity and links are valid and it remains in force.
pub fn is_live_decision(body: &str, id: &str) -> bool {
    decision_history(body).1.contains(id)
}

/// Returns whether a detected scope amendment carries valid authority evidence.
pub fn has_amendment_evidence(amendment: &Amendment) -> bool {
    if amendment.receipt.is_some() {
        return true;
    }
    if amendment.unit.kind != AmendmentUnitKind::Decision {
        return false;
    }
    static_regex!(r"(?i)^Decision, \d{4}-\d{2}-\d{2} \(founder(?:;|\))")
        .is_match(amendment.unit.heading.as_deref().unwrap_or(""))
        && static_regex!(r"(?m)^Authority: founder in session$").is_match(&amendment.unit.text)
}

/// A coordinator `hold until #N` decision parsed from an issue body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub until: u64,
    pub date: String,
    pub id: Option<String>,
    pub reason: Option<String>,
}

/// Parses active (non-superseded) coordinator hold decisions from an issue body.
pub fn parse_holds(body: &str) -> Vec<Hold> {
    let legacy_re = static_regex!(
        r"(?i)^Decision, (\d{4}-\d{2}-\d{2}) \(coordinator\): hold until #([1-9]\d*)\b"
    );
    let hold_re =
        static_regex!(r"(?i)^Decision, (\d{4}-\d{2}-\d{2}) \([^)]+\): hold until #([1-9]\d*)\b");
    let reason_re = static_regex!(r"(?i)^Reason: ");

    let record = parse_decisions(body);
    let superseded: HashSet<&str> = record
        .answers
        .iter()
        .flat_map(|a| a.supersedes.iter().map(String::as_str))
        .collect();
    let all = headings(body);
    let rows = normalize_lines(body);

    let mut holds = Vec::new();
    for h in &all {
        if h.level != 2 && h.level != 3 {
            continue;
        }
        let answer = record.answers.iter().find(|a| a.heading == h.text);
        let is_legacy = legacy_re.is_match(&h.text);
        if !is_legacy {
            let Some(ans) = answer else {
                continue;
            };
            if ans.who != "coordinator" || superseded.contains(ans.id.as_str()) {
                continue;
            }
        }
        let Some(caps) = hold_re.captures(&h.text) else {
            continue;
        };
        let Ok(until) = caps[2].parse::<u64>() else {
            continue;
        };
        let end = section_end(&all, h, rows.len());
        let reason = if is_legacy {
            None
        } else {
            rows[h.line + 1..end]
                .iter()
                .find(|line| reason_re.is_match(line))
                .map(|line| line[8..].to_owned())
        };
        holds.push(Hold {
            until,
            date: caps[1].to_owned(),
            id: answer.map(|a| a.id.clone()),
            reason,
        });
    }
    holds
}

/// Parsed `<!-- foreman-verification: issue=N pr=M -->` marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerificationMarker {
    pub source: u64,
    pub pr: u64,
}

/// Returns the single verification marker in `body`, or `None` if absent or repeated.
pub fn verification_marker(body: &str) -> Option<VerificationMarker> {
    let re =
        static_regex!(r"(?m)^<!-- foreman-verification: issue=([1-9]\d*) pr=([1-9]\d*) -->\r?$");
    let mut matches = re.captures_iter(body);
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let source = first[1].parse::<u64>().ok()?;
    let pr = first[2].parse::<u64>().ok()?;
    Some(VerificationMarker { source, pr })
}

/// Renders the marker that ties a closure remediation issue to its reviewed `carrier`.
pub fn closure_remediation_marker(carrier: u64) -> String {
    format!("<!-- foreman-closure-remediation: carrier=#{carrier} -->")
}

/// Returns the carrier named by the closure remediation marker outside fenced code, or `None`
/// if the marker is absent or names different carriers.
pub fn closure_remediation_carrier(body: &str) -> Option<u64> {
    let re = static_regex!(
        r"(?m)^ {0,3}<!--\s*foreman-closure-remediation:\s*carrier=#([1-9]\d*)\s*-->[ \t]*$"
    );
    let prose = outside_fences(body);
    let mut carriers = re
        .captures_iter(&prose)
        .map(|marker| marker[1].parse::<u64>().ok());
    let first = carriers.next()??;
    carriers.all(|next| next == Some(first)).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::{
        FenceIndent, FenceLine, FenceScanner, amendments, check_dedup_marker,
        check_failure_key_marker, closure_remediation_carrier, closure_remediation_marker,
        compute_spec_hash, extract_rfc_paths, has_marker_line, is_live_decision,
    };

    const SPEC_BODY: &str = "\
## Goal
Support widgets.

## Done when
- [ ] Widget renders.

## Out of scope
Themes.

## Choices made
Use the existing API.
";

    #[test]
    fn amendments_bind_decision_identity_to_the_actual_heading() {
        let body = concat!(
            "## Done when\r\n- [ ] Keep rendered headings stable.\r\n",
            "## Choices made\r\n",
            "```markdown\r\n### Decision, 2026-09-27 (founder; D2)\r\n",
            "Defer \"Keep rendered headings stable\".\r\n```\r\n",
            "#### Decision, 2026-09-27 (founder; D1)\r\n",
            "Defer \"Keep rendered headings stable\".\r\n",
            "### Decision, 2026-09-27 (founder; D1)\r\n",
            "Defer \"Keep rendered headings stable\".\r\n",
        );
        let amendments = amendments(body);
        let ids: Vec<_> = amendments
            .iter()
            .map(|unit| unit.unit.id.as_deref())
            .collect();
        assert_eq!(ids, [None, Some("D1")]);
    }

    #[test]
    fn live_decisions_ignore_cyclic_supersession_links() {
        for (case, edges, live) in [
            ("self-cycle", &["D1"][..], &[][..]),
            ("two-node cycle", &["D2", "D1"], &[]),
            ("three-node cycle", &["D2", "D3", "D1"], &[]),
            ("diamond", &["", "D1", "D1", "D2, D3"], &[4]),
            (
                "chain into cycle",
                &["D2", "D3", "D4", "D3, D5", ""],
                &[1, 5],
            ),
        ] {
            let body: String = edges
                .iter()
                .enumerate()
                .map(|(index, targets)| {
                    let id = index + 1;
                    let supersedes = if targets.is_empty() {
                        String::new()
                    } else {
                        format!("; supersedes {targets}")
                    };
                    format!("### Decision, 2026-04-12 (founder; D{id}{supersedes})\n\n")
                })
                .collect();
            let actual: Vec<_> = (1..=edges.len())
                .filter(|id| is_live_decision(&body, &format!("D{id}")))
                .collect();
            assert_eq!(actual, live, "{case}");
        }
    }

    #[test]
    fn commonmark_fence_rejects_backtick_info_string_and_accepts_tilde_with_backtick() {
        let mut scanner = FenceScanner::new(FenceIndent::CommonMark);
        assert_eq!(scanner.scan("```foo`bar"), FenceLine::Outside);
        assert!(!scanner.in_fence());

        assert_eq!(scanner.scan("~~~foo`bar"), FenceLine::Open);
        assert!(scanner.in_fence());
        assert_eq!(scanner.scan("# not a heading"), FenceLine::Inside);
        assert_eq!(scanner.scan("~~~"), FenceLine::Close);
        assert!(!scanner.in_fence());
    }

    #[test]
    fn spec_hash_normalizes_checkboxes_line_endings_and_metadata() {
        let expected = compute_spec_hash(SPEC_BODY);
        for marker in ["- [ ]", "- [x]", "- [X]", "* [ ]", "* [x]", "* [X]"] {
            let edited = SPEC_BODY.replace("- [ ]", marker);
            assert_eq!(compute_spec_hash(&edited), expected, "{marker}");
            assert_eq!(compute_spec_hash(&edited.replace('\n', "\r\n")), expected);
        }

        let metadata = SPEC_BODY.replace(
            "## Choices made\n",
            "## Choices made\n<!-- foreman-intake: example -->\n",
        );
        assert_eq!(compute_spec_hash(&metadata), expected);
        let with_block =
            format!("{SPEC_BODY}\n## Foreman\n```yaml\nlane: {{spec_hash: {expected}}}\n```");
        assert_eq!(compute_spec_hash(&with_block), expected);
    }

    #[test]
    fn spec_hash_detects_specification_edits_and_section_boundaries() {
        let expected = compute_spec_hash(SPEC_BODY);
        for (original, changed) in [
            ("Support widgets.", "Support all widgets."),
            ("Widget renders.", "Widget renders and resizes."),
            ("Themes.", "Fonts."),
            ("Use the existing API.", "Replace the API."),
        ] {
            assert_ne!(
                compute_spec_hash(&SPEC_BODY.replace(original, changed)),
                expected
            );
        }
        assert_ne!(
            compute_spec_hash("## Goal\nab\n## Choices made\nc"),
            compute_spec_hash("## Goal\na\n## Choices made\nbc"),
        );

        let example = SPEC_BODY.replace(
            "## Out of scope",
            "~~~md\n- [ ] Literal example.\n~~~\n## Out of scope",
        );
        assert_ne!(
            compute_spec_hash(&example),
            compute_spec_hash(&example.replace("- [ ] Literal", "- [x] Literal"))
        );
    }

    #[test]
    fn rfc_paths_accept_markdown_citation_styles() {
        const A: &str = "docs/rfcs/2026-12-30-a.md";
        for body in [
            "docs/rfcs/2026-12-30-a.md",
            "See docs/rfcs/2026-12-30-a.md.",
            "docs/rfcs/2026-12-30-a.md, then",
            "docs/rfcs/2026-12-30-a.md; then",
            "docs/rfcs/2026-12-30-a.md: summary",
            "Read docs/rfcs/2026-12-30-a.md?",
            "(docs/rfcs/2026-12-30-a.md)",
            "(see docs/rfcs/2026-12-30-a.md).",
            "- `docs/rfcs/2026-12-30-a.md`",
            "**docs/rfcs/2026-12-30-a.md**.",
            "_docs/rfcs/2026-12-30-a.md_",
            "<docs/rfcs/2026-12-30-a.md>",
            "| RFC |docs/rfcs/2026-12-30-a.md|",
            "[RFC](docs/rfcs/2026-12-30-a.md)",
            "[RFC](./docs/rfcs/2026-12-30-a.md)",
            "[RFC](docs/rfcs/2026-12-30-a.md#section)",
            "[RFC](./docs/rfcs/2026-12-30-a.md?plain=1#section)",
            "[RFC](docs/rfcs/2026-12-30-a.md \"Title\")",
            "[RFC]: docs/rfcs/2026-12-30-a.md",
            "[docs/rfcs/2026-12-30-a.md](docs/rfcs/2026-12-30-a.md)",
            "[docs/rfcs/2026-12-30-a.md][rfc]",
            "```inline``` docs/rfcs/2026-12-30-a.md",
        ] {
            assert_eq!(extract_rfc_paths(body), [A], "{body}");
        }
        assert_eq!(
            extract_rfc_paths("docs/rfcs/2026/a.v2.md"),
            ["docs/rfcs/2026/a.v2.md"]
        );
    }

    #[test]
    fn rfc_paths_reject_unsafe_and_foreign_paths() {
        for body in [
            "",
            "docs/rfcs/",
            "docs/rfcs/.md",
            "docs/rfcs/sub/.md",
            "docs/rfcs/foo.txt",
            "docs/rfcs/foo.md.bak",
            "docs/rfcs/foo.md/",
            "docs/rfcs/../secrets.md",
            "docs/rfcs/sub/../../x.md",
            "docs/rfcs/./x.md",
            "docs/rfcs//x.md",
            "docs/rfcs/*.md",
            "**docs/rfcs/*.md**",
            "docs/rfcs/**/x.md",
            "docs/rfcs/a?b.md",
            "docs/rfcs/[a].md",
            "docs/rfcs/{a,b}.md",
            "docs/rfcs/{a.md,b.md}",
            "docs/rfcs/foo bar.md",
            "[RFC](<docs/rfcs/foo bar.md>)",
            r"docs/rfcs/a\b.md",
            r"docs\rfcs\a.md",
            "/docs/rfcs/foo.md",
            "../docs/rfcs/foo.md",
            "other/docs/rfcs/foo.md",
            "other/./docs/rfcs/foo.md",
            "mydocs/rfcs/foo.md",
            "my_docs/rfcs/foo.md",
            "my-docs/rfcs/foo.md",
            "https://example.com/docs/rfcs/foo.md",
            "[RFC](https://github.com/org/repo/blob/main/docs/rfcs/foo.md)",
            "https://example.com/?path=docs/rfcs/foo.md",
        ] {
            assert!(extract_rfc_paths(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn closure_remediation_marker_names_one_carrier_outside_fences() {
        let marker = closure_remediation_marker(7);
        for (body, expected) in [
            (format!("{marker}\n\n## Goal\nFix it."), Some(7)),
            (format!("## Goal\r\n{marker}\r\n"), Some(7)),
            (format!("{marker}\n{marker}"), Some(7)),
            (marker.replace(' ', "\t"), Some(7)),
            (format!("{marker}\n{}", closure_remediation_marker(8)), None),
            (format!("```\n{marker}\n```"), None),
            (closure_remediation_marker(0), None),
            (format!("Quote `{marker}` inline."), None),
        ] {
            assert_eq!(closure_remediation_carrier(&body), expected, "{body}");
        }
    }

    #[test]
    fn a_check_marker_matches_only_its_own_whole_line_outside_fences() {
        for render in [check_dedup_marker, check_failure_key_marker] {
            let marker = render("check-1");
            for (body, expected) in [
                (format!("{marker}\r\n\r\n## Goal"), true),
                (format!("## Goal\n{marker}"), true),
                (render("check-10"), false),
                (format!("Quote {marker} inline."), false),
                (format!("```\n{marker}\n```"), false),
            ] {
                assert_eq!(has_marker_line(&body, &marker), expected, "{body}");
            }
        }
    }

    #[test]
    fn rfc_paths_ignore_fences_and_are_sorted_and_unique() {
        for body in [
            "```\ndocs/rfcs/a.md\n```",
            "~~~md\ndocs/rfcs/a.md\n~~~",
            "   ```\n   docs/rfcs/a.md\n   ```",
            "````\n```\ndocs/rfcs/a.md\n````",
            "~~~\n```\ndocs/rfcs/a.md\n~~~",
            "```\r\ndocs/rfcs/a.md\r\n```",
            "```\ndocs/rfcs/a.md",
        ] {
            assert!(extract_rfc_paths(body).is_empty(), "{body}");
        }
        assert_eq!(
            extract_rfc_paths(
                "docs/rfcs/c.md docs/rfcs/a.md\n```\ndocs/rfcs/d.md\n```\n`docs/rfcs/b.md` and [a](./docs/rfcs/a.md#x)"
            ),
            ["docs/rfcs/a.md", "docs/rfcs/b.md", "docs/rfcs/c.md"]
        );
    }

    #[test]
    fn rfc_paths_track_fences_nested_in_quotes_and_lists() {
        for body in [
            "> ```text\n> docs/rfcs/example.md\n> ```",
            ">```\n>docs/rfcs/example.md\n>```",
            "> > ~~~\n> > docs/rfcs/example.md\n> > ~~~",
            "- ```text\n  docs/rfcs/example.md\n  ```",
            "* ```\n  docs/rfcs/example.md\n  ```",
            "+ ~~~\n  docs/rfcs/example.md\n  ~~~",
            "1) ```\n   docs/rfcs/example.md\n   ```",
            "1.\t```\n\tdocs/rfcs/example.md\n\t```",
            "- - ```\n    docs/rfcs/example.md\n    ```",
            "- > ```\n  > docs/rfcs/example.md\n  > ```",
            "> - ```\n>   docs/rfcs/example.md\n>   ```",
            "1. Example\n\n    ```text\n    docs/rfcs/example.md\n    ```",
            "- a\n  - b\n\n        ```\n        docs/rfcs/example.md\n        ```",
            "- ```\n  a\n\n  docs/rfcs/example.md\n  ```",
            "```\n> ```\ndocs/rfcs/example.md\n```",
            "```\n- ```\ndocs/rfcs/example.md\n```",
            "```\n    ```\ndocs/rfcs/example.md\n```",
        ] {
            assert!(extract_rfc_paths(body).is_empty(), "{body}");
            assert_eq!(
                extract_rfc_paths(&format!("{body}\n\n[RFC](docs/rfcs/real.md)")),
                ["docs/rfcs/real.md"],
                "{body}"
            );
        }
        for body in [
            "> ```text\n> placeholder\n\n[RFC](docs/rfcs/real.md)",
            "> ```text\n> placeholder\n[RFC](docs/rfcs/real.md)",
            "> > ```\n> > placeholder\n> docs/rfcs/real.md",
            "- ```text\n  placeholder\n\n[RFC](docs/rfcs/real.md)",
            "- ```text\n  placeholder\n- docs/rfcs/real.md",
            "1. Example\n\n   ```\n   placeholder\n\ndocs/rfcs/real.md",
            "    ```\n    placeholder\n\ndocs/rfcs/real.md",
            "> docs/rfcs/real.md",
            ">docs/rfcs/real.md",
            "- a\n\n  docs/rfcs/real.md",
            "- ```inline``` docs/rfcs/real.md",
            "- - -\ndocs/rfcs/real.md",
            "-\n  docs/rfcs/real.md",
            "-      é docs/rfcs/real.md",
        ] {
            assert_eq!(extract_rfc_paths(body), ["docs/rfcs/real.md"], "{body}");
        }
    }
}
