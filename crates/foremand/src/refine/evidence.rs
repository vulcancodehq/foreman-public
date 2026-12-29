use super::draft::ParsedDraft;
use super::snapshot::is_design_directory;
use super::visual::{
    REGRESSION_ELEMENT, scenario_owned_by, scenario_value, uses_foreign_approved_design,
    visual_acceptance_inputs, visual_draft_gap, visual_required_recipes,
};
use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::tracker_body::outside_fences;
use foreman_contract::body::{
    FenceIndent, FenceLine, FenceScanner, Heading, PerformanceObligation, headings,
    is_live_decision, normalize_lines, normalized_ws_lower, parse_decisions,
};
use foreman_contract::config::{ForemanConfig, VisualQaPolicy};
use foreman_contract::glob::matches_glob;
use foreman_contract::planner::state::design_for;
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::snapshot::{Issue, VisualEvidence};
use foreman_protocol::{RefineDraftGap, RefineGapSection};
use std::collections::BTreeSet;

pub(super) async fn design_issue_exists(
    core: &DaemonCore,
    repo: &str,
    issue: u64,
) -> ForemandResult<bool> {
    Ok(core
        .store
        .list_issues(repo, None)
        .await?
        .iter()
        .any(|candidate| design_for(&candidate.body) == Some(issue)))
}

pub(super) async fn design_needed_gaps(
    core: &DaemonCore,
    repo: &str,
    issue: u64,
    cfg: &ForemanConfig,
    elements: &[String],
) -> ForemandResult<Vec<RefineDraftGap>> {
    if elements.is_empty() {
        return Ok(Vec::new());
    }
    let can_file = cfg.design.is_some()
        && cfg.visual_qa.is_some()
        && !design_issue_exists(core, repo, issue).await?;
    Ok(elements.iter().map(|element| {
        let (rule, message) = if can_file {
            ("design-needed", format!("design-needed: {element}; run foreman design {repo} {issue} --file"))
        } else {
            ("design-needed-existing", format!("design-needed-existing: {element}; a design already exists or its evidence is unavailable; a second design is a founder call"))
        };
        RefineDraftGap { section: RefineGapSection::ChoicesMade, rule: rule.to_owned(), message }
    }).collect())
}

pub(super) fn design_extension_gaps(
    draft: &ParsedDraft,
    live_issue: &Issue,
    policy: &VisualQaPolicy,
    evidence: &VisualEvidence,
    repo: &str,
) -> Vec<RefineDraftGap> {
    let paths: BTreeSet<_> = draft
        .scenarios
        .iter()
        .filter(|(_, elements)| {
            elements.is_empty() || elements.iter().any(|element| element != REGRESSION_ELEMENT)
        })
        .map(|(path, _)| path.as_str())
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }
    let waivers = live_design_waivers(&live_issue.body);
    let issue = live_issue.number;
    evidence
        .scenarios
        .iter()
        .filter(|scenario| {
            paths.contains(scenario.path.as_str())
                && uses_foreign_approved_design(scenario, &policy.scenario_dir, issue)
        })
        .filter_map(|scenario| {
            let scenario_path = &scenario.path;
            let waived = waivers.iter().any(|text| names_scenario(text, scenario_path));
            (!waived).then(|| visual_draft_gap("design-needed", format_args!(
                "{scenario_path} uses an approved_design reference from another design; emit Design needed: <element> to file a design issue (foreman design {repo} {issue} --file) or record a live dated Decision that existing design holds for {scenario_path}"
            )))
        })
        .collect()
}

fn live_design_waivers(body: &str) -> Vec<String> {
    let record = parse_decisions(body);
    let outside = outside_fences(body);
    let lines: Vec<_> = outside.split('\n').collect();
    let headings = headings(body);
    headings
        .iter()
        .enumerate()
        .filter(|(_, heading)| {
            is_design_waiver_heading(heading) && !record.malformed.contains(&heading.text)
        })
        .filter_map(|(index, heading)| {
            let end = headings[index + 1..]
                .iter()
                .find(|next| next.level <= heading.level)
                .map_or(lines.len(), |next| next.line);
            let raw = lines[heading.line..end].join("\n");
            if !normalized_ws_lower(&raw).contains("existing design holds") {
                return None;
            }
            record
                .answers
                .iter()
                .find(|answer| answer.heading == heading.text)
                .is_none_or(|answer| is_live_decision(body, &answer.id))
                .then_some(raw)
        })
        .collect()
}

