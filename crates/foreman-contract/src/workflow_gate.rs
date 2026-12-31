//! Static gatekeeper for lane-authored `.github/workflows/*` changes.
//!
//! Compares a proposed workflow file with its live default-branch version and refuses anything it
//! cannot model. See `docs/design/0005-autonomous-workflow-publication.md`.

use std::collections::{BTreeMap, BTreeSet};

use foreman_protocol::{WorkflowFileGrant, WorkflowTier, is_workflow_grant_path};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use thiserror::Error;

/// Largest workflow file that the gate reads, in bytes.
pub const MAX_WORKFLOW_BYTES: usize = 131_072;

const TOP_LEVEL_KEYS: &str = "name run-name on permissions env defaults concurrency jobs";
const JOB_KEYS: &str = "name needs if permissions runs-on environment concurrency outputs env \
    defaults steps timeout-minutes strategy continue-on-error container services uses with secrets";
const STEP_KEYS: &str =
    "id if name uses run working-directory shell with env continue-on-error timeout-minutes";
/// Root-owned workflow policy of one repository. `deny` overrides both allowlists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowHostRepoPolicy {
    pub allow_tier1: Vec<String>,
    pub allow_tier2: Vec<String>,
    pub deny: Vec<String>,
    pub allowed_hosted_runners: Vec<String>,
}

/// One side of a workflow file comparison. `Absent` means confirmed missing, not unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowBlob<'a> {
    Absent,
    Unreadable,
    Bytes(&'a [u8]),
}

