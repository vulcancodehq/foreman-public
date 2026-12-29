use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use foreman_host_config::hosts::subagent_model;
use foreman_host_config::roles::{
    ROLES_FILE_PATH, Role, RoleChoice, RoleChoiceError, RolesError, RolesFile, read_roles,
};
use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::read_regular_file_bounded;
use foreman_protocol::{EXIT_FINDINGS, HarnessKind, RepoSlug};
use serde::Serialize;

use super::{MAX_LOCAL_FILE_BYTES, decode_utf8_no_nul, resolve_cwd};
use crate::roles::{RefinementPair, describe_refinement_roles, refinement_views};

const KNOWN_SKILL_IDS: [&str; 6] = [
    "entry",
    "coordinator",
    "issue",
    "file",
    "investigate",
    "setup",
];

fn run_git_scrubbed(cwd: &Path, args: &[&str]) -> Result<Option<String>, CliError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd).args(args);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&k);
        }
    }
    let out = cmd
        .output()
        .map_err(|e| CliError::runtime(format!("failed to execute git: {e}")))?;
    if !out.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(Some(
        stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned(),
    ))
}

fn parse_github_repo_from_remote(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let tail = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .or_else(|| trimmed.strip_prefix("git://github.com/"))?;
    let stripped = tail.strip_suffix(".git").unwrap_or(tail);
    let slug = RepoSlug::parse(stripped).ok()?;
    Some(slug.canonical().as_str().to_owned())
}

fn read_args_file_bounded(path: &Path) -> Result<String, CliError> {
    if path == Path::new("-") {
        let mut buf = Vec::new();
        let limit = (MAX_LOCAL_FILE_BYTES as u64).saturating_add(1);
        io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| {
                CliError::runtime(format!("failed to read --args-file from stdin: {e}"))
            })?;
        if buf.len() > MAX_LOCAL_FILE_BYTES {
            return Err(CliError::usage(format!(
                "--args-file exceeds maximum allowed size of {MAX_LOCAL_FILE_BYTES} bytes"
            )));
        }
        let text = String::from_utf8(buf)
            .map_err(|_| CliError::usage("--args-file input must be valid UTF-8"))?;
        if text.contains('\0') {
            return Err(CliError::usage(
                "--args-file input must not contain NUL bytes",
            ));
        }
        return Ok(text);
    }
    let bytes = read_regular_file_bounded(path, MAX_LOCAL_FILE_BYTES)
        .map_err(|e| CliError::usage(format!("cannot read --args-file {}: {e}", path.display())))?;
    decode_utf8_no_nul(bytes, path, "--args-file")
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ContextTarget {
    repo: Option<String>,
    checkout: Option<PathBuf>,
}

fn canonical_repo(value: &str) -> Result<String, CliError> {
    RepoSlug::parse(value)
        .map(|slug| slug.canonical_key())
        .map_err(|e| CliError::usage(format!("invalid --repo: {e}")))
}

fn agree<T: PartialEq>(
    first: Option<T>,
    second: Option<T>,
    flag: &str,
) -> Result<Option<T>, CliError> {
    if let (Some(first), Some(second)) = (&first, &second)
        && first != second
    {
        return Err(CliError::usage(format!(
            "conflicting {flag} values in context arguments"
        )));
    }
    Ok(first.or(second))
}

fn take_word(input: &mut &str) -> Result<String, CliError> {
    let mut chars = input.chars().peekable();
    let mut quote = None;
    let mut word = String::new();
    let mut consumed = 0;
    while let Some(ch) = chars.next_if(|ch| quote.is_some() || !ch.is_whitespace()) {
        consumed += ch.len_utf8();
        match (quote, ch) {
            (None, '\'' | '"') => quote = Some(ch),
            (Some(current), ch) if current == ch => quote = None,
            (None, '\\') => {
                let escaped = chars
                    .next()
                    .ok_or_else(|| CliError::usage("trailing escape in --args-file"))?;
                consumed += escaped.len_utf8();
                word.push(escaped);
            }
            (Some('"'), '\\') => {
                if let Some(escaped) = chars.next_if(|ch| matches!(*ch, '"' | '\\')) {
                    consumed += escaped.len_utf8();
                    word.push(escaped);
                } else {
                    word.push(ch);
                }
            }
            _ => word.push(ch),
        }
    }
    if quote.is_some() {
        return Err(CliError::usage("unterminated quote in --args-file"));
    }
    *input = input[consumed..].trim_start();
    Ok(word)
}

