//! Filed-specification lint rules (`lane-production-step`, `epic-verification-missing`,
//! `sibling-leaves-unlinked`, `synthetic-seed-unordered`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::body::{
    FenceIndent, FenceScanner, ForemanLane, issue_hash_references, outside_fences, section,
    valid_foreman_block,
};
use crate::config::VisualQaPolicy;
use crate::glob::matches_glob;
use crate::lint::{Finding, ItemClass, RuleId, classify, finding};
use crate::planner::overlap::overlaps;
use crate::snapshot::{BlockerRef, Issue, IssueState, is_local_blocker};

const DECLARATION_SECTIONS: [&str; 3] = ["Goal", "Done when", "Choices made"];

fn production_access_patterns() -> &'static [&'static Regex] {
    static PATS: LazyLock<[&Regex; 6]> = LazyLock::new(|| {
        [
            static_regex!(r"(?i)\bproduction\s+data\b"),
            static_regex!(r"(?i)\breal\s+data\b"),
            static_regex!(r"(?i)\blive\s+data\b"),
            static_regex!(r"(?i)\bthe\s+production\s+database\b"),
            static_regex!(r"(?i)\brunning\s+against\s+production\b"),
            static_regex!(
                r"(?i)\b(?:confirm(?:ing|ed|s)?|check(?:ing|ed|s)?)\b[^.!?]*?\bagainst\s+(?:recorded\s+days|stored\s+history)\b"
            ),
        ]
    });
    &*PATS
}

fn production_effect_patterns() -> &'static [&'static Regex] {
    static PATS: LazyLock<Vec<&Regex>> = LazyLock::new(|| {
        let mut patterns = production_access_patterns().to_vec();
        patterns.extend([
            static_regex!(r"(?i)\b(?:after|once|when)\b[^.!?]*?\b(?:deployed|deployment)\b"),
            static_regex!(r"(?i)\b(?:stored|recorded)\s+(?:[\w-]+\s+){0,2}history\b"),
            static_regex!(r"(?i)\b(?:measure|measured|EXPLAIN)\b[^.!?]*?\bread-only\b"),
            static_regex!(r"(?i)\bread-only\b[^.!?]*?\b(?:measure|measured|EXPLAIN)\b"),
            static_regex!(r"(?i)\b(?:recorded|stored)\s+(?:ledger|rows|logs)\b"),
            static_regex!(r"(?i)\bafter\s+deploy\b"),
            static_regex!(r"(?i)\bpost-deploy\b"),
            static_regex!(r"(?i)\bonce\s+deployed\b"),
            static_regex!(r"(?i)\bin\s+production\b"),
            static_regex!(r"(?i)\bproduction\s+history\b"),
            static_regex!(
                r"(?i)\b(?:backfill|regrade)(?:\s+of)?\s+(?:the\s+)?(?:stored|production)\s+data\b"
            ),
            static_regex!(r"(?i)\b(?:the\s+)?first\s+live\s+days\b"),
        ]);
        patterns
    });
    &PATS
}

fn dated_section_level(level: usize, heading_text: &str, current: Option<usize>) -> Option<usize> {
    if let Some(cur) = current
        && level > cur
    {
        return Some(cur);
    }
    static_regex!(r"\b\d{4}-\d{2}-\d{2}\b")
        .is_match(heading_text)
        .then_some(level)
}

