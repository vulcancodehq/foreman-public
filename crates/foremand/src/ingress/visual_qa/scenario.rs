use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use foreman_contract::schema::validate_run_surface_reference;
use foreman_contract::sha256::{canonical_json_digest, sha256_hex};
use foreman_protocol::diag::{MAX_REPLAY_TIMEOUT_SECS, VisualState};
use foreman_protocol::{is_clean_relative_path, is_zero_sha, validate_commit_sha};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use super::incomplete_answer;
use super::steps::{Scope, capture_steps};
use super::tree::{Tree, answered_object, file_text};
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;

pub(super) const MAX_SCENARIO_BYTES: usize = 1024 * 1024;
const MAX_REFERENCE_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_SCREEN_TIMEOUT_SECS: u64 = 120;
const RECIPE_SCREEN_OVERHEAD_SECS: u64 = 180;

#[derive(Serialize)]
pub(super) struct Obligation {
    pub(super) recipe: String,
    pub(super) scenario: String,
    pub(super) review_id: String,
}

pub(super) struct Screen {
    recipe: String,
    scenario: String,
    identity: Value,
    params: Value,
}

impl Screen {
    pub(super) fn obligation(&self, head: &str) -> Obligation {
        Obligation {
            recipe: self.recipe.clone(),
            scenario: self.scenario.clone(),
            review_id: self.review_id(head),
        }
    }

    fn review_id(&self, head: &str) -> String {
        let mut identity = self.identity.clone();
        identity["implementation"] = json!({"commit": head});
        canonical_json_digest(&identity)
    }

    pub(super) fn params(&self, head: &str) -> Value {
        let mut params = self.params.clone();
        params["review_id"] = self.review_id(head).into();
        params["run_name"] = uuid::Uuid::new_v4().simple().to_string().into();
        params
    }

    pub(super) fn wire_bytes(&self) -> ForemandResult<usize> {
        Ok(serde_json::to_vec(&self.params)?.len() + 128)
    }

    pub(super) fn recipe_revision(&self) -> Option<&str> {
        self.params["recipe_revision"].as_str()
    }

    pub(super) fn warn_rejected(&self, repo: &str, reason: &str) {
        warn_rejected(repo, &self.scenario, &self.recipe, reason);
    }
}

#[derive(Deserialize)]
struct Viewport {
    width: u32,
    height: u32,
    scale: f64,
}

pub(super) struct Scenario {
    declaration: Value,
    pub(super) path: String,
    pub(super) recipe: String,
    pub(super) issue: Option<u64>,
    pub(super) reference_path: String,
    viewport: Viewport,
    scope: Scope,
}

