//! Host renders are prepared entirely in memory before publishing any skill.
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use foreman_contract::vocab::CONTRACT_VERSION;
use foreman_host_config::hosts::host_descriptor;
use foreman_ipc::{
    IpcError, current_euid, ensure_trusted_runtime_dir, open_subdir_nofollow,
    open_trusted_dir_chain, read_regular_file_at_nofollow, resolve_foreman_state_dir_from,
};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, HarnessKind as Host};
use serde::Serialize;

use crate::atomic_rename::{RenameMode, rename_at};
use crate::{CliError, emit_result, write_stdout_line};

#[derive(Debug, Subcommand)]
pub(crate) enum SkillsAction {
    /// Install or refresh managed skills.
    Install {
        #[command(flatten)]
        selection: Selection,
        /// Preview changes without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Compare installed skills with their source without writing.
    Status(Selection),
}

#[derive(Debug, Args)]
pub(crate) struct Selection {
    /// Select claude, codex or agy (repeatable, defaults to all).
    #[arg(long)]
    host: Vec<Host>,
    /// Directory containing the raw Foreman skill directories.
    #[arg(long, value_name = "DIR")]
    source: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Status,
    Preview,
    Apply,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Outcome {
    Done,
    Pending,
    Applied,
    Refused { fix: String },
}

#[derive(Serialize)]
struct Skill {
    host: Host,
    skill: String,
    path: PathBuf,
    target: PathBuf,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize)]
struct Report {
    contract: u64,
    dry_run: bool,
    source: PathBuf,
    skills: Vec<Skill>,
}

impl Report {
    fn fixes(&self) -> impl Iterator<Item = &str> {
        self.skills.iter().filter_map(|s| match &s.outcome {
            Outcome::Refused { fix } => Some(fix.as_str()),
            _ => None,
        })
    }
}

pub(crate) fn host_dir(host: Host) -> &'static str {
    host_descriptor(host).skill_install_dir_rel
}

type Tree = BTreeMap<PathBuf, Vec<u8>>;
const MARKER: &str = ".foreman-rendered";
pub(crate) const SHARE: &str = "share/foreman/skills";

pub(crate) fn markdown(text: &str, host: Option<Host>) -> Result<String, String> {
    let mut active = None;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if let Some(id) = line
            .strip_prefix("<!-- host:")
            .and_then(|s| s.strip_suffix(" -->"))
        {
            if active.is_some() {
                return Err("nested host block".into());
            }
            active = Some(
                id.parse::<Host>()
                    .map_err(|_| format!("unknown host block: {id}"))?,
            );
        } else if line == "<!-- /host -->" {
            active.take().ok_or("unmatched host block end")?;
        } else if active.is_none() || active == host {
            lines.push(line);
        }
    }
    if active.is_some() {
        return Err("unclosed host block".into());
    }
    Ok(lines.join("\n"))
}

fn render_file(path: &Path, bytes: &[u8], host: Host) -> Result<Vec<u8>, String> {
    if path == Path::new("agents/openai.yaml") {
        use serde_yaml_ng::Value;
        let mut yaml: Value = serde_yaml_ng::from_slice(bytes).map_err(|e| e.to_string())?;
        if !yaml.is_mapping() {
            return Err("expected metadata mapping".into());
        }
        if !yaml["policy"].is_mapping() {
            yaml["policy"] = Value::Mapping(Default::default());
        }
        yaml["policy"]["allow_implicit_invocation"] = Value::Bool(false);
        return serde_yaml_ng::to_string(&yaml)
            .map(String::into_bytes)
            .map_err(|e| e.to_string());
    }
    if ![".md", ".mdx", ".markdown"].iter().any(|ext| {
        path.as_os_str()
            .as_encoded_bytes()
            .ends_with(ext.as_bytes())
    }) {
        return Ok(bytes.to_vec());
    }
    let text = markdown(
        std::str::from_utf8(bytes).map_err(|e| e.to_string())?,
        Some(host),
    )?;
    if host == Host::Claude && path == Path::new("SKILL.md") {
        let (header, rest) = text
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---"))
            .ok_or("missing frontmatter")?;
        let meta: String = header
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("disable-model-invocation:"))
            .collect();
        return Ok(format!("---\n{meta}\ndisable-model-invocation: true\n---{rest}").into_bytes());
    }
    Ok(text.into_bytes())
}

