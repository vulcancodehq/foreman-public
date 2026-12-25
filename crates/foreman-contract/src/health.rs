//! Default-branch health and release lifecycle classification, incident
//! fingerprinting, and incident-to-issue binding.

use std::collections::BTreeSet;

use foreman_protocol::HealthFailureKind;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{CheckEntry, ForemanConfig, parse_yaml_to_json};
use crate::sha256::sha256_hex;
use crate::snapshot::{Issue, Snapshot};

/// PR-only check contexts associated with Visual QA.
pub const VISUAL_QA_CONTEXTS: [&str; 2] = ["Visual QA", "Visual QA classification"];

/// Check observation on a commit or PR head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchCheck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<u64>,
    pub name: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Default-branch commit with check observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchCommit {
    pub oid: String,
    pub checks: Vec<WatchCheck>,
    pub pr: Option<u64>,
}

/// Check matching policy (strict requires every listed check to be present).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckPolicy {
    pub checks: Vec<CheckEntry>,
    pub strict: bool,
}

/// Release check policy with optional prerequisite health policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseHealthPolicy {
    pub checks: CheckPolicy,
    pub prerequisites: Option<CheckPolicy>,
}

/// Combined health and release evaluation policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthPolicy {
    pub checks: Vec<CheckEntry>,
    pub strict: bool,
    pub pr_only: Vec<String>,
    pub release: Option<ReleaseHealthPolicy>,
}

/// Workflow-detected or config-declared release source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum ReleaseSource {
    Config {
        checks: Vec<String>,
    },
    Workflows {
        workflow: String,
        checks: Vec<String>,
    },
    None,
    Unknown {
        reason: String,
    },
}

/// A file in `.github/workflows` on the default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFile {
    pub path: String,
    pub text: String,
}

/// Health status of a single commit (`none | pending | missing | failed | passed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum CommitHealthStatus {
    None,
    Pending,
    Missing,
    Failed,
    Passed,
}

