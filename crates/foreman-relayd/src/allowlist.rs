//! Strict fail-closed allowlist for GitHub GraphQL requests.
//!
//! Validates the AST against the capability-bound repository and protected branches.

use std::collections::BTreeMap;

use apollo_parser::{Parser, cst};
use foreman_protocol::{is_issue_branch, is_safe_git_ref, is_sha40, validate_commit_sha};
use serde_json::Value;
use thiserror::Error;

/// Errors returned when a lane request violates the relay's security allowlist.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AllowlistError {
    #[error("invalid repository slug: {0}")]
    InvalidRepo(String),

    #[error("request targets a repository outside the bound capability scope")]
    CrossRepoTarget,

    #[error("invalid or disallowed GraphQL document: {0}")]
    DisallowedGraphql(String),

    #[error("request payload exceeds maximum allowed size or complexity: {0}")]
    PayloadTooLarge(String),
}

/// Validates an `owner/name` repository slug without traversal or control characters.
pub fn validate_repo_slug(repo: &str) -> Result<(String, String), AllowlistError> {
    let slug = foreman_protocol::RepoSlug::parse(repo)
        .map_err(|e| AllowlistError::InvalidRepo(e.to_string()))?;
    Ok((slug.owner().to_owned(), slug.name().to_owned()))
}

/// Allowed GraphQL mutations scoped to the lane's bound repository.
const ALLOWED_GRAPHQL_MUTATIONS: &[&str] = &[
    "createCommitOnBranch",
    "createRef",
    ENABLE_AUTO_MERGE,
    "disablePullRequestAutoMerge",
    "addPullRequestReviewThreadReply",
    "resolveReviewThread",
    "unresolveReviewThread",
    "addComment",
];

const ENABLE_AUTO_MERGE: &str = "enablePullRequestAutoMerge";

/// The shared branch of author screenshots that contract §7 makes every lane push to.
const SCREENSHOT_BRANCH: &str = "pr-pictures";

/// Maximum allowed GraphQL document byte length checked before parsing (256 KiB).
pub const MAX_GRAPHQL_QUERY_BYTES: usize = 256 * 1024;

/// Maximum allowed number of GraphQL tokens parsed by `apollo-parser` to bound CPU/RAM.
pub const MAX_GRAPHQL_TOKENS: usize = 4_096;

/// Maximum allowed GraphQL AST recursion depth enforced by `apollo-parser`.
pub const MAX_GRAPHQL_RECURSION: usize = 32;

#[derive(Debug, Clone)]
enum GqlArgValue {
    StringLit(String),
    Variable(String),
    Other,
}

/// The `enablePullRequestAutoMerge` field of a validated mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeArming {
    /// Name of the GraphQL variable that holds the mutation input.
    pub input_variable: String,
    pub pull_request_id: String,
    pub expected_head_oid: Option<String>,
    /// `true` when the same request runs another mutation.
    pub batched: bool,
}

/// Validated GraphQL operation metadata returned by [`validate_graphql_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedGraphqlRequest {
    /// `true` when the validated GraphQL operation is a `mutation` (even after leading fragments).
    pub is_mutation: bool,
    pub auto_merge: Option<AutoMergeArming>,
    pub create_ref_repo_id: Option<String>,
}