fn is_design_waiver_heading(heading: &Heading) -> bool {
    let Some((name, rest)) = heading.text.split_once(", ") else {
        return false;
    };
    let Some((date, rest)) = rest.split_once(" (") else {
        return false;
    };
    let Some((metadata, _)) = rest.split_once(')') else {
        return false;
    };
    let role = metadata
        .split_once(';')
        .map_or(metadata, |(role, _)| role)
        .trim();
    heading.level == 3
        && name.eq_ignore_ascii_case("decision")
        && is_valid_calendar_date(date)
        && !metadata.contains('(')
        && (role.eq_ignore_ascii_case("coordinator") || role.eq_ignore_ascii_case("founder"))
}

fn names_scenario(text: &str, path: &str) -> bool {
    let boundary = |c: char| {
        c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '[' | ']' | '(' | ')' | '<' | '>')
    };
    text.match_indices(path).any(|(start, matched)| {
        text[..start].chars().next_back().is_none_or(boundary)
            && text[start + matched.len()..]
                .trim_start_matches(['.', ',', ':', ';', '!', '?'])
                .chars()
                .next()
                .is_none_or(boundary)
    })
}

pub(super) fn is_bug(issue: &Issue) -> bool {
    issue
        .issue_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("bug"))
}

fn has_fenced_block(text: &str) -> bool {
    let mut scan = FenceScanner::new(FenceIndent::Any);
    let mut saw_open = false;
    for line in normalize_lines(text) {
        match scan.scan(&line) {
            FenceLine::Open => saw_open = true,
            FenceLine::Close if saw_open => return true,
            _ => {}
        }
    }
    false
}

fn extract_performance_plan(text: &str) -> (String, Option<String>) {
    let rest = text
        .strip_prefix("Evidence plan (performance):")
        .unwrap_or("")
        .trim();
    let parts: Vec<&str> = rest.split(';').collect();
    let id = parts
        .first()
        .map(|s| s.split_whitespace().next().unwrap_or(""))
        .unwrap_or("")
        .to_owned();
    if parts.len() >= 4 {
        let route = parts[1].trim().strip_prefix("route:").map(str::trim);
        let results = parts[2].trim().strip_prefix("results:").map(str::trim);
        let tail = parts[3..].join(";");
        if route.is_some_and(|r| !r.is_empty())
            && let Some(res) = results
            && (res == "unchanged" || res == "changed")
            && !tail.trim().is_empty()
        {
            return (id, Some(res.to_owned()));
        }
    }
    (id, None)
}

type GapSink<'a> = dyn FnMut(&str, String) + 'a;

struct Bullets<'a>(&'a [String]);

impl Bullets<'_> {
    fn named(&self, name: &str) -> Vec<&String> {
        let prefix = format!("{name}:");
        self.0.iter().filter(|b| b.starts_with(&prefix)).collect()
    }

    fn has(&self, name: &str) -> bool {
        let prefix = format!("{name}:");
        self.0
            .iter()
            .filter_map(|b| b.strip_prefix(&prefix))
            .any(|rest| !rest.trim().is_empty())
    }
}

const MAX_TOUCH_FILES: usize = 12;
const MAX_TOUCH_CRATES: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TouchScope {
    pub(super) files: usize,
    pub(super) crates: usize,
}

impl TouchScope {
    pub(super) const fn fans_out(&self) -> bool {
        self.files > MAX_TOUCH_FILES || self.crates > MAX_TOUCH_CRATES
    }
}

pub(super) fn touch_scope(touches: &[String]) -> TouchScope {
    let mut files = BTreeSet::new();
    let mut directories = BTreeSet::new();
    for touch in touches {
        let path = touch.split('#').next().unwrap_or(touch).trim();
        let segments: Vec<_> = path
            .split('/')
            .filter(|segment| !matches!(*segment, "" | "."))
            .collect();
        let Some(top) = segments.first() else {
            continue;
        };
        if segments.len() > 1 || path.ends_with('/') || path.ends_with("/.") {
            directories.insert(*top);
        }
        files.insert(segments);
    }
    let crates: BTreeSet<_> = files
        .iter()
        .map(|segments| match segments.as_slice() {
            ["crates" | "packages", _, ..] => &segments[..2],
            [top, ..] if directories.contains(top) => &segments[..1],
            _ => &[],
        })
        .collect();
    TouchScope {
        files: files.len(),
        crates: crates.len(),
    }
}