fn take_flag_value<'a>(
    input: &mut &'a str,
    flag: &str,
    suffix: &'a str,
) -> Result<String, CliError> {
    let missing = || CliError::usage(format!("missing value for {flag} in --args-file"));
    *input = if let Some(value) = suffix.strip_prefix('=') {
        value
    } else {
        let value = suffix.trim_start();
        if value.starts_with("--") {
            return Err(missing());
        }
        value
    };
    let value = take_word(input)?;
    if value.is_empty() {
        return Err(missing());
    }
    Ok(value)
}

fn setup_target(input: &mut &str) -> Result<ContextTarget, CliError> {
    let repo = canonical_repo(&take_word(input)?)?;
    let checkout = if input.is_empty() || input.starts_with("--") {
        None
    } else {
        let path = take_word(input)?;
        if path.is_empty() {
            return Err(CliError::usage("empty checkout path in --args-file"));
        }
        Some(PathBuf::from(path))
    };
    Ok(ContextTarget {
        repo: Some(repo),
        checkout,
    })
}

fn parse_args_target(raw: &str, skill: Option<&str>) -> Result<ContextTarget, CliError> {
    let setup = skill == Some("setup");
    let mut input = raw.trim_start();
    let target = if setup && !input.is_empty() && !input.starts_with('-') {
        setup_target(&mut input)?
    } else {
        flag_target(&mut input)?
    };
    reject_late_targets(input)?;
    if setup
        && input
            .split_whitespace()
            .next()
            .is_some_and(|word| word != "--")
    {
        return Err(CliError::usage(
            "setup takes <owner/repo> [<checkout>] or target flags",
        ));
    }
    Ok(target)
}

fn reject_late_targets(mut input: &str) -> Result<(), CliError> {
    while let Some(word) = input.split_whitespace().next() {
        if word == "--" {
            break;
        }
        let (flag, value) = word.split_once('=').unwrap_or((word, ""));
        if matches!(flag, "--repo" | "--checkout") {
            return Err(CliError::usage(
                "target flags (--repo, --checkout) must precede other arguments",
            ));
        }
        if (word.starts_with('\'')
            || value.starts_with('\'')
            || word.contains('"')
            || word.ends_with('\\'))
            && take_word(&mut input).is_ok()
        {
            continue;
        }
        input = input[word.len()..].trim_start();
    }
    Ok(())
}

fn flag_target(input: &mut &str) -> Result<ContextTarget, CliError> {
    let mut target = ContextTarget::default();
    loop {
        let end = input
            .find(|ch: char| ch.is_whitespace() || ch == '=')
            .unwrap_or(input.len());
        let (flag, suffix) = (*input).split_at(end);
        match flag {
            "--repo" => {
                let repo = canonical_repo(&take_flag_value(input, flag, suffix)?)?;
                target.repo = agree(target.repo, Some(repo), flag)?;
            }
            "--checkout" => {
                let path = take_flag_value(input, flag, suffix)?;
                target.checkout = agree(target.checkout, Some(PathBuf::from(path)), flag)?;
            }
            _ => return Ok(target),
        }
    }
}

pub(super) fn detect_git_repo_info(cwd: &Path) -> Result<GitRepoInfo, CliError> {
    let root = run_git_scrubbed(cwd, &["rev-parse", "--show-toplevel"])?;
    let Some(root_str) = root.filter(|s| !s.is_empty()) else {
        return Ok(GitRepoInfo::default());
    };
    let root_path = PathBuf::from(&root_str);
    let origin =
        run_git_scrubbed(&root_path, &["remote", "get-url", "origin"])?.filter(|s| !s.is_empty());
    let branch = run_git_scrubbed(&root_path, &["rev-parse", "--abbrev-ref", "HEAD"])?
        .filter(|s| !s.is_empty());
    let head = run_git_scrubbed(&root_path, &["rev-parse", "HEAD"])?.filter(|s| !s.is_empty());
    let repo = origin.as_deref().and_then(parse_github_repo_from_remote);
    Ok(GitRepoInfo {
        checkout: Some(root_str),
        origin,
        repo,
        branch,
        head,
    })
}

