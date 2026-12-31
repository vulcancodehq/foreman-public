//! Classification and landing of pull requests that may change workflow files.

use std::collections::BTreeSet;

use foreman_contract::workflow_gate::{
    WorkflowFileDiff, WorkflowHostRepoPolicy, WorkflowPrInput, WorkflowPrLandingVerdict,
    classify_workflow_pr, is_workflow_path,
};
use foreman_protocol::relay::{
    RELAY_WORKFLOW_LAND_OP, RelayClassifyWorkflowPrParams, RelayClassifyWorkflowPrResult,
    RelayWorkflowLandMode, RelayWorkflowLandParams, RelayWorkflowLandResult,
    RelayWorkflowPrVerdict as Verdict,
};
use foreman_protocol::{
    ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_INVALID_PARAMS, MAX_WORKFLOW_GRANTS, PeerRole, RepoSlug,
    RpcError, validate_commit_sha,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::allowlist::AutoMergeArming;
use crate::broker_client::BrokerLaneToken;
use crate::gh_allowlist::{GhLanding, PrSelector};
use crate::proxy::GraphqlCall;
use crate::server::{
    ERR_DISALLOWED_OPERATION, ERR_UPSTREAM_ERROR, RelayService, map_proxy_error, parse_rpc_params,
};
use crate::workflow_commit::{file_blob, file_selections, is_missing_file};

const FILES_PER_PAGE: usize = 100;
/// GitHub lists at most 3000 files of a pull request.
const MAX_FILE_PAGES: usize = 30;

const ARM_MUTATION: &str = "mutation RelayWorkflowLand($input: EnablePullRequestAutoMergeInput!) { enablePullRequestAutoMerge(input: $input) { pullRequest { merged autoMergeRequest { enabledAt } } } }";
const MERGE_MUTATION: &str = "mutation RelayWorkflowLand($input: MergePullRequestInput!) { mergePullRequest(input: $input) { pullRequest { merged autoMergeRequest { enabledAt } } } }";

const PR_BY_ID: &str = "query RelayPullRequestById($id: ID!) { node(id: $id) { __typename ... on PullRequest { number repository { nameWithOwner } } } }";
const PR_BY_BRANCH: &str = "query RelayPullRequestByBranch($owner: String!, $name: String!, $branch: String!) { repository(owner: $owner, name: $name) { pullRequests(headRefName: $branch, states: OPEN, first: 2) { nodes { number isCrossRepository } } } }";

/// The head commit that a lane may land, and the token that must replace the lane token, if any.
type LandingPermit = (String, Option<BrokerLaneToken>);

#[derive(Deserialize)]
struct ChangedFile {
    filename: String,
    previous_filename: Option<String>,
}

#[derive(PartialEq, Eq)]
struct PullState {
    node_id: String,
    head_oid: String,
    base: Branch,
    changed_files: u64,
    default: Option<Branch>,
}

/// Name and tip.
type Branch = (String, String);

impl PullState {
    fn parse(snapshot: &Value) -> Option<Self> {
        let repository = &snapshot["repository"];
        let pull = &repository["pullRequest"];
        let default = &repository["defaultBranchRef"];
        let branch = |name: &Value, oid: &Value| {
            let oid = oid.as_str().and_then(validate_commit_sha)?;
            Some((name.as_str()?.to_owned(), oid))
        };
        Some(Self {
            node_id: pull["id"].as_str()?.to_owned(),
            head_oid: pull["headRefOid"].as_str().and_then(validate_commit_sha)?,
            base: branch(&pull["baseRefName"], &pull["baseRefOid"])?,
            changed_files: pull["changedFiles"].as_u64()?,
            default: branch(&default["name"], &default["target"]["oid"]),
        })
    }
}

fn upstream(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_UPSTREAM_ERROR, message)
}

fn disallowed(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_DISALLOWED_OPERATION, message)
}

fn unknown(reason: impl Into<String>) -> Verdict {
    Verdict::Unknown {
        reason: reason.into(),
    }
}

