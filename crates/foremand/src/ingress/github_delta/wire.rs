use chrono::DateTime;
use foreman_contract::health::{CheckLocation, check_location};
use serde::Deserialize;
use serde_json::Value;

use crate::snapshot_builder::{
    check_run_issuer, extract_closing_issues, normalize_check_run_state, normalize_check_state,
};

use super::super::commit_status_issuer;
use super::{DeltaCheckRun, DeltaIssue, DeltaPull, SnapshotCheck};

#[derive(Deserialize)]
pub(super) struct WireNamed {
    pub(super) name: String,
}
#[derive(Deserialize)]
pub(super) struct WireTitle {
    pub(super) title: String,
}
#[derive(Debug, Deserialize)]
pub(super) struct WireNumber {
    pub(super) number: u64,
}
#[derive(Deserialize)]
pub(super) struct WireSha {
    pub(super) sha: String,
}
#[derive(Deserialize)]
pub(super) struct WireLogin {
    pub(super) login: String,
}
#[derive(Deserialize)]
pub(super) struct WireFilename {
    pub(super) filename: String,
    pub(super) previous_filename: Option<String>,
    status: Option<String>,
}

impl WireFilename {
    pub(super) fn incomplete(&self) -> bool {
        self.filename.is_empty()
            || self.previous_filename.as_deref() == Some("")
            || (self.status.as_deref() == Some("renamed") && self.previous_filename.is_none())
    }
}
#[derive(Deserialize)]
pub(super) struct WireGitRef {
    pub(super) object: WireSha,
}
#[derive(Deserialize)]
pub(super) struct WireApp {
    #[serde(default)]
    pub(super) id: Option<u64>,
    #[serde(default)]
    pub(super) slug: Option<String>,
    #[serde(default)]
    pub(super) name: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct WirePullRef {
    pub(super) sha: String,
    #[serde(rename = "ref")]
    pub(super) ref_name: String,
}
#[derive(Deserialize)]
pub(super) struct WireIssue {
    pub(super) number: u64,
    pub(super) state: String,
    pub(super) title: String,
    #[serde(default)]
    pub(super) body: Option<String>,
    #[serde(default)]
    pub(super) labels: Vec<WireNamed>,
    #[serde(default)]
    pub(super) milestone: Option<WireTitle>,
    #[serde(default, rename = "type")]
    pub(super) issue_type: Option<WireNamed>,
    #[serde(default)]
    pub(super) pull_request: Option<Value>,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct WirePull {
    pub(super) number: u64,
    pub(super) state: String,
    #[serde(default)]
    pub(super) draft: bool,
    #[serde(default)]
    pub(super) merged_at: Option<String>,
    #[serde(default)]
    pub(super) merge_commit_sha: Option<String>,
    #[serde(default)]
    pub(super) auto_merge: Option<Value>,
    #[serde(default)]
    pub(super) body: Option<String>,
    pub(super) head: WirePullRef,
    pub(super) base: WirePullRef,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct WireCheckRun {
    pub(super) name: String,
    #[serde(default)]
    pub(super) id: Option<u64>,
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) conclusion: Option<String>,
    #[serde(default)]
    pub(super) app: Option<WireApp>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct WireCheckRuns {
    #[serde(default)]
    pub(super) check_runs: Vec<WireCheckRun>,
}
#[derive(Deserialize)]
pub(super) struct WireCommitStatusItem {
    pub(super) context: String,
    pub(super) state: String,
    #[serde(default)]
    pub(super) creator: Option<WireLogin>,
    #[serde(default)]
    pub(super) target_url: Option<String>,
}

pub(super) fn wire_status_to_snapshot(repo: &str, status: WireCommitStatusItem) -> SnapshotCheck {
    let login = status
        .creator
        .as_ref()
        .map(|creator| creator.login.as_str());
    SnapshotCheck {
        issuer: commit_status_issuer(login),
        name: status.context,
        state: normalize_check_state(&status.state),
        run: None,
        job: None,
        url: check_location(repo, [status.target_url.as_deref(), None]).url,
    }
}

#[derive(Deserialize)]
pub(super) struct WireCombinedStatus {
    #[serde(default)]
    pub(super) statuses: Vec<WireCommitStatusItem>,
}
#[derive(Deserialize)]
pub(super) struct WireReview {
    #[serde(default)]
    pub(super) id: Option<u64>,
    #[serde(default)]
    pub(super) user: Option<WireLogin>,
    pub(super) state: String,
    #[serde(default)]
    pub(super) submitted_at: Option<String>,
    #[serde(default)]
    pub(super) commit_id: Option<String>,
    #[serde(default)]
    pub(super) body: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct WireFileContent {
    pub(super) sha: String,
    #[serde(default)]
    pub(super) content: Option<String>,
    #[serde(default)]
    pub(super) encoding: Option<String>,
    #[serde(default)]
    pub(super) size: Option<u64>,
}

pub(super) struct CommitCheck {
    pub(super) check: SnapshotCheck,
    pub(super) app_id: Option<u64>,
}

impl From<CommitCheck> for DeltaCheckRun {
    fn from(CommitCheck { check, app_id }: CommitCheck) -> Self {
        Self {
            name: check.name,
            state: check.state,
            issuer: check.issuer,
            id: check.job,
            app_id,
        }
    }
}

pub(super) fn wire_check_to_commit_check(repo: &str, run: WireCheckRun) -> CommitCheck {
    let app_id = run.app.as_ref().and_then(|app| app.id);
    let issuer = run
        .app
        .as_ref()
        .and_then(|app| check_run_issuer(app.slug.as_deref(), app.name.as_deref()))
        .map(str::to_owned);
    let urls = [run.html_url.as_deref(), run.details_url.as_deref()];
    let CheckLocation { run: run_id, url } = check_location(repo, urls);
    CommitCheck {
        check: SnapshotCheck {
            name: run.name,
            state: normalize_check_run_state(run.status.as_deref(), run.conclusion.as_deref()),
            issuer,
            run: run_id,
            job: run.id,
            url,
        },
        app_id: app_id.filter(|&id| id != 0),
    }
}

pub(super) fn parse_rfc3339_unix(raw: Option<&str>) -> i64 {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

pub(super) fn convert_wire_issues(raw: Vec<WireIssue>) -> Vec<DeltaIssue> {
    raw.into_iter()
        .filter(|i| i.pull_request.is_none())
        .map(|i| DeltaIssue {
            number: i.number,
            state: i.state.to_ascii_lowercase(),
            title: i.title,
            body: i.body.unwrap_or_default(),
            labels: i.labels.into_iter().map(|l| l.name).collect(),
            milestone: i.milestone.map(|m| m.title),
            issue_type: i.issue_type.map(|t| t.name),
            updated_at: parse_rfc3339_unix(i.updated_at.as_deref()),
        })
        .collect()
}

pub(super) fn convert_wire_pulls(raw: Vec<WirePull>) -> Vec<DeltaPull> {
    raw.into_iter()
        .map(|p| {
            let state = if p.merged_at.is_some() {
                "merged".to_owned()
            } else {
                p.state.to_ascii_lowercase()
            };
            let closing_issues = p
                .body
                .as_deref()
                .map(extract_closing_issues)
                .unwrap_or_default();
            DeltaPull {
                number: p.number,
                head_sha: p.head.sha,
                base_sha: p.base.sha,
                base_ref: p.base.ref_name,
                branch: p.head.ref_name,
                state,
                draft: p.draft,
                auto_merge: p.auto_merge.is_some(),
                body: p.body,
                closing_issues,
                merge_sha: p.merge_commit_sha,
                updated_at: parse_rfc3339_unix(p.updated_at.as_deref()),
            }
        })
        .collect()
}
