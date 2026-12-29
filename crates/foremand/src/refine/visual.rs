use super::snapshot::VisualTree;
use crate::error::ForemandResult;
use foreman_contract::config::{GeneratedAcceptance, VisualQaPolicy};
use foreman_contract::glob::matches_glob;
use foreman_contract::lint::visual_qa::{resolves_visual_recipe, scenario_recipe_reference};
pub(super) use foreman_contract::refine::visual::{
    REGRESSION_ELEMENT, declared_scenarios, is_design_directory, visual_acceptance_inputs,
    visual_required_recipes,
};
use foreman_contract::schema::validate_run_surface_reference;
use foreman_contract::sha256::sha256_hex;
use foreman_contract::snapshot::{
    ImageDimensions, ReferenceEvidence, ScenarioEvidence, VisualEvidence,
};
use foreman_git::validate_repo_path;
use foreman_protocol::{RefineDraftGap, RefineGapSection};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

pub(crate) const ALLOWLIST_PATH: &str = ".github/foreman.yml";
pub(super) const MAX_SCENARIOS: usize = 200;
pub(super) const MAX_SCENARIO_BYTES: usize = 1024 * 1024;
const MAX_REFERENCE_BYTES: usize = 32 * 1024 * 1024;

/// The `changed` companions without a `kept` `checks.json` of an associated recipe.
pub(crate) fn unpaired_companions(
    policy: &VisualQaPolicy,
    changed: impl Fn(&str) -> bool,
    kept: impl Fn(&str) -> bool,
) -> impl Iterator<Item = &GeneratedAcceptance> {
    let companions = policy.generated_acceptance.iter().flatten();
    companions.filter(move |companion| {
        changed(&companion.path) && !recipe_checks(companion).any(|checks| kept(&checks))
    })
}

fn recipe_checks(companion: &GeneratedAcceptance) -> impl Iterator<Item = String> {
    let directories = companion.recipes.iter().filter_map(|r| r.rsplit_once('#'));
    directories.map(|(directory, _)| format!("{directory}/checks.json"))
}

/// Names the touches that would keep an acceptance-only pull request from being delegated.
pub(super) fn acceptance_scope_gaps(
    touches: &[String],
    policy: &VisualQaPolicy,
) -> Vec<RefineDraftGap> {
    let unpaired = unpaired_companions(
        policy,
        |companion| covers(touches, companion),
        |checks| covers(touches, checks),
    );
    let mut gaps: Vec<_> = unpaired
        .map(|companion| {
            let checks: BTreeSet<_> = recipe_checks(companion).collect();
            let checks: Vec<_> = checks.into_iter().collect();
            visual_draft_gap(
                "visual-companion-unpaired",
                format!(
                    "{}: also touch the associated {}",
                    companion.path,
                    checks.join(" or ")
                ),
            )
        })
        .collect();
    let scopes = touches.iter().map(|touch| (scope(touch, policy), touch));
    let scopes: Vec<_> = scopes.collect();
    let strongest = scopes.iter().map(|(scope, _)| *scope).max();
    let unmatched = scopes.iter().filter(|(scope, _)| Some(*scope) < strongest);
    gaps.extend(unmatched.map(|(_, path)| {
        let detail = format_args!("{path}: not an acceptance input; split it into another issue");
        visual_draft_gap("visual-acceptance-unmatched", detail)
    }));
    gaps
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Other,
    CoversInput,
    Input,
}

fn scope(touch: &String, policy: &VisualQaPolicy) -> Scope {
    let touch = std::slice::from_ref(touch);
    if !visual_acceptance_inputs(touch, policy).is_empty() {
        return Scope::Input;
    }
    let mut companions = policy.generated_acceptance.iter().flatten();
    let covers_input = covers(touch, ALLOWLIST_PATH)
        || companions.any(|input| covers(touch, &input.path))
        || recipe_directories(policy).iter().any(|directory| {
            ["checks.json", "SKILL.md"]
                .iter()
                .any(|name| covers(touch, &format!("{directory}/{name}")))
        });
    if covers_input && visual_required_recipes(touch, policy).is_empty() {
        Scope::CoversInput
    } else {
        Scope::Other
    }
}

pub(crate) fn recipe_directories(policy: &VisualQaPolicy) -> BTreeSet<&str> {
    let areas = policy.ui_paths.iter().flat_map(|area| &area.recipes);
    let shared = policy.shared_paths.iter().flat_map(|entry| &entry.affects);
    let recipes = areas.chain(shared);
    recipes
        .filter_map(|recipe| recipe.rsplit_once('#').map(|(directory, _)| directory))
        .collect()
}

