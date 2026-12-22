mod dirs;
mod source;
mod transaction;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::{Parser, Subcommand};
use foreman_ipc::cli::{CliError, emit_cli_error};
use foreman_ipc::{current_euid, open_dir_nofollow, open_subdir_nofollow, open_trusted_dir_chain};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, RUN_DIR};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, openat};
use nix::sys::stat::{Mode, fchmod, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, fchown};
use tempfile::{NamedTempFile, TempDir};

use crate::atomic_rename::{RenameMode, rename_at};

use super::ops::interactive_stdout;
use super::rundir::{PRIVATE_RUN_DIR, child_name};
use super::validate_absolute_path;
use dirs::{DIR_FLAGS, InstallDir};
pub(super) use source::{SharedAssets, SourceDir};
pub(super) use transaction::InstallTransaction;

pub(crate) const ELEVATED_COMMAND: &str = "__foreman-install-release";

#[derive(Parser)]
#[command(name = ELEVATED_COMMAND, hide = true, disable_help_flag = true)]
struct ElevatedArgs {
    #[command(subcommand)]
    operation: ElevatedOperation,
}

#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub(super) enum ElevatedOperation {
    Native {
        bundle: PathBuf,
        prefix: PathBuf,
    },
    EnsureRundir {
        #[arg(long)]
        run_dir: PathBuf,
        #[arg(long)]
        lane_dir: PathBuf,
        #[arg(long)]
        uid: u32,
        #[arg(long)]
        gid: u32,
    },
}

impl ElevatedOperation {
    fn install(self) -> Result<(), String> {
        match self {
            Self::Native { bundle, prefix } => install_native_writable(&bundle, &prefix),
            Self::EnsureRundir {
                run_dir,
                lane_dir,
                uid,
                gid,
            } => {
                let child = validate_rundir(&run_dir, &lane_dir, uid, gid)?;
                ensure_rundir_at(Path::new(PRIVATE_RUN_DIR), child, uid, gid)
            }
        }
    }

    pub(super) fn args(&self) -> Vec<OsString> {
        match self {
            Self::Native { bundle, prefix } => vec![
                "native".into(),
                bundle.as_os_str().to_owned(),
                prefix.as_os_str().to_owned(),
            ],
            Self::EnsureRundir {
                run_dir,
                lane_dir,
                uid,
                gid,
            } => vec![
                "ensure-rundir".into(),
                "--run-dir".into(),
                run_dir.as_os_str().to_owned(),
                "--lane-dir".into(),
                lane_dir.as_os_str().to_owned(),
                "--uid".into(),
                uid.to_string().into(),
                "--gid".into(),
                gid.to_string().into(),
            ],
        }
    }
}

pub(super) fn parse_elevated(
    args: impl IntoIterator<Item = OsString>,
) -> Result<ElevatedOperation, clap::Error> {
    ElevatedArgs::try_parse_from(std::iter::once(OsString::from(ELEVATED_COMMAND)).chain(args))
        .map(|parsed| parsed.operation)
}

pub(crate) fn run_elevated(args: impl Iterator<Item = OsString>) -> i32 {
    if current_euid() != 0 {
        return emit_cli_error(
            "foreman",
            &CliError::usage("the release installer must run as root"),
            false,
        );
    }
    let operation = match parse_elevated(args) {
        Ok(operation) => operation,
        Err(err) => {
            let _ = err.print();
            return EXIT_USAGE_OR_ERROR;
        }
    };
    match operation.install() {
        Ok(()) => EXIT_OK,
        Err(err) => emit_cli_error("foreman", &CliError::runtime(err), false),
    }
}