/// Validates a GraphQL query/mutation strictly against the bound repository, the lane's `issue` and
/// protected branches
/// using `apollo-parser` (fail-closed on any diagnostic, with bounded recursion & token limits and
/// full GraphQL spec string unescaping including `\uXXXX` and `\u{...}`).
pub fn validate_graphql_request(
    bound_repo: &str,
    issue: u64,
    query: &str,
    variables: Option<&Value>,
    protected_branches: &[String],
) -> Result<ValidatedGraphqlRequest, AllowlistError> {
    let (bound_owner, bound_name) = validate_repo_slug(bound_repo)?;
    let (is_mutation, op) = parse_operation(query)?;
    let Some(root_set) = op.selection_set() else {
        return Err(AllowlistError::DisallowedGraphql(
            "expected selection set '{' for GraphQL operation".to_owned(),
        ));
    };

    let mut selection_count = 0usize;
    let batched = root_set.selections().count() > 1;
    let mut auto_merge = None;
    let mut create_ref_repo_id = None;
    for sel in root_set.selections() {
        let (field, name_node) = root_field(sel)?;
        let field_name = name_node.text();
        let args = extract_field_args(field.arguments())?;
        selection_count += 1;

        if is_mutation {
            if !ALLOWED_GRAPHQL_MUTATIONS.contains(&field_name.as_ref()) {
                return Err(AllowlistError::DisallowedGraphql(format!(
                    "GraphQL mutation {:?} is not allowlisted",
                    field_name.as_ref()
                )));
            }
            match field_name.as_ref() {
                "createCommitOnBranch" => {
                    validate_create_commit_on_branch(
                        &args,
                        bound_repo,
                        issue,
                        variables,
                        protected_branches,
                    )?;
                }
                "createRef" => {
                    let repo_id = validate_create_ref(&args, issue, variables, protected_branches)?;
                    if create_ref_repo_id.replace(repo_id).is_some() {
                        return Err(AllowlistError::DisallowedGraphql(
                            "only one createRef field is permitted".to_owned(),
                        ));
                    }
                }
                ENABLE_AUTO_MERGE => {
                    let arming = validate_enable_auto_merge(&args, variables, batched)?;
                    if auto_merge.replace(arming).is_some() {
                        return Err(AllowlistError::DisallowedGraphql(format!(
                            "only one {ENABLE_AUTO_MERGE} field is permitted"
                        )));
                    }
                }
                _ => {}
            }
        } else {
            if field_name.as_ref() != "repository" {
                return Err(AllowlistError::DisallowedGraphql(format!(
                    "GraphQL query root field {:?} is not allowlisted (only `repository` is permitted)",
                    field_name.as_ref()
                )));
            }
            let owner = resolve_gql_string_arg(&args, "owner", variables)?;
            let name = resolve_gql_string_arg(&args, "name", variables)?;
            if !owner.eq_ignore_ascii_case(&bound_owner) || !name.eq_ignore_ascii_case(&bound_name)
            {
                return Err(AllowlistError::CrossRepoTarget);
            }
        }
    }

    if selection_count == 0 {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL operation must select at least one field".to_owned(),
        ));
    }

    Ok(ValidatedGraphqlRequest {
        is_mutation,
        auto_merge,
        create_ref_repo_id,
    })
}

fn parse_operation(query: &str) -> Result<(bool, cst::OperationDefinition), AllowlistError> {
    if query.len() > MAX_GRAPHQL_QUERY_BYTES {
        return Err(AllowlistError::PayloadTooLarge(format!(
            "GraphQL query size ({} bytes) exceeds maximum allowed ({MAX_GRAPHQL_QUERY_BYTES} bytes)",
            query.len()
        )));
    }
    if query.is_empty() || query.contains('\0') {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL query is empty or contains NUL".to_owned(),
        ));
    }

    let tree = Parser::new(query)
        .recursion_limit(MAX_GRAPHQL_RECURSION)
        .token_limit(MAX_GRAPHQL_TOKENS)
        .parse();
    if tree.errors().len() > 0 {
        if tree.errors().any(apollo_parser::Error::is_limit) {
            return Err(AllowlistError::PayloadTooLarge(
                "GraphQL query exceeds maximum token or recursion budget".to_owned(),
            ));
        }
        let first = tree
            .errors()
            .next()
            .map_or("syntax error", apollo_parser::Error::message);
        return Err(AllowlistError::DisallowedGraphql(format!(
            "invalid GraphQL syntax: {first}"
        )));
    }

    select_operation(tree.document())
}