pub(super) fn draft_structural_gaps(
    draft: &ParsedDraft,
    issue: &Issue,
    cfg: &ForemanConfig,
    evidence: Option<&VisualEvidence>,
) -> Vec<RefineDraftGap> {
    let mut gaps = Vec::new();
    let mut add = |rule: &str, message: String| {
        gaps.push(RefineDraftGap {
            section: RefineGapSection::ChoicesMade,
            rule: rule.to_owned(),
            message,
        })
    };
    let bullets = Bullets(&draft.bullets);
    let touches: Vec<_> = draft
        .lane
        .touches
        .iter()
        .map(|s| s.split('#').next().unwrap_or(s).to_owned())
        .collect();
    let obligations = draft.lane.performance.as_deref().unwrap_or_default();
    let is_bug = is_bug(issue);
    let perf_bug = performance_gaps(&bullets, obligations, is_bug, &mut add);
    let path = refinement_path(&draft.bullets);
    evidence_gaps(&bullets, path, is_bug, perf_bug, &mut add);
    visual_bug_gap(draft, &touches, cfg.visual_qa.as_ref(), is_bug, &mut add);
    intermittent_gaps(bullets.named("Evidence plan (bug)"), &mut add);
    architecture_gaps(&bullets, path, &mut add);
    scope_gap(&bullets, &touch_scope(&draft.lane.touches), &mut add);
    if let Some(policy) = &cfg.visual_qa {
        visual_gaps(draft, policy, issue.number, evidence, &mut add);
    }
    gaps
}

fn performance_gaps(
    list: &Bullets<'_>,
    obligations: &[PerformanceObligation],
    is_bug: bool,
    add: &mut GapSink<'_>,
) -> bool {
    let perf_plans: Vec<(String, Option<String>)> = list
        .named("Evidence plan (performance)")
        .into_iter()
        .map(|b| extract_performance_plan(b))
        .collect();

    for ob in obligations {
        let matching: Vec<_> = perf_plans.iter().filter(|(id, _)| id == &ob.id).collect();
        if matching.len() != 1 || matching[0].1.is_none() {
            add(
                "performance-plan-missing",
                format!(
                    "performance-plan-missing: {} needs one complete performance plan",
                    ob.id
                ),
            );
        }
        if matching
            .iter()
            .any(|(_, r)| r.as_deref() == Some("unchanged"))
            && !list.has("Evidence plan (refactor)")
        {
            add(
                "performance-companion-missing",
                format!(
                    "performance-companion-missing: {} needs a refactor plan pinning current results",
                    ob.id
                ),
            );
        }
        if matching
            .iter()
            .any(|(_, r)| r.as_deref() == Some("changed"))
        {
            let companion_ok = if is_bug {
                list.has("Evidence plan (bug)")
            } else {
                list.0.iter().any(|b| {
                    b.starts_with("Evidence plan (")
                        && !b.starts_with("Evidence plan (performance):")
                        && b.split_once("):")
                            .is_some_and(|(_, tail)| !tail.trim().is_empty())
                })
            };
            if !companion_ok {
                add(
                    "performance-companion-missing",
                    format!(
                        "performance-companion-missing: {} needs a non-performance evidence plan for changed results",
                        ob.id
                    ),
                );
            }
        }
    }
    for (plan_id, _) in &perf_plans {
        if !obligations.iter().any(|o| &o.id == plan_id) {
            add(
                "performance-plan-orphan",
                format!(
                    "performance-plan-orphan: {}",
                    if plan_id.is_empty() {
                        "missing id"
                    } else {
                        plan_id.as_str()
                    }
                ),
            );
        }
    }

    is_bug
        && !obligations.is_empty()
        && obligations.iter().all(|o| {
            let m: Vec<_> = perf_plans.iter().filter(|(id, _)| id == &o.id).collect();
            m.len() == 1 && m[0].1.as_deref() == Some("unchanged")
        })
}

pub(super) fn refinement_path(bullets: &[String]) -> Option<&str> {
    bullets
        .iter()
        .find_map(|b| b.strip_prefix("Refinement path:"))
        .map(|rest| rest.trim_start_matches([' ', '\t', '*', '_', '`']))
        .and_then(|rest| {
            let word = rest
                .split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or("");
            matches!(
                word,
                "routine" | "feature" | "bug" | "refactor" | "architecture"
            )
            .then_some(word)
        })
}