fn founder_hold(reason: impl Into<String>) -> Verdict {
    Verdict::FounderHold {
        reason: reason.into(),
    }
}

fn founder_target(
    repo: &str,
    pr_number: u64,
    expected_head_oid: &str,
) -> Result<(RepoSlug, String), RpcError> {
    let invalid = |message: &str| RpcError::new(ERR_INVALID_PARAMS, message);
    let repo = RepoSlug::parse(repo).map_err(|error| invalid(&error.to_string()))?;
    if pr_number == 0 {
        return Err(invalid("pr_number must be positive"));
    }
    let head = validate_commit_sha(expected_head_oid)
        .ok_or_else(|| invalid("expected_head_oid must be a 40-character hexadecimal SHA"))?;
    Ok((repo, head))
}

impl RelayService {
    pub(crate) async fn execute_founder_workflow_op(
        &self,
        role: PeerRole,
        op: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if role != PeerRole::Founder {
            let message = "only the founder may classify or land workflow pull requests";
            return Err(RpcError::new(ERR_FORBIDDEN, message));
        }
        if op == RELAY_WORKFLOW_LAND_OP {
            let params = parse_rpc_params(params, "workflow_land")?;
            return Ok(json!(self.land_for_founder(params).await?));
        }
        let params: RelayClassifyWorkflowPrParams =
            parse_rpc_params(params, "classify_workflow_pr")?;
        let (repo, head) =
            founder_target(&params.repo, params.pr_number, &params.expected_head_oid)?;
        let token = self.fetch_lane_token(repo.as_str()).await?;
        let (_, classified) = self
            .classify_pr(&repo, params.pr_number, Some(&head), &token)
            .await?;
        Ok(json!(classified))
    }

    async fn land_for_founder(
        &self,
        params: RelayWorkflowLandParams,
    ) -> Result<RelayWorkflowLandResult, RpcError> {
        let (repo, head) =
            founder_target(&params.repo, params.pr_number, &params.expected_head_oid)?;
        if self.policy.pr_only {
            return Err(disallowed("the relay is PR-only and lands no pull request"));
        }
        let lane_token = self.fetch_lane_token(repo.as_str()).await?;
        let (pr_node_id, classified) = self
            .classify_pr(&repo, params.pr_number, Some(&head), &lane_token)
            .await?;
        let refusal = match classified.verdict {
            Verdict::Tier1Eligible {} => None,
            Verdict::NoWorkflowChanges {} => Some("it changes no workflow file".to_owned()),
            Verdict::FounderHold { reason } | Verdict::Unknown { reason } => Some(reason),
        };
        if let Some(reason) = refusal {
            let message = format!("the relay cannot land this pull request: {reason}");
            return Err(disallowed(message));
        }
        let merge_token = self.fetch_workflow_merge_token(&repo).await?;
        let (query, field) = match params.mode {
            RelayWorkflowLandMode::EnableAutoMerge => (ARM_MUTATION, "enablePullRequestAutoMerge"),
            RelayWorkflowLandMode::MergeNow => (MERGE_MUTATION, "mergePullRequest"),
        };
        let variables = json!({ "input": {
            "pullRequestId": pr_node_id, "mergeMethod": "SQUASH",
            "expectedHeadOid": head,
        } });
        let call = GraphqlCall {
            query,
            variables: Some(&variables),
            operation_name: Some("RelayWorkflowLand"),
            is_mutation: true,
        };
        let data = self.graphql_data(call, &merge_token, |_| false).await?;
        let landed = &data[field]["pullRequest"];
        let merged = landed["merged"] == true;
        let auto_merge_enabled = landed["autoMergeRequest"].is_object();
        let arming = params.mode == RelayWorkflowLandMode::EnableAutoMerge;
        if !(merged || arming && auto_merge_enabled) {
            return Err(upstream("GitHub did not confirm the landing"));
        }
        tracing::info!(repo = %repo.as_str(), pr = params.pr_number, %head, mode = ?params.mode, "relay landed a workflow pull request");
        Ok(RelayWorkflowLandResult {
            mode: params.mode,
            head_oid: head,
            pr_node_id,
            merged,
            auto_merge_enabled,
        })
    }

