use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use foreman_contract::config::VisualQaPolicy;
use foreman_protocol::{MAX_ARTIFACT_FRAME_BYTES, is_clean_relative_path};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::scenario::{
    MAX_SCENARIO_BYTES, Rejection, RejectionLog, Report, Scenario, Screen, design_owner,
};
use super::tree::Tree;
use crate::core::WeakLockMap;
use crate::core::wakes::RetryBackoff;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;

const MAX_ASSESS_SCREENS: usize = 21;
pub(super) const SCREEN_LIMIT: &str = "assessment screen or frame limit exceeded";
const SCENARIO_BATCH: usize = 12;
const MAX_CACHED_PLANS: usize = 32;
const MAX_REFUSED_INPUTS: usize = 256;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHECK_TEXT: usize = 65_000;
const MAX_UNCERTIFIED: usize = 50;
const MAX_UNCERTIFIED_BYTES: usize = 65_536;

#[derive(Default)]
pub(super) struct Evidence {
    pub(super) screens: Arc<Screens>,
    pub(super) uncertified: Vec<Uncertified>,
    /// Why there is no screen to assess.
    pub(super) rejections: Vec<Rejection>,
}

impl Evidence {
    pub(super) fn rejected(rejection: Rejection) -> Self {
        Self {
            rejections: vec![rejection],
            ..Self::default()
        }
    }

    fn report(&self, key: &EvidenceKey, report: Report<'_>) {
        for rejection in &self.rejections {
            report.rejected(rejection);
        }
        if self.rejections.is_empty() {
            report.recovered("owed", &key.owed());
            for screen in &self.screens.rows {
                screen.recovered(report);
            }
        }
    }

