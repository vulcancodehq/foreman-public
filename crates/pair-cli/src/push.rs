use std::collections::HashSet;
use std::path::Path;

use clap::Args;
use foreman_ipc::{TrustedFileError, read_regular_file_bounded_nofollow};
use foreman_protocol::relay::{
    ERR_BRANCH_NOT_FOUND, RELAY_WORKFLOW_COMMIT_OP, RelayWorkflowCommitAddition,
    RelayWorkflowCommitParams, RelayWorkflowCommitResult, split_commit_message,
};
use foreman_protocol::{
    CapClaims, FOREMAN_LANE_CAP_ENV, RepoSlug, WorkflowFileGrant, is_issue_branch, is_safe_git_ref,
    validate_commit_sha,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::rpc_client::{SocketKind, scrub_secret, trim_secret};
use crate::{
    CliError, GlobalRpcConfig, JsonView, emit_json_or, validate_git_ref, validate_repo_slug,
    validate_sha40,
};

const MAX_PUSH_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PUSH_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const EXIT_STALE_WORKFLOW_BASE: i32 = 3;
/// The shared branch of author screenshots that contract §7 makes every lane push to.
const SCREENSHOT_BRANCH: &str = "pr-pictures";

const CREATE_COMMIT_MUTATION: &str = "\
mutation CreateCommit($input: CreateCommitOnBranchInput!) { \
  createCommitOnBranch(input: $input) { commit { oid url } } \
}";
const REPO_ID_QUERY: &str = "\
query PushRepositoryId($owner: String!, $name: String!) { \
  repository(owner: $owner, name: $name) { id } \
}";
const WORKFLOW_BASE_QUERY: &str = "\
query PushWorkflowBase($owner: String!, $name: String!, $expectedHead: GitObjectID!) { \
  repository(owner: $owner, name: $name) { \
    base: object(oid: $expectedHead) { \
      ... on Commit { workflows: file(path: \".github/workflows\") { oid } } \
    } \
    defaultBranchRef { \
      name \
      target { \
        oid \
        ... on Commit { workflows: file(path: \".github/workflows\") { oid } } \
      } \
    } \
  } \
}";
const CREATE_REF_MUTATION: &str = "\
mutation CreateBranch($input: CreateRefInput!) { \
  createRef(input: $input) { ref { name } } \
}";

#[derive(Debug, Args)]
pub struct PushArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "REF")]
    pub branch: String,
    #[arg(long, value_name = "SHA40")]
    pub expected_head: String,
    #[arg(long, value_name = "TEXT")]
    pub message: String,
    #[arg(long = "add", value_name = "REPO_PATH=LOCAL_FILE")]
    pub add: Vec<String>,
    #[arg(long = "delete", value_name = "REPO_PATH")]
    pub delete: Vec<String>,
    /// Optional assertion of the lane's issue; requires `--attempt-id`. Omit both in a Foreman lane:
    /// its capability token already binds them.
    #[arg(long, value_name = "ISSUE")]
    pub issue: Option<u64>,
    /// Optional assertion of the lane's existing attempt; requires `--issue`. Never generate a UUID.
    /// Omit both in a Foreman lane: its capability token already binds them.
    #[arg(long, value_name = "UUID")]
    pub attempt_id: Option<String>,
    #[arg(long)]
    pub dry_run: bool,
}

fn required_secret_env(name: &str) -> Result<SecretString, CliError> {
    let raw = std::env::var(name)
        .map_err(|_| CliError::runtime(format!("missing capability token in {name}")))?;
    trim_secret(raw).ok_or_else(|| CliError::runtime(format!("empty capability token in {name}")))
}

struct StagedAddition {
    repo_path: String,
    byte_len: usize,
    contents_b64: String,
}

impl StagedAddition {
    fn summary(&self) -> Value {
        json!({"path": self.repo_path, "bytes": self.byte_len})
    }
}

fn validate_repo_file_path(
    raw: &str,
    flag: &str,
    grants: &[WorkflowFileGrant],
) -> Result<String, CliError> {
    if !foreman_protocol::is_clean_relative_path(raw)
        || raw.split('/').any(|s| s.eq_ignore_ascii_case(".git"))
    {
        return Err(CliError::usage(format!(
            "{flag} repository path {raw:?} must be a clean relative path without traversal or .git segments"
        )));
    }
    let lower = raw.to_ascii_lowercase();
    if (lower == ".github/workflows" || lower.starts_with(".github/workflows/"))
        && !grants.iter().any(|grant| grant.path == raw)
    {
        return Err(CliError::usage(format!(
            "{flag} cannot modify .github/workflows ({raw:?}): a lane may only add workflow files granted to it, on its issue branch"
        )));
    }
    Ok(raw.to_owned())
}