    async fn fetch_workflow_merge_token(
        &self,
        repo: &RepoSlug,
    ) -> Result<BrokerLaneToken, RpcError> {
        self.broker_client
            .fetch_workflow_merge_token(repo.as_str())
            .await
            .map_err(|error| {
                tracing::error!(repo = %repo.as_str(), %error, "broker workflow_merge_token fetch failed");
                RpcError::new(ERR_BROKER_ERROR, error.to_string())
            })
    }

    /// Refuses a lane landing unless its workflow changes are proven safe. The workflow token is
    /// issued only for a request that does nothing except land (`only_lands`).
    async fn guard_lane_landing(
        &self,
        (repo, number): (&RepoSlug, u64),
        expected_head: Option<&str>,
        only_lands: bool,
        lane_token: &BrokerLaneToken,
    ) -> Result<LandingPermit, RpcError> {
        if number == 0 {
            return Err(disallowed("the pull request number must be positive"));
        }
        let (_, classified) = self
            .classify_pr(repo, number, expected_head, lane_token)
            .await?;
        let workflow_token = match classified.verdict {
            Verdict::NoWorkflowChanges {} => None,
            Verdict::Tier1Eligible {} if only_lands => {
                Some(self.fetch_workflow_merge_token(repo).await?)
            }
            verdict => {
                let reason = match verdict {
                    Verdict::FounderHold { reason } | Verdict::Unknown { reason } => reason,
                    _ => "a request that lands workflow changes must do nothing else".to_owned(),
                };
                tracing::warn!(repo = %repo.as_str(), number, reason, "relay refused a lane landing");
                let message = format!("the relay cannot land this pull request: {reason}");
                return Err(disallowed(message));
            }
        };
        Ok((classified.head_oid, workflow_token))
    }

    /// Pins the mutation input in `variables` to the classified head. Returns the token that must
    /// replace the lane token, if any.
    pub(crate) async fn guard_auto_merge(
        &self,
        repo: &str,
        arming: &AutoMergeArming,
        variables: Option<&mut Value>,
        token: &BrokerLaneToken,
    ) -> Result<Option<BrokerLaneToken>, RpcError> {
        let repo = RepoSlug::parse(repo)
            .map_err(|error| RpcError::new(ERR_INVALID_PARAMS, error.to_string()))?;
        let call = GraphqlCall {
            query: PR_BY_ID,
            variables: Some(&json!({ "id": arming.pull_request_id })),
            operation_name: Some("RelayPullRequestById"),
            is_mutation: false,
        };
        let data = self.graphql_data(call, token, |_| false).await?;
        let node = &data["node"];
        let owned = node["__typename"] == "PullRequest"
            && node["repository"]["nameWithOwner"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(repo.as_str()));
        let number = node["number"].as_u64().filter(|_| owned).ok_or_else(|| {
            disallowed("pullRequestId is not a pull request of the lane repository")
        })?;
        let expected_head = arming.expected_head_oid.as_deref();
        let (head, workflow_token) = self
            .guard_lane_landing((&repo, number), expected_head, !arming.batched, token)
            .await?;
        if let Some(variables) = variables {
            variables[&arming.input_variable]["expectedHeadOid"] = json!(head);
        }
        Ok(workflow_token)
    }

    /// Returns the arguments that land the verified pull request at its classified head.
    pub(crate) async fn guard_gh_merge(
        &self,
        repo: &RepoSlug,
        landing: GhLanding,
        mut argv: Vec<String>,
        token: &BrokerLaneToken,
    ) -> Result<(Vec<String>, Option<BrokerLaneToken>), RpcError> {
        let number = match &landing.pull {
            PrSelector::Number(number) => *number,
            PrSelector::Branch(branch) => self.pr_by_branch(repo, branch, token).await?,
        };
        let (expected_head, only_lands) = (landing.expected_head, !landing.deletes_branch);
        let (head, workflow_token) = self
            .guard_lane_landing((repo, number), expected_head.as_deref(), only_lands, token)
            .await?;
        argv.insert(2, number.to_string());
        argv.push(format!("--match-head-commit={head}"));
        Ok((argv, workflow_token))
    }

