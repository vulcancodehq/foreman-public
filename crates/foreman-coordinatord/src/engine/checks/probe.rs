//! The closed set of read-only probes, and the rules that decide a check without a judge.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, SecondsFormat, TimeDelta, Utc};
use foreman_contract::check::is_observed_token;
use foreman_contract::schema::is_valid_calendar_date;
use foreman_protocol::CheckVerdict;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value, json};
use url::{Url, form_urlencoded};

use crate::config::ChecksConfig;
use crate::error::{CoordError, CoordResult};
use crate::github::GitHubReader;
use crate::judge::ObservationVerdict;

const MAX_SNAPSHOT_BYTES: usize = 256 * 1024;
/// Most metrics of a snapshot, so that the context of a judge stays small.
const MAX_METRICS: usize = 256;
const MAX_TEXT_BYTES: usize = 200;
/// Oldest telemetry sample that counts if the check sets no `max_sample_age_secs`.
const MAX_SAMPLE_AGE_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum JudgeMode {
    Never,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OnPass {
    RecordOnly,
    Notify,
    CommentIssue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OnFail {
    NotifyOnly,
    FileIssue,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum GithubTarget {
    Pr {
        number: u64,
    },
    Issue {
        number: u64,
    },
    CheckRun {
        name: String,
        #[serde(default, rename = "ref")]
        reference: Option<String>,
    },
    Commit {
        sha: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "probe", rename_all = "snake_case")]
pub(super) enum Probe {
    Reminder,
    Github { target: GithubTarget },
    Telemetry { view: String },
}

#[derive(Debug, Default, Deserialize)]
struct ReadyWhen {
    min_finish_at: Option<DateTime<Utc>>,
    data_day: Option<String>,
    deployed_sha: Option<String>,
    deployed_before_start: Option<DateTime<Utc>>,
    max_sample_age_secs: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
}

#[derive(Debug, Deserialize)]
struct Assertion {
    metric: String,
    op: Op,
    value: Value,
}

/// The signed `spec` of a schedule, whose shape its schema has validated.
#[derive(Debug, Deserialize)]
pub(super) struct Spec {
    #[serde(flatten)]
    pub probe: Probe,
    pub judge_mode: JudgeMode,
    pub on_pass: OnPass,
    pub on_fail: OnFail,
    #[serde(default)]
    ready_when: ReadyWhen,
    #[serde(default)]
    assertions: Vec<Assertion>,
}

/// What a probe read. This is also the exact answer of the telemetry endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sample {
    view: String,
    sampled_at: DateTime<Utc>,
    #[serde(default)]
    finish_at: Option<DateTime<Utc>>,
    #[serde(default)]
    data_day: Option<String>,
    #[serde(default)]
    pub deployed_sha: Option<String>,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    deployed_at: Option<DateTime<Utc>>,
    /// The GitHub check run, which no telemetry endpoint may name.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    run_id: Option<u64>,
    metrics: BTreeMap<String, Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Assessment {
    Wait(String),
    Settled(CheckVerdict),
}

/// `at` in whole seconds, unless RFC 3339 cannot express its year.
fn stamp(at: DateTime<Utc>) -> Option<String> {
    let whole = DateTime::from_timestamp(at.timestamp(), 0)?;
    (0..=9999)
        .contains(&whole.year())
        .then(|| whole.to_rfc3339_opts(SecondsFormat::Secs, true))
}

fn is_commit_sha(value: &str) -> bool {
    let is_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    (7..=40).contains(&value.len()) && value.bytes().all(is_hex)
}

impl Sample {
    /// Where the sample came from: the valid fields that a result of `probe` may publish.
    pub fn provenance(&self, probe: &Probe) -> Value {
        let telemetry = matches!(probe, Probe::Telemetry { .. }).then_some(self);
        let data_day = self.data_day.as_deref();
        let deployed_sha = telemetry.and_then(|sample| sample.deployed_sha.as_deref());
        let deployed_at = telemetry.and_then(|sample| sample.deployed_at);
        let fields = [
            ("sampled_at", json!(stamp(self.sampled_at))),
            ("started_at", json!(self.started_at.and_then(stamp))),
            ("finish_at", json!(self.finish_at.and_then(stamp))),
            (
                "data_day",
                json!(data_day.filter(|day| is_valid_calendar_date(day))),
            ),
            ("run_id", json!(self.run_id)),
            (
                "deployed_sha",
                json!(deployed_sha.filter(|sha| is_commit_sha(sha))),
            ),
            ("deployed_at", json!(deployed_at.and_then(stamp))),
        ];
        let known = fields.into_iter().filter(|(_, value)| !value.is_null());
        known
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    fn is_bounded(&self) -> bool {
        let is_scalar = |value: &Value| match value {
            Value::String(text) => text.len() <= MAX_TEXT_BYTES,
            value => value.is_number() || value.is_boolean(),
        };
        self.metrics.len() <= MAX_METRICS
            && self.metrics.keys().all(|key| key.len() <= MAX_TEXT_BYTES)
            && self.metrics.values().all(is_scalar)
    }

    fn of_github(now: DateTime<Utc>, metrics: Value) -> Self {
        let metrics = match metrics {
            Value::Object(metrics) => metrics,
            _ => Map::new(),
        };
        Self {
            view: "github".to_owned(),
            sampled_at: now,
            finish_at: None,
            data_day: None,
            deployed_sha: None,
            started_at: None,
            deployed_at: None,
            run_id: None,
            metrics: metrics.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        }
    }
}

fn integer(number: &Number) -> Option<i128> {
    let signed = number.as_i64().map(i128::from);
    signed.or_else(|| number.as_u64().map(i128::from))
}

fn compare_to_float(integer: i128, float: f64) -> Option<Ordering> {
    let order = integer.cmp(&(float.trunc() as i128));
    Some(order.then(0.0.partial_cmp(&float.fract())?))
}

fn compare_exactly(left: &Number, right: &Number) -> Option<Ordering> {
    match (integer(left), integer(right)) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        (Some(left), None) => compare_to_float(left, right.as_f64()?),
        (None, Some(right)) => compare_to_float(right, left.as_f64()?).map(Ordering::reverse),
        (None, None) => left.as_f64()?.partial_cmp(&right.as_f64()?),
    }
}

impl Assertion {
    /// Whether the assertion holds, or `None` if the metric has another type.
    fn holds(&self, metric: &Value) -> Option<bool> {
        let order = match (metric, &self.value) {
            (Value::Number(metric), Value::Number(value)) => compare_exactly(metric, value)?,
            (Value::Bool(metric), Value::Bool(value)) => metric.cmp(value),
            (Value::String(metric), Value::String(value)) => metric.cmp(value),
            _ => return None,
        };
        Some(match self.op {
            Op::Eq => order.is_eq(),
            Op::Ne => order.is_ne(),
            Op::Lt => order.is_lt(),
            Op::Lte => order.is_le(),
            Op::Gt => order.is_gt(),
            Op::Gte => order.is_ge(),
        })
    }
}

impl Spec {
    /// Whether the founder and this host both let a failure of the check file a Bug.
    pub fn may_file(&self, config: &ChecksConfig) -> bool {
        config.allow_issue_filing && self.on_fail == OnFail::FileIssue
    }

    /// Whether a failure has to be read twice before a Bug is filed.
    pub fn needs_reread(&self) -> bool {
        matches!(self.probe, Probe::Telemetry { .. })
    }

    /// Whether the target is a run, whose end has to lie in the window of the check.
    fn observes_run(&self) -> bool {
        matches!(
            self.probe,
            Probe::Telemetry { .. }
                | Probe::Github {
                    target: GithubTarget::CheckRun { .. }
                }
        )
    }

    /// Why the sample does not show the awaited run yet, if it does not.
    fn unready(
        &self,
        sample: &Sample,
        opens: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<&'static str> {
        let ready = &self.ready_when;
        let is_telemetry = matches!(self.probe, Probe::Telemetry { .. });
        let max_age = ready
            .max_sample_age_secs
            .or(is_telemetry.then_some(MAX_SAMPLE_AGE_SECS))
            .and_then(TimeDelta::try_seconds);
        let is_of_later_second = sample.sampled_at.timestamp() > now.timestamp();
        if is_of_later_second || max_age.is_some_and(|max| now - sample.sampled_at > max) {
            return Some("the sample is not fresh");
        }
        if sample.finish_at.is_some_and(|finish| finish > now) {
            return Some("the run has not finished");
        }
        if self.observes_run() || ready.min_finish_at.is_some() {
            let earliest = ready.min_finish_at.map_or(opens, |min| min.max(opens));
            let may_lack_end = ready.data_day.is_some() && ready.min_finish_at.is_none();
            let is_in_window = sample
                .finish_at
                .map_or(may_lack_end, |finish| finish >= earliest);
            if !is_in_window {
                return Some("no run is known to have finished in the window");
            }
        }
        if ready.data_day.is_some() && ready.data_day != sample.data_day {
            return Some("the sample is of another data_day");
        }
        if ready.deployed_sha.is_some() && ready.deployed_sha != sample.deployed_sha {
            return Some("another commit is deployed");
        }
        let required = ready.deployed_before_start;
        let needs_order = required.is_some() || (is_telemetry && ready.deployed_sha.is_some());
        let times = sample.deployed_at.zip(sample.started_at);
        let is_live = times.is_some_and(|(deployed, started)| {
            deployed <= started && required.is_none_or(|required| deployed >= required)
        });
        (needs_order && !is_live)
            .then_some("the required deployment is not known to precede the run")
    }

    /// Decides the check, unless the sample is not ready or lacks a metric.
    pub fn assess(&self, sample: &Sample, opens: DateTime<Utc>, now: DateTime<Utc>) -> Assessment {
        if let Some(reason) = self.unready(sample, opens, now) {
            return Assessment::Wait(reason.to_owned());
        }
        let mut verdict = CheckVerdict::Passed;
        for assertion in &self.assertions {
            let Some(metric) = sample.metrics.get(&assertion.metric) else {
                return Assessment::Wait(format!("the sample lacks {}", assertion.metric));
            };
            match assertion.holds(metric) {
                Some(true) => {}
                Some(false) => verdict = CheckVerdict::Failed,
                None if verdict == CheckVerdict::Passed => verdict = CheckVerdict::Inconclusive,
                None => {}
            }
        }
        Assessment::Settled(verdict)
    }

    /// The asserted numbers, booleans and tokens, which a result may publish.
    pub fn observed(&self, sample: &Sample) -> Value {
        let is_exact = |value: &Value| {
            serde_json::from_str::<Value>(&value.to_string()).is_ok_and(|reread| reread == *value)
        };
        let asserted = self.assertions.iter().filter_map(|assertion| {
            let value = sample.metrics.get(&assertion.metric)?;
            let is_published = value
                .as_str()
                .map_or_else(|| is_exact(value), is_observed_token);
            is_published.then(|| (assertion.metric.clone(), value.clone()))
        });
        Value::Object(asserted.collect())
    }
}

/// The verdict after a judge looked at it. Only a deterministic pass can change.
pub(super) fn after_judge(assessed: CheckVerdict, judged: ObservationVerdict) -> CheckVerdict {
    match (assessed, judged) {
        (CheckVerdict::Passed, ObservationVerdict::Fail) => CheckVerdict::Failed,
        (CheckVerdict::Passed, ObservationVerdict::Inconclusive) => CheckVerdict::Inconclusive,
        (assessed, _) => assessed,
    }
}

fn time_of(object: &Value, key: &str) -> CoordResult<Option<DateTime<Utc>>> {
    let raw = object[key].as_str();
    raw.map(super::intake::parse_time).transpose()
}

fn text_of(object: &Value, key: &str) -> Option<String> {
    object[key].as_str().map(str::to_owned)
}

/// `commits/<reference>/<rest>` with the reference encoded as one segment.
fn commit_endpoint(reference: &str, rest: &str) -> String {
    let reference: String = form_urlencoded::byte_serialize(reference.as_bytes()).collect();
    format!("commits/{}{rest}", reference.replace('+', "%20"))
}

pub(super) async fn read_github(
    github: &GitHubReader,
    target: &GithubTarget,
    default_branch: &str,
    now: DateTime<Utc>,
) -> CoordResult<Sample> {
    match target {
        GithubTarget::Pr { number } => {
            let pull = github.object(&format!("pulls/{number}")).await?;
            let metrics = json!({
                "state": pull["state"], "open": pull["state"] == "open", "merged": pull["merged"] == true,
                "draft": pull["draft"], "head_sha": pull["head"]["sha"],
            });
            Ok(Sample {
                finish_at: time_of(&pull, "merged_at")?,
                deployed_sha: text_of(&pull["head"], "sha"),
                ..Sample::of_github(now, metrics)
            })
        }
        GithubTarget::Issue { number } => {
            let issue = github.object(&format!("issues/{number}")).await?;
            if !issue["pull_request"].is_null() {
                return Err(CoordError::answer("GitHub", "a pull request, not an issue"));
            }
            let metrics = json!({
                "state": issue["state"], "open": issue["state"] == "open",
                "state_reason": issue["state_reason"],
            });
            Ok(Sample {
                finish_at: time_of(&issue, "closed_at")?,
                ..Sample::of_github(now, metrics)
            })
        }
        GithubTarget::CheckRun { name, reference } => {
            let query = form_urlencoded::Serializer::new(String::new())
                .append_pair("check_name", name)
                .append_pair("filter", "latest")
                .append_pair("per_page", "100")
                .finish();
            let reference = reference.as_deref().unwrap_or(default_branch);
            let endpoint = commit_endpoint(reference, &format!("/check-runs?{query}"));
            let page = github.object(&endpoint).await?;
            let runs = page["check_runs"].as_array().into_iter().flatten();
            let run = runs
                .filter(|run| run["name"] == name.as_str())
                .max_by_key(|run| run["id"].as_u64())
                .filter(|run| run["status"] == "completed")
                .ok_or_else(|| CoordError::answer("GitHub", "no completed check run"))?;
            let metrics = json!({
                "conclusion": run["conclusion"], "app_id": run["app"]["id"],
                "head_sha": run["head_sha"],
            });
            Ok(Sample {
                finish_at: time_of(run, "completed_at")?,
                started_at: time_of(run, "started_at")?,
                deployed_sha: text_of(run, "head_sha"),
                run_id: run["id"].as_u64().filter(|id| *id > 0),
                ..Sample::of_github(now, metrics)
            })
        }
        GithubTarget::Commit { sha } => {
            let commit = github.object(&commit_endpoint(sha, "")).await?;
            Ok(Sample {
                finish_at: time_of(&commit["commit"]["committer"], "date")?,
                deployed_sha: text_of(&commit, "sha"),
                ..Sample::of_github(now, json!({ "sha": commit["sha"] }))
            })
        }
    }
}

fn unusable(detail: impl ToString) -> CoordError {
    CoordError::answer("the telemetry endpoint", detail)
}

pub(super) async fn read_telemetry(
    http: &reqwest::Client,
    mut url: Url,
    view: &str,
) -> CoordResult<Sample> {
    url.query_pairs_mut().append_pair("view", view);
    let failed = |error: reqwest::Error| std::io::Error::other(error.without_url());
    let mut response = http.get(url).send().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(unusable(response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > MAX_SNAPSHOT_BYTES {
            return Err(unusable("an oversized snapshot"));
        }
        body.extend_from_slice(&chunk);
    }
    let sample: Sample = serde_json::from_slice(&body).map_err(unusable)?;
    if sample.view != view {
        return Err(unusable("another view"));
    }
    if stamp(sample.sampled_at).is_none() {
        return Err(unusable("a sampled_at that RFC 3339 cannot express"));
    }
    if !sample.is_bounded() {
        return Err(unusable("metrics that are not short scalars"));
    }
    Ok(sample)
}