fn stage_push_changes(
    add_specs: &[String],
    delete_specs: &[String],
    grants: &[WorkflowFileGrant],
) -> Result<(Vec<StagedAddition>, Vec<String>), CliError> {
    let mut seen = HashSet::new();
    let mut total_bytes = 0usize;
    let mut additions = Vec::with_capacity(add_specs.len());
    for spec in add_specs {
        let Some((raw_repo, raw_local)) = spec.split_once('=') else {
            return Err(CliError::usage(format!(
                "--add expects <REPO_PATH>=<LOCAL_FILE>, got {spec:?}"
            )));
        };
        if raw_local.is_empty() {
            return Err(CliError::usage(format!(
                "--add local path empty ({spec:?})"
            )));
        }
        let repo_path = validate_repo_file_path(raw_repo, "--add", grants)?;
        if !seen.insert(repo_path.clone()) {
            return Err(CliError::usage(format!(
                "duplicate staged path {repo_path:?}"
            )));
        }
        let buf = read_push_file(Path::new(raw_local))?;
        total_bytes = total_bytes.saturating_add(buf.len());
        if total_bytes > MAX_PUSH_TOTAL_BYTES {
            return Err(CliError::usage(format!(
                "total push payload exceeds {MAX_PUSH_TOTAL_BYTES} bytes"
            )));
        }
        additions.push(StagedAddition {
            repo_path,
            byte_len: buf.len(),
            contents_b64: encode_base64(&buf),
        });
    }
    let mut deletions = Vec::with_capacity(delete_specs.len());
    for raw in delete_specs {
        let repo_path = validate_repo_file_path(raw, "--delete", &[])?;
        if !seen.insert(repo_path.clone()) {
            return Err(CliError::usage(format!(
                "duplicate staged path {repo_path:?}"
            )));
        }
        deletions.push(repo_path);
    }
    Ok((additions, deletions))
}

fn read_push_file(path: &Path) -> Result<Vec<u8>, CliError> {
    read_regular_file_bounded_nofollow(path, MAX_PUSH_FILE_BYTES).map_err(|error| match error {
        TrustedFileError::NotRegularFile { .. } => {
            CliError::usage(format!("--add {} must be a regular file", path.display()))
        }
        TrustedFileError::InvalidSize { .. } => CliError::usage(format!(
            "--add {} exceeds {MAX_PUSH_FILE_BYTES} bytes",
            path.display()
        )),
        TrustedFileError::Io { source, .. } => {
            CliError::runtime(format!("open {}: {source}", path.display()))
        }
        other => CliError::runtime(format!("open {}: {other}", path.display())),
    })
}

