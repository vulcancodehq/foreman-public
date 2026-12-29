use std::collections::HashSet;
use std::path::Path;

use clap::Args;
use foreman_ipc::{TrustedFileError, read_regular_file_bounded_nofollow};
use foreman_protocol::{
    CapClaims, FOREMAN_LANE_CAP_ENV, RepoSlug, is_issue_branch, is_safe_git_ref,
    validate_commit_sha,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::rpc_client::{SocketKind, scrub_secret, trim_secret};
use crate::{
    CliError, GlobalRpcConfig, JsonView, emit_json_or, validate_git_ref, validate_inline_text,
    validate_repo_slug, validate_sha40,
};

const MAX_COMMIT_MESSAGE_BYTES: usize = 64 * 1024;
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

fn validate_repo_file_path(raw: &str, flag: &str) -> Result<String, CliError> {
    if !foreman_protocol::is_clean_relative_path(raw)
        || raw.split('/').any(|s| s.eq_ignore_ascii_case(".git"))
    {
        return Err(CliError::usage(format!(
            "{flag} repository path {raw:?} must be a clean relative path without traversal or .git segments"
        )));
    }
    let lower = raw.to_ascii_lowercase();
    if lower == ".github/workflows" || lower.starts_with(".github/workflows/") {
        return Err(CliError::usage(format!(
            "{flag} cannot modify .github/workflows ({raw:?})"
        )));
    }
    Ok(raw.to_owned())
}

fn stage_push_changes(
    add_specs: &[String],
    delete_specs: &[String],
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
        let repo_path = validate_repo_file_path(raw_repo, "--add")?;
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
        let repo_path = validate_repo_file_path(raw, "--delete")?;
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

fn split_commit_message(message: &str) -> Result<(String, Option<String>), CliError> {
    validate_inline_text("--message", message, MAX_COMMIT_MESSAGE_BYTES)?;
    let mut lines = message.splitn(2, '\n');
    let headline = lines.next().unwrap_or("").trim();
    if headline.is_empty() {
        return Err(CliError::usage("--message must have a non-empty headline"));
    }
    let body = lines
        .next()
        .map(|r| r.trim_start_matches(['\r', '\n']))
        .filter(|b| !b.is_empty())
        .map(ToOwned::to_owned);
    Ok((headline.to_owned(), body))
}

pub fn run_push(cfg: &GlobalRpcConfig<'_>, args: &PushArgs) -> Result<i32, CliError> {
    let repo = validate_repo_slug(&args.repo)?;
    validate_git_ref("--branch", &args.branch)?;
    let expected_head = validate_sha40("--expected-head", &args.expected_head)?;
    let (headline, body) = split_commit_message(&args.message)?;

    let lane = push_lane(args)?;
    if let Some(issue) = lane.map(|(issue, _)| issue).or_else(capability_issue) {
        check_lane_branch(&args.branch, issue)?;
    }

    let (additions, deletions) = stage_push_changes(&args.add, &args.delete)?;
    if args.dry_run {
        let summary = json!({
            "dry_run": true,
            "op": "relay.graphql",
            "mutation": "createCommitOnBranch",
            "repo": args.repo,
            "branch": args.branch,
            "expected_head": expected_head,
            "headline": headline,
            "has_body": body.is_some(),
            "additions": additions.iter().map(|a| json!({"path": a.repo_path, "bytes": a.byte_len})).collect::<Vec<_>>(),
            "deletions": deletions,
        });
        return emit_json_or(cfg.json, &summary, || {
            format!(
                "dry-run createCommitOnBranch {}@{} (+{} -{})",
                args.repo,
                args.branch,
                additions.len(),
                deletions.len()
            )
        });
    }

    let cap = required_secret_env(FOREMAN_LANE_CAP_ENV)?;
    let message = commit_message(headline, body);
    let file_changes = commit_file_changes(additions, deletions);
    let mut binding = Map::from_iter([
        ("capability".into(), json!(cap.expose_secret())),
        ("repo".into(), json!(args.repo)),
    ]);
    if let Some((issue, attempt)) = lane {
        binding.insert("issue".into(), json!(issue));
        binding.insert("attempt_id".into(), json!(attempt));
    }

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
    let commit_variables = json!({"input": {
        "branch": {"repositoryNameWithOwner": args.repo, "branchName": args.branch},
        "message": message,
        "expectedHeadOid": expected_head,
        "fileChanges": file_changes,
    }});
    let mut raw_resp = call(
        CREATE_COMMIT_MUTATION,
        "CreateCommit",
        commit_variables.clone(),
    )?;
    let body = graphql_body(&raw_resp, &cap)?;
    if body
        .pointer("/data/createCommitOnBranch/commit")
        .is_none_or(Value::is_null)
        && matching_graphql_errors(body, is_missing_branch_error)
    {
        create_push_branch(&call, &repo, &args.branch, &expected_head, &cap)?;
        raw_resp = call(CREATE_COMMIT_MUTATION, "CreateCommit", commit_variables)?;
    }

    emit_push_result(cfg.json, args, &cap, &raw_resp)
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
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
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

/// The issue that the lane's capability names. The relay verifies the signature; this unverified read
/// only lets a push that the relay would refuse fail before any network call.
fn capability_issue() -> Option<u64> {
    let token = trim_secret(std::env::var(FOREMAN_LANE_CAP_ENV).ok()?)?;
    let payload = decode_base64_url(token.expose_secret().split('.').nth(1)?)?;
    let claims: CapClaims = serde_json::from_slice(&payload).ok()?;
    Some(claims.issue)
}

fn check_lane_branch(branch: &str, issue: u64) -> Result<(), CliError> {
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if name == SCREENSHOT_BRANCH || is_issue_branch(name, issue) {
        return Ok(());
    }
    Err(CliError::usage(format!(
        "--branch {branch:?} does not belong to issue #{issue}; name it <type>/<issue>-<slug>, for example feat/{issue}-short-name"
    )))
}

fn commit_message(headline: String, body: Option<String>) -> Value {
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

fn emit_push_result(
    json_mode: bool,
    args: &PushArgs,
    cap: &SecretString,
    raw_resp: &Value,
) -> Result<i32, CliError> {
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
            assert!(validate_repo_file_path(bad, "--add").is_err(), "bad={bad}");
        }
    }
}
