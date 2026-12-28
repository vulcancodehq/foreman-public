use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use foreman_git::path_guard::{
    make_dir_fd_writable, open_child_dir, open_partition, open_pinned_dir, read_dir_names_at,
    remove_entry_cstr_in_dir_fd, repair_dir,
};
use foreman_runtime::PrivilegeStrategy;
use nix::errno::Errno;
use nix::fcntl::{self, AtFlags};
use nix::sys::stat::{self, Mode};
use nix::unistd;
use serde::Serialize;

use crate::error::ForemandResult;

use super::checkout::{CheckoutRequest, RestrictedGitCheckout};
use super::lane_exec::{CredentialMode, read_model_env};
use super::paths::{
    account_relative, clean_abs_utf8, io_path, is_lane_tmp_name, is_lane_tmp_prefix, open_subpath,
    plain_lane_name, ws_err,
};
use super::prepare::{PrepareReply, prepare_batch, prepare_launch, prepare_resume, read_request};
use super::private_files::{read_lane_result, validate_safe_lane_filename, write_private_at};
use super::provisioner::{ResumeMode, provision_as_lane, resume_workspace};
use super::runner::{MAX_COMMAND_STDOUT_BYTES, read_bounded};
use super::staging::{
    PROVISION_STAGE_PREFIX, STAGE_DIR_NAME, lock_provision_stage, stage_directory, stage_snapshot,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
}