pub fn run_push(cfg: &GlobalRpcConfig<'_>, args: &PushArgs) -> Result<i32, CliError> {
    let repo = validate_repo_slug(&args.repo)?;
    validate_git_ref("--branch", &args.branch)?;
    let expected_head = validate_sha40("--expected-head", &args.expected_head)?;
    let (headline, body) = split_commit_message(&args.message).ok_or_else(|| {
        CliError::usage("--message must have a headline, no NUL and at most 65536 bytes")
    })?;

    let lane = push_lane(args)?;
    let claims = capability_claims();
    let issue = lane.map(|(issue, _)| issue);
    if let Some(issue) = issue.or(claims.as_ref().map(|claims| claims.issue)) {
        check_lane_branch(&args.branch, issue)?;
    }
    let branch = branch_name(&args.branch);
    let grants = claims.as_ref().filter(|_| branch != SCREENSHOT_BRANCH);
    let grants = grants.map_or(&[][..], |claims| &claims.workflow_grants);

    let (additions, deletions) = stage_push_changes(&args.add, &args.delete, grants)?;
    let (workflows, additions): (Vec<_>, Vec<_>) = additions
        .into_iter()
        .partition(|file| grants.iter().any(|grant| grant.path == file.repo_path));
    let workflow_only = !workflows.is_empty() && additions.is_empty() && deletions.is_empty();
    if args.dry_run {
        let summary = json!({
            "dry_run": true,
            "op": if workflow_only { RELAY_WORKFLOW_COMMIT_OP } else { "relay.graphql" },
            "mutation": "createCommitOnBranch",
            "repo": args.repo,
            "branch": args.branch,
            "expected_head": expected_head,
            "headline": headline,
            "has_body": body.is_some(),
            "deletions": deletions,
        });
        return emit_dry_run(cfg.json, summary, &additions, &workflows);
    }

    let cap = required_secret_env(FOREMAN_LANE_CAP_ENV)?;
    let binding = lane_binding(&args.repo, lane, &cap);
    let call = |query: &str, operation: &str, variables: Value| {
        let mut rpc = binding.clone();
        rpc.insert("query".into(), json!(query));
        rpc.insert("operation_name".into(), json!(operation));
        rpc.insert("variables".into(), variables);
        cfg.call_secret(
            SocketKind::Relay,
            "relay.graphql",
            Value::Object(rpc),
            Some(&cap),
        )
    };
    let create_branch = || create_push_branch(&call, &repo, &args.branch, &expected_head, &cap);
    let push_workflows =
        |parent: &str| push_workflows(cfg, args, (&cap, claims.as_ref()), parent, &workflows);
    let pushed = if workflow_only {
        match push_workflows(&expected_head) {
            Err(CliError::Runtime {
                code: Some(code), ..
            }) if code == ERR_BRANCH_NOT_FOUND => {
                create_branch()?;
                push_workflows(&expected_head)?
            }
            pushed => pushed?,
        }
    } else {
        let variables = json!({"input": {
            "branch": {"repositoryNameWithOwner": args.repo, "branchName": args.branch},
            "message": commit_message(headline, body),
            "expectedHeadOid": expected_head,
            "fileChanges": commit_file_changes(additions, deletions),
        }});
        let code = push_code(&call, create_branch, &variables, &cap)?;
        if workflows.is_empty() {
            code
        } else {
            push_workflows(&code.0).map_err(|error| after_code_commit(error, branch, &code.0))?
        }
    };
    emit_push_result(cfg.json, args, &pushed)
}

fn lane_binding(repo: &str, lane: Option<(u64, Uuid)>, cap: &SecretString) -> Map<String, Value> {
    let mut binding = Map::from_iter([
        ("capability".into(), json!(cap.expose_secret())),
        ("repo".into(), json!(repo)),
    ]);
    if let Some((issue, attempt)) = lane {
        binding.insert("issue".into(), json!(issue));
        binding.insert("attempt_id".into(), json!(attempt));
    }
    binding
}

fn emit_dry_run(
    json_mode: bool,
    mut summary: Value,
    additions: &[StagedAddition],
    workflows: &[StagedAddition],
) -> Result<i32, CliError> {
    summary["additions"] = additions.iter().map(StagedAddition::summary).collect();
    if !workflows.is_empty() {
        summary["workflow_additions"] = workflows.iter().map(StagedAddition::summary).collect();
    }
    let view = JsonView(&summary);
    emit_json_or(json_mode, &summary, || {
        format!(
            "dry-run createCommitOnBranch {}@{} (+{} -{})",
            view.str("repo", ""),
            view.str("branch", ""),
            additions.len() + workflows.len(),
            summary["deletions"].as_array().map_or(0, Vec::len)
        )
    })
}

fn push_code(
    call: &impl Fn(&str, &str, Value) -> Result<Value, CliError>,
    create_branch: impl FnOnce() -> Result<(), CliError>,
    variables: &Value,
    cap: &SecretString,
) -> Result<PushedCommit, CliError> {
    let commit = || call(CREATE_COMMIT_MUTATION, "CreateCommit", variables.clone());
    let response = commit()?;
    let body = graphql_body(&response, cap)?;
    if body
        .pointer("/data/createCommitOnBranch/commit")
        .is_none_or(Value::is_null)
        && matching_graphql_errors(body, is_missing_branch_error)
    {
        create_branch()?;
        return created_commit(cap, &commit()?);
    }
    created_commit(cap, &response)
}

fn after_code_commit(mut error: CliError, branch: &str, code_oid: &str) -> CliError {
    if let CliError::Runtime { message, .. } = &mut error {
        message.push_str(&format!(
            ". The other files are on {branch} as commit {code_oid}, but the workflow commit is not confirmed. \
             Check the branch tip, then push only the workflow files with it as --expected-head"
        ));
    }
    error
}

