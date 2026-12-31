//! Validation and GitHub payloads for `relay.workflow_commit`.

use std::collections::HashSet;
use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STD};
use foreman_contract::workflow_gate::{
    MAX_WORKFLOW_BYTES, WorkflowBlob, WorkflowCommitInput, WorkflowCommitVerdict, WorkflowFileDiff,
    WorkflowHostRepoPolicy, classify_workflow_commit,
};
use foreman_protocol::relay::{
    ERR_BRANCH_NOT_FOUND, RelayWorkflowCommitParams, split_commit_message,
};
use foreman_protocol::{
    CapClaims, ERR_INVALID_PARAMS, MAX_WORKFLOW_GRANTS, RepoSlug, RpcError, WorkflowTier,
    is_issue_branch, is_safe_git_ref, validate_commit_sha, validate_workflow_grants,
};
use serde_json::{Map, Value, json};

use crate::allowlist::is_protected_branch;
use crate::config::is_exact_workflow_path;
use crate::server::{ERR_DISALLOWED_OPERATION, ERR_PAYLOAD_TOO_LARGE, ERR_UPSTREAM_ERROR};

pub(crate) const COMMIT_MUTATION: &str = "mutation RelayWorkflowCommit($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid url } } }";

const REGULAR_FILE_MODES: [u64; 2] = [0o100_644, 0o100_755];

struct WorkflowAddition {
    path: String,
    contents: Vec<u8>,
}

/// A request that passed every check that needs no network access.
pub(crate) struct WorkflowCommit {
    branch: String,
    expected_head: String,
    message: Value,
    additions: Vec<WorkflowAddition>,
}

fn disallowed(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_DISALLOWED_OPERATION, message)
}

impl WorkflowCommit {
    pub(crate) fn validate(
        params: RelayWorkflowCommitParams,
        claims: &CapClaims,
        protected_branches: &[String],
    ) -> Result<Self, RpcError> {
        let invalid = |message: &str| RpcError::new(ERR_INVALID_PARAMS, message);
        let branch = params.branch;
        if !is_issue_branch(&branch, claims.issue)
            || !is_safe_git_ref(&branch)
            || branch.contains('@')
            || is_protected_branch(&branch, protected_branches)
        {
            return Err(disallowed(format!(
                "branch {branch:?} is not an unprotected branch of issue #{}",
                claims.issue
            )));
        }
        let expected_head = validate_commit_sha(&params.expected_head_oid)
            .ok_or_else(|| invalid("expected_head_oid must be a 40-character hexadecimal SHA"))?;
        let (headline, body) = split_commit_message(&params.message)
            .ok_or_else(|| invalid("message is too long, contains NUL or has no headline"))?;
        if params.additions.is_empty() || params.additions.len() > MAX_WORKFLOW_GRANTS {
            return Err(invalid("additions must hold 1 to 16 workflow files"));
        }
        validate_workflow_grants(&claims.workflow_grants)
            .map_err(|error| disallowed(format!("invalid workflow grants: {error}")))?;
        let mut seen = HashSet::new();
        for addition in &params.additions {
            let path = &addition.path;
            if !is_exact_workflow_path(path) || !seen.insert(path) {
                return Err(disallowed(format!(
                    "{path:?} is repeated or is not a workflow file"
                )));
            }
            if !claims
                .workflow_grants
                .iter()
                .any(|grant| grant.path == *path)
            {
                return Err(disallowed(format!("{path:?} is not granted to this lane")));
            }
        }
        let message = json!({ "headline": headline, "body": body });
        let too_large = |path: &str| {
            let message = format!("{path:?} exceeds {MAX_WORKFLOW_BYTES} bytes");
            RpcError::new(ERR_PAYLOAD_TOO_LARGE, message)
        };
        let additions = params
            .additions
            .into_iter()
            .map(|addition| {
                let path = addition.path;
                if addition.contents_b64.len() > MAX_WORKFLOW_BYTES.div_ceil(3) * 4 {
                    return Err(too_large(&path));
                }
                let contents = BASE64_STD
                    .decode(addition.contents_b64)
                    .map_err(|_| invalid("contents_b64 is invalid base64"))?;
                if contents.len() > MAX_WORKFLOW_BYTES {
                    return Err(too_large(&path));
                }
                Ok(WorkflowAddition { path, contents })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            branch,
            expected_head,
            message,
            additions,
        })
    }

    /// Reads the branch tip, the default branch and the base files in one query, so that all of
    /// them describe the same moment.
    pub(crate) fn snapshot_query(&self, repo: &RepoSlug) -> (String, Value) {
        let mut variables = Map::from_iter([
            ("owner".to_owned(), json!(repo.owner())),
            ("name".to_owned(), json!(repo.name())),
            (
                "branch".to_owned(),
                json!(format!("refs/heads/{}", self.branch)),
            ),
        ]);
        for (index, addition) in self.additions.iter().enumerate() {
            variables.insert(format!("p{index}"), json!(addition.path));
        }
        let (declared, files) = file_selections(self.additions.len());
        let query = format!(
            "query RelayWorkflowSnapshot($owner: String!, $name: String!, $branch: String!{declared}) {{ \
             repository(owner: $owner, name: $name) {{ \
             branch: ref(qualifiedName: $branch) {{ target {{ oid }} }} \
             defaultBranchRef {{ name target {{ oid ... on Commit {{{files} }} }} }} }} }}"
        );
        (query, Value::Object(variables))
    }