fn evidence_gaps(
    list: &Bullets<'_>,
    path: Option<&str>,
    is_bug: bool,
    perf_bug: bool,
    add: &mut GapSink<'_>,
) {
    if path.is_none() {
        add(
            "refinement-path",
            "a bullet must name Refinement path: routine, feature, bug, refactor or architecture"
                .to_owned(),
        );
    }

    if let Some(p) = path {
        let ev = match p {
            "bug" => "bug",
            "refactor" => "refactor",
            "architecture" => "risky change",
            _ => "other",
        };
        if !list.has(&format!("Evidence plan ({ev})")) && !(perf_bug && ev == "bug") {
            add(
                "evidence-plan",
                format!("missing Evidence plan ({ev}): bullet"),
            );
        }
    }

    if (is_bug || !list.named("Evidence plan (bug)").is_empty())
        && !list.has("Evidence plan (bug)")
        && path != Some("bug")
        && !perf_bug
    {
        add(
            "bug-evidence-plan",
            "Bug work requires an Evidence plan (bug): bullet".to_owned(),
        );
    }
}

fn intermittent_gaps(bugs: Vec<&String>, add: &mut GapSink<'_>) {
    for bug in &bugs {
        let Some(rest) = bug.strip_prefix("Evidence plan (bug):") else {
            continue;
        };
        if !rest.trim_start().starts_with("Intermittent;") {
            continue;
        }
        let prose = outside_fences(bug);
        if prose
            .split("seam:")
            .nth(1)
            .is_some_and(|r| !r.trim().is_empty())
        {
            continue;
        }
        let bounded = prose.split("bounded run:").nth(1).unwrap_or("");
        let lower_bounded = bounded.to_ascii_lowercase();
        let has_fields = !bounded.is_empty()
            && ["command", "load", "runs", "budget", "reproduced when"]
                .iter()
                .all(|field| lower_bounded.contains(field));
        if !has_fields {
            add(
                "intermittent-evidence",
                "Intermittent evidence needs seam: or bounded run: with command, load, runs, budget and reproduced when".to_owned(),
            );
        }
    }
}

fn scope_gap(list: &Bullets<'_>, scope: &TouchScope, add: &mut GapSink<'_>) {
    if scope.fans_out() && !list.has("Scope rationale") {
        add(
            "scope-fanout",
            format!(
                "touches span {} distinct files (limit {MAX_TOUCH_FILES}) and {} crates, packages or top-level directories (limit {MAX_TOUCH_CRATES}); split the work into smaller blocked-by leaves, or add Scope rationale: explaining why it cannot be split",
                scope.files, scope.crates
            ),
        );
    }
}

fn architecture_gaps(list: &Bullets<'_>, path: Option<&str>, add: &mut GapSink<'_>) {
    if path == Some("architecture") {
        if !list.has("Callers") {
            add(
                "architecture-callers",
                "architecture needs Callers:".to_owned(),
            );
        }
        if !list
            .named("Usage sketch")
            .iter()
            .any(|b| has_fenced_block(b))
        {
            add(
                "architecture-usage",
                "architecture needs Usage sketch: with a fenced block".to_owned(),
            );
        }
        if !list.has("Alternatives") && !list.has("Settled by") {
            add(
                "architecture-alternatives",
                "architecture needs Alternatives: with Selected shape: or a Settled by: precedent"
                    .to_owned(),
            );
        }
        if !list.has("Commit boundary") {
            add(
                "architecture-commit-boundary",
                "architecture needs Commit boundary: naming the async reads, the single atomic commit and the fail-closed check, or none (read-only)"
                    .to_owned(),
            );
        }
    }
    if !list.named("Alternatives").is_empty() && !list.has("Selected shape") {
        add(
            "selected-shape",
            "Alternatives: needs Selected shape:".to_owned(),
        );
    }
    if path == Some("routine")
        && ["Alternatives", "Usage sketch", "Investigation"]
            .iter()
            .any(|name| !list.named(name).is_empty())
    {
        add(
            "routine-shape",
            "routine must not include Alternatives:, Usage sketch: or Investigation:".to_owned(),
        );
    }
}

fn visual_bug_gap(
    draft: &ParsedDraft,
    touches: &[String],
    policy: Option<&VisualQaPolicy>,
    is_bug: bool,
    add: &mut GapSink<'_>,
) {
    if draft.decision_bullets.iter().any(|b| {
        b.strip_prefix("Evidence plan (bug):")
            .is_some_and(|r| r.trim_start().starts_with("Visual QA reproduction"))
    }) {
        let ok = if let Some(vqa) = policy {
            let touches_ui = vqa.ui_paths.iter().any(|area| {
                touches
                    .iter()
                    .any(|t| area.paths.iter().any(|pat| matches_glob(t, pat)))
            });
            let all_ui_scoped = touches.iter().all(|t| {
                vqa.ui_paths
                    .iter()
                    .flat_map(|a| a.paths.iter())
                    .chain(vqa.shared_paths.iter().flat_map(|a| a.paths.iter()))
                    .chain(vqa.exemptions.iter().flat_map(|a| a.paths.iter()))
                    .any(|pat| matches_glob(t, pat))
            });
            is_bug && !draft.declared.is_empty() && touches_ui && all_ui_scoped
        } else {
            false
        };
        if !ok {
            add(
                "visual-bug-evidence",
                "visual-bug-evidence: Visual QA reproduction needs a Bug, a Visual scenario and UI-only touches under visual_qa policy".to_owned(),
            );
        }
    }
}