pub(super) fn allowlist_warning(touches: &[String]) -> Option<String> {
    covers(touches, ALLOWLIST_PATH)
        .then(|| {
            format!(
                "visual-allowlist-modified: {ALLOWLIST_PATH}: Visual QA applies the default-branch policy to this pull request; land policy changes before the work that needs them"
            )
        })
}

fn covers(touches: &[String], path: &str) -> bool {
    touches.iter().any(|touch| {
        let touched = touch
            .split_once('#')
            .map_or(touch.as_str(), |(path, _)| path);
        touched == path || matches_glob(path, touched)
    })
}

pub(super) fn scenario_owned_by(scenario: &Value, issue: u64) -> bool {
    scenario.is_object()
        && scenario
            .get("issue")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .is_none_or(|owner| owner == issue)
}

pub(super) fn scenario_value(scenario: &ScenarioEvidence) -> Option<Value> {
    let text = scenario
        .text
        .as_deref()
        .filter(|_| scenario.error.is_none())?;
    serde_json::from_str(text).ok()
}

pub(super) fn uses_foreign_approved_design(
    scenario: &ScenarioEvidence,
    scenario_dir: &str,
    issue: u64,
) -> bool {
    let Some(value) = scenario_value(scenario) else {
        return false;
    };
    value.pointer("/reference/kind").and_then(Value::as_str) == Some("approved_design")
        && value.get("issue").and_then(Value::as_u64) != Some(issue)
        && !scenario
            .path
            .rsplit_once('/')
            .is_some_and(|(directory, _)| is_design_directory(directory, scenario_dir, issue))
}

pub(super) fn visual_draft_gap(rule: &str, detail: impl Display) -> RefineDraftGap {
    RefineDraftGap {
        section: RefineGapSection::ChoicesMade,
        rule: rule.to_owned(),
        message: format!("{rule}: {detail}"),
    }
}

pub(super) fn visual_evidence_gaps(
    evidence: Option<&VisualEvidence>,
    declared: &[String],
    issue: u64,
    required: Option<&BTreeSet<String>>,
) -> Vec<RefineDraftGap> {
    let unvalidated = || {
        visual_draft_gap(
            "visual-scenario-unvalidated",
            "visual validation evidence is unavailable or unverified",
        )
    };
    let Some(evidence) = evidence else {
        return vec![unvalidated()];
    };
    let mut gaps = Vec::new();
    let mut verified = BTreeSet::new();
    let mut covered = BTreeSet::new();
    for scenario in &evidence.scenarios {
        let Some(value) = scenario_value(scenario) else {
            continue;
        };
        let path = &scenario.path;
        let owned = scenario_owned_by(&value, issue);
        if !owned {
            gaps.push(visual_draft_gap(
                "visual-scenario-invalid",
                format_args!("{path}: names_other_issue"),
            ));
        }
        let Some(recipe) = value.pointer("/recipe/reference").and_then(Value::as_str) else {
            continue;
        };
        let resolved = validate_run_surface_reference(recipe)
            && resolves_visual_recipe(recipe, &evidence.recipes);
        if !resolved {
            gaps.push(visual_draft_gap(
                "visual-recipe-unresolved",
                format_args!("{path}: {recipe}"),
            ));
        }
        if !verified_reference(scenario, &value) {
            continue;
        }
        verified.insert(path);
        if owned && resolved {
            covered.insert(recipe.to_owned());
        }
    }
    if declared.is_empty() || declared.iter().any(|path| !verified.contains(path)) {
        gaps.push(unvalidated());
    }
    if let Some(required) = required.filter(|_| !declared.is_empty()) {
        gaps.extend(
            required
                .difference(&covered)
                .map(|recipe| visual_draft_gap("visual-scenario-missing", recipe)),
        );
    }
    gaps
}

fn verified_reference(scenario: &ScenarioEvidence, declaration: &Value) -> bool {
    let Some(reference) = &scenario.reference else {
        return false;
    };
    if reference.error.is_some() || matches!(reference.image, Some(None)) {
        return false;
    }
    let expected = declaration.pointer("/reference/sha256");
    reference
        .digest
        .as_deref()
        .is_some_and(|digest| expected.is_none_or(|value| value == digest))
}