fn push_workflows(
    cfg: &GlobalRpcConfig<'_>,
    args: &PushArgs,
    (cap, claims): (&SecretString, Option<&CapClaims>),
    expected_head: &str,
    files: &[StagedAddition],
) -> Result<PushedCommit, CliError> {
    let claims = claims.ok_or_else(|| CliError::runtime("unreadable capability token"))?;
    let additions = files.iter().map(|file| RelayWorkflowCommitAddition {
        path: file.repo_path.clone(),
        contents_b64: file.contents_b64.clone(),
    });
    let params = RelayWorkflowCommitParams {
        capability: cap.expose_secret().to_owned(),
        repo: args.repo.clone(),
        issue: args.issue.unwrap_or(claims.issue),
        attempt_id: push_lane(args)?.map_or(claims.attempt_id, |(_, attempt)| attempt),
        branch: branch_name(&args.branch).to_owned(),
        expected_head_oid: expected_head.to_owned(),
        message: args.message.clone(),
        additions: additions.collect(),
    };
    let result = cfg.call_secret(
        SocketKind::Relay,
        RELAY_WORKFLOW_COMMIT_OP,
        json!(params),
        Some(cap),
    )?;
    let RelayWorkflowCommitResult { oid, url, .. } = serde_json::from_value(result)
        .map_err(|_| CliError::runtime("relay returned an invalid workflow commit result"))?;
    Ok((oid, url))
}

