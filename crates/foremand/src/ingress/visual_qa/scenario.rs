use std::collections::HashMap;
use std::sync::Mutex;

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
const MAX_LOGGED_REJECTIONS: usize = 4096;
const MAX_REJECTION_TEXT: usize = 1024;

/// A code that is safe to publish, and the detail that only the daemon log may name.
type Cause = (&'static str, String);

fn cause(code: &'static str, detail: impl Into<String>) -> Cause {
    (code, detail.into())
}

/// Cuts text that a rejected declaration controls, since rejections outlive the pass.
pub(super) fn bounded(text: impl Into<String>) -> String {
    let mut text = text.into();
    text.truncate(text.floor_char_boundary(MAX_REJECTION_TEXT));
    text.shrink_to_fit();
    text
}

/// Why one scenario, or the evidence owed for a recipe, cannot be assessed.
#[derive(Clone, Debug, Default)]
pub(super) struct Rejection {
    pub(super) path: String,
    pub(super) recipe: String,
    pub(super) code: &'static str,
    pub(super) detail: String,
    /// What recovers separately: a declaration, its screen, or the evidence owed together.
    subject: String,
}

impl Rejection {
    pub(super) fn new(path: &str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            path: path.to_owned(),
            code,
            detail: bounded(detail),
            subject: format!("declaration {path}"),
            ..Self::default()
        }
    }

    pub(super) fn owed(
        owed: &str,
        recipe: &str,
        code: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            recipe: bounded(recipe),
            subject: format!("owed {owed}"),
            ..Self::new("", code, detail)
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let texts = [&self.path, &self.recipe, &self.detail, &self.subject];
        size_of::<Self>() + texts.map(String::len).iter().sum::<usize>()
    }
}

/// Where the evidence of one repository is reported, if anywhere.
#[derive(Clone, Copy)]
pub(super) struct Report<'a> {
    pub(super) repo: &'a str,
    pub(super) log: Option<&'a RejectionLog>,
}

impl Report<'_> {
    pub(super) fn rejected(self, rejection: &Rejection) {
        if let Some(log) = self.log {
            log.warn_evidence(self.repo, rejection);
        }
    }

    pub(super) fn recovered(self, kind: &str, name: &str) {
        if let Some(log) = self.log {
            log.forget(self.repo, format!("{kind} {name}"));
        }
    }
}

/// The last warning about each subject, so that an unchanged rejection is logged once.
#[derive(Default)]
pub(super) struct RejectionLog(Mutex<HashMap<(String, String), String>>);

impl RejectionLog {
    fn is_new(&self, repo: &str, subject: String, cause: &str) -> bool {
        let cause = sha256_hex(cause.as_bytes());
        let mut logged = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = (repo.to_owned(), subject);
        if logged.len() >= MAX_LOGGED_REJECTIONS && !logged.contains_key(&key) {
            logged.clear();
        }
        logged.insert(key, cause.clone()) != Some(cause)
    }

    fn forget(&self, repo: &str, subject: String) {
        let mut logged = self.0.lock().unwrap_or_else(|e| e.into_inner());
        logged.remove(&(repo.to_owned(), subject));
    }

    pub(super) fn warn_evidence(&self, repo: &str, rejection: &Rejection) {
        let (path, recipe) = (&rejection.path, &rejection.recipe);
        let (code, reason) = (rejection.code, &rejection.detail);
        let cause = format!("{code} {recipe} {reason}");
        if self.is_new(repo, rejection.subject.clone(), &cause) {
            warn!(%repo, scenario_path = %path, %recipe, code, %reason, "Visual QA evidence rejected");
        }
    }

    pub(super) fn warn_unclassified(&self, repo: &str, (pr, head): (u64, &str), reason: &str) {
        if self.is_new(repo, format!("#{pr}"), &format!("{head} {reason}")) {
            warn!(%repo, pr, %head, %reason, "Visual QA classification withheld");
        }
    }

