use foreman_protocol::relay::{gh_value_flag, split_gh_flag};
use foreman_protocol::{RepoSlug, is_issue_branch, validate_commit_sha};

const MAX_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 256 * 1024;
const COMMANDS: &[(&str, &str)] = &[
    ("pr", "create"),
    ("pr", "edit"),
    ("pr", "view"),
    ("pr", "list"),
    ("pr", "diff"),
    ("pr", "checks"),
    ("pr", "merge"),
    ("pr", "close"),
    ("pr", "ready"),
    ("issue", "view"),
    ("issue", "list"),
    ("repo", "view"),
    ("run", "view"),
    ("run", "list"),
    ("run", "rerun"),
    ("label", "list"),
];

const SWITCHES: &[&str] = &[
    "--include",
    "-i",
    "--paginate",
    "--slurp",
    "--silent",
    "--auto",
    "--disable-auto",
    "--squash",
    "--merge",
    "--rebase",
    "--delete-branch",
    "--draft",
    "--exit-status",
    "--required",
    "--log",
    "--log-failed",
    "--failed",
    "--comments",
    "--files",
    "--patch",
    "--help",
    "-h",
];

pub(crate) struct GhCommand {
    pub argv: Vec<String>,
    pub ready_selector: Option<String>,
    /// Set for every `gh pr merge` except a plain disarm. `argv` then omits the selector and
    /// `--match-head-commit`, so that the caller adds the verified number and head.
    pub landing: Option<GhLanding>,
}

pub(crate) struct GhLanding {
    pub pull: PrSelector,
    pub expected_head: Option<String>,
    pub deletes_branch: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrSelector {
    Number(u64),
    Branch(String),
}

impl PrSelector {
    /// Reads a selector that [`validate_selector`] accepted.
    fn parse(selector: &str, repo: &RepoSlug) -> Option<Self> {
        let is_url = selector.contains("://");
        let target = if is_url {
            let tail = repo_path_tail(https_path(selector, "github.com")?, repo)?;
            tail.strip_prefix("pull/")?.split(['/', '?', '#']).next()?
        } else {
            selector.strip_prefix('#').unwrap_or(selector)
        };
        if is_url || target.bytes().all(|byte| byte.is_ascii_digit()) {
            let number = target.parse().ok().filter(|number| *number > 0);
            return number.map(Self::Number);
        }
        let branch = selector.split_once(':').map_or(selector, |(_, name)| name);
        Some(Self::Branch(branch.to_owned()))
    }
}

pub(crate) fn validate(
    argv: &[String],
    repo: &RepoSlug,
    issue: u64,
    pr_only: bool,
) -> Result<GhCommand, &'static str> {
    if !(1..=MAX_ARGS).contains(&argv.len())
        || argv.iter().map(String::len).sum::<usize>() > MAX_ARG_BYTES
        || argv.iter().any(|arg| arg.contains('\0'))
    {
        return Err("gh arguments exceed relay limits or contain NUL");
    }

    if pr_only
        && let [group, name, args @ ..] = argv
        && (group.as_str(), name.as_str()) == ("pr", "merge")
        && !is_plain_disarm(args)
    {
        return Err("the relay is PR-only and allows only `gh pr merge <pr> --disable-auto`");
    }
    scope_command(argv, repo, issue)
}

