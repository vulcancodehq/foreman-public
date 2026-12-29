use super::choices::{classify_choices, contradiction_gaps, own_section_text};
use super::coverage::coverage_gaps;
use super::draft::{ParsedDraft, is_valid_dated_decision_heading, parse_draft};
use super::evidence::{
    draft_structural_gaps, is_bug, lane_path_checks, lane_tree_paths, preflight_warnings,
};
use super::visual::is_design_directory;
use crate::body::{heading_matches, headings};
use crate::config::{LanesConfig, VisualQaPolicy};
use crate::sha256::sha256_hex;
use foreman_protocol::{
    RefineBriefContext, RefineChoiceChanges, RefineDraftGap, RefineDraftValidation,
    RefineGapSection, is_sha40, is_sha256_hex,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Checks that only `foremand` can decide. The live preview and apply stay authoritative.
const DEFERRED_CHECKS: [&str; 8] = [
    "scope-amendment-authority: grants and receipts for narrowed or changed Done-when items",
    "design-issue: existing design issues for Design needed elements and approved designs",
    "visual-evidence: scenario files, references, recipes and required design scenarios",
    "performance-staging: grants for staged performance obligations",
    "issue-revision: the live issue body, its state and its labels",
    "base-freshness: changes to the lane's paths since lane.base",
    "lane-anchors: symbol and heading anchors in touches and reads",
    "contract-lint: contract rules and decision merges on the edited issue body",
];

/// Reads a context file, refusing one that could misstate the attempt.
pub fn parse_brief_context(bytes: &[u8]) -> Result<RefineBriefContext, String> {
    let context: RefineBriefContext =
        serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
    let initial = context.initial_draft_sha256.as_deref();
    for (field, valid) in [
        ("issue", context.issue > 0),
        ("main", is_sha40(&context.main)),
        ("initial_draft_sha256", initial.is_none_or(is_sha256_hex)),
        (
            "body_revision",
            context.body_revision == sha256_hex(context.body.as_bytes()),
        ),
        ("visual_qa", visual_policy(&context).is_ok()),
    ] {
        if !valid {
            return Err(format!("invalid {field}"));
        }
    }
    Ok(context)
}

fn visual_policy(context: &RefineBriefContext) -> serde_json::Result<Option<VisualQaPolicy>> {
    let policy = context.visual_qa.clone();
    policy.map(serde_json::from_value).transpose()
}

/// Says why `draft` cannot come from the attempt that `context` describes, if it cannot.
pub fn leftover_draft(context: &RefineBriefContext, draft: &str) -> Option<String> {
    let digest = sha256_hex(draft.as_bytes());
    (context.initial_draft_sha256.as_ref() == Some(&digest)).then(|| {
        format!(
            "draft-leftover: draft {digest} was already there when the current brief was written; revise it for that brief first"
        )
    })
}

/// Runs the checks that need no daemon. `pinned_tree` maps each given path that exists at the
/// brief's commit to whether it is a directory.
pub fn validate_draft(
    context: &RefineBriefContext,
    text: &str,
    pinned_tree: impl FnOnce(&BTreeSet<String>) -> Result<BTreeMap<String, bool>, String>,
) -> Result<RefineDraftValidation, serde_json::Error> {
    let policy = visual_policy(context)?;
    let lanes: LanesConfig =
        serde_json::from_value(json!({ "unsupported_commands": context.unsupported_commands }))?;
    let reading = parse_draft(text, context.design);
    let mut findings: Vec<_> = leftover_draft(context, text).into_iter().collect();
    let (mut gaps, mut warnings) = (Vec::new(), Vec::new());
    warnings.extend(reading.design_needed.iter().map(|element| {
        format!("design-needed: {element}; the coordinator files or finds its design issue")
    }));
    match &reading.draft {
        Err(unparsed) => extend_unique(&mut findings, unparsed.iter().cloned()),
        Ok(draft) => {
            let is_owned_design = |path: &str| {
                let directory = path.rsplit_once('/').map(|(directory, _)| directory);
                let policy = directory.zip(policy.as_ref());
                policy.is_some_and(|(directory, policy)| {
                    is_design_directory(directory, &policy.scenario_dir, context.issue)
                })
            };
            gaps = draft_structural_gaps(
                draft,
                is_bug(context.issue_type.as_deref()),
                policy.as_ref(),
                &is_owned_design,
            );
            match pinned_tree(&lane_tree_paths(draft)) {
                Ok(tree) => {
                    let (missing, unverified, _) = lane_path_checks(draft, &context.main, &tree);
                    extend_unique(&mut gaps, missing);
                    warnings.extend(unverified);
                }
                Err(error) => warnings.push(format!(
                    "lane-path-unverified: cannot read the tree at {}: {error}",
                    context.main
                )),
            }
            warnings.extend(preflight_warnings(draft, &context.body, &lanes));
            check_body_choices(&context.body, draft, &mut findings, &mut gaps);
        }
    }
    extend_unique(&mut findings, reading.changed_read_only(&context.body));
    extend_unique(&mut findings, gaps.iter().map(gap_finding));
    Ok(RefineDraftValidation {
        issue: context.issue,
        valid: findings.is_empty(),
        findings,
        gaps,
        warnings,
        deferred_checks: DEFERRED_CHECKS.map(str::to_owned).to_vec(),
    })
}

pub fn gap_finding(gap: &RefineDraftGap) -> String {
    format!("{}: {}", gap.section.as_str(), gap.message)
}

pub fn extend_unique<T: PartialEq>(list: &mut Vec<T>, items: impl IntoIterator<Item = T>) {
    for item in items {
        if !list.contains(&item) {
            list.push(item);
        }
    }
}

pub fn check_body_choices(
    body: &str,
    draft: &ParsedDraft,
    findings: &mut Vec<String>,
    gaps: &mut Vec<RefineDraftGap>,
) -> Option<RefineChoiceChanges> {
    let live_headings = headings(body);
    let mut ambiguous = false;
    for name in ["Choices made", "Foreman"] {
        if live_headings
            .iter()
            .filter(|h| h.level == 2 && heading_matches(&h.text, name))
            .count()
            > 1
        {
            findings.push(format!("ambiguous {name} sections"));
            ambiguous = true;
        }
    }
    if ambiguous {
        return None;
    }

    if let Some(dw) = draft.done_when.as_ref()
        && !draft
            .decisions
            .iter()
            .any(|decision| is_valid_dated_decision_heading(&decision.heading))
        && own_section_text(body, "Done when").unwrap_or_default() != *dw
    {
        gaps.push(RefineDraftGap {
            section: RefineGapSection::DoneWhen,
            rule: "done-when-decision".to_owned(),
            message: "changed Done when needs a dated Decision".to_owned(),
        });
    }

    let existing = own_section_text(body, "Choices made").unwrap_or_default();
    let (choices, missing) = classify_choices(&existing, &draft.own_choices);
    findings.extend(missing.into_iter().map(|t| {
        format!(
            r#"missing existing choice: "{t}"; keep it or declare a Dropped choice with a reason"#
        )
    }));

    let dw_source = draft.done_when.as_ref().map(|dw| {
        format!(
            "## Done when
{dw}"
        )
    });
    let uncovered = coverage_gaps(
        dw_source.as_deref().unwrap_or(body),
        &draft.own_choices,
        &draft.lane,
        body,
    );
    extend_unique(gaps, uncovered);
    gaps.extend(contradiction_gaps(&choices));
    Some(choices)
}
