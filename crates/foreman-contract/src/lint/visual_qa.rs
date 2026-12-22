//! Visual QA contract lint rules.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::config::VisualQaPolicy;
use crate::glob::matches_glob;
use crate::lint::{Finding, RuleId, finding};
use crate::schema::validate_run_surface_reference;
use crate::snapshot::VisualEvidence;

/// Extracts a valid `recipe.reference` string from a scenario JSON text, if present.
pub fn scenario_recipe_reference(text: Option<&str>) -> Option<String> {
    let raw = text?;
    let val: Value = serde_json::from_str(raw).ok()?;
    let reference = val.get("recipe")?.get("reference")?.as_str()?;
    if validate_run_surface_reference(reference) {
        Some(reference.to_owned())
    } else {
        None
    }
}

/// Returns whether `<dir>#<id>` resolves in `recipes`.
pub fn resolves_visual_recipe(
    reference: &str,
    recipes: &BTreeMap<String, Option<Vec<String>>>,
) -> bool {
    let Some((directory, id)) = reference.split_once('#') else {
        return false;
    };
    recipes
        .get(directory)
        .and_then(|opt| opt.as_ref())
        .is_some_and(|ids| ids.iter().any(|candidate| candidate == id))
}

fn check_duplicates<'a, I>(values: I, context: &str, out: &mut Vec<Finding>)
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen = HashSet::new();
    for value in values {
        if !seen.insert(value) {
            out.push(finding(
                RuleId::VisualEntryDuplicate,
                "repo",
                format!("{context} repeats {value}"),
            ));
        }
    }
}

fn sorted_strs(values: &[String]) -> Vec<&str> {
    let mut out: Vec<&str> = values.iter().map(String::as_str).collect();
    out.sort_unstable();
    out
}

type StringListField<T> = (&'static str, fn(&T) -> &[String]);

fn check_entry_duplicates<T>(
    entries: &[T],
    context: &str,
    key_fn: impl Fn(&T) -> Value,
    lists: &[StringListField<T>],
    out: &mut Vec<Finding>,
) {
    let keys: Vec<String> = entries.iter().map(|e| key_fn(e).to_string()).collect();
    check_duplicates(keys.iter().map(String::as_str), context, out);
    for entry in entries {
        for &(sub_ctx, getter) in lists {
            check_duplicates(getter(entry).iter().map(String::as_str), sub_ctx, out);
        }
    }
}

/// Evaluates all `visual-*` lint rules against a repository's `visual_qa` policy and
/// optional [`VisualEvidence`].
pub fn visual_qa_findings(
    policy: &VisualQaPolicy,
    evidence: Option<&VisualEvidence>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    check_companions(policy, evidence, &mut out);
    check_policy_entries(policy, &mut out);
    if let Some(evidence) = evidence {
        check_recipe_coverage(policy, evidence, &mut out);
        check_scenario_images(evidence, &mut out);
    }
    out
}

fn check_companions(
    policy: &VisualQaPolicy,
    evidence: Option<&VisualEvidence>,
    out: &mut Vec<Finding>,
) {
    let mut invalid_companion = |message: String| {
        out.push(finding(RuleId::VisualCompanionInvalid, "repo", message));
    };

    let policy_recipes: HashSet<&str> = policy
        .ui_paths
        .iter()
        .flat_map(|entry| entry.recipes.iter().map(String::as_str))
        .chain(
            policy
                .shared_paths
                .iter()
                .flat_map(|entry| entry.affects.iter().map(String::as_str)),
        )
        .collect();

    let directories: HashSet<_> = policy_recipes
        .iter()
        .filter_map(|recipe| recipe.split_once('#').map(|(dir, _)| dir))
        .chain(
            evidence
                .into_iter()
                .flat_map(|ev| ev.recipes.keys().map(String::as_str)),
        )
        .collect();

    let mut companion_paths: HashSet<&str> = HashSet::new();
    for entry in policy.generated_acceptance.as_deref().unwrap_or(&[]) {
        if !companion_paths.insert(entry.path.as_str()) {
            invalid_companion(format!("{}: repeated companion path", entry.path));
        }
        let overlaps_dir = std::iter::once(policy.scenario_dir.as_str())
            .chain(directories.iter().copied())
            .any(|dir| {
                entry.path == dir
                    || (entry.path.starts_with(dir)
                        && entry.path.as_bytes().get(dir.len()) == Some(&b'/'))
            });
        if overlaps_dir {
            invalid_companion(format!(
                "{}: overlaps a scenario or recipe directory",
                entry.path
            ));
        }
        let matches_mapping = policy
            .ui_paths
            .iter()
            .flat_map(|m| m.paths.iter())
            .chain(policy.shared_paths.iter().flat_map(|m| m.paths.iter()))
            .any(|glob| matches_glob(&entry.path, glob));
        if matches_mapping {
            invalid_companion(format!(
                "{}: matches a UI or shared-path mapping",
                entry.path
            ));
        }
        let mut seen_recipes: HashSet<&str> = HashSet::new();
        for recipe in &entry.recipes {
            if !seen_recipes.insert(recipe.as_str()) {
                invalid_companion(format!("{}: repeated recipe {recipe}", entry.path));
            }
            if !policy_recipes.contains(recipe.as_str()) {
                invalid_companion(format!("{}: non-policy recipe {recipe}", entry.path));
            } else if let Some(ev) = evidence
                && !resolves_visual_recipe(recipe, &ev.recipes)
            {
                invalid_companion(format!("{}: unresolved recipe {recipe}", entry.path));
            }
        }
    }
}

fn check_policy_entries(policy: &VisualQaPolicy, out: &mut Vec<Finding>) {
    let area_recipes: HashSet<&str> = policy
        .ui_paths
        .iter()
        .flat_map(|area| area.recipes.iter().map(String::as_str))
        .collect();
    for shared in &policy.shared_paths {
        for reference in &shared.affects {
            if !area_recipes.contains(reference.as_str()) {
                out.push(finding(
                    RuleId::VisualAffectsOrphan,
                    "repo",
                    format!("{reference} affects no UI area"),
                ));
            }
        }
    }

    for exemption in &policy.exemptions {
        if exemption
            .reason
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            out.push(finding(
                RuleId::VisualExemptionReasonMissing,
                "repo",
                format!(
                    "exemption for {} lacks a reason",
                    exemption.paths.join(", ")
                ),
            ));
        }
    }

    check_entry_duplicates(
        &policy.ui_paths,
        "ui_paths",
        |e| {
            serde_json::json!([
                ["paths", sorted_strs(&e.paths)],
                ["recipes", sorted_strs(&e.recipes)]
            ])
        },
        &[
            ("ui_paths.paths", |e| &e.paths),
            ("ui_paths.recipes", |e| &e.recipes),
        ],
        out,
    );
    check_entry_duplicates(
        &policy.shared_paths,
        "shared_paths",
        |e| {
            serde_json::json!([
                ["affects", sorted_strs(&e.affects)],
                ["paths", sorted_strs(&e.paths)]
            ])
        },
        &[
            ("shared_paths.paths", |e| &e.paths),
            ("shared_paths.affects", |e| &e.affects),
        ],
        out,
    );
    check_entry_duplicates(
        &policy.exemptions,
        "exemptions",
        |e| match &e.reason {
            Some(reason) => {
                serde_json::json!([["paths", sorted_strs(&e.paths)], ["reason", reason]])
            }
            None => serde_json::json!([["paths", sorted_strs(&e.paths)]]),
        },
        &[("exemptions.paths", |e| &e.paths)],
        out,
    );
}