impl Scenario {
    pub(super) fn parse(repo: &str, path: String, raw: &[u8]) -> Option<Self> {
        let declaration: Value = match serde_json::from_slice(raw) {
            Ok(value) => value,
            Err(_) => {
                warn_rejected(repo, &path, "", "invalid scenario JSON");
                return None;
            }
        };
        let recipe = declaration
            .pointer("/recipe/reference")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let parse = || {
            if declaration["version"] != 1
                || declaration["repository"]
                    .as_str()
                    .is_none_or(|source| !repo.eq_ignore_ascii_case(source))
                || declaration.get("native").is_some()
            {
                return Err("unsupported scenario version, repository or platform");
            }
            if !validate_run_surface_reference(&recipe) {
                return Err("invalid recipe reference");
            }
            let viewport = Viewport::deserialize(&declaration["viewport"])
                .ok()
                .filter(|viewport| {
                    (1..=8192).contains(&viewport.width)
                        && (1..=8192).contains(&viewport.height)
                        && (0.01..=4.0).contains(&viewport.scale)
                })
                .ok_or("invalid viewport")?;
            let issue = declaration
                .get("issue")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|&n| n > 0)
                        .ok_or("invalid scenario issue")
                })
                .transpose()?;
            let reference_path = declaration
                .pointer("/reference/path")
                .and_then(Value::as_str)
                .and_then(|reference| reference_path(&path, reference))
                .ok_or("invalid reference PNG path")?;
            let scope = declaration
                .pointer("/reference/scope")
                .filter(|value| !value.is_null())
                .map(Scope::deserialize)
                .transpose()
                .map_err(|_| "invalid reference scope")?
                .unwrap_or_default();
            Ok((viewport, issue, reference_path, scope))
        };
        let (viewport, issue, reference_path, scope) = parse()
            .inspect_err(|reason| warn_rejected(repo, &path, &recipe, reason))
            .ok()?;
        Some(Self {
            declaration,
            path,
            recipe,
            issue,
            reference_path,
            viewport,
            scope,
        })
    }

    pub(super) fn recipe_revision(&self) -> Option<&str> {
        self.declaration
            .pointer("/recipe/revision")
            .and_then(Value::as_str)
    }

    pub(super) fn state_id(&self) -> Option<&str> {
        self.declaration
            .pointer("/state/id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
    }

    pub(super) async fn screen(
        mut self,
        github: &GitHubGateway<'_>,
        tree: &mut Tree<'_>,
        trusted_sha: &str,
    ) -> ForemandResult<Option<Screen>> {
        let Some(revision) = self
            .recipe_pin(github, trusted_sha)
            .await
            .inspect_err(|error| {
                self.warn_rejected(github.repo(), &error.to_string());
            })?
        else {
            self.warn_rejected(
                github.repo(),
                "recipe revision is missing or is not trusted",
            );
            return Ok(None);
        };
        let Some((dir, check_id)) = self.recipe.split_once('#') else {
            self.warn_rejected(github.repo(), "recipe check id is missing");
            return Ok(None);
        };
        let recipe_path = format!("{dir}/checks.json");
        let raw = file_text(github, &revision, &recipe_path)
            .await
            .inspect_err(|error| {
                self.warn_rejected(github.repo(), &error.to_string());
            })?;
        let Some(recipe) = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        else {
            self.warn_rejected(github.repo(), "pinned recipe is missing or invalid JSON");
            return Ok(None);
        };
        let Some(check) = recipe["checks"]
            .as_array()
            .and_then(|checks| checks.iter().find(|check| check["id"] == check_id))
            .filter(|_| recipe["environment"] == "isolated")
        else {
            self.warn_rejected(
                github.repo(),
                "pinned isolated recipe does not contain the check",
            );
            return Ok(None);
        };
        let Some(reference) = tree
            .read(&self.reference_path, MAX_REFERENCE_BYTES)
            .await
            .inspect_err(|error| self.warn_rejected(github.repo(), &error.to_string()))?
            .filter(|png| self.valid_reference(png))
        else {
            self.warn_rejected(
                github.repo(),
                "reference PNG is missing or does not match the declaration",
            );
            return Ok(None);
        };
        Ok(self
            .make_screen(
                (&revision, &recipe_path),
                &recipe["launch"],
                check,
                &reference,
            )
            .inspect_err(|reason| self.warn_rejected(github.repo(), reason))
            .ok())
    }

    pub(super) fn warn_rejected(&self, repo: &str, reason: &str) {
        warn_rejected(repo, &self.path, &self.recipe, reason);
    }

    pub(super) fn owner(&self, scenario_dir: &str) -> Option<u64> {
        self.issue
            .or_else(|| design_owner(&self.path, scenario_dir))
    }

    async fn recipe_pin(
        &self,
        github: &GitHubGateway<'_>,
        trusted_sha: &str,
    ) -> ForemandResult<Option<String>> {
        let Some(raw) = self.recipe_revision() else {
            return Ok(None);
        };
        if raw == "declaration" {
            const QUERY: &str = "query VisualQaDeclarationPin($owner: String!, $repo: String!, $sha: String!, $path: String!) { repository(owner: $owner, name: $repo) { object(expression: $sha) { ... on Commit { history(first: 1, path: $path) { nodes { oid } } } } } }";
            let data = github
                .repo_query(QUERY, json!({"sha": trusted_sha, "path": self.path}))
                .await?;
            let incomplete = || incomplete_answer("declaration history");
            let commit = answered_object(&data, "Commit")?.ok_or_else(incomplete)?;
            let history = commit["history"]["nodes"].as_array();
            return history
                .ok_or_else(incomplete)?
                .first()
                .map(|declared| {
                    let oid = declared["oid"].as_str().and_then(validate_commit_sha);
                    oid.filter(|sha| !is_zero_sha(sha)).ok_or_else(incomplete)
                })
                .transpose();
        }
        let Some(revision) = validate_commit_sha(raw).filter(|sha| !is_zero_sha(sha)) else {
            return Ok(None);
        };
        if revision != trusted_sha
            && github.compare(&revision, trusted_sha).await?.relation()? != Some("ahead")
        {
            return Ok(None);
        }
        Ok(Some(revision))
    }

    fn valid_reference(&self, bytes: &[u8]) -> bool {
        let reference = &self.declaration["reference"];
        let viewport = &self.viewport;
        reference["unavailable"] != true
            && matches!(
                reference["kind"].as_str(),
                Some("approved_design" | "accepted_regression_baseline")
            )
            && reference["sha256"] == sha256_hex(bytes)
            && png_dimensions(bytes).is_some_and(|(width, height)| {
                let expected_width = f64::from(viewport.width) * viewport.scale;
                let expected_height = f64::from(viewport.height) * viewport.scale;
                match self.scope {
                    Scope::Viewport => width == expected_width && height == expected_height,
                    Scope::FullPage => width >= expected_width && height >= expected_height,
                    Scope::Region => width > 0.0 && height > 0.0,
                }
            })
    }

    fn make_screen(
        &mut self,
        (revision, recipe_path): (&str, &str),
        launch: &Value,
        check: &Value,
        png: &[u8],
    ) -> Result<Screen, String> {
        let declaration = &mut self.declaration;
        let command = Vec::<String>::deserialize(&check["drive"]["argv"])
            .map_err(|_| "invalid recipe drive argv")?;
        if command.first().is_none_or(|value| value.trim().is_empty()) {
            return Err("empty recipe drive argv".into());
        }
        if check["state"] != declaration["state"]
            || check["fixture"] != declaration["fixture"]["identity"]
            || check["fixture"]
                .as_str()
                .is_none_or(|fixture| fixture.trim().is_empty())
        {
            return Err("recipe state or fixture differs from the declaration".into());
        }
        let state = VisualState::deserialize(&declaration["state"])
            .ok()
            .filter(VisualState::is_valid)
            .ok_or("invalid scenario state")?;
        let details = Vec::<String>::deserialize(&declaration["acceptance"]["details"])
            .map_err(|_| "invalid acceptance details")?;
        let differences =
            Vec::<Difference>::deserialize(&declaration["acceptance"]["accepted_differences"])
                .map_err(|_| "invalid accepted differences")?;
        let scenario_id = sha256_hex(self.path.as_bytes());
        let viewport = &self.viewport;
        let viewport_key = format!("{}x{}@{}", viewport.width, viewport.height, viewport.scale);
        let steps = capture_steps(check, self.scope)?;
        let is_passing_baseline = declaration
            .pointer("/reference/kind")
            .and_then(Value::as_str)
            == Some("accepted_regression_baseline");
        let identity = declaration
            .as_object_mut()
            .ok_or("invalid scenario declaration")?;
        identity.remove("version");
        identity.remove("evaluator");
        identity
            .get_mut("reference")
            .and_then(Value::as_object_mut)
            .ok_or("invalid scenario reference")?
            .remove("path");
        identity
            .get_mut("recipe")
            .and_then(Value::as_object_mut)
            .ok_or("invalid scenario recipe")?
            .insert("revision".into(), json!(revision));
        identity.remove("implementation");
        let stable_id = canonical_json_digest(declaration);
        let params = json!({
            "scenario_id": scenario_id, "stable_id": stable_id, "viewport_key": viewport_key,
            "capture_command": command, "recipe_path": recipe_path, "recipe_revision": revision,
            "timeout_secs": screen_timeout_secs(launch),
            "check_id": check["id"], "state": state,
            "reference_png_b64": B64.encode(png),
            "reference_is_passing_baseline": is_passing_baseline,
            "acceptance_details": details, "accepted_differences": differences.into_iter()
                .map(|entry| format!("{}: {}", entry.id, entry.reason)).collect::<Vec<_>>(),
            "steps": steps, "viewport_width": viewport.width, "viewport_height": viewport.height,
            "device_scale_factor": viewport.scale,
        });
        Ok(Screen {
            recipe: self.recipe.clone(),
            scenario: self.path.clone(),
            identity: declaration.clone(),
            params,
        })
    }
}