    /// Classifies every file against the live default branch, then checks the branch tip.
    pub(crate) fn classify(
        &self,
        snapshot: &Value,
        claims: &CapClaims,
        policy: &WorkflowHostRepoPolicy,
        pr_only: bool,
    ) -> Result<WorkflowTier, RpcError> {
        let unavailable =
            || RpcError::new(ERR_UPSTREAM_ERROR, "GitHub returned an incomplete snapshot");
        let repository = snapshot.get("repository").ok_or_else(unavailable)?;
        let default = &repository["defaultBranchRef"];
        let default_branch = default["name"].as_str().ok_or_else(unavailable)?;
        let target = &default["target"];
        target["oid"]
            .as_str()
            .and_then(validate_commit_sha)
            .ok_or_else(unavailable)?;
        if default_branch.eq_ignore_ascii_case(&self.branch) {
            return Err(disallowed(
                "workflow commits cannot target the default branch",
            ));
        }
        let files: Vec<_> = self
            .additions
            .iter()
            .enumerate()
            .map(|(index, addition)| WorkflowFileDiff {
                path: &addition.path,
                base: file_blob(target, index),
                head: WorkflowBlob::Bytes(&addition.contents),
            })
            .collect();
        let verdict = classify_workflow_commit(&WorkflowCommitInput {
            files: &files,
            grants: &claims.workflow_grants,
            policy,
            pr_only,
            default_branch,
        });
        let tier = match verdict {
            WorkflowCommitVerdict::Accepted { tier } => tier,
            WorkflowCommitVerdict::Refused { reason } => {
                return Err(disallowed(format!("workflow commit refused: {reason}")));
            }
        };
        let tip = match repository.get("branch") {
            Some(Value::Null) => {
                let message = format!("branch {:?} does not exist", self.branch);
                return Err(RpcError::new(ERR_BRANCH_NOT_FOUND, message));
            }
            Some(branch) => branch["target"]["oid"].as_str().ok_or_else(unavailable)?,
            None => return Err(unavailable()),
        };
        if !tip.eq_ignore_ascii_case(&self.expected_head) {
            return Err(disallowed(format!(
                "expected_head_oid is not the tip of {:?}, which is at {tip}",
                self.branch
            )));
        }
        Ok(tier)
    }

    pub(crate) fn mutation_variables(&self, repo: &str) -> Value {
        let additions: Vec<_> = self
            .additions
            .iter()
            .map(|file| json!({ "path": file.path, "contents": BASE64_STD.encode(&file.contents) }))
            .collect();
        json!({ "input": {
            "branch": { "repositoryNameWithOwner": repo, "branchName": self.branch },
            "message": self.message,
            "expectedHeadOid": self.expected_head,
            "fileChanges": { "additions": additions },
        } })
    }
}

/// Declares `$p<index>` variables and selects those files of a commit for [`file_blob`].
pub(crate) fn file_selections(count: usize) -> (String, String) {
    let (mut declared, mut files) = (String::new(), String::new());
    for index in 0..count {
        let _ = write!(declared, ", $p{index}: String!");
        let _ = write!(
            files,
            " f{index}: file(path: $p{index}) {{ mode object {{ ... on Blob {{ text isTruncated byteSize }} }} }}"
        );
    }
    (declared, files)
}

/// GitHub answers a missing `file(path:)` with `null` and a `NOT_FOUND` error for its alias.
pub(crate) fn is_missing_file(error: &Value) -> bool {
    let path: Option<Vec<_>> = error["path"]
        .as_array()
        .and_then(|path| path.iter().map(Value::as_str).collect());
    let alias = match path.as_deref() {
        Some(
            ["repository", "defaultBranchRef", "target", alias]
            | ["repository", "headCommit", alias],
        ) => alias.strip_prefix('f'),
        _ => None,
    };
    error["type"] == "NOT_FOUND" && alias.is_some_and(|index| index.parse::<usize>().is_ok())
}

pub(crate) fn file_blob(commit: &Value, index: usize) -> WorkflowBlob<'_> {
    let Some(entry) = commit.get(format!("f{index}")) else {
        return WorkflowBlob::Unreadable;
    };
    if entry.is_null() {
        return WorkflowBlob::Absent;
    }
    let blob = &entry["object"];
    let regular = entry["mode"]
        .as_u64()
        .is_some_and(|mode| REGULAR_FILE_MODES.contains(&mode));
    match blob["text"].as_str() {
        Some(text)
            if regular
                && blob["isTruncated"] == false
                && blob["byteSize"].as_u64() == Some(text.len() as u64) =>
        {
            WorkflowBlob::Bytes(text.as_bytes())
        }
        _ => WorkflowBlob::Unreadable,
    }
}