fn check_recipe_coverage(policy: &VisualQaPolicy, ev: &VisualEvidence, out: &mut Vec<Finding>) {
    let mut seen = HashSet::new();
    let scenario_recipes: Vec<String> = ev
        .scenarios
        .iter()
        .filter_map(|scenario| scenario_recipe_reference(scenario.text.as_deref()))
        .filter(|reference| seen.insert(reference.clone()))
        .collect();
    let scenario_recipe_set: HashSet<&str> = scenario_recipes.iter().map(String::as_str).collect();

    for area in &policy.ui_paths {
        if !area
            .recipes
            .iter()
            .any(|reference| scenario_recipe_set.contains(reference.as_str()))
        {
            out.push(finding(
                RuleId::VisualAreaUncovered,
                "repo",
                format!("no scenario covers {}", area.paths.join(", ")),
            ));
        }
    }

    let mut checked = HashSet::new();
    let references = policy
        .ui_paths
        .iter()
        .flat_map(|area| &area.recipes)
        .chain(&scenario_recipes);
    for reference in references {
        if checked.insert(reference) && !resolves_visual_recipe(reference, &ev.recipes) {
            out.push(finding(
                RuleId::VisualRecipeUnresolved,
                "repo",
                format!("{reference} has no valid recipe check"),
            ));
        }
    }
    if let Some(full_viewport) = ev.full_viewport_checks.as_ref() {
        for reference in &scenario_recipes {
            if !resolves_visual_recipe(reference, &ev.recipes) {
                continue;
            }
            let Some((directory, id)) = reference.split_once('#') else {
                continue;
            };
            let covered = full_viewport
                .get(directory)
                .is_some_and(|checks| checks.iter().any(|c| c == id));
            if !covered {
                out.push(finding(
                    RuleId::VisualCheckNoFullCapture,
                    "repo",
                    format!("{reference} has no full-viewport screenshot capture"),
                ));
            }
        }
    }
}

fn check_scenario_images(ev: &VisualEvidence, out: &mut Vec<Finding>) {
    for scenario in &ev.scenarios {
        if let Some(ref error) = scenario.error {
            out.push(finding(
                RuleId::VisualEvidenceUnreadable,
                "repo",
                format!("{}: {error}", scenario.path),
            ));
        }
        let Some(ref reference) = scenario.reference else {
            continue;
        };
        if let Some(ref error) = reference.error {
            out.push(finding(
                RuleId::VisualEvidenceUnreadable,
                "repo",
                format!("{}: {error}", reference.path),
            ));
            continue;
        }
        if matches!(reference.image, Some(None)) && reference.digest.is_some() {
            out.push(finding(
                RuleId::VisualReferenceNotPng,
                "repo",
                format!(
                    "{}: {} has no valid PNG header",
                    scenario.path, reference.path
                ),
            ));
        }
        let Some(Some(image)) = reference.image else {
            continue;
        };
        let Some((expected_w, expected_h)) = expected_reference_size(scenario.text.as_deref())
        else {
            continue;
        };
        if image.width != expected_w || image.height != expected_h {
            out.push(finding(
                RuleId::VisualReferenceSizeMismatch,
                "repo",
                format!(
                    "{}: expected {}x{}, actual {}x{}",
                    scenario.path, expected_w, expected_h, image.width, image.height
                ),
            ));
        }
    }
}

fn expected_reference_size(text: Option<&str>) -> Option<(u64, u64)> {
    let parsed: Value = serde_json::from_str(text?).ok()?;
    let viewport = parsed.get("viewport")?;
    let positive_number = |key| {
        viewport
            .get(key)?
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
    };
    let width = positive_number("width")?;
    let height = positive_number("height")?;
    let scale = positive_number("scale")?;
    Some((
        (width * scale).round() as u64,
        (height * scale).round() as u64,
    ))
}