fn create_push_branch(
    call: &impl Fn(&str, &str, Value) -> Result<Value, CliError>,
    repo: &RepoSlug,
    branch: &str,
    expected_head: &str,
    cap: &SecretString,
) -> Result<(), CliError> {
    let lookup = call(
        REPO_ID_QUERY,
        "PushRepositoryId",
        json!({"owner": repo.owner(), "name": repo.name()}),
    )?;
    let lookup = graphql_body(&lookup, cap)?;
    check_graphql_errors(lookup, "repository lookup", cap)?;
    let repo_id = lookup
        .pointer("/data/repository/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CliError::runtime("relay response missing repository.id"))?;
    let branch = branch_name(branch);
    let created = call(
        CREATE_REF_MUTATION,
        "CreateBranch",
        json!({"input": {
            "repositoryId": repo_id,
            "name": format!("refs/heads/{branch}"),
            "oid": expected_head,
        }}),
    )?;
    let created = graphql_body(&created, cap)?;
    if matching_graphql_errors(created, |err| {
        graphql_error_message(err).contains("already exists")
    }) {
        return Ok(());
    }
    if matching_graphql_errors(created, is_create_ref_permission_error)
        && let Some((default_branch, default_head)) =
            default_branch_with_workflow_drift(call, repo, expected_head, cap)
    {
        let original = JsonView(&created["errors"][0]).str("message", "GraphQL error");
        return Err(CliError::runtime_coded(
            scrub_secret(
                cap,
                &format!(
                    "createRef refused branch {branch} at --expected-head {}. \
                     .github/workflows changed on {default_branch} at {}. \
                     Rebase the unpublished commits onto {default_branch} and push with its head as --expected-head. \
                     GitHub reported {original}",
                    &expected_head[..7],
                    &default_head[..7],
                ),
            ),
            Some("stale_workflow_base".to_owned()),
            EXIT_STALE_WORKFLOW_BASE,
        ));
    }
    check_graphql_errors(created, "createRef", cap)?;
    if !created
        .pointer("/data/createRef/ref")
        .is_some_and(Value::is_object)
    {
        return Err(CliError::runtime("relay response missing createRef.ref"));
    }
    Ok(())
}

fn default_branch_with_workflow_drift(
    call: &impl Fn(&str, &str, Value) -> Result<Value, CliError>,
    repo: &RepoSlug,
    expected_head: &str,
    cap: &SecretString,
) -> Option<(String, String)> {
    let response = call(
        WORKFLOW_BASE_QUERY,
        "PushWorkflowBase",
        json!({"owner": repo.owner(), "name": repo.name(), "expectedHead": expected_head}),
    )
    .ok()?;
    let body = graphql_body(&response, cap).ok()?;
    if body
        .get("errors")
        .is_some_and(|errors| errors.as_array().is_none_or(|errors| !errors.is_empty()))
    {
        return None;
    }
    let repository = body.pointer("/data/repository")?;
    let default = repository.get("defaultBranchRef")?;
    let name = default
        .get("name")?
        .as_str()
        .filter(|name| is_safe_git_ref(name))?;
    let target = default.get("target")?;
    let oid = validate_commit_sha(target.get("oid")?.as_str()?)?;
    if oid == expected_head || workflow_oid(repository.get("base")?)? == workflow_oid(target)? {
        return None;
    }
    Some((name.to_owned(), oid))
}

fn workflow_oid(commit: &Value) -> Option<Option<String>> {
    match commit.get("workflows")? {
        Value::Null => Some(None),
        workflow => validate_commit_sha(workflow.get("oid")?.as_str()?).map(Some),
    }
}

fn push_lane(args: &PushArgs) -> Result<Option<(u64, Uuid)>, CliError> {
    match (args.issue, args.attempt_id.as_deref()) {
        (Some(n), Some(raw)) if n > 0 => {
            let aid = Uuid::parse_str(raw)
                .map_err(|_| CliError::usage(format!("invalid UUID --attempt-id {raw:?}")))?;
            Ok(Some((n, aid)))
        }
        (None, None) => Ok(None),
        _ => Err(CliError::usage(
            "--issue (>0) and --attempt-id must be paired or both omitted",
        )),
    }
}

/// The claims in the lane's capability. The relay verifies the signature; this unverified read
/// only lets a push that the relay would refuse fail before any network call.
fn capability_claims() -> Option<CapClaims> {
    let token = trim_secret(std::env::var(FOREMAN_LANE_CAP_ENV).ok()?)?;
    let payload = decode_base64_url(token.expose_secret().split('.').nth(1)?)?;
    serde_json::from_slice(&payload).ok()
}

fn branch_name(branch: &str) -> &str {
    branch.strip_prefix("refs/heads/").unwrap_or(branch)
}

fn check_lane_branch(branch: &str, issue: u64) -> Result<(), CliError> {
    let name = branch_name(branch);
    if name == SCREENSHOT_BRANCH || is_issue_branch(name, issue) {
        return Ok(());
    }
    Err(CliError::usage(format!(
        "--branch {branch:?} does not belong to issue #{issue}; name it <type>/<issue>-<slug>, for example feat/{issue}-short-name"
    )))
}

fn commit_message(headline: &str, body: Option<&str>) -> Value {
    let mut message = Map::from_iter([("headline".into(), json!(headline))]);
    if let Some(body) = body {
        message.insert("body".into(), json!(body));
    }
    Value::Object(message)
}

fn commit_file_changes(additions: Vec<StagedAddition>, deletions: Vec<String>) -> Value {
    let mut fc = Map::new();
    if !additions.is_empty() {
        let arr = additions
            .into_iter()
            .map(|a| json!({"path": a.repo_path, "contents": a.contents_b64}))
            .collect();
        fc.insert("additions".into(), Value::Array(arr));
    }
    if !deletions.is_empty() {
        let arr = deletions.into_iter().map(|p| json!({"path": p})).collect();
        fc.insert("deletions".into(), Value::Array(arr));
    }

    Value::Object(fc)
}

fn graphql_body<'a>(raw_resp: &'a Value, cap: &SecretString) -> Result<&'a Value, CliError> {
    let status = raw_resp
        .get("status")
        .and_then(Value::as_u64)
        .unwrap_or(200);
    if !(200..300).contains(&status) {
        return Err(CliError::runtime(scrub_secret(
            cap,
            &format!("relay HTTP {status}"),
        )));
    }
    Ok(raw_resp.get("body").unwrap_or(raw_resp))
}

fn check_graphql_errors(body: &Value, operation: &str, cap: &SecretString) -> Result<(), CliError> {
    if let Some(err) = body
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errs| errs.first())
    {
        let message = JsonView(err).str("message", "GraphQL error");
        return Err(CliError::runtime(scrub_secret(
            cap,
            &format!("{operation}: {message}"),
        )));
    }
    Ok(())
}

fn matching_graphql_errors(body: &Value, matches: impl FnMut(&Value) -> bool) -> bool {
    body.get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty() && errors.iter().all(matches))
}