fn scope_command(argv: &[String], repo: &RepoSlug, issue: u64) -> Result<GhCommand, &'static str> {
    let api = argv[0] == "api";
    let subcommand = if api {
        None
    } else {
        let name = (argv[0].as_str(), argv.get(1).map_or("", String::as_str));
        if !COMMANDS.contains(&name) {
            return Err("gh command is not allowlisted");
        }
        Some(name)
    };
    let ready = subcommand == Some(("pr", "ready"));
    let repo_view = subcommand == Some(("repo", "view"));
    let landing = subcommand == Some(("pr", "merge")) && !is_plain_disarm(&argv[2..]);
    let arg_start = if api { 1 } else { 2 };
    let mut args = argv[arg_start..].iter().map(String::as_str);
    let mut command = argv[..arg_start].to_vec();
    let mut selector = None;
    let mut has_repo = false;
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            let scoped = scoped_selector(arg, repo, subcommand)?;
            if selector.replace(scoped).is_some() && (api || repo_view || ready || landing) {
                return Err("gh command accepts exactly one endpoint or selector");
            }
            command.extend((!landing).then(|| scoped.to_owned()));
            continue;
        }

        let (flag, attached) = split_gh_flag(arg);
        let repo_flag = matches!(flag, "--repo" | "-R");
        if ready && !repo_flag {
            return Err("gh pr ready accepts only a selector and --repo");
        }
        if SWITCHES.contains(&flag) {
            if attached.is_some_and(|value| !matches!(value, "true" | "false")) {
                return Err("gh switches accept only true or false");
            }
            command.push(arg.to_owned());
            continue;
        }
        if !gh_value_flag(flag) {
            return Err("gh flag is not allowlisted");
        }
        let value = attached
            .or_else(|| args.next())
            .ok_or("gh flag requires a value")?;
        if repo_flag {
            if !value.eq_ignore_ascii_case(repo.as_str()) {
                return Err("gh --repo must target the lane repository");
            }
            if !api && !repo_view && !has_repo {
                command.extend(["--repo".to_owned(), repo.as_str().to_owned()]);
                has_repo = true;
            }
        } else {
            command.push(checked_value_flag(subcommand, flag, value)?);
        }
    }

    if api {
        let endpoint = selector.ok_or("gh api requires one endpoint")?;
        validate_api_method(endpoint, &mut command)?;
    } else if ready && selector.is_none() {
        return Err("gh pr ready requires one selector");
    } else if subcommand == Some(("pr", "create")) {
        require_issue_head(&command, issue)?;
    }
    if repo_view && selector.is_none() {
        command.push(repo.as_str().to_owned());
    }
    if !api && !repo_view && !has_repo {
        command.extend(["--repo".to_owned(), repo.as_str().to_owned()]);
    }

    let landing = landing
        .then(|| take_landing(selector, &mut command, repo))
        .transpose()?;

    Ok(GhCommand {
        argv: command,
        landing,
        ready_selector: selector.filter(|_| ready).map(str::to_owned),
    })
}

fn take_landing(
    selector: Option<&str>,
    command: &mut Vec<String>,
    repo: &RepoSlug,
) -> Result<GhLanding, &'static str> {
    let pull = selector
        .and_then(|selector| PrSelector::parse(selector, repo))
        .ok_or("gh pr merge requires one pull request number, URL or branch")?;
    let is_head = |arg: &mut String| arg.starts_with("--match-head-commit=");
    let mut heads = command
        .extract_if(.., is_head)
        .map(|arg| validate_commit_sha(arg.split_once('=')?.1))
        .collect::<Option<Vec<_>>>()
        .ok_or("--match-head-commit requires a 40-character hexadecimal SHA")?;
    if heads.len() > 1 {
        return Err("gh pr merge accepts at most one --match-head-commit");
    }
    Ok(GhLanding {
        pull,
        expected_head: heads.pop(),
        deletes_branch: command.iter().any(|arg| arg.starts_with("--delete-branch")),
    })
}

fn require_issue_head(command: &[String], issue: u64) -> Result<(), &'static str> {
    let mut heads = command.iter().filter_map(|arg| arg.strip_prefix("--head="));
    match (heads.next(), heads.next()) {
        (Some(head), None) if is_issue_branch(head, issue) => Ok(()),
        _ => Err(
            "gh pr create requires exactly one --head naming this lane's branch as <type>/<issue>-<slug>, without an owner prefix",
        ),
    }
}

/// Whether the arguments of `gh pr merge` are one PR number, one bare `--disable-auto` and at most
/// one `--repo`. Any other form could still merge.
fn is_plain_disarm(args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    let (mut number, mut disarm, mut repo) = (0, 0, 0);
    while let Some(arg) = args.next() {
        if arg == "--disable-auto" {
            disarm += 1;
        } else if arg == "--repo" {
            repo += 1;
            args.next();
        } else if arg.starts_with("--repo=") {
            repo += 1;
        } else if !arg.starts_with('0')
            && !arg.is_empty()
            && arg.bytes().all(|b| b.is_ascii_digit())
        {
            number += 1;
        } else {
            return false;
        }
    }
    number == 1 && disarm == 1 && repo <= 1
}