/// A workflow file at the live default branch (`base`) and at the proposed commit (`head`).
#[derive(Debug, Clone, Copy)]
pub struct WorkflowFileDiff<'a> {
    pub path: &'a str,
    pub base: WorkflowBlob<'a>,
    pub head: WorkflowBlob<'a>,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkflowCommitInput<'a> {
    pub files: &'a [WorkflowFileDiff<'a>],
    pub grants: &'a [WorkflowFileGrant],
    pub policy: &'a WorkflowHostRepoPolicy,
    /// Whether this host leaves every merge to a founder.
    pub pr_only: bool,
    pub default_branch: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowCommitVerdict {
    /// Every file passed; `tier` is the highest tier used.
    Accepted {
        tier: WorkflowTier,
    },
    Refused {
        reason: WorkflowRefusal,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{path:?}: {error}")]
pub struct WorkflowRefusal {
    pub path: String,
    pub error: WorkflowClassificationError,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkflowClassificationError {
    #[error("the commit has no workflow files or repeats a path")]
    InvalidFileList,
    #[error("the path is not granted to this lane")]
    NotGranted,
    #[error("host policy does not allow this path at the required tier")]
    NotAllowedByHost,
    #[error("tier 1 publication is not supported yet")]
    Tier1Unsupported,
    #[error("tier 2 needs a PR-only host")]
    Tier2NeedsPrOnly,
    #[error("the file contents are unavailable")]
    Unreadable,
    #[error("workflow files cannot be added, deleted or renamed")]
    AddedDeletedOrRenamed,
    #[error("the file exceeds {MAX_WORKFLOW_BYTES} bytes")]
    TooLarge,
    #[error("forbidden character {0:?}")]
    ForbiddenCharacter(String),
    #[error("document markers are not allowed")]
    DocumentMarker,
    #[error("invalid YAML: {0}")]
    InvalidYaml(String),
    #[error("anchors, aliases, tags and merge keys are not allowed")]
    NodeIndirection,
    #[error("mapping keys must be strings")]
    NonStringKey,
    #[error("duplicate key {0:?}")]
    DuplicateKey(String),
    #[error("unknown key {0:?}")]
    UnknownKey(String),
    #[error("{0} is missing or has an unsupported shape")]
    UnsupportedShape(&'static str),
    #[error("trigger {0:?} is not allowed in this form")]
    ForbiddenTrigger(String),
    #[error("job {0:?} checks out an unsafe ref under pull_request_target")]
    UnsafeCheckout(String),
}

use WorkflowClassificationError as Refusal;

/// Decides whether a lane may commit these workflow files.
pub fn classify_workflow_commit(input: &WorkflowCommitInput<'_>) -> WorkflowCommitVerdict {
    let refused = |path: &str, error| WorkflowCommitVerdict::Refused {
        reason: WorkflowRefusal {
            path: path.to_owned(),
            error,
        },
    };
    let mut seen = BTreeSet::new();
    let mut highest = None;
    for file in input.files {
        if !seen.insert(file.path) {
            return refused(file.path, Refusal::InvalidFileList);
        }
        match check_commit_file(input, file) {
            Ok(tier) => highest = highest.max(Some(tier)),
            Err(error) => return refused(file.path, error),
        }
    }
    highest.map_or_else(
        || refused("", Refusal::InvalidFileList),
        |tier| WorkflowCommitVerdict::Accepted { tier },
    )
}

/// Matches any spelling of `.github/workflows` and anything below it. Also matches `.github`
/// itself, which appears as a changed file only when a symlink or submodule replaces it.
pub fn is_workflow_path(path: &str) -> bool {
    let mut segments = path
        .split(['/', '\\'])
        .filter(|segment| !matches!(*segment, "" | "."))
        .map(|segment| {
            let name = segment.split(':').next().unwrap_or("");
            name.trim_end_matches(['.', ' '])
        });
    let is = |segment: Option<&str>, name| segment.is_none_or(|s| s.eq_ignore_ascii_case(name));
    let climbs = path.split(['/', '\\']).any(|segment| segment == "..");
    climbs || (is(segments.next(), ".github") && is(segments.next(), "workflows"))
}

fn check_commit_file(
    input: &WorkflowCommitInput<'_>,
    file: &WorkflowFileDiff<'_>,
) -> Result<WorkflowTier, Refusal> {
    let mut grants = input.grants.iter();
    let grant = grants
        .find(|grant| grant.path == file.path && is_workflow_grant_path(file.path))
        .ok_or(Refusal::NotGranted)?;
    if grant.tier == WorkflowTier::Tier1SafeCi {
        return Err(Refusal::Tier1Unsupported);
    }
    if !input.pr_only {
        return Err(Refusal::Tier2NeedsPrOnly);
    }
    check_host_path(file.path, input.policy)?;
    let (base, head) = contents(file)?;
    let base = Workflow::parse(base).ok();
    Workflow::parse(head)?.check_triggers(base.as_ref(), input.default_branch)?;
    Ok(grant.tier)
}

fn check_host_path(path: &str, policy: &WorkflowHostRepoPolicy) -> Result<(), Refusal> {
    let mut denied = policy.deny.iter();
    let mut allowed = policy.allow_tier1.iter().chain(&policy.allow_tier2);
    if denied.any(|entry| entry.eq_ignore_ascii_case(path)) || !allowed.any(|entry| entry == path) {
        return Err(Refusal::NotAllowedByHost);
    }
    Ok(())
}

fn contents<'a>(file: &WorkflowFileDiff<'a>) -> Result<(&'a [u8], &'a [u8]), Refusal> {
    match (file.base, file.head) {
        (WorkflowBlob::Bytes(base), WorkflowBlob::Bytes(head)) => Ok((base, head)),
        (WorkflowBlob::Unreadable, _) | (_, WorkflowBlob::Unreadable) => Err(Refusal::Unreadable),
        _ => Err(Refusal::AddedDeletedOrRenamed),
    }
}

struct Workflow {
    root: Mapping,
    jobs: BTreeMap<String, Mapping>,
}

impl Workflow {
    fn parse(bytes: &[u8]) -> Result<Self, Refusal> {
        let Value::Mapping(root) = parse_strict_yaml(bytes)? else {
            return Err(Refusal::UnsupportedShape("workflow"));
        };
        check_known_keys(&root, TOP_LEVEL_KEYS)?;
        let jobs = root
            .get("jobs")
            .and_then(Value::as_mapping)
            .filter(|jobs| !jobs.is_empty())
            .ok_or(Refusal::UnsupportedShape("jobs"))?
            .iter()
            .map(|(id, job)| {
                let id = id.as_str().ok_or(Refusal::NonStringKey)?;
                let job = job.as_mapping().ok_or(Refusal::UnsupportedShape("job"))?;
                check_known_keys(job, JOB_KEYS)?;
                check_steps(job)?;
                Ok((id.to_owned(), job.clone()))
            })
            .collect::<Result<_, Refusal>>()?;
        Ok(Self { root, jobs })
    }

    fn check_triggers(&self, base: Option<&Self>, default_branch: &str) -> Result<(), Refusal> {
        let triggers = match self.root.get("on") {
            Some(Value::Mapping(triggers)) if !triggers.is_empty() => triggers,
            Some(name @ Value::String(_)) => {
                return check_bare_triggers(std::slice::from_ref(name));
            }
            Some(Value::Sequence(names)) => return check_bare_triggers(names),
            _ => return Err(Refusal::UnsupportedShape("on")),
        };
        for (name, config) in triggers {
            let name = name.as_str().ok_or(Refusal::NonStringKey)?;
            let allowed = !contains_expression(config)
                && match name {
                    "workflow_dispatch" | "schedule" => true,
                    "push" => pushes_only_to(config, default_branch),
                    "pull_request_target" => {
                        self.check_target_checkouts()?;
                        base.and_then(|base| base.root.get("on")?.get(name)) == Some(config)
                    }
                    _ => false,
                };
            if !allowed {
                return Err(Refusal::ForbiddenTrigger(name.to_owned()));
            }
        }
        Ok(())
    }

    fn check_target_checkouts(&self) -> Result<(), Refusal> {
        for (id, job) in &self.jobs {
            let mut inputs = steps(job)
                .filter(|step| {
                    let action = step.get("uses").and_then(Value::as_str).unwrap_or("");
                    action.to_lowercase().starts_with("actions/checkout")
                })
                .filter_map(|step| step.get("with")?.as_mapping())
                .flatten();
            if inputs.any(|(name, value)| !is_safe_checkout_input(name, value)) {
                return Err(Refusal::UnsafeCheckout(id.clone()));
            }
        }
        Ok(())
    }
}

fn check_bare_triggers(names: &[Value]) -> Result<(), Refusal> {
    let mut seen = BTreeSet::new();
    for name in names {
        let name = name.as_str().ok_or(Refusal::UnsupportedShape("on"))?;
        if name != "workflow_dispatch" || !seen.insert(name) {
            return Err(Refusal::ForbiddenTrigger(name.to_owned()));
        }
    }
    if seen.is_empty() {
        return Err(Refusal::UnsupportedShape("on"));
    }
    Ok(())
}

fn is_safe_checkout_input(name: &Value, value: &Value) -> bool {
    let base_only =
        static_regex!(r"^(?:\$\{\{\s*github\.(?:sha|ref|base_ref|repository)\s*\}\}|[\w./-]*)$");
    let name = name.as_str().unwrap_or("").trim().to_lowercase();
    let value = value.as_str().unwrap_or("${{");
    !matches!(name.as_str(), "ref" | "repository")
        || (base_only.is_match(value) && !value.contains("pull/"))
}

fn parse_strict_yaml(bytes: &[u8]) -> Result<Value, Refusal> {
    if bytes.len() > MAX_WORKFLOW_BYTES {
        return Err(Refusal::TooLarge);
    }
    let text =
        std::str::from_utf8(bytes).map_err(|error| Refusal::InvalidYaml(error.to_string()))?;
    let forbidden = static_regex!(
        r"[[\p{Cc}--[\t\n\r]]\u{61C}\u{200E}\u{200F}\u{2028}-\u{202E}\u{2066}-\u{2069}\u{FEFF}]"
    );
    if let Some(found) = forbidden.find(text) {
        return Err(Refusal::ForbiddenCharacter(found.as_str().to_owned()));
    }
    if static_regex!(r"(?:^|[\n\r])(?:---|\.\.\.)").is_match(text) {
        return Err(Refusal::DocumentMarker);
    }
    let value = parse_yaml(text)?;
    if !has_only_plain_nodes(text, &value) {
        return Err(Refusal::NodeIndirection);
    }
    check_keys(&value)?;
    Ok(value)
}

fn parse_yaml(text: &str) -> Result<Value, Refusal> {
    serde_yaml_ng::from_str(text).map_err(|error| Refusal::InvalidYaml(error.to_string()))
}

const INDICATORS: [(char, char); 3] = [('&', '\u{E000}'), ('*', '\u{E001}'), ('!', '\u{E002}')];

fn has_only_plain_nodes(text: &str, value: &Value) -> bool {
    let masked = INDICATORS
        .iter()
        .fold(text.to_owned(), |text, (plain, mask)| {
            text.replace(*plain, &mask.to_string())
        });
    parse_yaml(&masked).is_ok_and(|masked| unmask(masked) == unmask(value.clone()))
}

fn unmask(value: Value) -> Value {
    match value {
        Value::String(text) => {
            Value::String(INDICATORS.iter().fold(text, |text, (plain, mask)| {
                text.replace(*mask, &plain.to_string())
            }))
        }
        Value::Sequence(items) => items.into_iter().map(unmask).collect(),
        Value::Mapping(map) => Value::Mapping(
            map.into_iter()
                .map(|(key, value)| (unmask(key), unmask(value)))
                .collect(),
        ),
        other => other,
    }
}

fn check_keys(value: &Value) -> Result<(), Refusal> {
    match value {
        Value::Sequence(items) => items.iter().try_for_each(check_keys),
        Value::Mapping(map) => {
            let mut seen = BTreeSet::new();
            for (key, value) in map {
                let key = key.as_str().ok_or(Refusal::NonStringKey)?;
                if key == "<<" {
                    return Err(Refusal::NodeIndirection);
                }
                if !seen.insert(key.to_lowercase()) {
                    return Err(Refusal::DuplicateKey(key.to_owned()));
                }
                check_keys(value)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_known_keys(map: &Mapping, known: &str) -> Result<(), Refusal> {
    let is_known = |key: &&str| known.split_whitespace().any(|known| known == *key);
    match map
        .keys()
        .filter_map(Value::as_str)
        .find(|key| !is_known(key))
    {
        Some(key) => Err(Refusal::UnknownKey(key.to_owned())),
        None => Ok(()),
    }
}

fn check_steps(job: &Mapping) -> Result<(), Refusal> {
    let Some(steps) = job.get("steps") else {
        return Ok(());
    };
    let shape = Refusal::UnsupportedShape("steps");
    for step in steps.as_sequence().ok_or(shape.clone())? {
        let step = step.as_mapping().ok_or(shape.clone())?;
        check_known_keys(step, STEP_KEYS)?;
    }
    Ok(())
}

fn steps(job: &Mapping) -> impl Iterator<Item = &Value> {
    job.get("steps")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
}

fn pushes_only_to(config: &Value, default_branch: &str) -> bool {
    let literal = !default_branch.is_empty() && !default_branch.contains(['*', '?', '[', '!', '+']);
    config.as_mapping().is_some_and(|filters| {
        let branches = filters.get("branches").and_then(Value::as_sequence);
        literal
            && check_known_keys(filters, "branches paths paths-ignore").is_ok()
            && branches.is_some_and(
                |names| matches!(names.as_slice(), [name] if name.as_str() == Some(default_branch)),
            )
    })
}

fn contains_expression(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("${{"),
        Value::Sequence(items) => items.iter().any(contains_expression),
        Value::Mapping(map) => map
            .iter()
            .any(|(key, value)| contains_expression(key) || contains_expression(value)),
        _ => false,
    }
}