fn screen_timeout_secs(launch: &Value) -> u64 {
    launch["timeoutSeconds"]
        .as_u64()
        .or_else(|| launch["timeout_secs"].as_u64())
        .map_or(DEFAULT_SCREEN_TIMEOUT_SECS, |seconds| {
            seconds
                .saturating_add(RECIPE_SCREEN_OVERHEAD_SECS)
                .clamp(DEFAULT_SCREEN_TIMEOUT_SECS, MAX_REPLAY_TIMEOUT_SECS)
        })
}

pub(super) fn warn_rejected(repo: &str, path: &str, recipe: &str, reason: &str) {
    warn!(%repo, scenario_path = %path, %recipe, %reason, "Visual QA evidence rejected");
}

pub(super) fn design_owner(path: &str, scenario_dir: &str) -> Option<u64> {
    let relative = path.strip_prefix(scenario_dir)?.strip_prefix("/designs/")?;
    let (directory, _) = relative.split_once('/')?;
    directory
        .split_once('-')?
        .0
        .parse::<u64>()
        .ok()
        .filter(|&issue| issue > 0)
}

#[derive(Deserialize)]
struct Difference {
    id: String,
    reason: String,
}

fn png_dimensions(bytes: &[u8]) -> Option<(f64, f64)> {
    let dimensions = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?;
    let width = u32::from_be_bytes(dimensions.get(..4)?.try_into().ok()?);
    let height = u32::from_be_bytes(dimensions.get(4..8)?.try_into().ok()?);
    Some((f64::from(width), f64::from(height)))
}