pub(super) async fn load_visual_evidence(
    mut tree: VisualTree<'_>,
    scenario_dir: &str,
    declared: &[String],
    required: &BTreeSet<String>,
) -> ForemandResult<VisualEvidence> {
    let prefix = format!("{scenario_dir}/");
    let mut seen = BTreeSet::new();
    let mut scenarios = Vec::with_capacity(declared.len().min(MAX_SCENARIOS));
    for path in declared
        .iter()
        .filter(|path| seen.insert(path.as_str()))
        .take(MAX_SCENARIOS)
    {
        scenarios.push(read_scenario(&mut tree, path, &prefix).await?);
    }
    let directories: BTreeSet<_> = scenarios
        .iter()
        .filter_map(|scenario| scenario_recipe_reference(scenario.text.as_deref()))
        .chain(required.iter().cloned())
        .filter_map(|recipe| recipe.split_once('#').map(|(dir, _)| dir.to_owned()))
        .collect();
    let mut recipes = BTreeMap::new();
    for directory in directories {
        let path = format!("{directory}/checks.json");
        let bytes = tree.read(&path, MAX_SCENARIO_BYTES).await?;
        let checks = bytes.and_then(|bytes| {
            let value: Value = serde_json::from_slice(&bytes).ok()?;
            let ids = value["checks"]
                .as_array()?
                .iter()
                .filter_map(|check| check["id"].as_str().map(str::to_owned));
            Some(ids.collect())
        });
        recipes.insert(directory, checks);
    }
    Ok(VisualEvidence {
        scenarios,
        recipes,
        full_viewport_checks: None,
        design_directories: None,
    })
}

async fn read_scenario(
    tree: &mut VisualTree<'_>,
    path: &str,
    prefix: &str,
) -> ForemandResult<ScenarioEvidence> {
    let mut scenario = ScenarioEvidence {
        path: path.to_owned(),
        text: None,
        reference: None,
        error: None,
    };
    if !path.starts_with(prefix) || !path.ends_with(".json") || validate_repo_path(path).is_err() {
        scenario.error = Some("invalid scenario path".to_owned());
        return Ok(scenario);
    }
    scenario.text = tree
        .read(path, MAX_SCENARIO_BYTES)
        .await?
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let Some(text) = &scenario.text else {
        scenario.error = Some("scenario missing or unreadable".to_owned());
        return Ok(scenario);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Map<String, Value>>(text) else {
        scenario.error = Some("invalid scenario JSON".to_owned());
        return Ok(scenario);
    };
    if let Some(reference_path) = value
        .get("reference")
        .and_then(|reference| reference.get("path"))
        .and_then(Value::as_str)
    {
        scenario.reference = Some(read_reference(tree, &scenario.path, reference_path).await?);
    }
    Ok(scenario)
}

fn resolve_reference_path(scenario: &str, reference: &str) -> Option<String> {
    let (directory, _) = scenario.rsplit_once('/')?;
    if reference.is_empty() || reference.starts_with('/') || reference.contains('\\') {
        return None;
    }
    let mut segments = Vec::new();
    for segment in reference.split('/') {
        match segment {
            "." | "" => (),
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    let path = format!("{directory}/{}", segments.join("/"));
    validate_repo_path(&path).ok().map(|()| path)
}

async fn read_reference(
    tree: &mut VisualTree<'_>,
    scenario: &str,
    reference_path: &str,
) -> ForemandResult<ReferenceEvidence> {
    let mut reference = ReferenceEvidence {
        path: reference_path.to_owned(),
        digest: None,
        error: None,
        image: None,
    };
    let Some(path) = resolve_reference_path(scenario, reference_path) else {
        reference.error =
            Some("reference path must stay beneath the scenario directory".to_owned());
        return Ok(reference);
    };
    reference.path = path;
    if let Some(bytes) = tree.read(&reference.path, MAX_REFERENCE_BYTES).await? {
        reference.digest = Some(sha256_hex(&bytes));
        reference.image = Some(png_dimensions(&bytes));
    } else {
        reference.error = Some("reference missing or unreadable".to_owned());
    }
    Ok(reference)
}

fn png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let dimensions = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?;
    let width = u32::from_be_bytes(dimensions.get(..4)?.try_into().ok()?);
    let height = u32::from_be_bytes(dimensions.get(4..8)?.try_into().ok()?);
    (width > 0 && height > 0).then_some(ImageDimensions {
        width: width.into(),
        height: height.into(),
    })
}