fn visual_gaps(
    draft: &ParsedDraft,
    vqa: &VisualQaPolicy,
    issue: u64,
    evidence: Option<&VisualEvidence>,
    add: &mut GapSink<'_>,
) {
    let touches = &draft.lane.touches;
    let req_recipes = visual_required_recipes(touches, vqa);
    let owned_design = |path: &str| {
        path.rsplit_once('/')
            .is_some_and(|(directory, _)| is_design_directory(directory, &vqa.scenario_dir, issue))
            && evidence
                .and_then(|evidence| {
                    evidence
                        .scenarios
                        .iter()
                        .find(|scenario| scenario.path == path)
                })
                .and_then(scenario_value)
                .is_some_and(|value| scenario_owned_by(&value, issue))
    };
    if req_recipes.is_empty() && draft.declared.iter().any(|path| !owned_design(path)) {
        add(
                "visual-scenario-no-ui",
                "visual-scenario-no-ui: Visual scenario declarations require non-exempt ui_paths or shared_paths touches, except required design scenarios".to_owned(),
            );
    }
    let acceptance = visual_acceptance_inputs(touches, vqa);
    if !acceptance.is_empty() && acceptance.len() < touches.len() {
        add(
                "visual-acceptance-mixed",
                "visual-acceptance-mixed: acceptance inputs must be refined separately from UI or other code, including exempt paths".to_owned(),
            );
    }
    if !req_recipes.is_empty() && acceptance.is_empty() && draft.declared.is_empty() {
        for recipe in &req_recipes {
            add(
                "visual-scenario-missing",
                format!("visual-scenario-missing: {recipe}"),
            );
        }
    }
    for (sc_path, elems) in &draft.scenarios {
        for elem in elems {
            let low = elem.to_ascii_lowercase();
            if elem != REGRESSION_ELEMENT
                && (low.starts_with("none")
                    || low.starts_with("n/a")
                    || low.starts_with("no change")
                    || low.starts_with("unchanged")
                    || low.starts_with("not changed"))
            {
                add(
                    "visual-scenario-invalid",
                    format!("visual-scenario-invalid: {sc_path}: regression_unmarked"),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TouchScope, touch_scope};

    #[test]
    fn touch_scope_counts_distinct_files_and_buckets() {
        for (touches, files, crates) in [
            (&[][..], 0, 0),
            (&["", " ", "#anchor", "./"], 0, 0),
            (
                &["crates/a/src/lib.rs#foo", "crates/a/src/lib.rs#bar"],
                1,
                1,
            ),
            (&["./crates/a/src/lib.rs", "crates/a/src/lib.rs "], 1, 1),
            (&["crates/a", "crates/a/"], 1, 1),
            (&["AGENTS.md", "Cargo.toml", "./README.md#usage"], 3, 1),
            (&["crates/foo/src/a.rs", "crates/foo/tests/b.rs"], 2, 1),
            (&["packages/pair/a.md", "packages/workflow/b.md"], 2, 2),
            (&["docs/a.md", "docs/design/b.md", "scripts/b.ts"], 3, 2),
            (&["docs/", "AGENTS.md"], 2, 2),
            (&["docs/", "docs/.", "crates/a/x", "packages/b/y"], 3, 3),
            (&["docs/.", "docs/", "crates/a/x", "packages/b/y"], 3, 3),
            (&["docs/", "AGENTS.md", "crates/a/x", "packages/b/y"], 4, 4),
            (&["docs/", "docs/.", "docs/./", "./docs/.", "docs"], 1, 1),
            (&["docs/./", "AGENTS.md"], 2, 2),
            (&["docs", "docs/a.md"], 2, 1),
            (&["./AGENTS.md", "AGENTS.md", "./Cargo.toml"], 2, 1),
            (&["crates/a/.", "crates/a/", "crates/a"], 1, 1),
        ] {
            let touches: Vec<_> = touches.iter().map(|touch| (*touch).to_owned()).collect();
            assert_eq!(
                touch_scope(&touches),
                TouchScope { files, crates },
                "{touches:?}"
            );
        }
    }
}