fn reference_path(path: &str, reference: &str) -> Option<String> {
    let directory = path.rsplit_once('/')?.0;
    let reference = reference.strip_prefix("./").unwrap_or(reference);
    (is_clean_relative_path(reference) && reference.ends_with(".png"))
        .then(|| format!("{directory}/{reference}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_marks_only_accepted_regression_references_as_passing_baselines() {
        let state = json!({"scenario": "Header", "id": "header"});
        let check = json!({
            "id": "header",
            "state": state,
            "fixture": "sample",
            "drive": {"argv": ["capture"]},
            "captures": [{"op": "screenshot"}],
        });
        for (kind, expected) in [
            ("accepted_regression_baseline", true),
            ("approved_design", false),
        ] {
            let declaration = json!({
                "version": 1,
                "repository": "acme/app",
                "reference": {"kind": kind, "path": "header.png"},
                "state": state,
                "fixture": {"identity": "sample"},
                "recipe": {"reference": "recipes/screen#header"},
                "viewport": {"width": 1, "height": 1, "scale": 1.0},
                "acceptance": {"details": ["Header is visible"], "accepted_differences": []}
            });
            let mut scenario = Scenario::parse(
                "acme/app",
                "scenarios/header.json".into(),
                declaration.to_string().as_bytes(),
            )
            .unwrap();
            let revision = "a".repeat(40);
            let screen = scenario
                .make_screen(
                    (&revision, "recipes/screen/checks.json"),
                    &Value::Null,
                    &check,
                    &[],
                )
                .unwrap();

            assert_eq!(
                screen.params["reference_is_passing_baseline"], expected,
                "{kind}"
            );
        }
    }

    #[test]
    fn screen_timeout_includes_recipe_launch_and_is_bounded() {
        for (launch, expected) in [
            (json!({"timeoutSeconds": 600}), 780),
            (json!({"timeout_secs": 60}), 240),
            (json!({"timeoutSeconds": 1700}), MAX_REPLAY_TIMEOUT_SECS),
            (json!({"timeoutSeconds": u64::MAX}), MAX_REPLAY_TIMEOUT_SECS),
            (Value::Null, DEFAULT_SCREEN_TIMEOUT_SECS),
        ] {
            assert_eq!(screen_timeout_secs(&launch), expected);
        }
    }
}
