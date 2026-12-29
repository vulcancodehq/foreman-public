use super::draft::ParsedDraft;
use super::evidence::{lane_path_checks, lane_tree_paths};
use super::snapshot::{VisualTree, pinned_paths};
use super::visual::{
    MAX_SCENARIO_BYTES, REGRESSION_ELEMENT, is_design_directory, scenario_owned_by, scenario_value,
    uses_foreign_approved_design, visual_acceptance_inputs, visual_draft_gap,
    visual_required_recipes,
};
use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::ingress::preview_screens;
use crate::tracker_body::outside_fences;
use foreman_contract::body::{
    Heading, headings, is_live_decision, normalized_ws_lower, parse_decisions,
};
use foreman_contract::config::{ForemanConfig, VisualQaPolicy};
use foreman_contract::planner::state::design_for;
use foreman_contract::planner::symbols::names_anchor;
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::snapshot::{Issue, Snapshot, VisualEvidence};
use foreman_protocol::{RefineDraftGap, RefineGapSection};
use std::collections::{BTreeMap, BTreeSet};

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

/// Warns when the default branch holds no evidence that Visual QA could assess for this draft.
pub(super) async fn screen_warnings(
    core: &DaemonCore,
    snapshot: &Snapshot,
    touches: &[String],
    policy: &VisualQaPolicy,
    issue: u64,
) -> Vec<String> {
    let recipes = visual_required_recipes(touches, policy);
    let Some(base) = snapshot.default_branch_sha.as_deref() else {
        return Vec::new();
    };
    if recipes.is_empty() || !visual_acceptance_inputs(touches, policy).is_empty() {
        return Vec::new();
    }
    match preview_screens(core, (&snapshot.repo, issue), base, policy, recipes).await {
        Ok(rejected) => rejected
            .iter()
            .map(|named| format!("visual-screen-rejected: {named}"))
            .collect(),
        Err(error) => vec![format!("visual-screen-unverified: {error}")],
    }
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

/// Whether `path` is a readable scenario in one of the issue's own design directories.
pub(super) fn is_owned_design(
    path: &str,
    scenario_dir: &str,
    issue: u64,
    evidence: Option<&VisualEvidence>,
) -> bool {
    path.rsplit_once('/')
        .is_some_and(|(directory, _)| is_design_directory(directory, scenario_dir, issue))
        && evidence
            .and_then(|evidence| {
                evidence
                    .scenarios
                    .iter()
                    .find(|scenario| scenario.path == path)
            })
            .and_then(scenario_value)
            .is_some_and(|value| scenario_owned_by(&value, issue))
}

/// Checks the lane's paths and anchors in the pinned tree. Only a path proven absent is a gap.
pub(super) async fn lane_path_gaps(
    core: &DaemonCore,
    snapshot: &Snapshot,
    draft: &ParsedDraft,
    base: &str,
) -> ForemandResult<(Vec<RefineDraftGap>, Vec<String>)> {
    if draft.lane.touches.is_empty() && draft.lane.reads.iter().flatten().next().is_none() {
        return Ok((Vec::new(), Vec::new()));
    }
    let tree = pinned_paths(core, snapshot, &lane_tree_paths(draft)).await?;
    let (gaps, mut warnings, present) = lane_path_checks(draft, base, &tree);
    warnings.extend(anchor_warnings(core, snapshot, &present, base).await?);
    Ok((gaps, warnings))
}

async fn anchor_warnings(
    core: &DaemonCore,
    snapshot: &Snapshot,
    entries: &[&str],
    base: &str,
) -> ForemandResult<Vec<String>> {
    let mut anchors = BTreeMap::<String, BTreeSet<&str>>::new();
    for (path, anchor) in entries.iter().filter_map(|entry| entry.split_once('#')) {
        if !anchor.is_empty() {
            anchors.entry(path.to_owned()).or_default().insert(anchor);
        }
    }
    let files: Vec<_> = anchors.keys().cloned().collect();
    let Some(mut tree) = VisualTree::open(core, snapshot)? else {
        return Ok(Vec::new());
    };
    let texts = match tree.read_many(&files, MAX_SCENARIO_BYTES).await {
        Ok(texts) => texts,
        Err(error) => return Ok(vec![format!("lane-anchor-unverified: {error}")]),
    };
    let mut warnings = Vec::new();
    for (path, bytes) in texts {
        let text = String::from_utf8_lossy(bytes.as_deref().unwrap_or_default());
        for anchor in &anchors[&path] {
            if !names_anchor(&path, &text, anchor) {
                warnings.push(format!(
                    "lane-anchor-unverified: {path}#{anchor} was not located at {base}; check the name"
                ));
            }
        }
    }
    Ok(warnings)
}
