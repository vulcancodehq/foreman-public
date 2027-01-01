mod codex_config;
mod json;
mod plugins;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;
use foreman_host_config::hosts::{
    HOST_DESCRIPTORS, HostDescriptor, PluginLayout, SHARED_SKILLS_DIR_REL, host_descriptor,
};
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, HarnessKind};
use serde::Serialize;

use crate::local_inspect::resolve_cwd;

#[derive(Debug, Args)]
pub(crate) struct RoutesArgs {
    /// Working directory to scan for local skills (default: current directory).
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
    /// Optional host filter (`claude`, `codex`, or `agy`).
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
    /// Check a single route id (exits 1 if unavailable).
    #[arg(long, value_name = "ID")]
    route: Option<String>,
}

#[derive(Clone, Copy)]
enum Provider {
    Cli,
    Foreman(&'static str),
    Workflow(&'static str),
    Pair(&'static str),
}

struct Route {
    id: &'static str,
    provider: Provider,
    target: &'static str,
    summary: &'static str,
    handoff: Option<&'static str>,
    handoff_repo_only: Option<&'static str>,
    writes: &'static str,
}

const REQUEST: &str = "--repo {repo} --checkout {checkout} {request}";
const PLANNING: &str = "--repo {repo} --checkout {checkout} {afk} {arguments}";
const CHECKOUT: &str = "--checkout {checkout} {arguments}";

const ROUTES: &[Route] = &[
    Route {
        id: "coordinate",
        provider: Provider::Foreman("foreman-coordinator"),
        target: "required",
        summary: "Execute, refine, launch or supervise existing issues",
        handoff: Some("--repo {repo} --checkout {checkout} {afk} {interactive} {arguments}"),
        handoff_repo_only: None,
        writes: "Issue refinement, lane processes and supervision",
    },
    Route {
        id: "status",
        provider: Provider::Cli,
        target: "required",
        summary: "Read repository state and investigate",
        handoff: None,
        handoff_repo_only: None,
        writes: "none",
    },
    Route {
        id: "setup",
        provider: Provider::Foreman("foreman-setup"),
        target: "required",
        summary: "Set up a repository for Foreman",
        handoff: Some("{repo} {checkout}"),
        handoff_repo_only: None,
        writes: "Repository and machine setup",
    },
    Route {
        id: "issue",
        provider: Provider::Foreman("foreman-issue"),
        target: "required",
        summary: "File one issue at the founder's request",
        handoff: Some(REQUEST),
        handoff_repo_only: Some("--repo {repo} {request}"),
        writes: "One GitHub issue and its relations",
    },
    Route {
        id: "file",
        provider: Provider::Foreman("foreman-file"),
        target: "required",
        summary: "File an Epic with leaves from work groomed in the session",
        handoff: Some(REQUEST),
        handoff_repo_only: None,
        writes: "One Epic, its sub-issues and their relations",
    },
    Route {
        id: "product",
        provider: Provider::Workflow("develop-product"),
        target: "optional",
        summary: "Shape a product, plan a release or preview a backlog",
        handoff: Some(PLANNING),
        handoff_repo_only: None,
        writes: "Local product planning artifacts",
    },
    Route {
        id: "publish",
        provider: Provider::Workflow("publish-backlog"),
        target: "required",
        summary: "Explicitly publish a reviewed backlog",
        handoff: Some(PLANNING),
        handoff_repo_only: None,
        writes: "GitHub backlog after separate workflow authorization",
    },
    Route {
        id: "review",
        provider: Provider::Pair("pair:review"),
        target: "required",
        summary: "Review a pull request with Pair",
        handoff: Some("--repo {repo} {arguments}"),
        handoff_repo_only: None,
        writes: "Pair review records and PR review",
    },
    Route {
        id: "audit",
        provider: Provider::Workflow("audit-comments"),
        target: "required",
        summary: "Audit repository comments and propose a cleanup plan",
        handoff: Some(CHECKOUT),
        handoff_repo_only: None,
        writes: "none",
    },
    Route {
        id: "investigate",
        provider: Provider::Foreman("foreman-investigate"),
        target: "required",
        summary: "Produce a verified RFC (default), also land and file it without a second prompt (--auto), or answer a technical question (--qa)",
        handoff: Some(REQUEST),
        handoff_repo_only: None,
        writes: "private run artifacts and founder-approved docs/rfcs/ PR, closing issue, and Epic/leaf or single-issue filing, plus Pair review, head-bound auto-merge and cleanup of that PR on authorized full-bundle runs (default); opt-in --auto authorizes that full bundle up front, gated by verifier reports before any outside write and by a worktree hygiene check before push and auto-merge; none in --qa / coordinator Q&A",
    },
    Route {
        id: "verify",
        provider: Provider::Workflow("create-verification-recipe"),
        target: "required",
        summary: "Audit verification recipe drift and local evidence",
        handoff: Some(CHECKOUT),
        handoff_repo_only: None,
        writes: "Local app runs and evidence outside the checkout",
    },
    Route {
        id: "schedule",
        provider: Provider::Foreman("foreman-schedule"),
        target: "required",
        summary: "Schedule signed observation checks after a change",
        handoff: Some(REQUEST),
        handoff_repo_only: None,
        writes: "Signed check comments on observations_issue after dry run and founder approval",
    },
    Route {
        id: "lessons",
        provider: Provider::Workflow("learn-from-failures"),
        target: "required",
        summary: "Turn repeated failures into tested improvement proposals",
        handoff: Some(CHECKOUT),
        handoff_repo_only: None,
        writes: "One report; issues only under the workflow's existing filing gates",
    },
];

#[derive(Debug, Serialize)]
struct Entry {
    workflow: Option<&'static str>,
    owner: &'static str,
    target: &'static str,
    summary: &'static str,
    handoff: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handoff_repo_only: Option<&'static str>,
    writes: &'static str,
    invoke: String,
    fix: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum RouteDetails {
    Summary {
        summary: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        fix: Option<String>,
    },
    Full(Entry),
}

impl Route {
    fn resolve(
        &self,
        host: &HostDescriptor,
        found: &BTreeMap<String, DiscoveredRoute>,
        summary_only: bool,
    ) -> DiscoveredRoute {
        let (kind, owner, workflow) = match self.provider {
            Provider::Cli => ("cli", "foreman", None),
            Provider::Foreman(w) => ("skill", "foreman", Some(w)),
            Provider::Workflow(w) => ("skill", "workflow", Some(w)),
            Provider::Pair(w) => ("plugin", "pair", Some(w)),
        };
        let source = match workflow {
            Some(w) => found.get(w).map(|row| row.source.as_str()),
            None => Some("cli"),
        };
        let fix = source.is_none().then(|| match self.provider {
            Provider::Workflow(w) => format!("node <release>/install.mjs link-skills --skill {w}"),
            Provider::Pair(_) => format!("node <release>/install.mjs plan {}", host.id),
            _ => "foreman skills install".to_owned(),
        });
        let details = if summary_only {
            RouteDetails::Summary {
                summary: self.summary,
                fix,
            }
        } else {
            let prefix = host.skill_prefix;
            let invoke = match workflow {
                Some(w) => format!("{prefix}{w}"),
                None => "foreman status".to_owned(),
            };
            RouteDetails::Full(Entry {
                workflow,
                owner,
                target: self.target,
                summary: self.summary,
                handoff: self.handoff,
                handoff_repo_only: self.handoff_repo_only,
                writes: self.writes,
                invoke,
                fix,
            })
        };
        DiscoveredRoute {
            id: self.id.to_owned(),
            kind,
            available: source.is_some(),
            source: source.unwrap_or("not-found").to_owned(),
            details: Some(details),
        }
    }
}

#[derive(Debug, Serialize)]
struct DiscoveredRoute {
    #[serde(flatten)]
    details: Option<RouteDetails>,
    id: String,
    kind: &'static str,
    available: bool,
    source: String,
}

#[derive(Debug, Serialize)]
struct RoutesOutput {
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<&'static str>,
    routes: Vec<DiscoveredRoute>,
}

fn sorted_dir_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            Some((name, entry.path()))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn record(
    found: &mut BTreeMap<String, DiscoveredRoute>,
    id: String,
    kind: &'static str,
    path: &Path,
) {
    found.entry(id.clone()).or_insert_with(|| DiscoveredRoute {
        id,
        kind,
        available: true,
        source: path.display().to_string(),
        details: None,
    });
}

fn scan_skill_dir(dir: &Path, kind: &'static str, found: &mut BTreeMap<String, DiscoveredRoute>) {
    for (name, path) in sorted_dir_entries(dir) {
        if !name.contains(':') && regular_file(&path.join("SKILL.md")) {
            record(found, name, kind, &path);
        }
    }
}

fn scan_user_skills(
    home: &Path,
    dirs: impl IntoIterator<Item = (&'static str, &'static str)>,
    found: &mut BTreeMap<String, DiscoveredRoute>,
) {
    for (rel, kind) in dirs {
        scan_skill_dir(&home.join(rel), kind, found);
    }
}

fn discover(
    cwd: &Path,
    host: Option<&HostDescriptor>,
) -> Result<BTreeMap<String, DiscoveredRoute>, CliError> {
    let absolute = std::path::absolute(cwd).map_err(|e| CliError::runtime(e.to_string()))?;
    let repo_path = fs::canonicalize(cwd).map_err(|e| CliError::runtime(e.to_string()))?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let mut found = BTreeMap::new();
    if let Some(host) = host {
        let local = absolute.join(host.skill_discovery.local_dir_rel);
        scan_skill_dir(&local, "local-skill", &mut found);
        if let Some(home) = &home {
            scan_user_skills(
                home,
                host.skill_discovery.user_dirs.iter().copied(),
                &mut found,
            );
        }
        if let Some(repo) = repo_path.ancestors().find(|p| {
            p.join("crates/foreman-cli/Cargo.toml").is_file()
                && p.join("skills/foreman/SKILL.md").is_file()
        }) {
            scan_skill_dir(&repo.join("skills"), "local-skill", &mut found);
            scan_skill_dir(
                &repo.join("packages/workflow/skills"),
                "workflow-skill",
                &mut found,
            );
        }
        if let Some(home) = &home {
            plugins::scan_pair(home, host, &mut found);
        }
    } else {
        for (rel, kind) in [
            ("skills", "local-skill"),
            (SHARED_SKILLS_DIR_REL, "local-skill"),
            ("packages/workflow/skills", "workflow-skill"),
            ("packages/pair/skills", "pair-skill"),
        ] {
            scan_skill_dir(&cwd.join(rel), kind, &mut found);
        }
        if let Some(home) = &home {
            scan_skill_dir(&home.join(SHARED_SKILLS_DIR_REL), "user-skill", &mut found);
            let dirs = HOST_DESCRIPTORS
                .iter()
                .flat_map(|host| host.skill_discovery.user_dirs.iter().copied())
                .filter(|&(rel, _)| rel != SHARED_SKILLS_DIR_REL);
            scan_user_skills(home, dirs, &mut found);
            let directory_layout = |host: &&HostDescriptor| {
                host.plugin_discovery.layout == PluginLayout::JsonDirectory
            };
            for host in HOST_DESCRIPTORS.iter().filter(directory_layout).chain(
                HOST_DESCRIPTORS
                    .iter()
                    .filter(|host| !directory_layout(host)),
            ) {
                plugins::scan_pair(home, host, &mut found);
            }
        }
    }
    Ok(found)
}

pub(crate) fn run_routes(json_mode: bool, args: RoutesArgs) -> Result<i32, CliError> {
    let host_filter = args
        .host
        .as_deref()
        .map(|raw| {
            raw.parse::<HarnessKind>()
                .map(host_descriptor)
                .map_err(|_| {
                    CliError::usage(format!(
                        "--host expects 'claude', 'codex', or 'agy', got {raw:?}"
                    ))
                })
        })
        .transpose()?;
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let mut discovered = discover(&cwd, host_filter)?;
    let routes: Vec<_> = match (host_filter, args.route.as_deref()) {
        (Some(host), None) => ROUTES
            .iter()
            .map(|r| r.resolve(host, &discovered, json_mode))
            .collect(),
        (Some(host), Some(id)) if let Some(route) = ROUTES.iter().find(|r| r.id == id) => {
            vec![route.resolve(host, &discovered, false)]
        }
        (_, Some(id)) => vec![discovered.remove(id).unwrap_or_else(|| DiscoveredRoute {
            id: id.to_owned(),
            kind: "unknown",
            source: "not-found".into(),
            available: false,
            details: None,
        })],
        (None, None) => discovered.into_values().collect(),
    };

    let missing_requested = args.route.is_some() && !routes.first().is_some_and(|r| r.available);
    let output = RoutesOutput {
        cwd: cwd.display().to_string(),
        host: host_filter.map(|host| host.id),
        routes,
    };

    emit_result(json_mode, &output, || {
        if output.routes.is_empty() {
            write_stdout_line("foreman routes: none discovered")
        } else {
            for r in &output.routes {
                write_stdout_line(&format!(
                    "{}: {} [{}] ({})",
                    r.id,
                    if r.available {
                        "available"
                    } else {
                        "unavailable"
                    },
                    r.kind,
                    r.source
                ))?;
                if let Some(RouteDetails::Full(entry)) = &r.details {
                    write_stdout_line(&format!("  {} — {}", entry.invoke, entry.summary))?;
                    if let Some(fix) = &entry.fix {
                        write_stdout_line(&format!("  Fix: {fix}"))?;
                    }
                }
            }
            Ok(())
        }
    })?;
    Ok(if missing_requested {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}