    pub(super) fn classified(&self, repo: &str, pr: u64) {
        self.forget(repo, format!("#{pr}"));
    }
}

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

    pub(super) fn recovered(&self, report: Report<'_>) {
        report.recovered("declaration", &self.scenario);
        report.recovered("screen", &self.scenario);
    }

    /// What the screen retains beyond its request.
    pub(super) fn identity_bytes(&self) -> ForemandResult<usize> {
        let identity = serde_json::to_vec(&self.identity)?.len();
        Ok(identity + self.recipe.len() + self.scenario.len())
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
    sha256: String,
}

impl Scenario {
    pub(super) fn parse(repo: &str, path: String, raw: &[u8]) -> Result<Self, Rejection> {
        let sha256 = sha256_hex(raw);
        let reject = |recipe: &str, (code, detail): Cause| Rejection {
            recipe: bounded(recipe),
            ..Rejection::new(&path, code, format!("declaration {sha256}: {detail}"))
        };
        let declaration: Value = serde_json::from_slice(raw)
            .map_err(|_| reject("", cause("invalid_scenario", "invalid scenario JSON")))?;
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
                return Err(cause(
                    "unsupported_scenario",
                    "unsupported scenario version, repository or platform",
                ));
            }
            if !validate_run_surface_reference(&recipe) {
                return Err(cause(
                    "invalid_recipe_reference",
                    "invalid recipe reference",
                ));
            }
            let viewport = Viewport::deserialize(&declaration["viewport"])
                .ok()
                .filter(|viewport| {
                    (1..=8192).contains(&viewport.width)
                        && (1..=8192).contains(&viewport.height)
                        && (0.01..=4.0).contains(&viewport.scale)
                })
                .ok_or_else(|| cause("invalid_scenario", "invalid viewport"))?;
            let issue = declaration
                .get("issue")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| cause("invalid_scenario", "invalid scenario issue"))
                })
                .transpose()?;
            let reference_path = declaration
                .pointer("/reference/path")
                .and_then(Value::as_str)
                .and_then(|reference| reference_path(&path, reference))
                .ok_or_else(|| cause("invalid_reference_path", "invalid reference PNG path"))?;
            let scope = declaration
                .pointer("/reference/scope")
                .filter(|value| !value.is_null())
                .map(Scope::deserialize)
                .transpose()
                .map_err(|_| cause("invalid_scenario", "invalid reference scope"))?
                .unwrap_or_default();
            Ok((viewport, issue, reference_path, scope))
        };
        let (viewport, issue, reference_path, scope) =
            parse().map_err(|cause| reject(&recipe, cause))?;
        Ok(Self {
            declaration,
            path,
            recipe,
            issue,
            reference_path,
            viewport,
            scope,
            sha256,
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

    /// Builds the screen to assess, and reports a rejection or a failed read with its scenario.
    pub(super) async fn screen(
        self,
        github: &GitHubGateway<'_>,
        tree: &mut Tree<'_>,
        trusted_sha: &str,
        report: Report<'_>,
    ) -> ForemandResult<Result<Screen, Rejection>> {
        let base = Rejection {
            recipe: bounded(self.recipe.as_str()),
            subject: format!("screen {}", self.path),
            ..Rejection::new(&self.path, "", "")
        };
        let declaration = self.sha256.clone();
        let reject = |code, detail: String| {
            let rejection = Rejection {
                code,
                detail: bounded(format!("declaration {declaration}: {detail}")),
                ..base
            };
            report.rejected(&rejection);
            rejection
        };
        match self.load_screen(github, tree, trusted_sha).await {
            Ok(Ok(screen)) => {
                screen.recovered(report);
                Ok(Ok(screen))
            }
            Ok(Err((code, detail))) => Ok(Err(reject(code, detail))),
            Err(error) => {
                reject("evidence_unreadable", error.to_string());
                Err(error)
            }
        }
    }

    async fn load_screen(
        mut self,
        github: &GitHubGateway<'_>,
        tree: &mut Tree<'_>,
        trusted_sha: &str,
    ) -> ForemandResult<Result<Screen, Cause>> {
        let Some(revision) = self.recipe_pin(github, trusted_sha).await? else {
            let detail = "recipe revision is missing or is not trusted";
            return Ok(Err(cause("invalid_recipe_pin", detail)));
        };
        let Some((dir, check_id)) = self.recipe.split_once('#') else {
            let detail = "recipe check id is missing";
            return Ok(Err(cause("invalid_recipe_reference", detail)));
        };
        let recipe_path = format!("{dir}/checks.json");
        let raw = file_text(github, &revision, &recipe_path).await?;
        let Some(recipe) = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        else {
            let detail = format!("recipe at {revision} is missing or invalid JSON");
            return Ok(Err(cause("missing_recipe", detail)));
        };
        let Some(check) = recipe["checks"]
            .as_array()
            .and_then(|checks| checks.iter().find(|check| check["id"] == check_id))
            .filter(|_| recipe["environment"] == "isolated")
        else {
            let detail = format!("isolated recipe at {revision} does not contain the check");
            return Ok(Err(cause("missing_recipe_check", detail)));
        };
        let Some(reference) = tree.read(&self.reference_path, MAX_REFERENCE_BYTES).await? else {
            let detail = "reference PNG is missing, empty or too large";
            return Ok(Err(cause("missing_reference", detail)));
        };
        if let Err(defect) = self.check_reference(&reference) {
            return Ok(Err(defect));
        }
        Ok(self.make_screen(
            (&revision, &recipe_path),
            &recipe["launch"],
            check,
            &reference,
        ))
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

    fn check_reference(&self, bytes: &[u8]) -> Result<(), Cause> {
        let reference = &self.declaration["reference"];
        let viewport = &self.viewport;
        if reference["unavailable"] == true
            || !matches!(
                reference["kind"].as_str(),
                Some("approved_design" | "accepted_regression_baseline")
            )
        {
            let detail = "reference is unavailable or its kind is not accepted";
            return Err(cause("reference_not_accepted", detail));
        }
        let digest = sha256_hex(bytes);
        if reference["sha256"] != digest {
            let detail = format!("reference PNG has SHA-256 {digest}");
            return Err(cause("reference_sha_mismatch", detail));
        }
        png_dimensions(bytes)
            .filter(|&(width, height)| {
                let scaled = |side: u32| (f64::from(side) * viewport.scale).round() as u64;
                let expected = (scaled(viewport.width), scaled(viewport.height));
                let is_visible = expected.0 > 0 && expected.1 > 0;
                match self.scope {
                    Scope::Viewport => is_visible && (width, height) == expected,
                    Scope::FullPage => is_visible && width >= expected.0 && height >= expected.1,
                    Scope::Region => true,
                }
            })
            .map(|_| ())
            .ok_or_else(|| {
                let detail = "reference PNG does not match the declared viewport";
                cause("reference_size_mismatch", detail)
            })
    }

    fn make_screen(
        &mut self,
        (revision, recipe_path): (&str, &str),
        launch: &Value,
        check: &Value,
        png: &[u8],
    ) -> Result<Screen, Cause> {
        let recipe_defect = |detail: &str| cause("invalid_recipe_check", detail);
        let scenario_defect = |detail: &str| cause("invalid_scenario", detail);
        let declaration = &mut self.declaration;
        let command = Vec::<String>::deserialize(&check["drive"]["argv"])
            .map_err(|_| recipe_defect("invalid recipe drive argv"))?;
        if command.first().is_none_or(|value| value.trim().is_empty()) {
            return Err(recipe_defect("empty recipe drive argv"));
        }
        if check["state"] != declaration["state"]
            || check["fixture"] != declaration["fixture"]["identity"]
            || check["fixture"]
                .as_str()
                .is_none_or(|fixture| fixture.trim().is_empty())
        {
            let detail = "recipe state or fixture differs from the declaration";
            return Err(cause("recipe_scenario_mismatch", detail));
        }
        let state = VisualState::deserialize(&declaration["state"])
            .ok()
            .filter(VisualState::is_valid)
            .ok_or_else(|| scenario_defect("invalid scenario state"))?;
        let details = Vec::<String>::deserialize(&declaration["acceptance"]["details"])
            .map_err(|_| scenario_defect("invalid acceptance details"))?;
        let differences =
            Vec::<Difference>::deserialize(&declaration["acceptance"]["accepted_differences"])
                .map_err(|_| scenario_defect("invalid accepted differences"))?;
        let scenario_id = sha256_hex(self.path.as_bytes());
        let viewport = &self.viewport;
        let viewport_key = format!("{}x{}@{}", viewport.width, viewport.height, viewport.scale);
        let steps = capture_steps(check, self.scope).map_err(|detail| recipe_defect(&detail))?;
        let is_passing_baseline = declaration
            .pointer("/reference/kind")
            .and_then(Value::as_str)
            == Some("accepted_regression_baseline");
        let identity = declaration
            .as_object_mut()
            .ok_or_else(|| scenario_defect("invalid scenario declaration"))?;
        identity.remove("version");
        identity.remove("evaluator");
        identity
            .get_mut("reference")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| scenario_defect("invalid scenario reference"))?
            .remove("path");
        identity
            .get_mut("recipe")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| scenario_defect("invalid scenario recipe"))?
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

fn png_dimensions(bytes: &[u8]) -> Option<(u64, u64)> {
    let dimensions = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?;
    let width = u32::from_be_bytes(dimensions.get(..4)?.try_into().ok()?);
    let height = u32::from_be_bytes(dimensions.get(4..8)?.try_into().ok()?);
    (width > 0 && height > 0).then_some((width.into(), height.into()))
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
    fn a_reference_must_have_the_rounded_and_positive_size_of_its_viewport() {
        for (scope, viewport, png, accepted) in [
            ("viewport", (393, 851, 2.75), (1081, 2340), true),
            ("viewport", (393, 851, 2.75), (1080, 2340), false),
            ("viewport", (393, 851, 2.75), (1081, 2341), false),
            ("viewport", (800, 600, 1.1), (880, 660), true),
            ("viewport", (1, 1, 0.5), (1, 1), true),
            ("viewport", (1, 1, 0.01), (0, 0), false),
            ("viewport", (1, 1, 0.01), (1, 1), false),
            ("full_page", (393, 851, 2.75), (1081, 2340), true),
            ("full_page", (393, 851, 2.75), (1081, 9000), true),
            ("full_page", (393, 851, 2.75), (1081, 2339), false),
            ("full_page", (800, 600, 1.1), (880, 660), true),
            ("full_page", (1, 1, 0.01), (0, 0), false),
            ("full_page", (1, 1, 0.01), (1, 1), false),
            ("region", (1, 1, 0.01), (5, 7), true),
            ("region", (393, 851, 2.75), (0, 7), false),
            ("region", (393, 851, 2.75), (5, 0), false),
        ] {
            let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
            bytes.extend(u32::to_be_bytes(png.0));
            bytes.extend(u32::to_be_bytes(png.1));
            let declaration = json!({
                "version": 1,
                "repository": "acme/app",
                "reference": {
                    "kind": "approved_design",
                    "path": "header.png",
                    "scope": scope,
                    "sha256": sha256_hex(&bytes),
                },
                "recipe": {"reference": "recipes/screen#header"},
                "viewport": {"width": viewport.0, "height": viewport.1, "scale": viewport.2},
            });
            let scenario = Scenario::parse(
                "acme/app",
                "scenarios/header.json".into(),
                declaration.to_string().as_bytes(),
            )
            .unwrap();

            assert_eq!(
                scenario.check_reference(&bytes).map_err(|(code, _)| code),
                accepted.then_some(()).ok_or("reference_size_mismatch"),
                "{scope} {viewport:?} {png:?}"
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