fn render(raw: &Tree, host: Host, name: &str) -> Result<Tree, String> {
    let mut files = Tree::new();
    for (path, bytes) in raw {
        if (host != Host::Codex && path.as_os_str().as_encoded_bytes().starts_with(b"agents/"))
            || (host != Host::Claude && path == Path::new("claude-settings.json"))
            || path == Path::new("references/enforcers.md")
        {
            continue;
        }
        files.insert(
            path.clone(),
            render_file(path, bytes, host)
                .map_err(|e| format!("{name}/{}: {e}", path.display()))?,
        );
    }
    files.insert(
        MARKER.into(),
        format!("{}/{name}\n", host.as_str()).into_bytes(),
    );
    Ok(files)
}

// Walk from a trusted root so a symlink in any source component is rejected.
// macOS exposes /var and /tmp through root-owned aliases.
fn open_tree(path: &Path) -> io::Result<std::os::fd::OwnedFd> {
    let mut base = Path::new("/");
    if cfg!(target_os = "macos") {
        for alias in [Path::new("/var"), Path::new("/tmp")] {
            if path.starts_with(alias) && path != alias {
                base = alias;
            }
        }
    }
    let parts = path
        .strip_prefix(base)
        .map_err(io::Error::other)?
        .iter()
        .map(|s| {
            s.to_str()
                .ok_or_else(|| io::Error::other("non-UTF8 skill path"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    open_subdir_nofollow(base, &parts).map_err(io::Error::other)
}

// Reject undecodable entries too, including symlinks hidden behind invalid UTF-8.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut entries = fs::read_dir(dir)?
        .map(|e| {
            e?.file_name()
                .into_string()
                .map_err(|_| io::Error::other("non-UTF8 skill path"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn read_tree(root: &Path) -> io::Result<Tree> {
    let mut files = Tree::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        let dir = root.join(&rel);
        let fd = open_tree(&dir)?;
        for name in names(&dir)? {
            let path = dir.join(&name);
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                dirs.push(rel.join(name));
            } else if meta.is_file() {
                let bytes = read_regular_file_at_nofollow(&fd, &name, &path, 4 * 1024 * 1024)
                    .map_err(io::Error::other)?;
                files.insert(rel.join(name), bytes);
            } else {
                return Err(io::Error::other(format!(
                    "unsafe skill entry {}",
                    path.display()
                )));
            }
        }
    }
    Ok(files)
}

fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn trusted_parent(path: &Path) -> Result<(), PathBuf> {
    match open_trusted_dir_chain(path, Some(current_euid())) {
        Ok(_) => Ok(()),
        Err(IpcError::IoPath { source, .. }) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(IpcError::UnsafePath { path, .. }) => Err(path),
        Err(_) => Err(path.to_owned()),
    }
}

fn publish(
    dest: &Path,
    old: Option<&Metadata>,
    prepare: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let (parent, name) = parent_and_name(dest)?;
    let parent_fd = match open_trusted_dir_chain(parent, Some(current_euid())) {
        Err(IpcError::IoPath { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            ensure_trusted_runtime_dir(parent, 0o700, None)
        }
        result => result,
    }
    .map_err(io::Error::other)?;
    let stage = tempfile::Builder::new()
        .prefix(".tmp-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let next = stage.path().join("next");
    let stage_fd =
        open_trusted_dir_chain(stage.path(), Some(current_euid())).map_err(io::Error::other)?;
    prepare(&next)?;
    let identity = |m: &Metadata| (m.dev(), m.ino());
    if metadata(dest)?.as_ref().map(identity) != old.map(identity) {
        return Err(io::Error::other(
            "skill destination changed during installation",
        ));
    }
    let mode = if old.is_some() {
        RenameMode::Exchange
    } else {
        RenameMode::Exclusive
    };
    let rename = || {
        rename_at(
            stage_fd.as_fd(),
            OsStr::new("next"),
            parent_fd.as_fd(),
            name,
            mode,
        )
    };
    rename()?;
    if let Some(expected) = old {
        match fs::symlink_metadata(&next) {
            Ok(meta) if identity(&meta) == identity(expected) => (),
            _ => {
                let saved = stage.keep();
                rename().map_err(|e| {
                    io::Error::other(format!(
                        "changed destination retained in {}: {e}",
                        saved.display()
                    ))
                })?;
                fs::remove_dir_all(saved)?;
                return Err(io::Error::other(
                    "skill destination changed during exchange",
                ));
            }
        }
    }
    Ok(())
}

fn parent_and_name(path: &Path) -> io::Result<(&Path, &OsStr)> {
    path.parent().zip(path.file_name()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid skill path {}", path.display()),
        )
    })
}

enum Link {
    Current,
    Previous(PathBuf),
    Install,
}

fn classify_link(
    path: &Path,
    target: &Path,
    raw: &Path,
    link: Option<&Metadata>,
) -> io::Result<Option<Link>> {
    let Some(meta) = link else {
        return Ok(Some(Link::Install));
    };
    if !meta.is_symlink() {
        return Ok(None);
    }
    let to = fs::read_link(path)?;
    if to == target {
        return Ok(Some(Link::Current));
    }
    if to.starts_with(target)
        && !to
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Ok(Some(Link::Previous(to)));
    }
    let (_, name) = parent_and_name(path)?;
    let legacy = (to == raw && raw.parent().is_some_and(|parent| parent.ends_with(SHARE)))
        || ["/opt/homebrew", "/usr/local"]
            .iter()
            .any(|prefix| to == Path::new(prefix).join(SHARE).join(name));
    Ok(legacy.then_some(Link::Install))
}

fn refused(path: &Path) -> Outcome {
    Outcome::Refused {
        fix: format!(
            "operator-owned: move {} aside, then re-run foreman skills install",
            path.display()
        ),
    }
}

fn reconcile(
    path: &Path,
    target: &Path,
    raw: &Path,
    files: &Tree,
    mode: Mode,
) -> io::Result<Outcome> {
    for dest in [path, target] {
        let (parent, _) = parent_and_name(dest)?;
        if let Err(unsafe_path) = trusted_parent(parent) {
            return Ok(refused(&unsafe_path));
        }
    }
    let link = metadata(path)?;
    let Some(link_state) = classify_link(path, target, raw, link.as_ref())? else {
        return Ok(refused(path));
    };
    let cache = metadata(target)?;
    let fresh = if let Some(meta) = &cache {
        if !meta.is_dir() || meta.uid() != current_euid() {
            return Ok(refused(target));
        }
        let Ok(current) = read_tree(target) else {
            return Ok(refused(target));
        };
        if current.get(Path::new(MARKER)) != files.get(Path::new(MARKER)) {
            return Ok(refused(target));
        }
        if let Link::Previous(previous) = &link_state
            && (!current.contains_key(Path::new("SKILL.md"))
                || !previous
                    .strip_prefix(target)
                    .is_ok_and(|rel| current.contains_key(&rel.join("SKILL.md"))))
        {
            return Ok(refused(path));
        }
        current == *files
    } else if matches!(link_state, Link::Previous(_)) {
        return Ok(refused(path));
    } else {
        false
    };
    if fresh && matches!(link_state, Link::Current) {
        return Ok(Outcome::Done);
    }
    if mode != Mode::Apply {
        return Ok(Outcome::Pending);
    }
    let relink = || publish(path, link.as_ref(), |stage| symlink(target, stage));
    if matches!(link_state, Link::Previous(_)) {
        relink()?;
    }
    if !fresh {
        publish(target, cache.as_ref(), |stage| {
            fs::create_dir(stage)?;
            for (file, bytes) in files {
                let out = stage.join(file);
                fs::create_dir_all(parent_and_name(&out)?.0)?;
                fs::write(out, bytes)?;
            }
            Ok(())
        })?;
    }
    if matches!(link_state, Link::Install) {
        relink()?;
    }
    Ok(Outcome::Applied)
}

fn install(
    selection: Selection,
    mode: Mode,
    home: Option<&Path>,
    xdg: Option<&Path>,
) -> Result<Report, CliError> {
    let home = home.ok_or_else(|| CliError::runtime("HOME is required"))?;
    crate::upgrade::validate_absolute_path("HOME", home)?;
    let state = resolve_foreman_state_dir_from(xdg.map(Path::as_os_str), Some(home.as_os_str()))
        .ok_or_else(|| CliError::runtime("cannot resolve the Foreman state directory"))?;
    crate::upgrade::validate_absolute_path("state", &state)?;
    let source = if let Some(path) = selection.source {
        crate::upgrade::validate_absolute_path("--source", &path)?
    } else {
        let exe = env::current_exe().map_err(|e| CliError::runtime(e.to_string()))?;
        [
            exe.parent().and_then(Path::parent),
            Some(Path::new("/opt/homebrew")),
            Some(Path::new("/usr/local")),
        ]
        .into_iter()
        .flatten()
        .map(|p| p.join(SHARE))
        .find(|p| !matches!(metadata(p), Ok(None)))
        .ok_or_else(|| CliError::runtime("missing share/foreman/skills, pass --source <DIR>"))?
    };
    open_tree(&source).map_err(|e| CliError::runtime(format!("{}: {e}", source.display())))?;
    let names = names(&source).map_err(|e| CliError::runtime(e.to_string()))?;
    if names.is_empty() {
        return Err(CliError::runtime("empty skill source"));
    }
    let mut plans = Vec::new();
    for name in names {
        if !crate::local_inspect::is_valid_skill_name(&name) {
            return Err(CliError::runtime(format!("invalid skill name {name:?}")));
        }
        let raw = source.join(&name);
        let tree =
            read_tree(&raw).map_err(|e| CliError::runtime(format!("{}: {e}", raw.display())))?;
        if !tree.contains_key(Path::new("SKILL.md")) || tree.contains_key(Path::new(MARKER)) {
            return Err(CliError::runtime(format!(
                "{name}: missing SKILL.md or already rendered"
            )));
        }
        for &host in Host::ALL {
            if selection.host.is_empty() || selection.host.contains(&host) {
                plans.push((
                    host,
                    name.clone(),
                    render(&tree, host, &name).map_err(CliError::runtime)?,
                ));
            }
        }
    }
    let mut skills = Vec::new();
    for (host, skill, files) in plans {
        let path = home.join(host_dir(host)).join(&skill);
        let target = state
            .join("rendered-skills")
            .join(host.as_str())
            .join(&skill);
        let outcome = reconcile(&path, &target, &source.join(&skill), &files, mode)
            .map_err(|e| CliError::runtime(format!("{}: {e}", path.display())))?;
        skills.push(Skill {
            host,
            skill,
            path,
            target,
            outcome,
        });
    }
    Ok(Report {
        contract: CONTRACT_VERSION,
        dry_run: mode != Mode::Apply,
        source,
        skills,
    })
}

pub(crate) fn refresh_from(
    source: &Path,
    home: Option<&Path>,
    xdg: Option<&Path>,
) -> Result<Vec<String>, CliError> {
    let report = install(
        Selection {
            source: Some(source.to_owned()),
            host: vec![],
        },
        Mode::Apply,
        home,
        xdg,
    )?;
    Ok(report.fixes().map(str::to_owned).collect())
}

pub(crate) fn run(json: bool, action: SkillsAction) -> Result<i32, CliError> {
    let (selection, mode) = match action {
        SkillsAction::Install {
            selection,
            dry_run: true,
        } => (selection, Mode::Preview),
        SkillsAction::Install {
            selection,
            dry_run: false,
        } => (selection, Mode::Apply),
        SkillsAction::Status(selection) => (selection, Mode::Status),
    };
    let report = install(
        selection,
        mode,
        env::var_os("HOME").as_deref().map(Path::new),
        env::var_os("XDG_STATE_HOME").as_deref().map(Path::new),
    )?;
    emit_result(json, &report, || {
        for row in &report.skills {
            let status = match &row.outcome {
                Outcome::Applied => "applied",
                Outcome::Done => "done",
                Outcome::Pending => "pending",
                Outcome::Refused { fix } => &format!("refused ({fix})"),
            };
            write_stdout_line(&format!(
                "{} {}: {status}",
                row.host.as_str(),
                row.path.display()
            ))?;
        }
        Ok(())
    })?;
    Ok(
        if report.fixes().next().is_some()
            || (mode == Mode::Status
                && report
                    .skills
                    .iter()
                    .any(|s| matches!(s.outcome, Outcome::Pending)))
        {
            EXIT_FINDINGS
        } else {
            EXIT_OK
        },
    )
}