fn select_operation(
    document: cst::Document,
) -> Result<(bool, cst::OperationDefinition), AllowlistError> {
    let mut operation: Option<(bool, cst::OperationDefinition)> = None;
    for def in document.definitions() {
        match def {
            cst::Definition::OperationDefinition(op) => {
                if operation.is_some() {
                    return Err(AllowlistError::DisallowedGraphql(
                        "multiple GraphQL operations in one request are not allowed".to_owned(),
                    ));
                }
                let is_mutation = validate_operation_type(&op)?;
                operation = Some((is_mutation, op));
            }
            cst::Definition::FragmentDefinition(frag) => {
                validate_fragment(&frag)?;
            }
            _ => {
                return Err(AllowlistError::DisallowedGraphql(
                    "only executable GraphQL operations are allowed".to_owned(),
                ));
            }
        }
    }

    operation.ok_or_else(|| {
        AllowlistError::DisallowedGraphql("GraphQL document must contain an operation".to_owned())
    })
}

fn validate_operation_type(op: &cst::OperationDefinition) -> Result<bool, AllowlistError> {
    if op.directives().is_some() {
        return Err(AllowlistError::DisallowedGraphql(
            "directives on GraphQL operation are not allowed".to_owned(),
        ));
    }
    if let Some(vars) = op.variable_definitions() {
        for var in vars.variable_definitions() {
            if var.directives().is_some() {
                return Err(AllowlistError::DisallowedGraphql(
                    "directives on GraphQL variable definitions are not allowed".to_owned(),
                ));
            }
            if var.default_value().is_some() {
                return Err(AllowlistError::DisallowedGraphql(
                    "default values on GraphQL variable definitions are not allowed".to_owned(),
                ));
            }
        }
    }
    let is_mutation = match op.operation_type() {
        None => false,
        Some(ty) if ty.query_token().is_some() => false,
        Some(ty) if ty.mutation_token().is_some() => true,
        Some(ty) if ty.subscription_token().is_some() => {
            return Err(AllowlistError::DisallowedGraphql(
                "GraphQL subscriptions are not allowed".to_owned(),
            ));
        }
        Some(_) => {
            return Err(AllowlistError::DisallowedGraphql(
                "unknown GraphQL operation type".to_owned(),
            ));
        }
    };
    Ok(is_mutation)
}

fn validate_fragment(frag: &cst::FragmentDefinition) -> Result<(), AllowlistError> {
    if frag.directives().is_some() {
        return Err(AllowlistError::DisallowedGraphql(
            "directives on GraphQL fragment definition are not allowed".to_owned(),
        ));
    }
    let Some(type_name) = frag
        .type_condition()
        .and_then(|tc| tc.named_type())
        .and_then(|nt| nt.name())
    else {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL fragment definition missing type condition".to_owned(),
        ));
    };
    if is_root_graphql_type(&type_name.text()) {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL fragments on root operation types are not allowed".to_owned(),
        ));
    }
    let Some(sel_set) = frag.selection_set() else {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL fragment definition missing selection set".to_owned(),
        ));
    };
    validate_nested_selection_set(&sel_set)
}

fn root_field(selection: cst::Selection) -> Result<(cst::Field, cst::Name), AllowlistError> {
    let cst::Selection::Field(field) = selection else {
        return Err(AllowlistError::DisallowedGraphql(
            "fragments at GraphQL root selection are not allowed".to_owned(),
        ));
    };
    if field.alias().is_some() {
        return Err(AllowlistError::DisallowedGraphql(
            "aliases at GraphQL root selection are not allowed".to_owned(),
        ));
    }
    if field.directives().is_some() {
        return Err(AllowlistError::DisallowedGraphql(
            "directives at GraphQL root selection are not allowed".to_owned(),
        ));
    }
    let Some(name_node) = field.name() else {
        return Err(AllowlistError::DisallowedGraphql(
            "GraphQL root field missing name".to_owned(),
        ));
    };
    let field_name = name_node.text();
    if field_name.starts_with("__") {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "GraphQL introspection field {:?} is not allowed",
            field_name.as_ref()
        )));
    }
    if let Some(nested) = field.selection_set() {
        validate_nested_selection_set(&nested)?;
    }
    Ok((field, name_node))
}