#[derive(Debug, Default)]
pub(super) struct GitRepoInfo {
    checkout: Option<String>,
    origin: Option<String>,
    pub(super) repo: Option<String>,
    branch: Option<String>,
    head: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ContextArgs {
    /// Skill identifier (`entry`, `coordinator`, `issue`, `file`, `investigate`, `setup`, or slug).
    #[arg(long, value_name = "NAME")]
    skill: Option<String>,
    /// File containing raw skill arguments (regular file <= 1 MiB, or `-` for stdin).
    #[arg(long, value_name = "PATH")]
    args_file: Option<PathBuf>,
    /// Working directory to inspect (default: current directory).
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
    /// Explicit repository slug (`owner/name`).
    #[arg(long, value_name = "REPO")]
    repo: Option<String>,
    /// Checkout directory to inspect, relative to the working directory if needed.
    #[arg(long, value_name = "PATH")]
    checkout: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct ContextOutput {
    repo: Option<String>,
    checkout: Option<String>,
    branch: Option<String>,
    head: Option<String>,
    origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args_raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roles: Option<RefinementRoles>,
    sources: ContextSources,
}

#[derive(Debug, Default, Serialize)]
struct RefinementRoles {
    drafter: Option<RefinementRole>,
    verifier: Option<RefinementRole>,
    harnesses: BTreeMap<HarnessKind, RefinementPair<RefinementRole>>,
}

#[derive(Debug, Clone, Serialize)]
struct RefinementRole {
    #[serde(flatten)]
    choice: RoleChoice,
    subagent_model: String,
}

fn refinement_choices(
    file: &RolesFile,
    role: Role,
) -> Result<BTreeMap<HarnessKind, RefinementRole>, RolesError> {
    file.refinement_choices(role)?
        .into_iter()
        .map(|(harness, choice)| {
            let Some(subagent_model) = subagent_model(&choice.model, choice.effort.as_deref())
            else {
                return Err(RolesError::InvalidRole {
                    path: file.path.clone(),
                    role,
                    source: RoleChoiceError::Harness {
                        role,
                        model: choice.model,
                        harness,
                    },
                });
            };
            Ok((
                harness,
                RefinementRole {
                    choice,
                    subagent_model,
                },
            ))
        })
        .collect()
}

fn read_refinement_roles(path: &Path, owner_uid: u32) -> Result<RefinementRoles, RolesError> {
    let file = match read_roles(path, owner_uid) {
        Ok(file) => file,
        Err(RolesError::Missing { .. }) => return Ok(RefinementRoles::default()),
        Err(err) => return Err(err),
    };
    let (single, harnesses) = refinement_views(
        refinement_choices(&file, Role::Drafter)?,
        refinement_choices(&file, Role::Verifier)?,
    );
    Ok(RefinementRoles {
        drafter: single.drafter,
        verifier: single.verifier,
        harnesses,
    })
}

#[derive(Debug, Serialize)]
struct ContextSources {
    repo: &'static str,
    checkout: &'static str,
}

pub(crate) fn is_valid_skill_name(name: &str) -> bool {
    if KNOWN_SKILL_IDS.contains(&name) {
        return true;
    }
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
}

pub(crate) fn run_context(json_mode: bool, args: ContextArgs) -> Result<i32, CliError> {
    if let Some(ref skill) = args.skill
        && !is_valid_skill_name(skill)
    {
        return Err(CliError::usage(format!("invalid --skill {skill:?}")));
    }
    let args_raw = args
        .args_file
        .as_deref()
        .map(read_args_file_bounded)
        .transpose()?;

    let output = resolve_context(args, args_raw, Path::new(ROLES_FILE_PATH), 0)?;
    emit_json_or(json_mode, &output, || {
        let mut lines = vec![
            format!(
                "repo: {} ({})",
                output.repo.as_deref().unwrap_or("none"),
                output.sources.repo
            ),
            format!(
                "checkout: {} ({})",
                output.checkout.as_deref().unwrap_or("none"),
                output.sources.checkout
            ),
            format!("branch: {}", output.branch.as_deref().unwrap_or("none")),
        ];
        if let Some(ref s) = output.skill {
            lines.push(format!("skill: {s}"));
        }
        if let Some(roles) = &output.roles {
            lines.extend(describe_refinement_roles(&roles.harnesses, |entry| {
                &entry.choice
            }));
        }
        lines.join("\n")
    })
}

fn target_source(explicit: bool, from_file: bool, inferred: &'static str) -> &'static str {
    match (explicit, from_file) {
        (true, _) => "flag",
        (false, true) => "args-file",
        (false, false) => inferred,
    }
}

fn resolve_context(
    args: ContextArgs,
    args_raw: Option<String>,
    roles_path: &Path,
    roles_owner_uid: u32,
) -> Result<ContextOutput, CliError> {
    let target = parse_args_target(
        args_raw.as_deref().unwrap_or_default(),
        args.skill.as_deref(),
    )?;
    let repo_source = target_source(args.repo.is_some(), target.repo.is_some(), "origin");
    let inferred_checkout = if args.cwd.is_some() {
        "cwd"
    } else {
        "working-directory"
    };
    let checkout_source = target_source(
        args.checkout.is_some(),
        target.checkout.is_some(),
        inferred_checkout,
    );
    let repo = agree(
        args.repo.as_deref().map(canonical_repo).transpose()?,
        target.repo,
        "--repo",
    )?;
    let checkout = agree(args.checkout, target.checkout, "--checkout")?;
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let git = resolve_git_context(
        &cwd,
        checkout.as_deref(),
        repo.as_deref(),
        args.skill.as_deref(),
    )?;
    let repo = repo.or(git.repo);
    let sources = ContextSources {
        repo: if repo.is_some() { repo_source } else { "none" },
        checkout: if git.checkout.is_some() {
            checkout_source
        } else {
            "none"
        },
    };
    let roles = (args.skill.as_deref() == Some("coordinator"))
        .then(|| read_refinement_roles(roles_path, roles_owner_uid))
        .transpose()
        .map_err(|err| CliError::runtime(err.to_string()))?;
    Ok(ContextOutput {
        repo,
        checkout: git.checkout,
        branch: git.branch,
        head: git.head,
        origin: git.origin,
        skill: args.skill,
        args_raw,
        roles,
        sources,
    })
}

fn resolve_git_context(
    cwd: &Path,
    checkout: Option<&Path>,
    repo: Option<&str>,
    skill: Option<&str>,
) -> Result<GitRepoInfo, CliError> {
    if checkout.is_some_and(|path| path.as_os_str().is_empty()) {
        return Err(CliError::usage("empty --checkout path"));
    }
    let explicit_path = checkout.map(|path| cwd.join(path));
    if let Some(path) = &explicit_path
        && !path.is_dir()
    {
        return Err(CliError::usage(format!(
            "--checkout {} is not an existing directory",
            path.display()
        )));
    }
    let git = detect_git_repo_info(explicit_path.as_deref().unwrap_or(cwd))?;
    if git.checkout.is_none()
        && let Some(path) = explicit_path
    {
        return Err(CliError::usage(format!(
            "--checkout {} is not in a git checkout",
            path.display()
        )));
    }
    if let Some(expected) = repo
        && git.checkout.is_some()
        && git.repo.as_deref() != Some(expected)
    {
        if skill == Some("issue") && checkout.is_none() {
            return Ok(GitRepoInfo::default());
        }
        let message = git.repo.as_deref().map_or_else(
            || format!("checkout has no GitHub origin matching {expected}"),
            |detected| format!("checkout origin is {detected}, not {expected}"),
        );
        return Err(CliError::runtime_coded(
            message,
            Some("origin_mismatch".to_owned()),
            EXIT_FINDINGS,
        ));
    }
    Ok(git)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use foreman_ipc::current_euid;
    use serde_json::json;

    use super::*;

    #[test]
    fn context_reads_refinement_roles_only_for_the_coordinator() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("roles.json");
        let resolve = |skill: &str| {
            resolve_context(
                ContextArgs {
                    skill: Some(skill.to_owned()),
                    args_file: None,
                    cwd: Some(tmp.path().to_owned()),
                    repo: None,
                    checkout: None,
                },
                None,
                &path,
                current_euid(),
            )
        };
        let coordinator = || serde_json::to_value(resolve("coordinator").unwrap()).unwrap();

        assert_eq!(
            coordinator()["roles"],
            json!({"drafter": null, "verifier": null, "harnesses": {}})
        );

        let mut file = json!({
            "version": 1,
            "revision": 3,
            "updated_at": "2026-12-17T10:00:00Z",
            "roles": {"reviewer": {"model": "unlisted-model"}},
        });
        fs::write(&path, file.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            coordinator()["roles"],
            json!({"drafter": null, "verifier": null, "harnesses": {}})
        );

        file["roles"]["verifier"] = json!({"model": "haiku"});
        for (model, effort, selector) in [
            ("gemini-4-neon", "high", "Gemini Neon (High)"),
            ("gemini-4-neon", "xhigh", "Gemini Neon (XHigh)"),
            ("gemini-helium", "low", "Gemini Helium (Low)"),
            ("gemini-helium", "medium", "Gemini Helium (Medium)"),
            ("gemini-helium", "high", "Gemini Helium (High)"),
            ("gemini-helium", "xhigh", "Gemini Helium (XHigh)"),
        ] {
            file["roles"]["drafter"] = json!({"model": model, "effort": effort});
            fs::write(&path, file.to_string()).unwrap();
            let drafter = json!({
                "model": model, "effort": effort, "harness": "agy", "subagent_model": selector,
            });
            let verifier = json!({
                "model": "haiku", "effort": null, "harness": "claude", "subagent_model": "haiku",
            });
            assert_eq!(
                coordinator()["roles"],
                json!({
                    "drafter": drafter,
                    "verifier": verifier,
                    "harnesses": {
                        "agy": {"drafter": drafter, "verifier": null},
                        "claude": {"drafter": null, "verifier": verifier},
                    },
                })
            );
        }

        file["roles"]["verifier"] = json!({"model": "gpt-6.1-sol", "effort": "ultra"});
        fs::write(&path, file.to_string()).unwrap();
        assert_eq!(
            coordinator()["roles"]["verifier"],
            json!({
                "model": "gpt-6.1-sol", "effort": "ultra",
                "harness": "codex", "subagent_model": "gpt-6.1-sol",
            })
        );

        file["roles"]["drafter"] = json!({
            "claude": {"model": "opus", "effort": "high"},
            "agy": {"model": "gemini-helium", "effort": "high"},
        });
        fs::write(&path, file.to_string()).unwrap();
        let context = coordinator();
        assert_eq!(
            context["roles"],
            json!({
                "drafter": null,
                "verifier": {
                    "model": "gpt-6.1-sol", "effort": "ultra", "harness": "codex",
                    "subagent_model": "gpt-6.1-sol",
                },
                "harnesses": {
                    "agy": {
                        "drafter": {
                            "model": "gemini-helium", "effort": "high", "harness": "agy",
                            "subagent_model": "Gemini Helium (High)",
                        },
                        "verifier": null,
                    },
                    "claude": {
                        "drafter": {
                            "model": "opus", "effort": "high", "harness": "claude",
                            "subagent_model": "opus",
                        },
                        "verifier": null,
                    },
                    "codex": {
                        "drafter": null,
                        "verifier": {
                            "model": "gpt-6.1-sol", "effort": "ultra", "harness": "codex",
                            "subagent_model": "gpt-6.1-sol",
                        },
                    },
                },
            })
        );
        foreman_contract::schema::validate_command_result("v2-context", &context).unwrap();

        let mut misplaced = file.clone();
        misplaced["roles"]["verifier"] =
            json!({"claude": {"model": "gpt-6.1-sol", "effort": "high"}});
        file["roles"]["verifier"] = json!({"model": "gemini-4-carbon", "effort": "xhigh"});
        for (contents, mode, reason) in [
            (file.to_string(), 0o644, "invalid verifier"),
            (misplaced.to_string(), 0o644, "invalid verifier"),
            ("{".to_owned(), 0o644, "is invalid"),
            (file.to_string(), 0o664, "is untrusted"),
        ] {
            fs::write(&path, contents).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let err = resolve("coordinator").unwrap_err();
            assert!(
                matches!(err, CliError::Runtime { exit_code: 2, ref message, .. }
                    if message.contains(&path.display().to_string()) && message.contains(reason)),
                "{err:?}"
            );
            let entry = serde_json::to_value(resolve("entry").unwrap()).unwrap();
            assert!(entry.get("roles").is_none());
        }
    }

    #[test]
    fn args_file_parses_only_the_target_prefix() {
        for (raw, skill, repo, checkout) in [
            (
                "--repo Acme/Demo --checkout '/tmp/work tree'",
                None,
                Some("acme/demo"),
                Some("/tmp/work tree"),
            ),
            (
                r#"--checkout="/tmp/with \"quotes\" and \\slash" --repo='Acme/Demo'"#,
                None,
                Some("acme/demo"),
                Some(r#"/tmp/with "quotes" and \slash"#),
            ),
            (
                "--repo='Acme/Demo' -- --checkout='unterminated",
                None,
                Some("acme/demo"),
                None,
            ),
            (
                "--repo acme/demo --repo Acme/Demo Don't change the target",
                None,
                Some("acme/demo"),
                None,
            ),
            ("--afk -- --repo ignored/repo", None, None, None),
            ("-- --repo ignored/repo", None, None, None),
            ("2128", Some("coordinator"), None, None),
            ("#2128 --afk", Some("coordinator"), None, None),
            (
                "Acme/Demo 'some path'",
                Some("setup"),
                Some("acme/demo"),
                Some("some path"),
            ),
            ("Acme/Demo --", Some("setup"), Some("acme/demo"), None),
            ("Acme/Demo 'some path'", Some("issue"), None, None),
        ] {
            let expected = ContextTarget {
                repo: repo.map(str::to_owned),
                checkout: checkout.map(PathBuf::from),
            };
            assert!(
                matches!(parse_args_target(raw, skill), Ok(target) if target == expected),
                "{raw}"
            );
        }
    }

    #[test]
    fn args_file_refuses_malformed_and_conflicting_targets() {
        for raw in [
            "--repo",
            "--repo=''",
            "--repo --",
            "--checkout",
            "--checkout= x",
            "--checkout='unterminated",
            "--repo \"unterminated",
            "--repo invalid",
            "--repo acme/demo --repo other/demo",
            "--checkout=one --checkout two",
        ] {
            assert!(
                matches!(parse_args_target(raw, None), Err(CliError::Usage(_))),
                "{raw}"
            );
        }
    }

    #[test]
    fn args_file_refuses_targets_after_other_arguments() {
        for (skill, raw) in [
            (None, "--afk --repo else/target"),
            (None, "--interactive --checkout /tmp/other"),
            (None, "request --repo=else/target"),
            (None, "request --checkout='/tmp/other'"),
            (None, r#"--note "title -- heading" --repo else/target"#),
            (None, "--note='title -- heading' --checkout=/tmp/other"),
            (Some("setup"), "acme/demo --checkout /tmp/other"),
            (Some("setup"), "acme/demo --repo other/repo"),
            (Some("setup"), "--repo acme/demo /tmp/other"),
            (Some("setup"), "acme/demo /tmp/other extra"),
        ] {
            assert!(
                matches!(parse_args_target(raw, skill), Err(CliError::Usage(_))),
                "{raw}"
            );
        }
    }
}