fn scoped_selector<'a>(
    arg: &'a str,
    repo: &'a RepoSlug,
    subcommand: Option<(&str, &str)>,
) -> Result<&'a str, &'static str> {
    match subcommand {
        None => api_endpoint(arg, repo),
        Some(("repo", "view")) => {
            validate_repo_view(arg, repo)?;
            Ok(repo.as_str())
        }
        _ => {
            validate_selector(arg, repo, subcommand)?;
            Ok(arg)
        }
    }
}

fn checked_value_flag(
    subcommand: Option<(&str, &str)>,
    flag: &str,
    value: &str,
) -> Result<String, &'static str> {
    let api = subcommand.is_none();
    let flag = match (flag, subcommand) {
        ("-F", None) => "--field",
        ("-F", _) => "--body-file",
        ("-H", Some(("pr", "create" | "list"))) => "--head",
        ("-H", _) => "--header",
        ("-t", Some(("pr", "create" | "edit"))) => "--title",
        ("-t", Some(("pr", "merge"))) => "--subject",
        ("-t", _) => "--template",
        ("-q", _) => "--jq",
        ("-X", _) => "--method",
        ("-f", _) => "--raw-field",
        ("-p", Some(("pr", "create"))) => "--project",
        ("-p", _) => "--preview",
        ("-L", _) => "--limit",
        _ => flag,
    };
    match flag {
        "--template" if subcommand == Some(("pr", "create")) => {
            Err("gh pr create cannot read a template file")
        }
        "--input" | "--body-file" if value != "-" => Err("gh file flags accept stdin only"),
        "--field"
            if api
                && value
                    .match_indices("=@")
                    .any(|(i, _)| &value[i + 2..] != "-") =>
        {
            Err("gh api typed fields accept @- for file input")
        }
        "--jq" if jq_reads_env(value) => Err("gh --jq cannot access the environment"),
        "--header" if api && !valid_api_header(value) => Err("gh api header is not allowlisted"),
        "--method" => {
            let method = value.to_ascii_uppercase();
            if !matches!(
                method.as_str(),
                "GET" | "POST" | "PATCH" | "PUT" | "DELETE" | "HEAD"
            ) {
                return Err("gh API method is not allowlisted");
            }
            Ok(format!("{flag}={method}"))
        }
        _ => Ok(format!("{flag}={value}")),
    }
}

fn jq_reads_env(value: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    value.split(|c| !word(c)).any(|token| token == "env")
        || value
            .match_indices("$ENV")
            .any(|(i, _)| !value[i + "$ENV".len()..].starts_with(word))
}

fn valid_api_header(header: &str) -> bool {
    if header.contains(['\r', '\n']) {
        return false;
    }
    let Some((name, _)) = header.split_once(':') else {
        return false;
    };
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "accept"
            | "content-type"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "x-github-api-version"
            | "cache-control"
    )
}

fn invalid_url_text(value: &str) -> bool {
    value.contains('\\') || value.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn https_path<'a>(value: &'a str, host: &str) -> Option<&'a str> {
    let (scheme, location) = value.split_once("://")?;
    let (authority, path) = location.split_once('/')?;
    (scheme.eq_ignore_ascii_case("https") && authority.eq_ignore_ascii_case(host)).then_some(path)
}

fn has_ambiguous_path(path: &str) -> bool {
    path.contains("//")
        || path.contains("..")
        || path.as_bytes().windows(3).any(|escape| {
            escape[0] == b'%'
                && matches!(
                    (
                        escape[1].to_ascii_lowercase(),
                        escape[2].to_ascii_lowercase()
                    ),
                    (b'0' | b'1', _) | (b'2', b'5' | b'e') | (b'5', b'c') | (b'7', b'f')
                )
        })
}

fn repo_path_tail<'a>(path: &'a str, repo: &RepoSlug) -> Option<&'a str> {
    let (owner, rest) = path.split_once('/')?;
    let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
    (owner.eq_ignore_ascii_case(repo.owner()) && name.eq_ignore_ascii_case(repo.name()))
        .then_some(tail)
}