fn own_section(body: &str, name: &str) -> String {
    let subhead_re = static_regex!(r"^(#{3,6})\s+(.*)");
    let Some(sec) = section(body, name) else {
        return String::new();
    };
    let mut fenced = FenceScanner::new(FenceIndent::Any);
    let mut lines = Vec::new();
    let mut dated_level: Option<usize> = None;
    for line in sec.content.split('\n') {
        if fenced.is_fenced(line) {
            continue;
        }
        if let Some(caps) = subhead_re.captures(line) {
            dated_level = dated_section_level(caps[1].len(), &caps[2], dated_level);
            continue;
        }
        if dated_level.is_none() {
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn bullets(text: &str) -> Vec<String> {
    let bullet_re = static_regex!(r"^(\s*)[-*+]\s+(.*)");
    let lines: Vec<&str> = text.split('\n').collect();
    let min_indent = lines
        .iter()
        .filter_map(|line| bullet_re.captures(line).map(|c| c[1].len()))
        .min();
    let Some(indent) = min_indent else {
        return Vec::new();
    };
    let mut units = Vec::new();
    let mut current: Option<String> = None;
    for line in lines {
        if let Some(caps) = bullet_re.captures(line)
            && caps[1].len() == indent
        {
            if let Some(prev) = current.take() {
                units.push(prev);
            }
            current = Some(caps[2].to_owned());
        } else if let Some(ref mut cur) = current {
            cur.push(' ');
            cur.push_str(line.trim());
        }
    }
    if let Some(last) = current {
        units.push(last);
    }
    units
}

fn choices(body: &str) -> Vec<String> {
    let non_op = static_regex!(r"(?i)^(?:Limit|Dropped choice|Not applicable|Done-when coverage):");
    bullets(&own_section(body, "Choices made"))
        .into_iter()
        .filter(|b| !non_op.is_match(b))
        .collect()
}

fn production_text(body: &str) -> String {
    let choices_sec = own_section(body, "Choices made");
    let preamble = match static_regex!(r"(?m)^\s*[-*+]\s+").find(&choices_sec) {
        Some(m) => &choices_sec[..m.start()],
        None => choices_sec.as_str(),
    };
    let mut parts = vec![
        own_section(body, "Goal"),
        own_section(body, "Done when"),
        preamble.to_owned(),
    ];
    parts.extend(choices(body));
    parts.join("\n")
}

fn production_step(issue: &Issue) -> Vec<Finding> {
    if classify(issue) != ItemClass::Agent {
        return Vec::new();
    }
    let task_re = static_regex!(r"^\[[ xX]\]\s");
    let tasks: Vec<String> = bullets(&own_section(&issue.body, "Done when"))
        .into_iter()
        .filter(|item| task_re.is_match(item))
        .collect();
    let choice_list = choices(&issue.body);

    let mut out = Vec::new();
    for (name, units) in [("Done when", tasks), ("Choices made", choice_list)] {
        for unit in units {
            if let Some(m) = production_access_patterns()
                .iter()
                .find_map(|pat| pat.find(&unit))
            {
                out.push(finding(
                    RuleId::LaneProductionStep,
                    format!("#{}", issue.number),
                    format!("{name} requires production access: {}", m.as_str()),
                ));
            }
        }
    }
    out
}

fn local_blockers<'a>(issue: &'a Issue, repo: &'a str) -> impl Iterator<Item = &'a BlockerRef> {
    issue
        .blocked_by
        .iter()
        .filter(move |b| is_local_blocker(b, repo))
}

fn blocks_on(issue: &Issue, number: u64, repo: &str) -> bool {
    local_blockers(issue, repo).any(|b| b.number == number)
}

fn issue_lane(issue: &Issue) -> Option<ForemanLane> {
    valid_foreman_block(&issue.body).and_then(|block| block.lane)
}

fn shared_lane_entry<'a>(writer: &'a ForemanLane, other: &ForemanLane) -> Option<&'a str> {
    writer.touches.iter().find_map(|touch| {
        let conflicts = other
            .touches
            .iter()
            .chain(other.reads.as_deref().unwrap_or(&[]).iter())
            .any(|entry| overlaps(touch, entry));
        conflicts.then_some(touch.as_str())
    })
}

pub(crate) fn declaration_paths(issue: &Issue) -> Vec<String> {
    let combined = DECLARATION_SECTIONS
        .iter()
        .map(|name| {
            section(&issue.body, name)
                .map(|s| s.content)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let clean = outside_fences(&combined);
    static_regex!(r"`([^`\s]*/[^`\s]*)`")
        .captures_iter(&clean)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

fn shared_entry(left: &Issue, right: &Issue) -> Option<String> {
    let left_lane = issue_lane(left);
    let right_lane = issue_lane(right);
    match (left_lane.as_ref(), right_lane.as_ref()) {
        (Some(ll), Some(rl)) => shared_lane_entry(ll, rl)
            .or_else(|| shared_lane_entry(rl, ll))
            .map(str::to_owned),
        (Some(ll), None) => {
            let draft_paths = declaration_paths(right);
            ll.touches
                .iter()
                .find(|touch| draft_paths.iter().any(|p| overlaps(touch, p)))
                .cloned()
        }
        (None, Some(rl)) => {
            let draft_paths = declaration_paths(left);
            rl.touches
                .iter()
                .find(|touch| draft_paths.iter().any(|p| overlaps(touch, p)))
                .cloned()
        }
        (None, None) => {
            let right_paths: HashSet<String> = declaration_paths(right).into_iter().collect();
            declaration_paths(left)
                .into_iter()
                .find(|p| right_paths.contains(p))
        }
    }
}

fn references_issue(issue: &Issue, number: u64) -> bool {
    issue_hash_references(&issue.body).contains(&number)
}

fn unlinked_pair(left: &Issue, right: &Issue, repo: &str) -> Option<Finding> {
    if left.blockers_complete == Some(false)
        || right.blockers_complete == Some(false)
        || blocks_on(left, right.number, repo)
        || blocks_on(right, left.number, repo)
        || references_issue(left, right.number)
        || references_issue(right, left.number)
    {
        return None;
    }
    let shared = shared_entry(left, right)?;
    Some(finding(
        RuleId::SiblingLeavesUnlinked,
        format!("#{}", right.number),
        format!(
            "interacts with #{} on {shared} without an issue reference or native dependency",
            left.number
        ),
    ))
}

fn is_leaf(issue: &Issue) -> bool {
    !issue.sub_issues.iter().any(|r| r.state == IssueState::Open)
}

fn missing_verification(epic: &Issue, children: &[&Issue], repo: &str) -> Option<Finding> {
    let leaves: Vec<&Issue> = children.iter().copied().filter(|i| is_leaf(i)).collect();
    let verification: Vec<&Issue> = leaves
        .iter()
        .copied()
        .filter(|c| classify(c) == ItemClass::Human)
        .collect();
    let effects: Vec<&Issue> = leaves
        .iter()
        .copied()
        .filter(|c| {
            let text = production_text(&c.body);
            production_effect_patterns()
                .iter()
                .any(|pat| pat.is_match(&text))
        })
        .collect();
    let closed_siblings: HashSet<u64> = epic
        .sub_issues
        .iter()
        .filter(|r| r.state == IssueState::Closed)
        .map(|r| r.number)
        .collect();

    let mut uncovered: Vec<u64> = effects
        .iter()
        .copied()
        .filter(|child| {
            let self_verified_human = classify(child) == ItemClass::Human
                && (effects
                    .iter()
                    .any(|eff| eff.number != child.number && blocks_on(child, eff.number, repo))
                    || child
                        .blocked_by
                        .iter()
                        .any(|b| closed_siblings.contains(&b.number) && is_local_blocker(b, repo)));
            let covered_by_other = verification
                .iter()
                .any(|cand| blocks_on(cand, child.number, repo));
            !self_verified_human && !covered_by_other
        })
        .map(|c| c.number)
        .collect();

    if uncovered.is_empty() {
        return None;
    }
    uncovered.sort_unstable();
    let list = uncovered
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(finding(
        RuleId::EpicVerificationMissing,
        format!("#{}", epic.number),
        format!("no ordered human verification leaf for {list}"),
    ))
}

fn unlinked_siblings(children: &[&Issue], repo: &str) -> Vec<Finding> {
    let mut leaves: Vec<&Issue> = children.iter().copied().filter(|i| is_leaf(i)).collect();
    leaves.sort_by_key(|i| i.number);
    let mut out = Vec::new();
    for (idx, left) in leaves.iter().enumerate() {
        for right in &leaves[idx + 1..] {
            if let Some(f) = unlinked_pair(left, right, repo) {
                out.push(f);
            }
        }
    }
    out
}

fn open_epic_children<'a>(
    issues: &'a [&Issue],
) -> impl Iterator<Item = (&'a Issue, Vec<&'a Issue>)> {
    let by_number: HashMap<u64, &Issue> = issues.iter().map(|i| (i.number, *i)).collect();
    issues
        .iter()
        .copied()
        .filter(|epic| {
            epic.issue_type.as_deref() == Some("Epic") && epic.hierarchy_complete != Some(false)
        })
        .map(move |epic| {
            let children = epic
                .sub_issues
                .iter()
                .filter(|r| r.state == IssueState::Open)
                .filter_map(|r| by_number.get(&r.number).copied())
                .collect();
            (epic, children)
        })
}

/// Evaluates `lane-production-step`, `epic-verification-missing`, and `sibling-leaves-unlinked`.
pub fn filed_spec_findings(issues: &[&Issue], repo: &str) -> Vec<Finding> {
    let mut out: Vec<Finding> = issues.iter().flat_map(|i| production_step(i)).collect();
    for (epic, children) in open_epic_children(issues) {
        if let Some(f) = missing_verification(epic, &children, repo) {
            out.push(f);
        }
        out.extend(unlinked_siblings(&children, repo));
    }
    out
}

fn reachable_sibling_blockers(
    start: &Issue,
    leaves: &HashMap<u64, &Issue>,
    repo: &str,
) -> HashSet<u64> {
    let mut seen = HashSet::from([start.number]);
    let mut pending = vec![start];
    while let Some(leaf) = pending.pop() {
        pending.extend(
            local_blockers(leaf, repo)
                .filter(|b| b.state == IssueState::Open)
                .filter_map(|b| leaves.get(&b.number).copied())
                .filter(|b| seen.insert(b.number)),
        );
    }
    seen
}

fn synthetic_seed_ordering(
    children: Vec<&Issue>,
    repo: &str,
    policy: &VisualQaPolicy,
) -> Vec<Finding> {
    let leaves: Vec<_> = children
        .into_iter()
        .filter(|issue| is_leaf(issue))
        .collect();
    if leaves
        .iter()
        .any(|leaf| leaf.blockers_complete == Some(false))
    {
        return Vec::new();
    }

    let phrase = static_regex!(r"(?i)\bsynthetic(?:\s+|-)(?:seed|fixture)s?\b");
    let agents: Vec<_> = leaves
        .iter()
        .copied()
        .filter(|leaf| classify(leaf) == ItemClass::Agent)
        .map(|leaf| (leaf, phrase.is_match(&own_section(&leaf.body, "Goal"))))
        .collect();
    if !agents.iter().any(|&(_, names_seed)| names_seed) {
        return Vec::new();
    }

    let mut ui_leaves = Vec::new();
    let mut missing_by_seed = Vec::new();
    for (leaf, names_seed) in agents {
        let block = valid_foreman_block(&leaf.body);
        if block.as_ref().is_some_and(|block| block.design.is_some()) {
            continue;
        }
        let paths = block
            .and_then(|block| block.lane)
            .map_or_else(|| declaration_paths(leaf), |lane| lane.touches);
        let touches_ui = paths.iter().any(|entry| {
            let path = entry
                .split_once('#')
                .map_or(entry.as_str(), |(path, _)| path);
            policy
                .ui_paths
                .iter()
                .flat_map(|mapping| &mapping.paths)
                .any(|pattern| matches_glob(path, pattern))
        });
        if touches_ui {
            ui_leaves.push(leaf);
        } else if names_seed {
            missing_by_seed.push((leaf.number, Vec::new()));
        }
    }
    if missing_by_seed.is_empty() || ui_leaves.is_empty() {
        return Vec::new();
    }

    let by_number = leaves.iter().map(|leaf| (leaf.number, *leaf)).collect();
    ui_leaves.sort_unstable_by_key(|leaf| leaf.number);
    for ui in ui_leaves {
        let blockers = reachable_sibling_blockers(ui, &by_number, repo);
        for (seed, missing) in &mut missing_by_seed {
            if !blockers.contains(seed) {
                missing.push(format!("#{}", ui.number));
            }
        }
    }
    missing_by_seed
        .into_iter()
        .filter(|(_, missing)| !missing.is_empty())
        .map(|(seed, missing)| {
            finding(
                RuleId::SyntheticSeedUnordered,
                format!("#{seed}"),
                format!(
                    "synthetic seed leaf should natively block UI leaves {}",
                    missing.join(", ")
                ),
            )
        })
        .collect()
}

/// Warns about missing native ordering from UI leaves to their Epic's synthetic seed leaves.
pub fn synthetic_seed_findings(
    issues: &[&Issue],
    repo: &str,
    policy: &VisualQaPolicy,
) -> Vec<Finding> {
    open_epic_children(issues)
        .flat_map(|(_, children)| synthetic_seed_ordering(children, repo, policy))
        .collect()
}