pub(super) fn elevated_install(
    operation: ElevatedOperation,
    verified_bundle: &Path,
    json: bool,
) -> Result<(), String> {
    if current_euid() == 0 {
        return operation.install();
    }
    let current_exe = std::env::current_exe().and_then(|path| path.canonicalize());
    let exe = resolve_elevated_installer(current_exe, verified_bundle)?;
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let status = Command::new("/usr/bin/sudo")
        .arg("--")
        .arg(exe)
        .arg(ELEVATED_COMMAND)
        .args(operation.args())
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdout(interactive_stdout(json))
        .status()
        .map_err(|e| format!("failed to execute sudo install: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("sudo install failed with exit status {status}"))
    }
}

pub(super) fn resolve_elevated_installer(
    current_exe: io::Result<PathBuf>,
    verified_bundle: &Path,
) -> Result<PathBuf, String> {
    let running = current_exe
        .map_err(|err| format!("cannot locate the running foreman: {err}"))
        .and_then(|path| {
            validate_elevated_installer(&path)?;
            Ok(path)
        });
    running.or_else(|running_error| {
        let staged = verified_bundle.join("bin/foreman");
        validate_elevated_installer(&staged).map_err(|staged_error| {
            format!(
                "Cannot use the running installer ({running_error}) or the staged installer \
                 ({staged_error}). Run `sudo foreman upgrade` from a trusted Foreman installation."
            )
        })?;
        Ok(staged)
    })
}

pub(super) fn validate_elevated_installer(exe: &Path) -> Result<(), String> {
    let uid = current_euid();
    let (parent, name) = parent_name(exe).map_err(|e| e.to_string())?;
    let dir = InstallDir::open_trusted(parent, uid)?;
    let meta = fstatat(&dir.file, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|err| format!("cannot inspect installer {}: {err}", exe.display()))?;
    if meta.st_mode & libc::S_IFMT != libc::S_IFREG
        || meta.st_mode & 0o022 != 0
        || ![0, uid].contains(&meta.st_uid)
    {
        return Err(format!(
            "refusing to run untrusted installer {} as root",
            exe.display()
        ));
    }
    Ok(())
}

pub(super) fn install_native_writable(bundle: &Path, prefix: &Path) -> Result<(), String> {
    validate_install_path("staged bundle", bundle)?;
    validate_install_path("--prefix", prefix)?;
    let bundle = SourceDir::open(bundle)?;
    bundle.validate()?;
    let mut transaction = InstallTransaction::default();
    transaction.stage_native(&bundle, prefix)?;
    transaction.publish()
}

pub(super) fn validate_rundir<'a>(
    run_dir: &Path,
    lane_dir: &'a Path,
    uid: u32,
    gid: u32,
) -> Result<&'a str, String> {
    let Some(run_dir @ (RUN_DIR | PRIVATE_RUN_DIR)) = run_dir.to_str() else {
        return Err(format!("--run-dir must be {RUN_DIR} or {PRIVATE_RUN_DIR}"));
    };
    if uid == 0 || uid == u32::MAX || gid == u32::MAX {
        return Err("--uid must be a non-root UID and --gid must be a valid GID".to_owned());
    }
    lane_dir
        .to_str()
        .and_then(|path| child_name(run_dir, path))
        .ok_or_else(|| {
            format!("--lane-dir must be a direct child with a safe name under {run_dir}")
        })
}

pub(super) fn ensure_rundir_at(
    run_dir: &Path,
    child: &str,
    uid: u32,
    gid: u32,
) -> Result<(), String> {
    let (parent, name) = parent_name(run_dir).map_err(|err| err.to_string())?;
    let parts: Vec<_> = parent
        .strip_prefix("/")
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| format!("invalid runtime directory {}", run_dir.display()))?
        .split('/')
        .collect();
    let parent = open_subdir_nofollow(Path::new("/"), &parts).map_err(|err| err.to_string())?;
    let run_fd = ensure_owned_directory(&parent, name, 0, 0)
        .map_err(|err| format!("{}: {err}", run_dir.display()))?;
    ensure_owned_directory(&run_fd, OsStr::new(child), uid, gid)
        .map_err(|err| format!("{}: {err}", run_dir.join(child).display()))?;
    Ok(())
}

fn ensure_owned_directory(
    parent: &OwnedFd,
    name: &OsStr,
    uid: u32,
    gid: u32,
) -> io::Result<OwnedFd> {
    let mode = Mode::from_bits_truncate(0o755);
    match mkdirat(parent, name, mode) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(err) => return Err(err.into()),
    }
    let fd = openat(parent, name, DIR_FLAGS, Mode::empty())?;
    let stat = fstat(&fd)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(io::Error::other("expected a directory"));
    }
    if current_euid() == 0 && (stat.st_uid != uid || stat.st_gid != gid) {
        fchown(&fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))?;
    }
    fchmod(&fd, mode)?;
    Ok(fd)
}

pub(super) fn open_asset(path: &Path) -> Result<Option<File>, String> {
    match source::open_regular(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot open {}: {err}", path.display())),
    }
}

pub(super) fn read_asset(path: &Path, mut file: File) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    Ok(bytes)
}

pub(super) fn stage_asset(stage: &Path, bytes: &[u8]) -> Result<NamedTempFile, String> {
    let write = || -> io::Result<NamedTempFile> {
        let mut file = tempfile::Builder::new()
            .prefix(".foreman-asset-")
            .tempfile_in(stage)?;
        file.write_all(bytes)?;
        Ok(file)
    };
    write().map_err(|err| format!("cannot stage asset under {}: {err}", stage.display()))
}

pub(super) enum SystemAsset {
    Existing(u32),
    CreateOrReplace(u32),
}