fn checked_entry_kind(parent: &OwnedFd, name: &OsStr) -> io::Result<Option<EntryKind>> {
    match stat::fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => Ok(Some(EntryKind::Directory)),
            libc::S_IFREG => Ok(Some(EntryKind::File)),
            _ => Err(io::Error::other("refusing symlink or special entry")),
        },
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn move_to_stage(src: &OwnedFd, name: &OsStr, dest: &OwnedFd, target: &OsStr) -> io::Result<()> {
    if checked_entry_kind(dest, target)?.is_some() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let st = stat::fstatat(src, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => {
            repair_dir(src, name)?;
        }
        libc::S_IFREG => {}
        _ => return Err(io::Error::other("refusing symlink or special workspace")),
    }
    // renameat never dereferences either leaf. Reject a concurrent substitution
    // before reporting success, and check again in the independent delete job.
    fcntl::renameat(src, name, dest, target)?;
    let moved = stat::fstatat(dest, target, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if (moved.st_dev, moved.st_ino) != (st.st_dev, st.st_ino) {
        return Err(io::Error::other("workspace changed during staging"));
    }
    Ok(())
}

pub(super) fn stage_sources(
    account: &OwnedFd,
    root: &Path,
    source: &Path,
    target: &str,
    matching: &[&str],
) -> ForemandResult<bool> {
    let account_sweep = source == root;
    let (parent, name) = if account_sweep {
        if !matching.first().is_some_and(|p| is_lane_tmp_prefix(p)) {
            return Err(ws_err("invalid lane tmpdir prefix"));
        }
        (None, None)
    } else {
        let rel = account_relative(root, source)?;
        let parts: Vec<_> = rel.iter().collect();
        let depth = if matching.is_empty() { 3 } else { 2 };
        match parts.as_slice() {
            [name] if matching.is_empty() && is_lane_tmp_name(name) => (None, Some(*name)),
            [owner, repo, ..]
                if parts.len() == depth
                    && !owner
                        .as_bytes()
                        .eq_ignore_ascii_case(STAGE_DIR_NAME.as_bytes()) =>
            {
                let dir =
                    match open_child_dir(account, owner).and_then(|fd| open_child_dir(fd, repo)) {
                        Err(Errno::ENOENT) => return Ok(false),
                        result => result.map_err(|e| io_path(source, e.into()))?,
                    };
                (Some(dir), parts.get(2).copied())
            }
            _ => return Err(ws_err("invalid workspace path")),
        }
    };
    let parent = parent.as_ref().unwrap_or(account);
    let target = OsStr::new(plain_lane_name(target)?);
    if let Some(name) = name {
        if checked_entry_kind(parent, name)?.is_none() {
            return Ok(false);
        }
        move_to_stage(parent, name, &stage_directory(account, true)?, target)?;
        return Ok(true);
    }
    let Some((prefix, keep)) = matching.split_first() else {
        return Err(ws_err("missing workspace or lane tmpdir prefix"));
    };
    let names = read_dir_names_at(parent, source)?;
    let mut selected = Vec::new();
    for name in &names {
        let n = OsStr::from_bytes(name.as_bytes());
        if !name.as_bytes().starts_with(prefix.as_bytes())
            || (account_sweep && !is_lane_tmp_name(n))
            || keep.iter().any(|k| n == OsStr::new(k))
        {
            continue;
        }
        if checked_entry_kind(parent, n)?.is_some() {
            selected.push(n);
        }
    }
    if selected.is_empty() {
        return Ok(false);
    }
    let stage = stage_directory(account, true)?;
    stat::mkdirat(&stage, target, Mode::S_IRWXU).map_err(io::Error::from)?;
    let container = repair_dir(&stage, target)?;
    for name in selected {
        move_to_stage(parent, name, &container, name)?;
    }
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum WorkspaceOpStatus {
    Done,
    Staged,
    Missing,
}

/// Private re-entry point of the installed binary, running as the lane account.
#[doc(hidden)]
pub fn run_workspace_op(args: &[String], input: impl Read) -> ForemandResult<bool> {
    match run_workspace_op_with_output(args, input, io::stdout().lock())? {
        WorkspaceOpStatus::Done => Ok(false),
        WorkspaceOpStatus::Staged => Ok(true),
        WorkspaceOpStatus::Missing => Err(ws_err("workspace no longer exists")),
    }
}

/// Runs one operation in the lane helper process.
#[doc(hidden)]
pub fn run_workspace_op_with_output(
    args: &[String],
    input: impl Read,
    mut output: impl Write,
) -> ForemandResult<WorkspaceOpStatus> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if args == ["exists"] {
        existing_paths(input, output)?;
        return Ok(WorkspaceOpStatus::Done);
    }
    let [op, dir, rest @ ..] = args.as_slice() else {
        return Err(ws_err("missing workspace arguments"));
    };
    let dir = Path::new(dir);
    clean_abs_utf8(dir)?;
    match (*op, rest) {
        ("private", [path, name, length, model_env @ ..]) => {
            let contents = read_exact_input(input, length)?;
            let model_env = match model_env {
                [] => None,
                [_] => return Err(ws_err("missing credential mode")),
                [home, mode, keys @ ..] => Some(ModelEnv {
                    home: Path::new(home),
                    mode: CredentialMode::parse(mode)?,
                    keys,
                }),
            };
            write_private(dir, Path::new(path), (name, &contents), model_env)?;
        }
        ("prepare-launch" | "prepare-resume" | "prepare-batch", []) => {
            return prepare_as_lane(op, dir, input, output);
        }
        ("writable", [path]) => {
            let path = Path::new(path);
            let fd = open_subpath(open_partition(dir)?, account_relative(dir, path)?)?;
            stat::fchmod(&fd, Mode::S_IRWXU).map_err(io::Error::from)?;
            make_dir_fd_writable(fd, path)?;
        }
        ("resume", [mode, path]) => {
            let ready = resume_workspace(dir, Path::new(path), ResumeMode::parse(mode)?)?;
            if !ready {
                return Ok(WorkspaceOpStatus::Missing);
            }
        }
        ("provision", [path, git @ ..]) => {
            provision_as_lane(dir, Path::new(path), checkout_args(git)?)?;
        }
        _ => {
            if reclaim_as_lane(op, dir, rest, &mut output)? {
                return Ok(WorkspaceOpStatus::Staged);
            }
        }
    }
    Ok(WorkspaceOpStatus::Done)
}

fn read_exact_input(input: impl Read, length: &str) -> ForemandResult<Vec<u8>> {
    let length = length
        .parse::<usize>()
        .map_err(|_| ws_err("invalid input length"))?;
    let contents = read_bounded(input, length)?;
    if contents.len() != length {
        return Err(ws_err("incomplete private file input"));
    }
    Ok(contents)
}

fn prepare_as_lane(
    op: &str,
    account: &Path,
    input: impl Read,
    output: impl Write,
) -> ForemandResult<WorkspaceOpStatus> {
    match op {
        "prepare-launch" => send_reply(prepare_launch(account, &read_request(input)?), output),
        "prepare-resume" => send_reply(prepare_resume(account, &read_request(input)?), output),
        _ => {
            let batch: Vec<_> = read_request(input)?;
            send_line(&prepare_batch(account, &batch), output)?;
            Ok(WorkspaceOpStatus::Done)
        }
    }
}

fn send_reply(reply: PrepareReply, output: impl Write) -> ForemandResult<WorkspaceOpStatus> {
    send_line(&reply, output)?;
    match reply {
        PrepareReply::Ready { .. } => Ok(WorkspaceOpStatus::Done),
        PrepareReply::Missing => Ok(WorkspaceOpStatus::Missing),
        PrepareReply::Failed(err) => Err(err.into_error()),
    }
}

fn send_line(value: &impl Serialize, mut output: impl Write) -> ForemandResult<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    output.write_all(&line)?;
    Ok(output.flush()?)
}