fn api_endpoint<'a>(arg: &'a str, repo: &RepoSlug) -> Result<&'a str, &'static str> {
    let endpoint = if arg.contains("://") {
        https_path(arg, "api.github.com").ok_or("gh api requires the GitHub API origin")?
    } else {
        arg.strip_prefix('/').unwrap_or(arg)
    };
    let path = endpoint.split('?').next().unwrap_or(endpoint);
    if invalid_url_text(endpoint)
        || endpoint.starts_with('/')
        || endpoint.contains("//")
        || endpoint.contains("..")
        || endpoint.contains(['#', '{', '}'])
        || has_ambiguous_path(path)
        || !path.split_once('/').is_some_and(|(collection, rest)| {
            collection.eq_ignore_ascii_case("repos") && repo_path_tail(rest, repo).is_some()
        })
    {
        return Err("gh api endpoint must be scoped to the lane repository");
    }
    Ok(endpoint)
}

fn validate_api_method(endpoint: &str, command: &mut Vec<String>) -> Result<(), &'static str> {
    let explicit = command
        .iter()
        .rev()
        .find_map(|arg| arg.strip_prefix("--method="));
    let has_input = command.iter().any(|arg| arg.starts_with("--input="));
    let has_fields = command
        .iter()
        .any(|arg| arg.starts_with("--field=") || arg.starts_with("--raw-field="));
    let method = explicit.unwrap_or(if has_input || has_fields {
        "POST"
    } else {
        "GET"
    });
    match method {
        "GET" | "HEAD" if !has_input => {}
        "GET" | "HEAD" => return Err("gh api --input requires POST"),
        "POST" if is_comment_endpoint(endpoint) => {}
        _ => return Err("gh api writes are allowed only for POSTs to comment endpoints"),
    }
    if explicit.is_none() {
        command.push(format!("--method={method}"));
    }
    Ok(())
}

fn is_comment_endpoint(endpoint: &str) -> bool {
    let path = endpoint.split_once('?').map_or(endpoint, |(path, _)| path);
    let tail: Vec<_> = path.split('/').skip(3).take(6).collect();
    let id = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match tail.as_slice() {
        ["pulls" | "issues", number, "comments"] => id(number),
        ["pulls", pr, "comments", comment, "replies"] => id(pr) && id(comment),
        _ => false,
    }
}

fn validate_repo_view(arg: &str, repo: &RepoSlug) -> Result<(), &'static str> {
    let target = https_path(arg, "github.com")
        .map(|path| path.strip_suffix('/').unwrap_or(path))
        .or_else(|| arg.strip_prefix("github.com/"))
        .unwrap_or(arg);
    if !target.eq_ignore_ascii_case(repo.as_str()) {
        return Err("gh repo view must target the lane repository");
    }
    Ok(())
}