    pub(super) fn rejection_codes(&self) -> BTreeSet<&'static str> {
        self.rejections.iter().map(|entry| entry.code).collect()
    }

    fn size(&self) -> ForemandResult<usize> {
        let identities = self.screens.rows.iter().map(Screen::identity_bytes);
        let identities: usize = identities.sum::<ForemandResult<_>>()?;
        let rejections = self.rejections.iter().map(Rejection::retained_bytes);
        let uncertified = serde_json::to_vec(&self.uncertified)?.len();
        Ok(self.screens.bytes + identities + uncertified + rejections.sum::<usize>())
    }

    pub(super) fn add_uncertified(&self, payload: &mut Value) -> ForemandResult<()> {
        if self.uncertified.is_empty() {
            return Ok(());
        }
        let mut count = self.uncertified.len().min(MAX_UNCERTIFIED);
        let budget = MAX_CHECK_TEXT.saturating_sub(serde_json::to_vec(payload)?.len() + 100);
        while serde_json::to_vec(&self.uncertified[..count])?.len() > budget && count > 0 {
            count -= 1;
        }
        if count > 0 {
            payload["uncertified_states"] = serde_json::to_value(&self.uncertified[..count])?;
        }
        if count < self.uncertified.len() {
            payload["uncertified_omitted"] = (self.uncertified.len() - count).into();
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct EvidenceKey {
    pub(super) repo: String,
    pub(super) base: String,
    pub(super) policy_digest: String,
    pub(super) recipes: BTreeSet<String>,
    pub(super) issues: BTreeSet<u64>,
}

impl EvidenceKey {
    fn owed(&self) -> String {
        format!("{:?} for {:?}", self.recipes, self.issues)
    }
}

#[derive(Default)]
struct Plans {
    entries: VecDeque<(EvidenceKey, Arc<Evidence>, usize)>,
    bytes: usize,
}

/// What was refused for unchanging inputs, kept until they are worth reading again. It never holds
/// a decision about authority or review.
pub(super) struct RefusedInputs<K, V>(Mutex<VecDeque<(K, V, RetryBackoff)>>);

impl<K, V> Default for RefusedInputs<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: PartialEq, V: Clone> RefusedInputs<K, V> {
    pub(super) fn held(&self, key: &K, now: i64) -> Option<V> {
        let entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .find(|(known, _, retry)| known == key && now < retry.at)
            .map(|(_, refusal, _)| refusal.clone())
    }

    pub(super) fn hold(&self, key: K, refusal: V, now: i64) {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let known = entries.iter().position(|(known, _, _)| *known == key);
        let mut retry = known
            .and_then(|index| entries.remove(index))
            .map_or_else(RetryBackoff::default, |(_, _, retry)| retry);
        retry.defer(now);
        if entries.len() >= MAX_REFUSED_INPUTS {
            entries.pop_front();
        }
        entries.push_back((key, refusal, retry));
    }
}

pub(super) struct EvidenceCache {
    refused: RefusedInputs<EvidenceKey, Arc<Evidence>>,
    locks: WeakLockMap<EvidenceKey>,
    plans: Mutex<Plans>,
}

impl Default for EvidenceCache {
    fn default() -> Self {
        Self {
            refused: RefusedInputs::default(),
            locks: WeakLockMap::new(MAX_CACHED_PLANS),
            plans: Mutex::default(),
        }
    }
}

impl EvidenceCache {
    /// Returns the evidence and reports whether it was rejected or recovered, even if it is cached.
    pub(super) async fn get_or_load(
        &self,
        github: &GitHubGateway<'_>,
        policy: &VisualQaPolicy,
        key: EvidenceKey,
        (log, now): (&RejectionLog, i64),
    ) -> ForemandResult<Arc<Evidence>> {
        let (repo, log) = (github.repo(), Some(log));
        let report = Report { repo, log };
        let evidence = self.load(github, policy, &key, (report, now)).await?;
        evidence.report(&key, report);
        Ok(evidence)
    }

    async fn load(
        &self,
        github: &GitHubGateway<'_>,
        policy: &VisualQaPolicy,
        key: &EvidenceKey,
        (report, now): (Report<'_>, i64),
    ) -> ForemandResult<Arc<Evidence>> {
        let _guard = self.locks.get(key.clone()).lock_owned().await;
        {
            let mut plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = plans.entries.iter().position(|(known, _, _)| known == key)
                && let Some(entry) = plans.entries.remove(index)
            {
                let evidence = entry.1.clone();
                plans.entries.push_back(entry);
                return Ok(evidence);
            }
        }
        if let Some(refused) = self.refused.held(key, now) {
            return Ok(refused);
        }
        let evidence = match pull_evidence(github, policy, key, report).await {
            Err(ForemandError::Plan(defect)) => {
                let (owed, code) = (key.owed(), "evidence_limit_exceeded");
                let rejection = Rejection::owed(&owed, "", code, defect);
                let refused = Arc::new(Evidence::rejected(rejection));
                self.refused.hold(key.clone(), refused.clone(), now);
                return Ok(refused);
            }
            read => Arc::new(read?),
        };
        self.remember(key.clone(), &evidence)?;
        Ok(evidence)
    }

    fn remember(&self, key: EvidenceKey, evidence: &Arc<Evidence>) -> ForemandResult<()> {
        let size = evidence.size()?;
        if size > MAX_CACHED_BYTES {
            return Ok(());
        }
        let mut plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
        while plans.entries.len() >= MAX_CACHED_PLANS || plans.bytes + size > MAX_CACHED_BYTES {
            let Some((_, _, removed)) = plans.entries.pop_front() else {
                break;
            };
            plans.bytes -= removed;
        }
        plans.bytes += size;
        plans.entries.push_back((key, evidence.clone(), size));
        Ok(())
    }
}

pub(super) async fn pull_evidence(
    github: &GitHubGateway<'_>,
    policy: &VisualQaPolicy,
    key: &EvidenceKey,
    report: Report<'_>,
) -> ForemandResult<Evidence> {
    let mut tree = Tree::new(github, &key.base);
    let paths = tree.scenario_paths(&policy.scenario_dir).await?;
    let mut candidates = Vec::new();
    let mut rejections = Vec::new();
    let mut references = BTreeSet::new();
    for batch in paths.chunks(SCENARIO_BATCH) {
        let declarations = tree.scenario_texts(batch).await?;
        for (path, text) in batch.iter().zip(declarations) {
            let parsed = match text {
                Some(text) => Scenario::parse(github.repo(), path.clone(), text.as_bytes()),
                None => Err(Rejection::new(path, "scenario_unavailable", "not readable")),
            };
            let scenario = match parsed {
                Ok(scenario) => {
                    report.recovered("declaration", path);
                    scenario
                }
                Err(rejection) => {
                    report.rejected(&rejection);
                    let owner = design_owner(path, &policy.scenario_dir);
                    if owner.map_or_else(
                        || key.recipes.contains(&rejection.recipe),
                        |issue| key.issues.contains(&issue),
                    ) {
                        rejections.push(rejection);
                    }
                    continue;
                }
            };
            references.insert(scenario.reference_path.clone());
            if candidates.len() <= MAX_ASSESS_SCREENS
                && key.recipes.contains(&scenario.recipe)
                && scenario
                    .owner(&policy.scenario_dir)
                    .is_none_or(|issue| key.issues.contains(&issue))
            {
                candidates.push(scenario);
            }
        }
    }
    let uncertified = uncertified(&mut tree, policy, &key.issues, &references).await?;
    let screens = match load_screens(github, &mut tree, key, candidates, report).await? {
        Ok(screens) => {
            rejections.clear();
            screens
        }
        Err(rejection) => {
            rejections.push(rejection);
            Screens::default()
        }
    };
    Ok(Evidence {
        screens: Arc::new(screens),
        uncertified,
        rejections,
    })
}

async fn load_screens(
    github: &GitHubGateway<'_>,
    tree: &mut Tree<'_>,
    key: &EvidenceKey,
    candidates: Vec<Scenario>,
    report: Report<'_>,
) -> ForemandResult<Result<Screens, Rejection>> {
    let owed = key.owed();
    let over_limit = || Rejection::owed(&owed, "", "screen_limit_exceeded", SCREEN_LIMIT);
    if candidates.len() > MAX_ASSESS_SCREENS {
        return Ok(Err(over_limit()));
    }
    let has_scenario = |recipe: &String| candidates.iter().any(|known| known.recipe == *recipe);
    if let Some(recipe) = key.recipes.iter().find(|recipe| !has_scenario(recipe)) {
        let (code, detail) = (
            "no_eligible_scenario",
            "no eligible scenario for the recipe",
        );
        return Ok(Err(Rejection::owed(&owed, recipe, code, detail)));
    }
    let mut screens = Screens::default();
    for scenario in candidates {
        let screen = match scenario.screen(github, tree, &key.base, report).await? {
            Ok(screen) => screen,
            Err(rejection) => return Ok(Err(rejection)),
        };
        if !screens.push(screen)? {
            return Ok(Err(over_limit()));
        }
    }
    Ok(Ok(screens))
}

pub(super) async fn read_scenario(
    repo: &str,
    tree: &mut Tree<'_>,
    path: &str,
) -> ForemandResult<Result<Scenario, Rejection>> {
    Ok(match tree.read(path, MAX_SCENARIO_BYTES).await? {
        Some(bytes) => Scenario::parse(repo, path.to_owned(), &bytes),
        None => Err(Rejection::new(path, "scenario_unavailable", "not readable")),
    })
}

#[derive(Default)]
pub(super) struct Screens {
    pub(super) rows: Vec<Screen>,
    bytes: usize,
}

impl Screens {
    pub(super) fn push(&mut self, screen: Screen) -> ForemandResult<bool> {
        let total = self.bytes + screen.wire_bytes()?;
        if self.rows.len() == MAX_ASSESS_SCREENS || total >= MAX_ARTIFACT_FRAME_BYTES - 4096 {
            return Ok(false);
        }
        self.bytes = total;
        self.rows.push(screen);
        Ok(true)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    state: String,
    reference: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DesignRecord {
    states: Vec<State>,
}

#[derive(Serialize)]
pub(super) struct Uncertified {
    issue: u64,
    #[serde(flatten)]
    entry: State,
}

async fn uncertified(
    tree: &mut Tree<'_>,
    policy: &VisualQaPolicy,
    issues: &BTreeSet<u64>,
    references: &BTreeSet<String>,
) -> ForemandResult<Vec<Uncertified>> {
    if issues.is_empty() {
        return Ok(Vec::new());
    }
    let root = format!("{}/designs", policy.scenario_dir);
    let directories = tree.directory(&root).await?.to_vec();
    let mut states = Vec::new();
    for entry in directories.iter().filter(|entry| entry.is_directory()) {
        let Some(issue) = entry
            .name
            .split_once('-')
            .and_then(|(number, _)| number.parse().ok())
            .filter(|number| issues.contains(number))
        else {
            continue;
        };
        let dir = format!("{root}/{}", entry.name);
        states.extend(
            design_states(tree, &dir, references)
                .await?
                .unwrap_or_default()
                .into_iter()
                .map(|entry| Uncertified { issue, entry }),
        );
    }
    Ok(states)
}

pub(super) async fn acceptance_uncertified_references(
    tree: &mut Tree<'_>,
    dir: &str,
    references: &BTreeSet<String>,
) -> ForemandResult<Result<BTreeSet<String>, String>> {
    let states = match design_states(tree, dir, references).await? {
        Ok(states) => states,
        Err(reason) => return Ok(Err(reason.into())),
    };
    let mut counts = BTreeMap::new();
    for state in &states {
        let reason = foreman_contract::body::normalized_ws_lower(&state.reason);
        *counts.entry(reason).or_insert(0) += 1;
    }
    if let Some(count) = counts.into_values().filter(|&count| count >= 3).max() {
        return Ok(Err(format!(
            "repeated uncertified reason across {count} states: name what each state's element cannot reach"
        )));
    }
    Ok(Ok(states
        .into_iter()
        .map(|state| state.reference)
        .collect()))
}

async fn design_states(
    tree: &mut Tree<'_>,
    dir: &str,
    references: &BTreeSet<String>,
) -> ForemandResult<Result<Vec<State>, &'static str>> {
    if !tree
        .directory(dir)
        .await?
        .iter()
        .any(|entry| entry.name == "uncertified.yml")
    {
        return Ok(Ok(Vec::new()));
    }
    let path = format!("{dir}/uncertified.yml");
    let Some(record) = tree
        .read(&path, MAX_UNCERTIFIED_BYTES)
        .await?
        .and_then(|bytes| serde_yaml_ng::from_slice::<DesignRecord>(&bytes).ok())
        .filter(|record| record.states.len() <= MAX_UNCERTIFIED)
    else {
        return Ok(Err("invalid or unreadable uncertified record"));
    };
    let mut output = Vec::new();
    let mut seen = HashSet::new();
    for mut entry in record.states {
        let path = format!("{dir}/{}", entry.reference);
        if !valid_state(&entry)
            || path.len() > 4096
            || references.contains(&path)
            || !seen.insert(path.clone())
            || !tree.has_file(&path).await?
        {
            return Ok(Err(
                "invalid, duplicate, or unreadable uncertified reference",
            ));
        }
        entry.reference = path;
        output.push(entry);
    }
    Ok(Ok(output))
}

fn valid_state(entry: &State) -> bool {
    is_clean_relative_path(&entry.reference)
        && !entry.reference.contains('/')
        && !entry.reference.contains("..")
        && entry.reference.ends_with(".png")
        && [(&entry.state, 120), (&entry.reason, 500)]
            .into_iter()
            .all(|(text, max)| {
                !text.trim().is_empty()
                    && text.chars().count() <= max
                    && !text.chars().any(char::is_control)
            })
}

pub(super) fn insufficient_evidence() -> ForemandError {
    ForemandError::Plan(
        "Visual QA assessment evidence is incomplete or exceeds the assessment limits".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_evidence_is_charged_for_the_bounded_text_of_its_rejections() {
        let recipe = "x".repeat(900 * 1024);
        let raw = serde_json::json!({
            "version": 1, "repository": "acme/app", "recipe": {"reference": recipe},
        })
        .to_string();
        let Err(rejection) = Scenario::parse("acme/app", "qa/a.json".into(), raw.as_bytes()) else {
            panic!("an unbounded recipe reference was accepted");
        };
        assert_eq!(rejection.code, "invalid_recipe_reference");
        let retained = rejection.retained_bytes();
        assert!((rejection.recipe.len()..4096).contains(&retained));
        let detail = Rejection::new("", "invalid_recipe_check", "é".repeat(900 * 1024)).detail;
        assert!(detail.capacity() <= 1024);

        let valid = Evidence::default().size().unwrap();
        let mut evidence = Evidence::rejected(rejection.clone());
        assert_eq!(evidence.size().unwrap(), valid + retained);

        evidence.rejections = vec![rejection; MAX_CACHED_BYTES / retained + 1];
        assert!(evidence.size().unwrap() > MAX_CACHED_BYTES);
    }
}