fn is_root_graphql_type(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "query" | "mutation" | "subscription"
    )
}

fn validate_nested_selection_set(sel_set: &cst::SelectionSet) -> Result<(), AllowlistError> {
    for sel in sel_set.selections() {
        match sel {
            cst::Selection::Field(field) => {
                if field.directives().is_some() {
                    return Err(AllowlistError::DisallowedGraphql(
                        "directives in GraphQL selection are not allowed".to_owned(),
                    ));
                }
                let Some(name) = field.name() else {
                    return Err(AllowlistError::DisallowedGraphql(
                        "GraphQL nested field missing name".to_owned(),
                    ));
                };
                let txt = name.text();
                // `__typename` is required inside nested union/interface selections (e.g.
                // `statusCheckRollup` `CheckRun` vs `StatusContext`); all other `__*`
                // introspection fields (`__schema`, `__type`, etc.) are forbidden everywhere.
                if txt.starts_with("__") && txt.as_ref() != "__typename" {
                    return Err(AllowlistError::DisallowedGraphql(format!(
                        "GraphQL introspection field {:?} is not allowed",
                        txt.as_ref()
                    )));
                }
                if let Some(nested) = field.selection_set() {
                    validate_nested_selection_set(&nested)?;
                }
            }
            cst::Selection::FragmentSpread(spread) => {
                if spread.directives().is_some() {
                    return Err(AllowlistError::DisallowedGraphql(
                        "directives on GraphQL fragment spread are not allowed".to_owned(),
                    ));
                }
            }
            cst::Selection::InlineFragment(inline) => {
                if inline.directives().is_some() {
                    return Err(AllowlistError::DisallowedGraphql(
                        "directives on GraphQL inline fragment are not allowed".to_owned(),
                    ));
                }
                let Some(type_name) = inline
                    .type_condition()
                    .and_then(|tc| tc.named_type())
                    .and_then(|nt| nt.name())
                else {
                    return Err(AllowlistError::DisallowedGraphql(
                        "untyped GraphQL inline fragments are not allowed".to_owned(),
                    ));
                };
                if is_root_graphql_type(&type_name.text()) {
                    return Err(AllowlistError::DisallowedGraphql(
                        "GraphQL inline fragments on root operation types are not allowed"
                            .to_owned(),
                    ));
                }
                if let Some(nested) = inline.selection_set() {
                    validate_nested_selection_set(&nested)?;
                }
            }
        }
    }
    Ok(())
}

fn extract_field_args(
    args_opt: Option<cst::Arguments>,
) -> Result<BTreeMap<String, GqlArgValue>, AllowlistError> {
    let mut args = BTreeMap::new();
    let Some(args_node) = args_opt else {
        return Ok(args);
    };
    for arg in args_node.arguments() {
        let (Some(name), Some(val)) = (arg.name(), arg.value()) else {
            return Err(AllowlistError::DisallowedGraphql(
                "malformed GraphQL field argument".to_owned(),
            ));
        };
        let parsed = match val {
            cst::Value::StringValue(sv) => GqlArgValue::StringLit(String::from(&sv)),
            cst::Value::Variable(var) => GqlArgValue::Variable(var.text().to_string()),
            _ => GqlArgValue::Other,
        };
        if args.insert(name.text().to_string(), parsed).is_some() {
            return Err(AllowlistError::DisallowedGraphql(format!(
                "duplicate GraphQL argument {:?}",
                name.text().as_ref()
            )));
        }
    }
    Ok(args)
}

fn mutation_input<'a>(
    mutation: &str,
    args: &'a BTreeMap<String, GqlArgValue>,
    variables: Option<&'a Value>,
) -> Result<(&'a str, &'a serde_json::Map<String, Value>), AllowlistError> {
    let Some(GqlArgValue::Variable(var_name)) = args.get("input") else {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "{mutation} must supply `input` via a GraphQL variable"
        )));
    };
    let Some(input) = variables
        .and_then(Value::as_object)
        .and_then(|vars| vars.get(var_name))
        .and_then(Value::as_object)
    else {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "{mutation} variable ${var_name} must be a JSON object"
        )));
    };
    Ok((var_name, input))
}