    async fn pr_by_branch(
        &self,
        repo: &RepoSlug,
        branch: &str,
        token: &BrokerLaneToken,
    ) -> Result<u64, RpcError> {
        let variables = json!({ "owner": repo.owner(), "name": repo.name(), "branch": branch });
        let call = GraphqlCall {
            query: PR_BY_BRANCH,
            variables: Some(&variables),
            operation_name: Some("RelayPullRequestByBranch"),
            is_mutation: false,
        };
        let data = self.graphql_data(call, token, |_| false).await?;
        let nodes = data["repository"]["pullRequests"]["nodes"].as_array();
        match nodes.map(Vec::as_slice) {
            Some([pull]) if pull["isCrossRepository"] == false => pull["number"].as_u64(),
            _ => None,
        }
        .ok_or_else(|| disallowed("the branch must have exactly one open pull request"))
    }

    async fn classify_pr(
        &self,
        repo: &RepoSlug,
        number: u64,
        expected_head: Option<&str>,
        token: &BrokerLaneToken,
    ) -> Result<(String, RelayClassifyWorkflowPrResult), RpcError> {
        let snapshot = self.pr_snapshot(repo, number, None, token).await?;
        let pull = PullState::parse(&snapshot)
            .ok_or_else(|| upstream("GitHub did not return the pull request"))?;
        let mut workflow_paths = Vec::new();
        let verdict = if expected_head.is_some_and(|head| head != pull.head_oid) {
            unknown("the pull request head is not the expected commit")
        } else {
            self.pr_verdict((repo, number), &pull, &mut workflow_paths, token)
                .await
                .unwrap_or_else(|error| unknown(error.message))
        };
        let result = RelayClassifyWorkflowPrResult {
            verdict,
            head_oid: pull.head_oid,
            default_branch: pull.default.map(|(name, _)| name),
            workflow_paths,
        };
        Ok((pull.node_id, result))
    }

    async fn pr_verdict(
        &self,
        (repo, number): (&RepoSlug, u64),
        pull: &PullState,
        workflow_paths: &mut Vec<String>,
        token: &BrokerLaneToken,
    ) -> Result<Verdict, RpcError> {
        let changed = self
            .changed_paths(repo, number, pull.changed_files, token)
            .await?;
        workflow_paths.extend(changed.into_iter().filter(|path| is_workflow_path(path)));
        if workflow_paths.len() > MAX_WORKFLOW_GRANTS {
            return Ok(founder_hold("it changes too many workflow files"));
        }
        let head = Some((pull.head_oid.as_str(), workflow_paths.as_slice()));
        let snapshot = self.pr_snapshot(repo, number, head, token).await?;
        if PullState::parse(&snapshot).as_ref() != Some(pull) {
            return Ok(unknown("the pull request changed while it was read"));
        }
        if workflow_paths.is_empty() {
            return Ok(Verdict::NoWorkflowChanges {});
        }
        let default_branch = match &pull.default {
            Some((branch, _)) if *branch == pull.base.0 => branch,
            Some(_) => return Ok(founder_hold("its base is not the default branch")),
            None => return Ok(unknown("the default branch is unavailable")),
        };
        let base = &snapshot["repository"]["defaultBranchRef"]["target"];
        let head = &snapshot["repository"]["headCommit"];
        let diffs: Vec<_> = workflow_paths
            .iter()
            .enumerate()
            .map(|(index, path)| WorkflowFileDiff {
                path,
                base: file_blob(base, index),
                head: file_blob(head, index),
            })
            .collect();
        let paths: Vec<_> = workflow_paths.iter().map(String::as_str).collect();
        let policy = self.config.workflows.repo(repo.as_str());
        let no_policy = WorkflowHostRepoPolicy::default();
        let verdict = classify_workflow_pr(&WorkflowPrInput {
            pr_files_complete: true,
            changed_paths: &paths,
            workflow_diffs: &diffs,
            policy: policy.unwrap_or(&no_policy),
            default_branch,
        });
        Ok(match verdict {
            WorkflowPrLandingVerdict::NoWorkflowChanges => Verdict::NoWorkflowChanges {},
            WorkflowPrLandingVerdict::Tier1Eligible => Verdict::Tier1Eligible {},
            WorkflowPrLandingVerdict::FounderHold { reason } => founder_hold(reason.to_string()),
            WorkflowPrLandingVerdict::Unknown { reason } => unknown(reason.to_string()),
        })
    }