fn validate_selector(
    arg: &str,
    repo: &RepoSlug,
    command: Option<(&str, &str)>,
) -> Result<(), &'static str> {
    if arg.is_empty() || invalid_url_text(arg) || arg.starts_with('/') {
        return Err("invalid gh selector");
    }
    if !arg.contains(':') {
        return Ok(());
    }
    if let Some(("pr", "view" | "checks" | "diff" | "merge" | "edit" | "close" | "ready")) = command
        && let Some((owner, branch)) = arg.split_once(':')
        && owner.eq_ignore_ascii_case(repo.owner())
        && foreman_protocol::is_safe_git_ref(branch)
    {
        return Ok(());
    }
    let url = https_path(arg, "github.com").ok_or("gh selector requires the GitHub origin")?;
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let tail = repo_path_tail(path, repo).ok_or("gh selector must target the lane repository")?;
    if has_ambiguous_path(path) || tail.is_empty() {
        return Err("invalid gh repository selector path");
    }
    if command == Some(("pr", "ready"))
        && (path != url
            || !tail.strip_prefix("pull/").is_some_and(|number| {
                number
                    .as_bytes()
                    .first()
                    .is_some_and(|digit| (b'1'..=b'9').contains(digit))
                    && number.bytes().all(|digit| digit.is_ascii_digit())
            }))
    {
        return Err("gh pr ready URL must identify a pull request in the lane repository");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(args: &[&str]) -> Result<GhCommand, &'static str> {
        validate(
            &args.iter().copied().map(str::to_owned).collect::<Vec<_>>(),
            &RepoSlug::parse("acme/app").unwrap(),
            1,
            false,
        )
    }

    #[test]
    fn pr_only_allows_no_merge_command_except_the_plain_disarm() {
        let check = |args: &[&str]| {
            let args: Vec<_> = args.iter().copied().map(str::to_owned).collect();
            validate(&args, &RepoSlug::parse("acme/app").unwrap(), 1, true)
                .map(|command| command.argv)
        };
        let disarm = ["pr", "merge", "5", "--disable-auto", "--repo", "acme/app"];
        for args in [
            &["pr", "merge", "5", "--disable-auto"][..],
            &["pr", "merge", "--disable-auto", "5"],
            &["pr", "merge", "5", "--disable-auto", "--repo", "acme/app"],
            &["pr", "merge", "5", "--repo=acme/app", "--disable-auto"],
        ] {
            let mut argv = check(args).unwrap_or_else(|err| panic!("{args:?}: {err}"));
            let mut expected = disarm.map(str::to_owned);
            argv.sort();
            expected.sort();
            assert_eq!(argv, expected, "{args:?}");
        }
        for tail in [
            &["5"][..],
            &["--disable-auto"],
            &["5", "6", "--disable-auto"],
            &["05", "--disable-auto"],
            &["feat/5-work", "--disable-auto"],
            &["https://github.com/acme/app/pull/5", "--disable-auto"],
            &["5", "--auto"],
            &["5", "--squash"],
            &["5", "--auto", "--squash"],
            &["5", "--disable-auto=false"],
            &["5", "--disable-auto=true"],
            &["5", "--disable-auto", "--disable-auto=false"],
            &["5", "--disable-auto", "--disable-auto"],
            &["5", "--disable-auto", "--auto"],
            &["5", "--disable-auto", "--squash"],
            &["5", "--disable-auto", "--merge"],
            &["5", "--disable-auto", "--rebase"],
            &["5", "--disable-auto", "--admin"],
            &["5", "--disable-auto", "-s"],
            &["5", "--disable-auto", "--delete-branch"],
            &["5", "--disable-auto", "--match-head-commit", "abc"],
            &["5", "--disable-auto", "--subject=x"],
            &["5", "--disable-auto", "--help"],
            &["5", "--disable-auto", "--"],
            &["5", "--disable-auto", "--repo"],
            &["5", "--disable-auto", "--repo", "acme/other"],
            &["5", "--disable-auto", "--repo=acme/app", "--repo=acme/app"],
        ] {
            let args: Vec<_> = ["pr", "merge"].iter().chain(tail).copied().collect();
            assert!(check(&args).is_err(), "allowed {args:?}");
        }
        assert!(check(&["pr", "view", "5"]).is_ok());
        assert!(check(&["api", "repos/acme/app/pulls/5/merge", "-XPUT"]).is_err());
    }

    #[test]
    fn pr_create_requires_one_head_owned_by_the_lane_issue() {
        for head in [
            &["--head", "feat/1-update"][..],
            &["--head=feat/1-update"],
            &["-H", "feat/1-update"],
            &["-Hfeat/1-update"],
        ] {
            let args: Vec<_> = ["pr", "create"].iter().chain(head).copied().collect();
            assert!(check(&args).is_ok(), "{head:?}");
        }
        for head in [
            &[][..],
            &["--head", "issue-1-update"],
            &["--head=issue-1-update"],
            &["--head", "feat/99-wrong-issue"],
            &["--head=feat/99-wrong-issue"],
            &["-Hfeat/99-wrong-issue"],
            &["--head", "feat/1"],
            &["--head", "main"],
            &["--head", "pr-pictures"],
            &["--head", "acme:feat/1-update"],
            &["--head", "fork:feat/1-update"],
            &["--head", "feat/1-update", "--head=feat/1-other"],
            &["--title", "--head=feat/1-update"],
        ] {
            let args: Vec<_> = ["pr", "create"].iter().chain(head).copied().collect();
            let error = check(&args)
                .err()
                .unwrap_or_else(|| panic!("allowed {head:?}"));
            assert!(error.contains("<type>/<issue>-<slug>"), "{head:?}: {error}");
        }
    }

    #[test]
    fn scopes_every_allowed_command_without_git_context() {
        for (args, expected_tail) in [
            (
                &["api", "/repos/acme/app/pulls"][..],
                &["repos/acme/app/pulls", "--method=GET"][..],
            ),
            (
                &["pr", "create", "--head", "feat/1-update"],
                &["--repo", "acme/app"],
            ),
            (&["pr", "edit", "5"], &["--repo", "acme/app"]),
            (&["pr", "view", "5"], &["--repo", "acme/app"]),
            (&["pr", "list"], &["--repo", "acme/app"]),
            (&["pr", "diff", "5"], &["--repo", "acme/app"]),
            (&["pr", "checks", "5"], &["--repo", "acme/app"]),
            (
                &["pr", "merge", "5", "--auto", "--squash"],
                &["--repo", "acme/app"],
            ),
            (&["pr", "close", "5"], &["--repo", "acme/app"]),
            (&["pr", "ready", "5"], &["--repo", "acme/app"]),
            (&["issue", "view", "1"], &["--repo", "acme/app"]),
            (&["issue", "list"], &["--repo", "acme/app"]),
            (&["repo", "view"], &["acme/app"]),
            (&["run", "view", "5"], &["--repo", "acme/app"]),
            (&["run", "list"], &["--repo", "acme/app"]),
            (&["run", "rerun", "5"], &["--repo", "acme/app"]),
            (&["label", "list"], &["--repo", "acme/app"]),
        ] {
            let actual = check(args).unwrap_or_else(|err| panic!("{args:?}: {err}"));
            assert!(
                actual.argv.ends_with(
                    &expected_tail
                        .iter()
                        .copied()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                ),
                "{args:?}"
            );
        }
    }

    #[test]
    fn scopes_explicit_targets_and_allows_stdin_instead_of_local_files() {
        for (args, expected) in [
            (
                &[
                    "pr",
                    "view",
                    "https://github.com/ACME/app/pull/42",
                    "-RAcme/App",
                    "--jq",
                    ".environment",
                ][..],
                &[
                    "pr",
                    "view",
                    "https://github.com/ACME/app/pull/42",
                    "--repo",
                    "acme/app",
                    "--jq=.environment",
                ][..],
            ),
            (
                &[
                    "repo",
                    "view",
                    "https://github.com/acme/App/",
                    "--repo=ACME/APP",
                ],
                &["repo", "view", "acme/app"],
            ),
            (
                &[
                    "pr",
                    "create",
                    "--body-file",
                    "-",
                    "-Hfeat/1-work",
                    "-tTitle",
                ],
                &[
                    "pr",
                    "create",
                    "--body-file=-",
                    "--head=feat/1-work",
                    "--title=Title",
                    "--repo",
                    "acme/app",
                ],
            ),
            (
                &["pr", "edit", "8", "-F-"],
                &["pr", "edit", "8", "--body-file=-", "--repo", "acme/app"],
            ),
            (
                &["pr", "edit", "5", "-t", "new-title"],
                &["pr", "edit", "5", "--title=new-title", "--repo", "acme/app"],
            ),
            (
                &[
                    "api",
                    "https://api.github.com/repos/Acme/App/pulls/12/comments",
                    "-F",
                    "body=@-",
                    "-Xpost",
                    "-HAccept: text/plain",
                ],
                &[
                    "api",
                    "repos/Acme/App/pulls/12/comments",
                    "--field=body=@-",
                    "--method=POST",
                    "--header=Accept: text/plain",
                ],
            ),
            (
                &["api", "repos/acme/app/issues/1/comments", "--input=-"],
                &[
                    "api",
                    "repos/acme/app/issues/1/comments",
                    "--input=-",
                    "--method=POST",
                ],
            ),
        ] {
            assert_eq!(check(args).unwrap().argv, expected, "{args:?}");
        }
        for selector in [
            "42",
            "feat/1-update",
            "acme:feat/1-update",
            "https://github.com/acme/app/pull/42",
        ] {
            let result = check(&["pr", "ready", "--repo", "ACME/app", selector]).unwrap();
            assert_eq!(result.ready_selector.as_deref(), Some(selector));
        }
    }

    #[test]
    fn api_reads_repository_paths_and_only_posts_to_numeric_comment_endpoints() {
        for path in [
            "git/refs",
            "contents/readme.md",
            "pulls/1/merge",
            "issues/1",
            "merges",
            "labels",
            "pulls/name/comments",
            "pulls/12/comments/１２/replies",
            "pulls/12/comments/",
            "issues/12/comments/34",
            "pulls/12/comments/34/replies/extra",
        ] {
            let endpoint = format!("repos/acme/app/{path}");
            for flags in [
                &["--method", "POST"][..],
                &["-f", "body=hello"],
                &["--raw-field=body=hello"],
                &["-Fbody=hello"],
                &["--field", "body=hello"],
                &["--input", "-"],
            ] {
                let mut args = vec!["api", endpoint.as_str()];
                args.extend_from_slice(flags);
                assert!(check(&args).is_err(), "{args:?}");
            }
            assert!(check(&["api", &endpoint]).is_ok());
            assert!(check(&["api", &endpoint, "-XGET", "-f", "page=1"]).is_ok());
            assert!(check(&["api", &endpoint, "--method=HEAD"]).is_ok());
        }

        for endpoint in [
            "repos/acme/app/pulls/12/comments/34/replies",
            "repos/acme/app/pulls/12/comments",
            "repos/acme/app/issues/12/comments",
        ] {
            assert!(check(&["api", endpoint, "-X", "POST"]).is_ok());
            assert!(check(&["api", endpoint, "--raw-field=body=hello"]).is_ok());
            assert!(check(&["api", endpoint, "--input=-"]).is_ok());
            for method in ["--method=GET", "--method=HEAD"] {
                assert!(check(&["api", endpoint, method, "--input=-"]).is_err());
            }
            for method in ["--method=DELETE", "--method=PATCH", "--method=PUT"] {
                assert!(check(&["api", endpoint, method]).is_err());
                assert!(check(&["api", "repos/acme/app/git/refs/heads/main", method]).is_err());
            }
        }
        assert!(check(&["api", "repos/acme/app", "-XPOST"]).is_err());
        assert!(check(&["api", "repos/acme/app", "-XGET", "-XPATCH"]).is_err());
        assert!(check(&["api", "repos/acme/app", "-XHEAD"]).is_ok());
    }

    #[test]
    fn api_refuses_every_workflow_dispatch_form() {
        for endpoint in [
            "repos/acme/app/actions/workflows/ci.yml/dispatches",
            "repos/ACME/App/actions/workflows/123/dispatches?a=/comments",
            "https://api.github.com/repos/acme/app/actions/workflows/ci.yml/dispatches",
            "repos/acme/app/dispatches",
        ] {
            for flags in [
                &["-X", "POST"][..],
                &["-Xpost"],
                &["-f", "ref=main"],
                &["--input", "-"],
                &["-XGET", "-XPOST"],
            ] {
                let args = [&["api"], flags, &[endpoint]].concat();
                assert!(check(&args).is_err(), "allowed {args:?}");
            }
        }
    }

    #[test]
    fn landings_name_one_pull_request_and_at_most_one_valid_head() {
        const HEAD: &str = "ABCDEF0123456789abcdef0123456789abcdef01";
        let number = PrSelector::Number;
        let branch = |name: &str| PrSelector::Branch(name.to_owned());
        let attached = format!("--match-head-commit={HEAD}");
        for (selector, pull) in [
            ("5", number(5)),
            ("#5", number(5)),
            ("https://github.com/ACME/app/pull/5?w=1", number(5)),
            ("feat/5-work", branch("feat/5-work")),
            ("acme:feat/5-work", branch("feat/5-work")),
        ] {
            let lower = Some(HEAD.to_ascii_lowercase());
            for (head, expected) in [
                (&[][..], None),
                (&[attached.as_str()], lower.clone()),
                (&["--match-head-commit", HEAD], lower),
            ] {
                let args = [&["pr", "merge", "--squash", selector][..], head].concat();
                let command = check(&args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
                assert_eq!(command.argv[2..], ["--squash", "--repo", "acme/app"]);
                let landing = command.landing.unwrap();
                assert_eq!(landing.pull, pull);
                assert_eq!(landing.expected_head, expected);
            }
        }
        for tail in [
            &["--squash"][..],
            &["5", "6"],
            &[""],
            &["0"],
            &["#"],
            &["99999999999999999999"],
            &["other:feat/5-work"],
            &["https://github.com/acme/app/issues/5"],
            &["https://github.com/acme/app/pull/x"],
            &["5", "--match-head-commit"],
            &["5", "--match-head-commit="],
            &["5", "--match-head-commit", "abc"],
            &["5", &attached, &attached],
            &["5", &attached, "--match-head-commit", HEAD],
        ] {
            let args = [&["pr", "merge"], tail].concat();
            assert!(check(&args).is_err(), "allowed {args:?}");
        }
    }

    #[test]
    fn refuses_unsafe_commands_flags_and_targets() {
        for args in [
            &[][..],
            &["auth", "token"],
            &["workflow", "run", "ci.yml"],
            &["workflow", "run", "ci.yml", "--ref", "main", "-f", "a=b"],
            &["pr", "merge", "5", "-d"],
            &["pr", "status"],
            &["pr", "create", "--template=template.md"],
            &["pr", "create", "-Ttemplate.md"],
            &["pr", "create", "--body-file", "/etc/passwd"],
            &["pr", "edit", "2", "-F/etc/passwd"],
            &["pr", "view", "2", "--jq", "env.GH_TOKEN"],
            &["pr", "view", "2", "-q=$ENV.GH_TOKEN"],
            &["pr", "view", "2", "--jq"],
            &["pr", "view", "2", "--repo", "acme/other"],
            &["pr", "view", "2", "--repo=acme/app", "-Racme/other"],
            &["pr", "view", "https://github.com/acme/other/pull/42"],
            &["pr", "view", "https://github.com:443/acme/app/pull/42"],
            &[
                "pr",
                "view",
                "https://user:pass@github.com/acme/app/pull/42",
            ],
            &["pr", "view", "https://example.com/acme/app/pull/42"],
            &["pr", "view", "https://github.com/acme/app/../other/pull/42"],
            &["pr", "view", "2", "--web"],
            &["pr", "view", "2", "--comments=anything"],
            &["pr", "view", "2", "--", "--web"],
            &["pr", "view", "x\0y"],
            &["pr", "ready"],
            &["pr", "ready", "1", "2"],
            &["pr", "ready", "1", "--draft"],
            &["pr", "ready", "1", "--help"],
            &["pr", "ready", "https://github.com/acme/app/issues/1"],
            &["pr", "ready", "https://github.com/acme/app/pull/1?view=1"],
            &["repo", "view", "acme/other"],
            &["api", "repos/acme/app", "repos/acme/app/pulls"],
            &[
                "api",
                "repos/acme/app/issues/1/comments",
                "--input",
                "input.json",
            ],
            &[
                "api",
                "repos/acme/app/issues/1/comments",
                "-Fbody=@/etc/passwd",
            ],
            &["api", "repos/acme/app", "--method=CONNECT"],
            &["api", "repos/acme/app", "--header=Host: example.com"],
            &["api", "repos/acme/app", "--header=Accept\r: text/plain"],
            &["api", "repos/acme/app", "--header=\nAccept: text/plain"],
            &["api", "repos/acme/app", "--header=Accept: text/plain\n"],
            &["api", "repos/acme/app", "--hostname", "example.com"],
            &["api", "repos/acme/other/pulls"],
            &["api", "repos/acme/application"],
            &["api", "/user"],
            &["api", "orgs/acme/repos"],
            &["api", "graphql"],
            &["api", "https://example.com/repos/acme/app"],
            &["api", "https://api.github.com:443/repos/acme/app"],
            &["api", "//repos/acme/app"],
            &["api", "repos/acme/app/./../other"],
            &["api", "repos/acme/app/%2e%2e/other"],
            &["api", "repos/acme/app//pulls"],
            &["api", "repos/acme/app\\pulls"],
            &["api", "repos/acme/app\npulls"],
            &["api", "repos/acme/app\rpulls"],
        ] {
            assert!(check(args).is_err(), "allowed {args:?}");
        }
        let mut too_many = vec!["pr", "list"];
        too_many.extend(std::iter::repeat_n("--help", MAX_ARGS - 1));
        assert!(check(&too_many).is_err());
        assert!(check(&["pr", "view", &"x".repeat(MAX_ARG_BYTES)]).is_err());
    }
}