pub(crate) fn is_protected_branch(branch: &str, protected_branches: &[String]) -> bool {
    branch.eq_ignore_ascii_case("head")
        || protected_branches
            .iter()
            .any(|p| p.eq_ignore_ascii_case(branch))
}

fn require_lane_branch(branch: &str, issue: u64) -> Result<(), AllowlistError> {
    if branch == SCREENSHOT_BRANCH || is_issue_branch(branch, issue) {
        return Ok(());
    }
    Err(AllowlistError::DisallowedGraphql(format!(
        "branch {branch:?} does not belong to issue #{issue}; name it <type>/<issue>-<slug>, for example feat/{issue}-short-name"
    )))
}

fn validate_enable_auto_merge(
    args: &BTreeMap<String, GqlArgValue>,
    variables: Option<&Value>,
    batched: bool,
) -> Result<AutoMergeArming, AllowlistError> {
    let refusal = |field: &str| {
        AllowlistError::DisallowedGraphql(format!("{ENABLE_AUTO_MERGE} requires a valid {field}"))
    };
    let (input_variable, input) = mutation_input(ENABLE_AUTO_MERGE, args, variables)?;
    let pull_request_id = input
        .get("pullRequestId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| refusal("pullRequestId"))?;
    let expected_head_oid = match input.get("expectedHeadOid") {
        None | Some(Value::Null) => None,
        Some(oid) => Some(
            oid.as_str()
                .and_then(validate_commit_sha)
                .ok_or_else(|| refusal("expectedHeadOid"))?,
        ),
    };
    Ok(AutoMergeArming {
        input_variable: input_variable.to_owned(),
        pull_request_id: pull_request_id.to_owned(),
        expected_head_oid,
        batched,
    })
}

fn validate_create_ref(
    args: &BTreeMap<String, GqlArgValue>,
    issue: u64,
    variables: Option<&Value>,
    protected_branches: &[String],
) -> Result<String, AllowlistError> {
    let (_, input) = mutation_input("createRef", args, variables)?;
    let branch = input
        .get("name")
        .and_then(Value::as_str)
        .and_then(|name| name.strip_prefix("refs/heads/"))
        .filter(|branch| {
            is_safe_git_ref(branch)
                && !branch.ends_with('.')
                && !branch.contains('@')
                && !branch.chars().any(|c| c.is_control() || c.is_whitespace())
                && branch
                    .split('/')
                    .all(|segment| !segment.starts_with('.') && !segment.ends_with(".lock"))
        })
        .ok_or_else(|| {
            AllowlistError::DisallowedGraphql(
                "createRef requires a valid refs/heads/ name".to_owned(),
            )
        })?;
    if is_protected_branch(branch, protected_branches) {
        return Err(AllowlistError::DisallowedGraphql(
            "createRef cannot target a protected branch".to_owned(),
        ));
    }
    require_lane_branch(branch, issue)?;
    if !input
        .get("oid")
        .and_then(Value::as_str)
        .is_some_and(is_sha40)
    {
        return Err(AllowlistError::DisallowedGraphql(
            "createRef requires a 40-character hexadecimal oid".to_owned(),
        ));
    }
    input
        .get("repositoryId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| {
            AllowlistError::DisallowedGraphql("createRef requires a valid repositoryId".to_owned())
        })
}