    /// Lists every changed path, with both names of a renamed file. Fails unless the list is
    /// complete.
    async fn changed_paths(
        &self,
        repo: &RepoSlug,
        number: u64,
        changed_files: u64,
        token: &BrokerLaneToken,
    ) -> Result<BTreeSet<String>, RpcError> {
        let mut paths = BTreeSet::new();
        let mut listed = 0;
        let limit = self.limits().max_graphql_response_bytes;
        for page in 1..=MAX_FILE_PAGES {
            let path = format!(
                "/repos/{}/{}/pulls/{number}/files?per_page={FILES_PER_PAGE}&page={page}",
                repo.owner(),
                repo.name()
            );
            let response = self
                .proxy
                .get(&path, (&token.token, token.installation_id), limit)
                .await
                .map_err(map_proxy_error)?;
            let status = response.status;
            if status != 200 {
                return Err(upstream(format!("GitHub returned HTTP {status}")));
            }
            let files: Vec<ChangedFile> = serde_json::from_slice(&response.body)
                .map_err(|_| upstream("GitHub returned an invalid changed-file list"))?;
            let count = files.len();
            listed += count;
            for file in files {
                paths.insert(file.filename);
                paths.extend(file.previous_filename);
            }
            if count < FILES_PER_PAGE {
                break;
            }
        }
        if listed as u64 != changed_files {
            return Err(upstream("the changed-file list is incomplete"));
        }
        Ok(paths)
    }

    async fn pr_snapshot(
        &self,
        repo: &RepoSlug,
        number: u64,
        files: Option<(&str, &[String])>,
        token: &BrokerLaneToken,
    ) -> Result<Value, RpcError> {
        let mut variables = Map::from_iter([
            ("owner".to_owned(), json!(repo.owner())),
            ("name".to_owned(), json!(repo.name())),
            ("number".to_owned(), json!(number)),
        ]);
        let (mut declared, mut base, mut head) = <(String, String, String)>::default();
        if let Some((oid, paths)) = files {
            let (path_declarations, selections) = file_selections(paths.len());
            variables.insert("head".to_owned(), json!(oid));
            for (index, path) in paths.iter().enumerate() {
                variables.insert(format!("p{index}"), json!(path));
            }
            declared = format!(", $head: GitObjectID!{path_declarations}");
            base = format!(" ... on Commit {{ oid{selections} }}");
            head = format!(
                " headCommit: object(oid: $head) {{ oid ... on Commit {{ oid{selections} }} }}"
            );
        }
        let query = format!(
            "query RelayPullRequest($owner: String!, $name: String!, $number: Int!{declared}) {{ \
             repository(owner: $owner, name: $name) {{ \
             pullRequest(number: $number) {{ id headRefOid baseRefName baseRefOid changedFiles }} \
             defaultBranchRef {{ name target {{ oid{base} }} }}{head} }} }}"
        );
        let call = GraphqlCall {
            query: &query,
            variables: Some(&Value::Object(variables)),
            operation_name: Some("RelayPullRequest"),
            is_mutation: false,
        };
        self.graphql_data(call, token, is_missing_file).await
    }
}