fn graphql_error_message(error: &Value) -> String {
    JsonView(error).str("message", "").to_ascii_lowercase()
}

fn is_create_ref_permission_error(error: &Value) -> bool {
    if ["/type", "/extensions/code"]
        .iter()
        .filter_map(|path| error.pointer(path).and_then(Value::as_str))
        .any(|code| code.eq_ignore_ascii_case("FORBIDDEN"))
    {
        return true;
    }
    let message = graphql_error_message(error);
    message.contains("resource not accessible by integration")
        || message.contains("without `workflows` permission")
        || message.contains("without workflows permission")
}

fn is_missing_branch_error(error: &Value) -> bool {
    let message = graphql_error_message(error);
    if [
        "no ref found for",
        "could not resolve to a ref",
        "branch not found",
    ]
    .iter()
    .any(|pattern| message.contains(pattern))
    {
        return true;
    }
    let not_found = ["/type", "/extensions/type", "/extensions/code"]
        .iter()
        .any(|path| error.pointer(path).and_then(Value::as_str) == Some("NOT_FOUND"));
    not_found
        && (message
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "branch" | "ref"))
            || error
                .get("path")
                .and_then(Value::as_array)
                .is_some_and(|path| {
                    path.iter()
                        .any(|part| matches!(part.as_str(), Some("branch" | "branchName" | "ref")))
                }))
}

/// The `oid` and optional URL of a commit.
type PushedCommit = (String, Option<String>);

fn created_commit(cap: &SecretString, raw_resp: &Value) -> Result<PushedCommit, CliError> {
    let gql = graphql_body(raw_resp, cap)?;
    check_graphql_errors(gql, "createCommitOnBranch", cap)?;
    let commit = gql
        .pointer("/data/createCommitOnBranch/commit")
        .ok_or_else(|| CliError::runtime("relay response missing createCommitOnBranch.commit"))?;
    let oid = commit
        .get("oid")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::runtime("createCommitOnBranch response missing commit.oid"))?;
    let url = commit.get("url").and_then(Value::as_str);
    Ok((oid.to_owned(), url.map(str::to_owned)))
}

fn emit_push_result(
    json_mode: bool,
    args: &PushArgs,
    (oid, url): &PushedCommit,
) -> Result<i32, CliError> {
    let out = json!({"repo": args.repo, "branch": args.branch, "oid": oid, "url": url});
    emit_json_or(json_mode, &out, || match url {
        Some(u) => format!("pushed {oid} ({u})"),
        None => format!("pushed {oid}"),
    })
}

fn decode_base64_url(text: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut width) = (0u32, 0);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        bits = (bits << 6 | u32::from(value)) & 0xffff;
        width += 6;
        if width >= 8 {
            width -= 8;
            decoded.push((bits >> width & 0xff) as u8);
        }
    }
    Some(decoded)
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or_default();
        let third = chunk.get(2).copied().unwrap_or_default();
        let indices = [
            first >> 2,
            ((first & 3) << 4) | (second >> 4),
            ((second & 15) << 2) | (third >> 6),
            third & 63,
        ];
        encoded.extend(
            indices
                .into_iter()
                .take(chunk.len() + 1)
                .map(|i| char::from(ALPHABET[usize::from(i)])),
        );
        encoded.extend(std::iter::repeat_n('=', 3 - chunk.len()));
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_base64_and_redacted_secret_invariants() {
        let vecs: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (b"\0\xff\x80", "AP+A"),
        ];
        for &(raw, exp) in vecs {
            assert_eq!(encode_base64(raw), exp);
        }
        let s = SecretString::from("cap_v1_secret_999".to_owned());
        assert!(!format!("{s:?}").contains("cap_v1_secret_999"));
        assert_eq!(scrub_secret(&s, "err cap_v1_secret_999"), "err [REDACTED]");
        assert_eq!(
            scrub_secret(&SecretString::from(String::new()), "unchanged"),
            "unchanged"
        );
    }

    #[test]
    fn push_refuses_protected_or_traversing_paths() {
        for bad in [
            ".GitHub/workflows/ci.yml",
            ".GITHUB/WORKFLOWS",
            ".git/config",
            ".GIT/hooks/pre-commit",
            "sub/.git/HEAD",
            "../escape",
        ] {
            assert!(
                validate_repo_file_path(bad, "--add", &[]).is_err(),
                "bad={bad}"
            );
        }
    }
}