fn validate_create_commit_on_branch(
    args: &BTreeMap<String, GqlArgValue>,
    bound_repo: &str,
    issue: u64,
    variables: Option<&Value>,
    protected_branches: &[String],
) -> Result<(), AllowlistError> {
    let (_, input) = mutation_input("createCommitOnBranch", args, variables)?;
    let Some(branch) = input.get("branch").and_then(Value::as_object) else {
        return Err(AllowlistError::DisallowedGraphql(
            "createCommitOnBranch input.branch object is required".to_owned(),
        ));
    };
    if branch
        .keys()
        .any(|k| !matches!(k.as_str(), "repositoryNameWithOwner" | "branchName"))
    {
        return Err(AllowlistError::DisallowedGraphql(
            "createCommitOnBranch input.branch contains disallowed field".to_owned(),
        ));
    }
    let Some(repo) = branch
        .get("repositoryNameWithOwner")
        .and_then(Value::as_str)
    else {
        return Err(AllowlistError::DisallowedGraphql(
            "createCommitOnBranch input.branch.repositoryNameWithOwner is required".to_owned(),
        ));
    };
    validate_repo_slug(repo)?;
    if !repo.eq_ignore_ascii_case(bound_repo) {
        return Err(AllowlistError::CrossRepoTarget);
    }

    let Some(branch_name) = branch.get("branchName").and_then(Value::as_str) else {
        return Err(AllowlistError::DisallowedGraphql(
            "createCommitOnBranch input.branch.branchName is required".to_owned(),
        ));
    };
    if !is_safe_git_ref(branch_name) || branch_name.contains('@') {
        return Err(AllowlistError::DisallowedGraphql(
            "invalid createCommitOnBranch branchName".to_owned(),
        ));
    }
    let lower_branch = branch_name.to_ascii_lowercase();
    let bare_branch = if let Some(rest) = lower_branch.strip_prefix("refs/heads/") {
        if rest.is_empty() {
            return Err(AllowlistError::DisallowedGraphql(
                "invalid createCommitOnBranch branchName".to_owned(),
            ));
        }
        rest
    } else if lower_branch.starts_with("refs/") || lower_branch == "refs" {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "createCommitOnBranch cannot target non-branch ref {branch_name:?}"
        )));
    } else {
        lower_branch.as_str()
    };
    if is_protected_branch(bare_branch, protected_branches) {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "createCommitOnBranch cannot target protected branch {bare_branch:?}"
        )));
    }
    require_lane_branch(&branch_name[branch_name.len() - bare_branch.len()..], issue)?;

    validate_commit_changes(input)
}

fn validate_commit_changes(input: &serde_json::Map<String, Value>) -> Result<(), AllowlistError> {
    if let Some(raw_changes) = input.get("fileChanges")
        && !raw_changes.is_null()
    {
        let Some(changes) = raw_changes.as_object() else {
            return Err(AllowlistError::DisallowedGraphql(
                "createCommitOnBranch input.fileChanges must be an object".to_owned(),
            ));
        };
        if changes
            .keys()
            .any(|k| !matches!(k.as_str(), "additions" | "deletions"))
        {
            return Err(AllowlistError::DisallowedGraphql(
                "createCommitOnBranch input.fileChanges contains disallowed field".to_owned(),
            ));
        }
        for key in ["additions", "deletions"] {
            if let Some(raw_entries) = changes.get(key)
                && !raw_entries.is_null()
            {
                let Some(entries) = raw_entries.as_array() else {
                    return Err(AllowlistError::DisallowedGraphql(format!(
                        "createCommitOnBranch fileChanges.{key} must be an array"
                    )));
                };
                for entry in entries {
                    let Some(path) = entry.get("path").and_then(Value::as_str) else {
                        return Err(AllowlistError::DisallowedGraphql(format!(
                            "createCommitOnBranch fileChanges.{key} entry missing string `path`"
                        )));
                    };
                    validate_commit_file_path(path)?;
                }
            }
        }
    }

    Ok(())
}

fn is_forbidden_path_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FF0E}'
                | '\u{FF0F}'
                | '\u{FF3C}'
        )
}

fn normalize_fs_segment(seg: &str) -> &str {
    seg.split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches(['.', ' '])
}