fn existing_paths(input: impl Read, mut output: impl Write) -> ForemandResult<()> {
    let bytes = read_bounded(input, MAX_COMMAND_STDOUT_BYTES)?;
    let paths = std::str::from_utf8(&bytes).map_err(|_| ws_err("invalid workspace path input"))?;
    for path in paths.split_terminator('\n') {
        let path = Path::new(path);
        if let Ok(path) = clean_abs_utf8(path)
            && fs::symlink_metadata(path).is_ok()
        {
            writeln!(output, "{path}")?;
        }
    }
    Ok(())
}

fn checkout_args<'a>(args: &'a [&str]) -> ForemandResult<Option<CheckoutRequest<'a>>> {
    let (deadline_ms, args) = if let Some((deadline, rest)) = args.split_first()
        && let Some(ms) = deadline.strip_prefix("--deadline-ms=")
    {
        let deadline = ms
            .parse()
            .map_err(|_| ws_err("invalid checkout deadline"))?;
        (Some(deadline), rest)
    } else {
        (None, args)
    };
    let (base, mirror, origin_url, base_sha, helper) = match args {
        [] if deadline_ms.is_none() => return Ok(None),
        [base, mirror, origin, sha, rest @ ..] if rest.len() <= 1 => {
            (base, mirror, origin, sha, rest.first().map(Path::new))
        }
        _ => return Err(ws_err("invalid checkout arguments")),
    };
    let (base_tree, mirror_path) = (Path::new(base), Path::new(mirror));
    clean_abs_utf8(base_tree)?;
    clean_abs_utf8(mirror_path)?;
    Ok(Some(CheckoutRequest {
        git: RestrictedGitCheckout {
            base_tree,
            mirror_path,
            origin_url,
            base_sha,
        },
        snapshot_digest: None,
        helper,
        deadline_ms,
    }))
}

#[derive(Clone, Copy)]
pub(super) struct ModelEnv<'a> {
    pub(super) home: &'a Path,
    pub(super) mode: CredentialMode,
    pub(super) keys: &'a [&'a str],
}

