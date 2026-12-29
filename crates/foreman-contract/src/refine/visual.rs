use super::choices::parse_unordered_bullet;
use crate::body::{FenceIndent, FenceLine, FenceScanner, normalize_lines, section};
use crate::config::VisualQaPolicy;
use crate::glob::matches_glob;
use foreman_protocol::refine_measure::{unwrap_label, unwrap_path};
use std::collections::BTreeSet;

pub const REGRESSION_ELEMENT: &str = "none (regression check)";

struct ScenarioSpan {
    index: usize,
    indent: usize,
}

pub fn scenario_elements(choices: &str) -> Vec<(String, Vec<String>)> {
    let mut scenarios: Vec<(String, Vec<String>)> = Vec::new();
    let mut current: Option<ScenarioSpan> = None;
    let mut scan = FenceScanner::new(FenceIndent::Any);
    for line in normalize_lines(choices) {
        let state = scan.scan(&line);
        if state == FenceLine::Open
            && let Some(span) = &current
        {
            let line_ind = line.len() - line.trim_start().len();
            if line_ind <= span.indent {
                current = None;
            }
        }
        if state != FenceLine::Outside {
            continue;
        }
        let ind = line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let trimmed_start = line.get(ind..).unwrap_or("");
        let label = parse_unordered_bullet(&line).map(|(_, content)| unwrap_label(content));
        if let Some(rest) = label
            .as_deref()
            .and_then(|l| l.strip_prefix("Visual scenario:"))
        {
            let path = unwrap_path(rest.trim());
            if !path.is_empty() && !path.contains(char::is_whitespace) {
                scenarios.push((path, Vec::new()));
                current = Some(ScenarioSpan {
                    index: scenarios.len() - 1,
                    indent: ind,
                });
                continue;
            }
        }
        if let Some(span) = &current {
            let is_bullet = parse_unordered_bullet(&line).is_some();
            if !line.trim().is_empty() && (ind <= span.indent || is_bullet) {
                current = None;
            } else if ind > span.indent
                && let Some(elem) = unwrap_label(trimmed_start).strip_prefix("Rendered element:")
            {
                let elem = elem.trim();
                if !elem.is_empty() {
                    scenarios[span.index].1.push(elem.to_owned());
                }
            }
        }
    }
    scenarios
}

pub fn declared_scenarios(text: &str) -> Vec<String> {
    let Some(choices) = section(text, "Choices made") else {
        return Vec::new();
    };
    scenario_elements(&choices.content)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

fn touch_path(touch: &str) -> &str {
    touch.split_once('#').map_or(touch, |(path, _)| path)
}

pub fn visual_required_recipes(touches: &[String], policy: &VisualQaPolicy) -> BTreeSet<String> {
    visual_recipes_for_paths(touches.iter().map(|touch| touch_path(touch)), policy)
}

pub fn visual_recipes_for_paths<'a>(
    paths: impl Iterator<Item = &'a str>,
    policy: &VisualQaPolicy,
) -> BTreeSet<String> {
    let non_exempt: Vec<&str> = paths
        .filter(|path| {
            !policy.exemptions.iter().any(|entry| {
                entry
                    .reason
                    .as_deref()
                    .is_some_and(|r| !r.trim().is_empty())
                    && entry.paths.iter().any(|glob| matches_glob(path, glob))
            })
        })
        .collect();
    let matches_any = |patterns: &[String]| -> bool {
        non_exempt
            .iter()
            .any(|path| patterns.iter().any(|glob| matches_glob(path, glob)))
    };
    let mut recipes = BTreeSet::new();
    for area in &policy.ui_paths {
        if matches_any(&area.paths) {
            for r in &area.recipes {
                recipes.insert(r.clone());
            }
        }
    }
    for entry in &policy.shared_paths {
        if matches_any(&entry.paths) {
            for r in &entry.affects {
                recipes.insert(r.clone());
            }
        }
    }
    recipes
}

pub fn visual_acceptance_inputs<'a>(
    touches: &'a [String],
    policy: &VisualQaPolicy,
) -> Vec<&'a String> {
    let matches = visual_acceptance_matcher(policy);
    touches
        .iter()
        .filter(|touch| matches(touch_path(touch)))
        .collect()
}

pub fn visual_acceptance_matcher(policy: &VisualQaPolicy) -> impl Fn(&str) -> bool + '_ {
    let scenario_prefix = format!("{}/", policy.scenario_dir);
    let generated = policy.generated_acceptance.as_deref().unwrap_or(&[]);
    let recipe_dirs: BTreeSet<_> = policy
        .ui_paths
        .iter()
        .flat_map(|area| &area.recipes)
        .chain(policy.shared_paths.iter().flat_map(|entry| &entry.affects))
        .map(|recipe| touch_path(recipe))
        .collect();
    move |path| {
        path == ".github/foreman.yml"
            || path.starts_with(&scenario_prefix)
            || generated.iter().any(|g| g.path == path)
            || path
                .strip_suffix("/checks.json")
                .or_else(|| path.strip_suffix("/SKILL.md"))
                .is_some_and(|dir| recipe_dirs.contains(dir))
    }
}

pub fn is_design_directory(path: &str, scenario_dir: &str, issue: u64) -> bool {
    path.strip_prefix(&format!("{scenario_dir}/designs/{issue}-"))
        .is_some_and(|slug| {
            !slug.is_empty() && !slug.contains('/') && !slug.contains(char::is_whitespace)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn required_visual_recipes_match_anchored_touches() -> Result<(), serde_json::Error> {
        let policy = serde_json::from_value(json!({
            "scenario_dir": "scenarios",
            "ui_paths": [{"paths": ["src/ui/home.tsx"], "recipes": ["recipes/ui#main"]}]
        }))?;
        let touches = ["src/ui/home.tsx#Home".to_owned()];
        assert_eq!(
            visual_required_recipes(&touches, &policy),
            BTreeSet::from(["recipes/ui#main".to_owned()])
        );
        Ok(())
    }
}