impl CommitHealthStatus {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Completed health status (`passed | failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompletedHealthStatus {
    Passed,
    Failed,
}

/// Sanitized failing check detail recorded inside an [`Incident`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentCheck {
    pub name: String,
    pub issuer: String,
    pub state: String,
    pub run: Option<u64>,
    pub job: Option<u64>,
    pub url: Option<String>,
}

/// Default-branch health or release failure incident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    pub fingerprint: String,
    pub repo: String,
    pub commit: String,
    pub kind: HealthFailureKind,
    pub checks: Vec<IncidentCheck>,
    pub truncated: bool,
}

/// Single-commit health classification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub status: CommitHealthStatus,
    pub kind: HealthFailureKind,
    pub failing: Vec<WatchCheck>,
}

/// Latest commit observation in a lifecycle series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestHealth {
    pub commit: String,
    pub status: CommitHealthStatus,
}

/// Last completed (`passed` or `failed`) commit observation in a lifecycle series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCompletedHealth {
    pub commit: String,
    pub status: CompletedHealthStatus,
    pub kind: HealthFailureKind,
    pub incident: Option<Incident>,
    pub recovered: Option<String>,
}

/// Lifecycle summary for source or release health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleHealth {
    pub latest: Option<LatestHealth>,
    pub last_completed: Option<LastCompletedHealth>,
}

/// Combined default-branch health and optional release lifecycle health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainHealth {
    pub latest: Option<LatestHealth>,
    pub last_completed: Option<LastCompletedHealth>,
    pub release: Option<LifecycleHealth>,
}

fn eligible(entries: &[CheckEntry], pr_only: &[String]) -> Vec<CheckEntry> {
    entries
        .iter()
        .filter(|entry| !pr_only.iter().any(|p| p == entry.name()))
        .cloned()
        .collect()
}

/// Derives the default-branch health and release evaluation policy from `.github/foreman.yml`.
pub fn health_policy(config: &ForemanConfig, release: Option<&ReleaseSource>) -> HealthPolicy {
    let mut pr_only = vec!["Pair review".to_owned()];
    if config.visual_qa.is_some() {
        for ctx in VISUAL_QA_CONTEXTS {
            pr_only.push(ctx.to_owned());
        }
    }
    let raw_checks: Vec<CheckEntry> = match config
        .health
        .as_ref()
        .and_then(|h| h.required_checks.as_ref())
    {
        Some(list) => list.clone(),
        None => config
            .merge
            .required_checks
            .iter()
            .cloned()
            .map(CheckEntry::Name)
            .collect(),
    };
    let checks = eligible(&raw_checks, &pr_only);
    let strict = config
        .health
        .as_ref()
        .and_then(|h| h.required_checks.as_ref())
        .is_some();

    let release_policy = if let Some(rel) = config.release.as_ref() {
        let prereq_raw = rel.required_checks.as_deref().unwrap_or(&checks);
        Some(ReleaseHealthPolicy {
            checks: CheckPolicy {
                checks: eligible(&rel.checks, &pr_only),
                strict: true,
            },
            prerequisites: Some(CheckPolicy {
                checks: eligible(prereq_raw, &pr_only),
                strict: rel.required_checks.is_some() || strict,
            }),
        })
    } else if let Some(ReleaseSource::Workflows {
        checks: wf_checks, ..
    }) = release
    {
        let wf_entries: Vec<CheckEntry> = wf_checks.iter().cloned().map(CheckEntry::Name).collect();
        Some(ReleaseHealthPolicy {
            checks: CheckPolicy {
                checks: eligible(&wf_entries, &pr_only),
                strict: false,
            },
            prerequisites: if strict {
                Some(CheckPolicy {
                    checks: checks.clone(),
                    strict: true,
                })
            } else {
                None
            },
        })
    } else {
        None
    };

    HealthPolicy {
        checks,
        strict,
        pr_only,
        release: release_policy,
    }
}

fn is_release_name(name: &str) -> bool {
    ["release", "publish", "publication"]
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
}

/// Translates a GitHub Actions branch filter without its leading `!`. Unlike a file glob, `?` and
/// `+` repeat what precedes them. Returns `None` for a filter that GitHub rejects.
fn branch_filter(pattern: &str) -> Option<Regex> {
    let mut atoms: Vec<String> = Vec::new();
    let mut rest = pattern.chars().peekable();
    let mut previous = None;
    while let Some(next) = rest.next() {
        let atom = match next {
            '*' if rest.next_if_eq(&'*').is_some() => {
                let whole_segment = matches!(previous, None | Some('/'));
                if whole_segment && rest.next_if_eq(&'/').is_some() {
                    previous = Some('/');
                    atoms.push("(?:.+/)?".to_owned());
                    continue;
                }
                ".*".to_owned()
            }
            '*' => "[^/]*".to_owned(),
            '?' | '+' => format!("(?:{}){next}", atoms.pop()?),
            '[' => character_class(&mut rest)?,
            '\\' => regex::escape(rest.next()?.encode_utf8(&mut [0; 4])),
            literal => regex::escape(literal.encode_utf8(&mut [0; 4])),
        };
        previous = Some(next);
        atoms.push(atom);
    }
    Regex::new(&format!("^(?:{})$", atoms.concat())).ok()
}

/// Reads the listed characters and ranges up to the closing `]`.
fn character_class(rest: &mut impl Iterator<Item = char>) -> Option<String> {
    let mut class = String::from("[");
    loop {
        match rest.next()? {
            ']' if class.len() == 1 => return None,
            ']' => break,
            '-' => class.push('-'),
            '\\' => class.push_str(&format!("\\x{{{:x}}}", u32::from(rest.next()?))),
            listed => class.push_str(&format!("\\x{{{:x}}}", u32::from(listed))),
        }
    }
    class.push(']');
    Some(class)
}

fn includes_branch(patterns: Option<&Value>, branch: &str) -> bool {
    let patterns = match patterns {
        Some(Value::Array(list)) => list.as_slice(),
        Some(one) => std::slice::from_ref(one),
        None => &[],
    };
    let mut included = false;
    for pattern in patterns.iter().filter_map(Value::as_str) {
        let (filter, include) = match pattern.strip_prefix('!') {
            Some(excluded) => (excluded, false),
            None => (pattern, true),
        };
        if branch_filter(filter).is_some_and(|filter| filter.is_match(branch)) {
            included = include;
        }
    }
    included
}

fn pushes_to_branch(on: Option<&Value>, branch: &str) -> bool {
    let push = match on {
        Some(Value::String(event)) => return event == "push",
        Some(Value::Array(events)) => return events.iter().any(|event| event == "push"),
        Some(Value::Object(events)) => events.get("push"),
        _ => None,
    };
    let Some(push) = push else {
        return false;
    };
    let filter = |name| push.get(name).filter(|value| !value.is_null());
    let (branches, ignored) = (filter("branches"), filter("branches-ignore"));
    let only_tags = (filter("tags").is_some() || filter("tags-ignore").is_some())
        && branches.is_none()
        && ignored.is_none();
    (branches.is_none() || includes_branch(branches, branch))
        && !includes_branch(ignored, branch)
        && !only_tags
}

/// The static check names of the workflow's release jobs that no other policy uses.
fn release_checks(workflow: &Value, branch: &str, policy: &HealthPolicy) -> Vec<String> {
    let Some(jobs) = workflow.get("jobs").and_then(Value::as_object) else {
        return Vec::new();
    };
    if !pushes_to_branch(workflow.get("on"), branch) {
        return Vec::new();
    }
    let jobs = || jobs.iter().filter(|(_, job)| job.is_object());
    let is_release_job = |id: &str, job: &Value| {
        is_release_name(id)
            || job
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_release_name)
    };
    let any_release_job = jobs().any(|(id, job)| is_release_job(id, job));
    let is_release_workflow = workflow
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(is_release_name);
    let mut checks = Vec::new();
    for (id, job) in jobs() {
        let watched = if any_release_job {
            is_release_job(id, job)
        } else {
            is_release_workflow
        };
        let name = match job.get("name") {
            None | Some(Value::Null) => Some(id.as_str()),
            Some(name) => name.as_str(),
        };
        let Some(name) = name.filter(|_| watched && job.get("uses").is_none()) else {
            continue;
        };
        let used_elsewhere = policy.pr_only.iter().any(|check| check == name)
            || policy.checks.iter().any(|check| check.name() == name);
        if !name.contains("${{") && !used_elsewhere && !checks.iter().any(|check| check == name) {
            checks.push(name.to_owned());
        }
    }
    checks
}

/// Finds the repository's release checks: those it declares, otherwise the jobs of the first
/// workflow in path order that releases from `branch`.
pub fn detect_release_source(
    config: &ForemanConfig,
    branch: &str,
    files: &[WorkflowFile],
) -> ReleaseSource {
    if let Some(release) = &config.release {
        let checks = release.checks.iter().map(|check| check.name().to_owned());
        return ReleaseSource::Config {
            checks: checks.collect(),
        };
    }
    let policy = health_policy(config, None);
    let mut files: Vec<_> = files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
        .into_iter()
        .find_map(|file| {
            let workflow = parse_yaml_to_json(&file.text).ok()?;
            let checks = release_checks(&workflow, branch, &policy);
            (!checks.is_empty()).then(|| ReleaseSource::Workflows {
                workflow: file.path.clone(),
                checks,
            })
        })
        .unwrap_or(ReleaseSource::None)
}

pub(crate) fn is_failure_state(state: &str) -> bool {
    matches!(
        state,
        "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
    )
}

pub(crate) fn is_pass_state(state: &str) -> bool {
    matches!(state, "SUCCESS" | "NEUTRAL" | "SKIPPED")
}

fn check_issuer(check: &WatchCheck) -> &str {
    check.issuer.as_deref().unwrap_or("unknown")
}

fn check_matches(check: &WatchCheck, entry: &CheckEntry) -> bool {
    check.name != "Pair review"
        && check.name == entry.name()
        && match entry.app() {
            None => true,
            Some(app) => check_issuer(check) == app,
        }
}

/// Name and issuer that identify a check across commits and reruns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckIdentity {
    pub name: String,
    pub issuer: String,
}

impl From<&WatchCheck> for CheckIdentity {
    fn from(check: &WatchCheck) -> Self {
        Self {
            name: check.name.clone(),
            issuer: check_issuer(check).to_owned(),
        }
    }
}

/// Returns the checks on `commit` that `policy` names.
pub fn reported_checks<'a>(commit: &'a WatchCommit, policy: &CheckPolicy) -> Vec<&'a WatchCheck> {
    commit
        .checks
        .iter()
        .filter(|check| {
            policy
                .checks
                .iter()
                .any(|entry| check_matches(check, entry))
        })
        .collect()
}

/// Returns whether `commit` has `SUCCESS` from the same issuer for every failing check. An empty
/// list proves nothing.
pub fn proves_recovery(commit: &WatchCommit, failing: &[CheckIdentity]) -> bool {
    !failing.is_empty()
        && failing.iter().all(|red| {
            commit.checks.iter().any(|green| {
                green.name != "Pair review"
                    && green.name == red.name
                    && check_issuer(green) == red.issuer
                    && green.state == "SUCCESS"
            })
        })
}

/// Classifies a single commit against a [`CheckPolicy`].
pub fn classify_commit(commit: &WatchCommit, policy: &CheckPolicy) -> Classification {
    let checks = reported_checks(commit, policy);
    let failing: Vec<WatchCheck> = checks
        .iter()
        .copied()
        .filter(|check| is_failure_state(&check.state))
        .cloned()
        .collect();
    let kind = if !failing.is_empty()
        && failing.iter().all(|check| {
            check.state == "STARTUP_FAILURE"
                || (check.state == "ERROR" && check_issuer(check).starts_with("status:"))
        }) {
        HealthFailureKind::Infrastructure
    } else {
        HealthFailureKind::Source
    };
    let status = if checks.is_empty() {
        CommitHealthStatus::None
    } else if !failing.is_empty() {
        CommitHealthStatus::Failed
    } else if checks.iter().any(|check| !is_pass_state(&check.state)) {
        CommitHealthStatus::Pending
    } else if policy.strict
        && policy
            .checks
            .iter()
            .any(|entry| !checks.iter().any(|check| check_matches(check, entry)))
    {
        CommitHealthStatus::Missing
    } else {
        CommitHealthStatus::Passed
    };
    Classification {
        status,
        kind,
        failing,
    }
}

/// Classifies release publication status for a single commit.
pub fn classify_release(commit: &WatchCommit, policy: &HealthPolicy) -> Classification {
    let none = Classification {
        status: CommitHealthStatus::None,
        kind: HealthFailureKind::Release,
        failing: Vec::new(),
    };
    let Some(rel) = policy.release.as_ref() else {
        return none;
    };
    let publication = classify_commit(commit, &rel.checks);
    if publication.status == CommitHealthStatus::None {
        return none;
    }
    if let Some(prereq_policy) = rel.prerequisites.as_ref() {
        let prereq = classify_commit(commit, prereq_policy);
        if prereq.status == CommitHealthStatus::Failed {
            return Classification {
                status: CommitHealthStatus::None,
                kind: prereq.kind,
                failing: prereq.failing,
            };
        }
        if prereq.status != CommitHealthStatus::Passed {
            return Classification {
                status: CommitHealthStatus::Pending,
                kind: HealthFailureKind::Release,
                failing: Vec::new(),
            };
        }
    }

    if publication.status == CommitHealthStatus::Passed
        && reported_checks(commit, &rel.checks)
            .iter()
            .all(|check| check.state == "SKIPPED" || check.state == "NEUTRAL")
    {
        return none;
    }

    Classification {
        status: publication.status,
        kind: HealthFailureKind::Release,
        failing: publication.failing,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registration {
    Registered,
    Awaiting,
    Never,
}

fn release_registration(commit: &WatchCommit, policy: &HealthPolicy) -> Registration {
    let Some(rel) = policy.release.as_ref() else {
        return Registration::Never;
    };
    if classify_release(commit, policy).status != CommitHealthStatus::None {
        return Registration::Registered;
    }
    let pr_only = if policy.pr_only.is_empty() {
        vec!["Pair review".to_owned()]
    } else {
        policy.pr_only.clone()
    };
    if classify_commit(commit, &rel.checks).status == CommitHealthStatus::None
        && commit
            .checks
            .iter()
            .any(|check| !pr_only.iter().any(|p| p == &check.name))
        && rel
            .prerequisites
            .as_ref()
            .is_none_or(|p| classify_commit(commit, p).status != CommitHealthStatus::Failed)
    {
        return Registration::Awaiting;
    }
    Registration::Never
}

/// Returns the newest commit that has, or still awaits, a release result. Only this commit can end
/// a release failure.
pub fn deciding_release<'a>(
    main: &'a [WatchCommit],
    policy: &HealthPolicy,
) -> Option<&'a WatchCommit> {
    main.iter()
        .find(|commit| release_registration(commit, policy) != Registration::Never)
}

fn safe_url(value: Option<&str>, repo: &str) -> Option<String> {
    let raw = value?;
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let rest = without_query.strip_prefix("https://github.com/")?;
    let in_repo = |path: &str| {
        path.get(..repo.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(repo))
            && path[repo.len()..].starts_with('/')
    };
    if rest.contains('@')
        || rest.contains('\\')
        || rest.chars().any(char::is_whitespace)
        || !in_repo(rest)
    {
        return None;
    }
    let mut normalized: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg == ".." {
            normalized.pop();
        } else if seg != "." {
            normalized.push(seg);
        }
    }
    let norm_path = normalized.join("/");
    in_repo(&norm_path).then(|| format!("https://github.com/{norm_path}"))
}

/// Where a check ran, from URLs that belong to its repository.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckLocation {
    pub run: Option<u64>,
    pub url: Option<String>,
}

/// Selects the first of `urls` that names a GitHub Actions run of `repo`, otherwise the first that
/// belongs to `repo`.
pub fn check_location(repo: &str, urls: [Option<&str>; 2]) -> CheckLocation {
    let mut locations = urls.into_iter().filter_map(|url| {
        let url = safe_url(url, repo)?;
        let run = actions_run_id(&url, repo);
        Some(CheckLocation {
            run,
            url: Some(url),
        })
    });
    let first = locations.next().unwrap_or_default();
    if first.run.is_some() {
        return first;
    }
    locations.find(|other| other.run.is_some()).unwrap_or(first)
}

/// Reads the run from a URL that [`safe_url`] returned for `repo`.
fn actions_run_id(url: &str, repo: &str) -> Option<u64> {
    let path = url.get("https://github.com/".len() + repo.len()..)?;
    let id = path.strip_prefix("/actions/runs/")?.split('/').next()?;
    if !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse().ok().filter(|&id| id > 0)
}

fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        let primary = la.cmp(&lb);
        if primary != std::cmp::Ordering::Equal {
            return primary;
        }
    }
    let len_ord = a.chars().count().cmp(&b.chars().count());
    if len_ord != std::cmp::Ordering::Equal {
        return len_ord;
    }
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            return ca
                .is_ascii_uppercase()
                .cmp(&cb.is_ascii_uppercase())
                .then_with(|| ca.cmp(&cb));
        }
    }
    std::cmp::Ordering::Equal
}

/// Returns the `sha256:` fingerprint of a failure of exactly these checks on `commit`.
pub fn incident_fingerprint(repo: &str, commit: &str, failing: &[CheckIdentity]) -> String {
    let mut identity_lines: Vec<String> = failing
        .iter()
        .map(|c| format!("{}\t{}", c.name, c.issuer))
        .collect();
    identity_lines.sort();
    let identity = identity_lines.join("\n");
    let preimage = format!("{}\n{commit}\n{identity}", repo.to_ascii_lowercase());
    format!("sha256:{}", sha256_hex(preimage.as_bytes()))
}

/// Builds a deterministic [`Incident`] with a `sha256:` fingerprint from a failed commit classification.
pub fn build_incident(repo: &str, commit: &WatchCommit, result: &Classification) -> Incident {
    let mut checks = result.failing.clone();
    checks.sort_by(|a, b| {
        locale_cmp(&a.name, &b.name).then_with(|| locale_cmp(check_issuer(a), check_issuer(b)))
    });
    let identities: Vec<CheckIdentity> = checks.iter().map(Into::into).collect();
    let fingerprint = incident_fingerprint(repo, &commit.oid, &identities);
    let truncated = checks.len() > 10;
    let bounded = checks
        .into_iter()
        .take(10)
        .map(|c| {
            let iss = check_issuer(&c).to_owned();
            let url = safe_url(c.url.as_deref(), repo);
            IncidentCheck {
                name: c.name,
                issuer: iss,
                state: c.state,
                run: c.run.filter(|_| url.is_some()),
                job: c.job,
                url,
            }
        })
        .collect();

    Incident {
        fingerprint,
        repo: repo.to_owned(),
        commit: commit.oid.clone(),
        kind: result.kind,
        checks: bounded,
        truncated,
    }
}

fn evaluate_lifecycle<F, R>(
    repo: &str,
    main: &[WatchCommit],
    evaluate: F,
    registration: Option<R>,
) -> LifecycleHealth
where
    F: Fn(&WatchCommit) -> Classification,
    R: Fn(&WatchCommit) -> Registration,
{
    let results: Vec<(&WatchCommit, Classification)> =
        main.iter().map(|c| (c, evaluate(c))).collect();
    let latest = results.first().map(|(c, r)| LatestHealth {
        commit: c.oid.clone(),
        status: r.status,
    });
    let Some(index) = results.iter().position(|(_, r)| {
        matches!(
            r.status,
            CommitHealthStatus::Passed | CommitHealthStatus::Failed
        )
    }) else {
        return LifecycleHealth {
            latest,
            last_completed: None,
        };
    };

    let (decided_commit, decided_result) = &results[index];
    let failed_index = results
        .iter()
        .enumerate()
        .skip(index)
        .find(|(_, (_, r))| r.status == CommitHealthStatus::Failed)
        .map(|(i, _)| i);

    let failure = failed_index.map(|fi| {
        let (fc, fr) = &results[fi];
        build_incident(repo, fc, fr)
    });

    let recovery_index = failed_index
        .and_then(|fi| recovery_after_failure(&results, fi, index, registration.as_ref()));

    let completed_status = match decided_result.status {
        CommitHealthStatus::Passed => CompletedHealthStatus::Passed,
        CommitHealthStatus::Failed => CompletedHealthStatus::Failed,
        _ => unreachable!("index filtered to passed/failed"),
    };

    let recovered = match (recovery_index, &failure) {
        (Some(ri), Some(inc)) if ri == index => Some(inc.fingerprint.clone()),
        _ => None,
    };
    let active_incident = if recovery_index.is_some() {
        None
    } else {
        failure
    };

    LifecycleHealth {
        latest,
        last_completed: Some(LastCompletedHealth {
            commit: decided_commit.oid.clone(),
            status: completed_status,
            kind: decided_result.kind,
            incident: active_incident,
            recovered,
        }),
    }
}

fn recovery_after_failure<R>(
    results: &[(&WatchCommit, Classification)],
    fi: usize,
    index: usize,
    registration: Option<&R>,
) -> Option<usize>
where
    R: Fn(&WatchCommit) -> Registration,
{
    let (_, failed_result) = &results[fi];
    let failing: Vec<CheckIdentity> = failed_result.failing.iter().map(Into::into).collect();
    let head = match registration {
        Some(reg_fn) => results
            .iter()
            .position(|(c, _)| reg_fn(c) != Registration::Never),
        None => Some(index),
    };
    head.and_then(|h| {
        let end = if registration.is_some() {
            (h + 1).min(fi)
        } else {
            fi
        };
        if h >= end {
            return None;
        }
        results[h..end]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (row_commit, row_result))| {
                row_result.status == CommitHealthStatus::Passed
                    && proves_recovery(row_commit, &failing)
            })
            .map(|(offset, _)| h + offset)
    })
}

/// Evaluates default-branch source and release health over newest-first commits.
pub fn main_health(repo: &str, main: &[WatchCommit], policy: &HealthPolicy) -> MainHealth {
    let check_policy = CheckPolicy {
        checks: policy.checks.clone(),
        strict: policy.strict,
    };
    let source = evaluate_lifecycle(
        repo,
        main,
        |c| classify_commit(c, &check_policy),
        None::<fn(&WatchCommit) -> Registration>,
    );
    let release = if policy.release.is_some() {
        Some(evaluate_lifecycle(
            repo,
            main,
            |c| classify_release(c, policy),
            Some(|c: &WatchCommit| release_registration(c, policy)),
        ))
    } else {
        None
    };
    MainHealth {
        latest: source.latest,
        last_completed: source.last_completed,
        release,
    }
}

/// Returns active unrecovered source and release incidents from [`MainHealth`].
pub fn main_incidents(health: &MainHealth) -> Vec<Incident> {
    let mut out = Vec::new();
    if let Some(inc) = health
        .last_completed
        .as_ref()
        .and_then(|lc| lc.incident.as_ref())
    {
        out.push(inc.clone());
    }
    if let Some(inc) = health
        .release
        .as_ref()
        .and_then(|rel| rel.last_completed.as_ref())
        .and_then(|lc| lc.incident.as_ref())
    {
        out.push(inc.clone());
    }
    out
}

/// Computes the incident key from its repository and failing check identities across commits.
pub fn incident_key(incident: &Incident) -> String {
    let unique: BTreeSet<String> = incident
        .checks
        .iter()
        .map(|c| format!("{}\t{}", c.name, c.issuer))
        .collect();
    let checks = unique.into_iter().collect::<Vec<_>>().join("\n");
    let suffix = if incident.truncated {
        "\ntruncated"
    } else {
        ""
    };
    let preimage = format!(
        "{}\n{}{}",
        incident.repo.to_ascii_lowercase(),
        checks,
        suffix
    );
    format!("sha256:{}", sha256_hex(preimage.as_bytes()))
}

/// Formats the HTML comment marker embedded in incident repair issues.
pub fn incident_marker(key: &str, fingerprint: &str) -> String {
    format!("<!-- foreman-incident: key={key} fingerprint={fingerprint} -->")
}

/// Parsed incident marker from an issue body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentMarker {
    pub key: String,
    pub fingerprint: String,
}

/// Parses all `<!-- foreman-incident: key=... fingerprint=... -->` markers from `body`.
pub fn parse_incident_markers(body: &str) -> Vec<IncidentMarker> {
    let re = static_regex!(
        r"(?m)^<!-- foreman-incident: key=(sha256:[a-f0-9]{64}) fingerprint=(sha256:[a-f0-9]{64}) -->\r?$"
    );
    re.captures_iter(body)
        .map(|caps| IncidentMarker {
            key: caps[1].to_owned(),
            fingerprint: caps[2].to_owned(),
        })
        .collect()
}

/// Returns true when an issue is a p0 Bug eligible to bind a main-branch incident.
pub fn is_incident_repair(issue: &Issue) -> bool {
    issue
        .issue_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("bug"))
        && issue.has_label("priority: p0")
}

/// Awaiting-health detail on an unfiled incident when a newer commit is pending/missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingHealth {
    pub commit: String,
    pub status: CommitHealthStatus,
}

/// Filing status of a bound incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IncidentBindingStatus {
    Filed,
    AwaitingHealth,
    Unfiled,
}

/// Binding of an active [`Incident`] against open p0 Bug issues in a [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundIncident {
    pub fingerprint: String,
    pub commit: String,
    pub kind: HealthFailureKind,
    pub key: String,
    pub issue: Option<u64>,
    pub status: IncidentBindingStatus,
    pub awaiting: Option<AwaitingHealth>,
}

/// Binds each active incident to the lowest-numbered matching p0 Bug issue (by fingerprint,
/// then by key), or reports `awaiting-health` / `unfiled`.
pub fn bind_incidents(
    snapshot: &Snapshot,
    incidents: &[Incident],
    health: Option<&MainHealth>,
) -> Vec<BoundIncident> {
    let mut repairs: Vec<(&Issue, Vec<IncidentMarker>)> = snapshot
        .issues
        .iter()
        .filter(|i| is_incident_repair(i))
        .map(|i| (i, parse_incident_markers(&i.body)))
        .collect();
    repairs.sort_by_key(|(i, _)| i.number);

    incidents
        .iter()
        .map(|inc| {
            let key = incident_key(inc);
            let bound = repairs
                .iter()
                .find(|(_, markers)| markers.iter().any(|m| m.fingerprint == inc.fingerprint))
                .or_else(|| {
                    repairs
                        .iter()
                        .find(|(_, markers)| markers.iter().any(|m| m.key == key))
                })
                .map(|(issue, _)| issue.number);

            let latest = match inc.kind {
                HealthFailureKind::Release => health
                    .and_then(|h| h.release.as_ref())
                    .and_then(|r| r.latest.as_ref()),
                _ => health.and_then(|h| h.latest.as_ref()),
            };
            let awaiting = latest
                .filter(|l| {
                    l.commit != inc.commit
                        && matches!(
                            l.status,
                            CommitHealthStatus::Pending | CommitHealthStatus::Missing
                        )
                })
                .map(|l| AwaitingHealth {
                    commit: l.commit.clone(),
                    status: l.status,
                });

            let status = if bound.is_some() {
                IncidentBindingStatus::Filed
            } else if awaiting.is_some() {
                IncidentBindingStatus::AwaitingHealth
            } else {
                IncidentBindingStatus::Unfiled
            };

            BoundIncident {
                fingerprint: inc.fingerprint.clone(),
                commit: inc.commit.clone(),
                kind: inc.kind,
                key,
                issue: bound,
                status,
                awaiting,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_config;

    const CONFIG: &str =
        "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check, Pair review]\n";

    fn detected(config: &str, branch: &str, workflows: &[&str]) -> Vec<String> {
        let files: Vec<_> = workflows
            .iter()
            .enumerate()
            .map(|(index, text)| WorkflowFile {
                path: format!(".github/workflows/{index}.yml"),
                text: (*text).to_owned(),
            })
            .rev()
            .collect();
        match detect_release_source(&parse_config(config).unwrap(), branch, &files) {
            ReleaseSource::Workflows { checks, .. } | ReleaseSource::Config { checks } => checks,
            ReleaseSource::None | ReleaseSource::Unknown { .. } => Vec::new(),
        }
    }

    #[test]
    fn release_checks_come_from_the_first_workflow_that_releases_from_the_branch() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "a release workflow supplies every static job",
                &[
                    "name: Release\non: {push: {branches: [main]}}\njobs: {ship: {}, tag: {name: Tag it}}",
                ],
                &["ship", "Tag it"],
            ),
            (
                "matching jobs win over their workflow's other jobs",
                &["name: Release\non: push\njobs: {test: {}, publish: {name: Ship}}"],
                &["Ship"],
            ),
            (
                "names match in any case",
                &["on: [push]\njobs: {ship: {name: PUBLICATION}}"],
                &["PUBLICATION"],
            ),
            (
                "the first path with checks left wins",
                &[
                    "name: [invalid",
                    "on: push\njobs: {release: {name: check}}",
                    "on: push\njobs: {release: {}}",
                    "on: push\njobs: {publish: {}}",
                ],
                &["release"],
            ),
            (
                "excluded jobs",
                &[
                    "name: Release\non: push\njobs: {check: {}, pair: {name: Pair review}, reuse: {uses: o/r/.github/workflows/x.yml@main}, matrix: {name: 'ship ${{ matrix.os }}'}}",
                ],
                &[],
            ),
            ("no push", &["on: pull_request\njobs: {release: {}}"], &[]),
            (
                "tags only",
                &["on: {push: {tags: ['v*']}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "another branch",
                &["on: {push: {branches: [develop]}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "an excluded branch",
                &["on: {push: {branches: ['*', '!main']}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "an ignored branch",
                &["on: {push: {branches-ignore: [main]}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "a repeated class",
                &["on: {push: {branches: ['mai[a-z]+']}}\njobs: {release: {}}"],
                &["release"],
            ),
            (
                "an optional character",
                &["on: {push: {branches: ['mainx?']}}\njobs: {release: {}}"],
                &["release"],
            ),
            (
                "a branch included again",
                &["on: {push: {branches: ['**', '!ma*', 'main']}}\njobs: {release: {}}"],
                &["release"],
            ),
            (
                "a branch excluded again",
                &["on: {push: {branches: [main, '!mainx?']}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "an ignored branch with an optional character",
                &["on: {push: {branches-ignore: ['mainx?']}}\njobs: {release: {}}"],
                &[],
            ),
            (
                "a single branch pattern beside tags",
                &["on: {push: {branches: 'ma*', tags: ['v*']}}\njobs: {release: {}}"],
                &["release"],
            ),
        ];
        for (case, workflows, expected) in cases {
            let mut checks = detected(CONFIG, "main", workflows);
            checks.sort();
            let mut expected = expected.to_vec();
            expected.sort_unstable();
            assert_eq!(checks, expected, "{case}");
        }
        let versions = "on: {push: {branches: ['release/[0-9]+']}}\njobs: {release: {}}";
        assert_eq!(detected(CONFIG, "release/12", &[versions]), ["release"]);
        for branch in ["release/", "release/1x", "release/1/2", "main"] {
            assert!(detected(CONFIG, branch, &[versions]).is_empty(), "{branch}");
        }
        let declared = format!("{CONFIG}release:\n  checks: [deploy]\n");
        let workflow = "on: push\njobs: {release: {}}";
        assert_eq!(detected(&declared, "main", &[workflow]), ["deploy"]);
    }

    #[test]
    fn branch_filters_follow_github_actions_syntax() {
        for (filter, matching, other) in [
            (
                "feature/*",
                &["feature/a", "feature/"][..],
                &["feature/a/b"][..],
            ),
            ("feature/**", &["feature/a", "feature/a/b"], &["feature"]),
            ("**", &["main", "a/b"], &[]),
            ("**/fix", &["fix", "a/fix", "a/b/fix"], &["afix"]),
            ("a**/b", &["a/b", "ax/y/b"], &["ab"]),
            ("v[12].[0-9]+", &["v1.0", "v2.10"], &["v3.0", "v1.", "v1x0"]),
            ("[a-c]?x", &["x", "ax"], &["dx", "abx"]),
            ("*+", &["main", ""], &["a/b"]),
            ("ab+?", &["a", "ab", "abb"], &["b"]),
            (r"what\?", &["what?"], &["wha", "what"]),
            (r"\!x", &["!x"], &["x"]),
            (r"[\]^]", &["]", "^"], &["a", r"\"]),
            ("a.b(c)|d$", &["a.b(c)|d$"], &["axb(c)|d$", "d"]),
            ("é+", &["é", "éé"], &["e"]),
            ("Main", &["Main"], &["main"]),
            ("", &[""], &["main"]),
        ] {
            let filter_regex = branch_filter(filter).unwrap();
            for branch in matching {
                assert!(filter_regex.is_match(branch), "{filter} {branch}");
            }
            for branch in other {
                assert!(!filter_regex.is_match(branch), "{filter} {branch}");
            }
        }
        for rejected in ["+", "?a", "[", "[a", "[]", "[z-a]", r"a\"] {
            assert!(branch_filter(rejected).is_none(), "{rejected}");
        }
    }

    #[test]
    fn a_check_location_prefers_an_actions_run_of_the_repository() {
        const JOB: &str = "https://github.com/acme/app/runs/70";
        const ACTIONS: &str = "https://github.com/acme/app/actions/runs/7/job/70";
        const MIXED_CASE: &str = "https://github.com/Acme/App/actions/runs/7/job/70";
        const OTHER_REPO: &str = "https://github.com/other/repo/actions/runs/7/job/70";
        for (html, details, run, url) in [
            (Some(JOB), Some(ACTIONS), Some(7), Some(ACTIONS)),
            (Some(ACTIONS), Some(JOB), Some(7), Some(ACTIONS)),
            (Some(MIXED_CASE), None, Some(7), Some(MIXED_CASE)),
            (None, Some(ACTIONS), Some(7), Some(ACTIONS)),
            (Some(JOB), Some("https://ci.example/7"), None, Some(JOB)),
            (Some(JOB), Some(OTHER_REPO), None, Some(JOB)),
            (Some(OTHER_REPO), Some(ACTIONS), Some(7), Some(ACTIONS)),
            (Some(OTHER_REPO), None, None, None),
            (Some(""), None, None, None),
            (None, None, None, None),
        ] {
            let expected = CheckLocation {
                run,
                url: url.map(ToOwned::to_owned),
            };
            let location = check_location("acme/app", [html, details]);
            assert_eq!(location, expected, "{html:?} {details:?}");
        }
        for path in [
            "runs/70?next=/actions/runs/999",
            "runs/70#/actions/runs/999",
            "blob/main/actions/runs/999",
            "actions/runs/0/job/70",
            "actions/runs/+7",
            "actions/runs/",
            "actions/runs/7x",
            "actions/runs/99999999999999999999",
        ] {
            let url = format!("https://github.com/acme/app/{path}");
            let location = check_location("acme/app", [Some(&url), None]);
            assert_eq!(location.run, None, "{path}");
            assert!(location.url.is_some(), "{path}");
        }
        let run_url = "https://github.com/acme/app/actions/runs/7?pr=1";
        assert_eq!(
            check_location("acme/app", [Some(run_url), None]).run,
            Some(7)
        );
    }

    #[test]
    fn incident_urls_match_the_repository_in_any_case() {
        for (url, expected) in [
            (
                "https://github.com/Acme/App/runs/1?x=1#y",
                Some("https://github.com/Acme/App/runs/1"),
            ),
            ("https://github.com/acme/application/runs/1", None),
            ("https://github.com/acme/app/../other/runs/1", None),
            ("https://example.com/acme/app/runs/1", None),
        ] {
            let safe = safe_url(Some(url), "acme/app");
            assert_eq!(safe.as_deref(), expected, "{url}");
        }
    }
}