pub(super) fn write_private(
    dir: &Path,
    path: &Path,
    (filename, contents): (&str, &[u8]),
    model_env: Option<ModelEnv<'_>>,
) -> ForemandResult<()> {
    validate_safe_lane_filename(filename)?;
    if let Some(ModelEnv { home, mode, keys }) = model_env {
        clean_abs_utf8(home)?;
        read_model_env(home, unistd::geteuid().as_raw(), mode, keys)?;
    }
    let fd = open_subpath(open_partition(dir)?, account_relative(dir, path)?)?;
    checked_entry_kind(&fd, OsStr::new(filename))?;
    write_private_at(
        fd,
        path,
        filename,
        contents,
        &PrivilegeStrategy::CurrentUser,
    )?;
    Ok(())
}

fn reclaim_as_lane(
    op: &str,
    dir: &Path,
    rest: &[&str],
    mut output: impl Write,
) -> ForemandResult<bool> {
    let root = dir
        .parent()
        .ok_or_else(|| ws_err("invalid workspace root"))?;
    if op == "empty" {
        let account = open_pinned_dir(root)?;
        let fd = repair_dir(
            &account,
            dir.file_name().ok_or_else(|| ws_err("missing entry"))?,
        )?;
        for name in read_dir_names_at(&fd, dir)? {
            remove_entry_cstr_in_dir_fd(&fd, dir, &name)?;
        }
        return Ok(false);
    }
    if dir.file_name() != Some(OsStr::new(STAGE_DIR_NAME)) {
        return Err(ws_err("invalid stage directory"));
    }
    let account = open_partition(root)?;
    match (op, rest) {
        ("stage", [target, source, matching @ ..]) => {
            stage_sources(&account, root, Path::new(source), target, matching)
        }
        ("stage-read", [target, source, filename]) => {
            validate_safe_lane_filename(filename)?;
            if !stage_sources(&account, root, Path::new(source), target, &[])? {
                return Ok(false);
            }
            let staged = stage_directory(&account, false).and_then(|stage| {
                open_child_dir(stage, OsStr::new(target)).map_err(io::Error::from)
            });
            serde_json::to_writer(&mut output, &read_lane_result(staged, filename))?;
            writeln!(output)?;
            Ok(true)
        }
        ("delete", _) | ("sweep", [] | [_]) => {
            let stage = match stage_directory(&account, false) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                result => result?,
            };
            let names = if op == "sweep" {
                let mut names = stage_snapshot(&stage, dir)?;
                if let [prefix] = rest {
                    let prefix = plain_lane_name(prefix)?.as_bytes();
                    names.retain(|name| !name.as_bytes().starts_with(prefix));
                }
                names
            } else {
                rest.iter()
                    .map(|n| {
                        CString::new(plain_lane_name(n)?).map_err(|_| ws_err("invalid stage entry"))
                    })
                    .collect::<ForemandResult<Vec<_>>>()?
            };
            let mut failures = 0;
            let mut last_error = None;
            for name in names {
                if let Err(err) = remove_staged_entry(&stage, dir, &name) {
                    failures += 1;
                    last_error = Some(err);
                }
            }
            if let Some(err) = last_error {
                return Err(ws_err(format!(
                    "{failures} stage entries failed to remove, last error: {err}"
                )));
            }
            Ok(false)
        }
        _ => Err(ws_err("unknown workspace operation")),
    }
}

fn remove_staged_entry(stage: &OwnedFd, dir: &Path, name: &CStr) -> ForemandResult<()> {
    let entry = OsStr::from_bytes(name.to_bytes());
    let Some(kind) = checked_entry_kind(stage, entry)? else {
        return Ok(());
    };
    let _lease = if kind == EntryKind::Directory
        && name
            .to_bytes()
            .starts_with(PROVISION_STAGE_PREFIX.as_bytes())
    {
        match lock_provision_stage(stage, name) {
            Ok(Some(lease)) => Some(lease),
            Ok(None) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(io_path(&dir.join(entry), err)),
        }
    } else {
        None
    };
    Ok(remove_entry_cstr_in_dir_fd(stage, dir, name)?)
}
