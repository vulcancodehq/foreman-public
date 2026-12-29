use chrono::DateTime;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

#[derive(Debug, Default)]
pub(super) enum FieldPatch<T> {
    #[default]
    Absent,
    Null,
    Present(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldPatch<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match Option::<Value>::deserialize(d)? {
            None => Self::Null,
            Some(v) => T::deserialize(v).map_or(Self::Null, Self::Present),
        })
    }
}

pub(super) struct Lenient<T>(pub(super) Option<T>);

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(
            Option::<Value>::deserialize(d)?.and_then(|v| T::deserialize(v).ok()),
        ))
    }
}

pub(super) fn non_empty_str(opt: &Option<String>) -> Option<&str> {
    opt.as_deref().filter(|s| !s.trim().is_empty())
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhRepo {
    pub(super) full_name: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhNumber {
    pub(super) number: Lenient<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhName {
    pub(super) name: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhTitle {
    pub(super) title: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhLogin {
    pub(super) login: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhApp {
    pub(super) slug: Lenient<String>,
    pub(super) name: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhGitRef {
    pub(super) sha: Lenient<String>,
    #[serde(rename = "ref")]
    pub(super) ref_name: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhBaseChange {
    #[serde(rename = "ref")]
    pub(super) base_ref: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhChanges {
    pub(super) base: Lenient<WhBaseChange>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhPullRequest {
    pub(super) number: Lenient<u64>,
    pub(super) state: Lenient<String>,
    pub(super) merged: Lenient<bool>,
    pub(super) draft: Lenient<bool>,
    pub(super) auto_merge: FieldPatch<Value>,
    pub(super) body: FieldPatch<String>,
    pub(super) head: Lenient<WhGitRef>,
    pub(super) base: Lenient<WhGitRef>,
    pub(super) updated_at: Lenient<String>,
    pub(super) merge_commit_sha: Lenient<String>,
    #[serde(alias = "merge_state_status", alias = "mergeStateStatus")]
    pub(super) mergeable_state: Lenient<String>,
    pub(super) changes: Lenient<WhChanges>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhCheckObj {
    pub(super) id: Lenient<u64>,
    pub(super) head_sha: Lenient<String>,
    pub(super) name: Lenient<String>,
    pub(super) status: Lenient<String>,
    pub(super) conclusion: Lenient<String>,
    pub(super) html_url: Lenient<String>,
    pub(super) details_url: Lenient<String>,
    pub(super) app: Lenient<WhApp>,
    pub(super) pull_requests: Lenient<Vec<Lenient<WhNumber>>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhCommit {
    pub(super) author: Lenient<WhLogin>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhReview {
    pub(super) id: Lenient<u64>,
    pub(super) user: Lenient<WhLogin>,
    pub(super) state: Lenient<String>,
    pub(super) submitted_at: Lenient<String>,
    pub(super) commit_id: Lenient<String>,
    pub(super) body: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhIssue {
    pub(super) number: Lenient<u64>,
    pub(super) state: Lenient<String>,
    pub(super) title: Lenient<String>,
    pub(super) body: FieldPatch<String>,
    pub(super) labels: Lenient<Vec<Lenient<WhName>>>,
    pub(super) milestone: FieldPatch<WhTitle>,
    #[serde(rename = "type")]
    pub(super) issue_type: FieldPatch<WhName>,
    pub(super) updated_at: Lenient<String>,
    pub(super) pull_request: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhSubIssueRef {
    pub(super) number: Lenient<u64>,
    pub(super) repository: Lenient<WhRepo>,
    pub(super) repository_url: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct WhPayload {
    pub(super) repository: Lenient<WhRepo>,
    pub(super) action: Lenient<String>,
    pub(super) deleted: Lenient<bool>,
    #[serde(rename = "ref")]
    pub(super) ref_name: Lenient<String>,
    pub(super) before: Lenient<String>,
    pub(super) after: FieldPatch<String>,
    pub(super) forced: Lenient<bool>,
    pub(super) pull_request: Lenient<WhPullRequest>,
    pub(super) changes: Lenient<WhChanges>,
    pub(super) check_run: Lenient<WhCheckObj>,
    pub(super) check_suite: Lenient<WhCheckObj>,
    pub(super) sha: Lenient<String>,
    pub(super) context: Lenient<String>,
    pub(super) target_url: Lenient<String>,
    pub(super) state: Lenient<String>,
    pub(super) commit: Lenient<WhCommit>,
    pub(super) sender: Lenient<WhLogin>,
    pub(super) pull_requests: Lenient<Vec<Lenient<WhNumber>>>,
    pub(super) review: Lenient<WhReview>,
    pub(super) issue: Lenient<WhIssue>,
    pub(super) parent_issue: Lenient<WhSubIssueRef>,
    pub(super) sub_issue: Lenient<WhSubIssueRef>,
}

pub(super) fn parse_rfc3339_opt(raw: Option<&str>) -> Option<i64> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
}