pub(super) fn replace_system_asset(
    staged: &Path,
    dest: &Path,
    owner: u32,
    asset: SystemAsset,
    invoke: impl Fn(&str, &[&OsStr]) -> Result<(), String>,
) -> Result<(), String> {
    let (source_dir, name) = parent_name(staged).map_err(|err| err.to_string())?;
    let (dest_dir, _) = parent_name(dest).map_err(|err| err.to_string())?;
    open_trusted_dir_chain(source_dir, Some(current_euid())).map_err(|err| err.to_string())?;
    open_trusted_dir_chain(dest_dir, Some(owner)).map_err(|err| err.to_string())?;
    let validate_destination = || match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(format!("{} must be a non-symlink file", dest.display())),
        Err(err)
            if err.kind() == io::ErrorKind::NotFound
                && matches!(asset, SystemAsset::CreateOrReplace(_)) =>
        {
            Ok(())
        }
        Err(err) => Err(format!("cannot inspect {}: {err}", dest.display())),
    };
    validate_destination()?;
    let temp = dest_dir.join(name);
    match fs::symlink_metadata(&temp) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(format!("cannot use temporary path {}", temp.display())),
    }
    let (SystemAsset::Existing(mode) | SystemAsset::CreateOrReplace(mode)) = asset;
    let mode = format!("{mode:04o}");
    let install = [
        OsStr::new("-o"),
        OsStr::new("0"),
        OsStr::new("-g"),
        OsStr::new("0"),
        OsStr::new("-m"),
        OsStr::new(&mode),
        OsStr::new("--"),
        staged.as_os_str(),
        temp.as_os_str(),
    ];
    let replace = invoke("/usr/bin/install", &install).and_then(|()| {
        validate_destination()?;
        invoke(
            "/bin/mv",
            &[
                OsStr::new("-f"),
                OsStr::new("--"),
                temp.as_os_str(),
                dest.as_os_str(),
            ],
        )
    });
    match replace {
        Ok(()) => Ok(()),
        Err(err)
            if fs::symlink_metadata(&temp).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            Err(err)
        }
        Err(err) => match invoke(
            "/bin/rm",
            &[OsStr::new("-f"), OsStr::new("--"), temp.as_os_str()],
        ) {
            Ok(()) => Err(err),
            Err(cleanup) => Err(format!(
                "{err}. Cannot remove {}: {cleanup}",
                temp.display()
            )),
        },
    }
}

pub(super) fn stage_in(dir: &Path) -> Result<TempDir, String> {
    let create = || -> io::Result<TempDir> {
        let stage = tempfile::Builder::new()
            .prefix(".foreman-upgrade-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(dir)?;
        File::from(open_dir_nofollow(stage.path()).map_err(io::Error::other)?)
            .set_permissions(Permissions::from_mode(0o700))?;
        Ok(stage)
    };
    create().map_err(|e| format!("failed to stage files under {}: {e}", dir.display()))
}

pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let source = SourceDir::open(src)?;
    let copy = || -> io::Result<()> {
        let (parent, name) = parent_name(dst)?;
        let target = File::from(open_dir_nofollow(parent).map_err(io::Error::other)?);
        source.copy_into(&target, name)
    };
    copy().map_err(|e| format!("failed copying {} to {}: {e}", src.display(), dst.display()))
}

pub(super) fn publish_staged(stage: &Path, dest: &Path) -> Result<(), String> {
    let mode = match fs::symlink_metadata(dest) {
        Ok(_) => RenameMode::Exchange,
        Err(err) if err.kind() == io::ErrorKind::NotFound => RenameMode::Exclusive,
        Err(err) => return Err(format!("unable to stat {}: {err}", dest.display())),
    };
    rename_entry(stage, dest, mode).map_err(|e| {
        format!(
            "failed moving staged {} into {}: {e}",
            stage.display(),
            dest.display()
        )
    })
}

pub(super) fn replace_installed(
    source: &Path,
    dest: &Path,
    mode: u32,
    owner: u32,
) -> Result<bool, String> {
    let file = source::open_regular(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let mut transaction = InstallTransaction::default();
    let staged = transaction.stage_installed(file, dest, mode, owner)?;
    transaction.publish()?;
    Ok(staged)
}

fn parent_name(path: &Path) -> io::Result<(&Path, &OsStr)> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| io::Error::other(format!("invalid installation path {}", path.display())))
}

fn rename_entry(source: &Path, dest: &Path, mode: RenameMode) -> io::Result<()> {
    let (from_dir, from_name) = parent_name(source)?;
    let (to_dir, to_name) = parent_name(dest)?;
    let from = open_dir_nofollow(from_dir).map_err(io::Error::other)?;
    let to = open_dir_nofollow(to_dir).map_err(io::Error::other)?;
    rename_at(from.as_fd(), from_name, to.as_fd(), to_name, mode)
}

pub(super) fn validate_install_path(flag: &str, path: &Path) -> Result<(), String> {
    validate_absolute_path(flag, path)
        .map(drop)
        .map_err(|error| match error {
            CliError::Usage(message) | CliError::Runtime { message, .. } => message,
            CliError::BrokenPipe => "broken pipe".to_owned(),
        })
}