fn is_ntfs_dotgit_shortname(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let Some((prefix, suffix)) = lower.split_once('~') else {
        return false;
    };
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if prefix == "git" || prefix == ".git" {
        return true;
    }
    prefix.strip_prefix("gi").is_some_and(|hex| {
        (1..=4).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn validate_commit_file_path(path: &str) -> Result<(), AllowlistError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.chars().any(is_forbidden_path_char)
    {
        return Err(AllowlistError::DisallowedGraphql(format!(
            "invalid createCommitOnBranch file path {path:?}"
        )));
    }
    let segments: Vec<&str> = path.split('/').collect();
    for &seg in &segments {
        let trimmed = normalize_fs_segment(seg);
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.eq_ignore_ascii_case(".git")
            || is_ntfs_dotgit_shortname(trimmed)
        {
            return Err(AllowlistError::DisallowedGraphql(format!(
                "disallowed createCommitOnBranch path segment {seg:?}"
            )));
        }
    }
    if segments.len() >= 2
        && normalize_fs_segment(segments[0]).eq_ignore_ascii_case(".github")
        && normalize_fs_segment(segments[1]).eq_ignore_ascii_case("workflows")
    {
        return Err(AllowlistError::DisallowedGraphql(
            "createCommitOnBranch cannot modify .github/workflows".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_gql_string_arg(
    args: &BTreeMap<String, GqlArgValue>,
    name: &str,
    variables: Option<&Value>,
) -> Result<String, AllowlistError> {
    match args.get(name) {
        Some(GqlArgValue::StringLit(s)) => Ok(s.clone()),
        Some(GqlArgValue::Variable(var_name)) => variables
            .and_then(Value::as_object)
            .and_then(|m| m.get(var_name))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                AllowlistError::DisallowedGraphql(format!(
                    "GraphQL variable ${var_name} for argument {name:?} must be a string"
                ))
            }),
        _ => Err(AllowlistError::DisallowedGraphql(format!(
            "GraphQL query requires string argument {name:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_ref_requires_a_safe_unprotected_branch_oid_and_repository_id() {
        let query =
            "mutation($input: CreateRefInput!) { createRef(input: $input) { ref { name } } }";
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let branches = ["main".to_owned(), "master".to_owned(), "RELEASE".to_owned()];
        let valid =
            json!({"name": "refs/heads/feat/123-update", "oid": oid, "repositoryId": "R_acme_app"});
        let allow = |input: &Value| {
            validate_graphql_request(
                "acme/app",
                123,
                query,
                Some(&json!({"input": input})),
                &branches,
            )
        };
        assert_eq!(
            allow(&valid).unwrap().create_ref_repo_id.as_deref(),
            Some("R_acme_app")
        );
        let mut screenshots = valid.clone();
        screenshots["name"] = json!("refs/heads/pr-pictures");
        assert!(allow(&screenshots).is_ok());

        for (field, invalid_values) in [
            (
                "name",
                vec![
                    json!(null),
                    json!(4),
                    json!("feat/123"),
                    json!("refs/heads/"),
                    json!("refs/tags/v1"),
                    json!("refs/heads/main"),
                    json!("refs/heads/MaStEr"),
                    json!("refs/heads/release"),
                    json!("refs/heads/HEAD"),
                    json!("refs/heads/feat/../oops"),
                    json!("refs/heads/feat//oops"),
                    json!("refs/heads/feat/"),
                    json!("refs/heads/feat/a b"),
                    json!("refs/heads/feat/a\tb"),
                    json!("refs/heads/feat/a\u{00a0}b"),
                    json!("refs/heads/.feature"),
                    json!("refs/heads/feature.lock"),
                    json!("refs/heads/issue-123-update"),
                    json!("refs/heads/feat/99-wrong-issue"),
                    json!("refs/heads/feat/123"),
                ],
            ),
            (
                "oid",
                vec![json!(null), json!(0), json!("abc"), json!("g".repeat(40))],
            ),
            (
                "repositoryId",
                vec![json!(null), json!(1), json!(""), json!("R_\napp")],
            ),
        ] {
            let mut input = valid.clone();
            input.as_object_mut().unwrap().remove(field);
            assert!(allow(&input).is_err(), "missing {field}");
            for value in invalid_values {
                input[field] = value;
                assert!(allow(&input).is_err(), "{field}={}", input[field]);
            }
        }
    }
}
