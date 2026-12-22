use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use foreman_contract::config::VisualQaPolicy;
use foreman_protocol::{MAX_ARTIFACT_FRAME_BYTES, is_clean_relative_path};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::scenario::{MAX_SCENARIO_BYTES, Scenario, Screen, warn_rejected};
use super::tree::Tree;
use crate::core::WeakLockMap;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;

const MAX_ASSESS_SCREENS: usize = 21;
const SCENARIO_BATCH: usize = 12;
const MAX_CACHED_PLANS: usize = 32;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHECK_TEXT: usize = 65_000;
const MAX_UNCERTIFIED: usize = 50;
const MAX_UNCERTIFIED_BYTES: usize = 65_536;

#[derive(Default)]
pub(super) struct Evidence {
    pub(super) screens: Arc<Screens>,
    pub(super) uncertified: Vec<Uncertified>,
}

impl Evidence {
    fn size(&self) -> ForemandResult<usize> {
        Ok(self.screens.bytes + serde_json::to_vec(&self.uncertified)?.len())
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

#[derive(Default)]
struct Plans {
    entries: VecDeque<(EvidenceKey, Arc<Evidence>, usize)>,
    bytes: usize,
}

pub(super) struct EvidenceCache {
    locks: WeakLockMap<EvidenceKey>,
    plans: Mutex<Plans>,
}

impl Default for EvidenceCache {
    fn default() -> Self {
        Self {
            locks: WeakLockMap::new(MAX_CACHED_PLANS),
            plans: Mutex::default(),
        }
    }
}

impl EvidenceCache {
    pub(super) async fn get_or_load(
        &self,
        github: &GitHubGateway<'_>,
        policy: &VisualQaPolicy,
        key: EvidenceKey,
    ) -> ForemandResult<Arc<Evidence>> {
        let _guard = self.locks.get(key.clone()).lock_owned().await;
        {
            let mut plans = self.plans.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = plans.entries.iter().position(|(known, _, _)| *known == key)
                && let Some(entry) = plans.entries.remove(index)
            {
                let evidence = entry.1.clone();
                plans.entries.push_back(entry);
                return Ok(evidence);
            }
        }
        let evidence = Arc::new(pull_evidence(github, policy, &key).await?);
        self.remember(key, &evidence)?;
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

async fn pull_evidence(
    github: &GitHubGateway<'_>,
    policy: &VisualQaPolicy,
    key: &EvidenceKey,
) -> ForemandResult<Evidence> {
    let mut tree = Tree::new(github, &key.base);
    let paths = tree.scenario_paths(&policy.scenario_dir).await?;
    let mut candidates = Vec::new();
    let mut references = BTreeSet::new();
    for batch in paths.chunks(SCENARIO_BATCH) {
        let declarations = tree.scenario_texts(batch).await?;
        for (path, text) in batch.iter().zip(declarations) {
            let Some(text) = text else {
                warn_rejected(github.repo(), path, "", "scenario declaration unavailable");
                continue;
            };
            let Some(scenario) = Scenario::parse(github.repo(), path.clone(), text.as_bytes())
            else {
                continue;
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
    let screens = load_screens(github, &mut tree, key, candidates).await?;
    Ok(Evidence {
        screens: Arc::new(screens),
        uncertified,
    })
}

async fn load_screens(
    github: &GitHubGateway<'_>,
    tree: &mut Tree<'_>,
    key: &EvidenceKey,
    candidates: Vec<Scenario>,
) -> ForemandResult<Screens> {
    if candidates.len() > MAX_ASSESS_SCREENS {
        for scenario in &candidates {
            scenario.warn_rejected(github.repo(), "assessment screen limit exceeded");
        }
        return Ok(Screens::default());
    }
    if let Some(recipe) = key.recipes.iter().find(|recipe| {
        !candidates
            .iter()
            .any(|scenario| &scenario.recipe == *recipe)
    }) {
        warn_rejected(
            github.repo(),
            "",
            recipe,
            "no eligible scenario for the owed recipe",
        );
        return Ok(Screens::default());
    }
    let mut screens = Screens::default();
    for scenario in candidates {
        let Some(screen) = scenario.screen(github, tree, &key.base).await? else {
            return Ok(Screens::default());
        };
        if !screens.push(github.repo(), screen)? {
            return Ok(Screens::default());
        }
    }
    Ok(screens)
}

pub(super) async fn read_scenario(
    github: &GitHubGateway<'_>,
    tree: &mut Tree<'_>,
    path: String,
) -> ForemandResult<Option<Scenario>> {
    Ok(tree
        .read(&path, MAX_SCENARIO_BYTES)
        .await?
        .and_then(|bytes| Scenario::parse(github.repo(), path, &bytes)))
}

#[derive(Default)]
pub(super) struct Screens {
    pub(super) rows: Vec<Screen>,
    bytes: usize,
}

impl Screens {
    pub(super) fn push(&mut self, repo: &str, screen: Screen) -> ForemandResult<bool> {
        let total = self.bytes + screen.wire_bytes()?;
        if self.rows.len() == MAX_ASSESS_SCREENS || total >= MAX_ARTIFACT_FRAME_BYTES - 4096 {
            screen.warn_rejected(repo, "assessment screen or frame limit exceeded");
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
