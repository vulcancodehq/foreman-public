use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::config::replace_regular_file_at;
use foreman_ipc::{current_euid, open_trusted_dir_chain};
use foreman_protocol::{EXIT_FINDINGS, EXIT_USAGE_OR_ERROR};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fchmod, fstat, fstatat, mkdirat};
use serde_json::json;

use crate::posix::quote_posix_arg;
use crate::upgrade::validate_absolute_path;

pub(crate) const COMMAND: &str = "__foreman-lane-gh-wrapper";
const GH: &str = "gh";
const WRAPPER_MODE: u32 = 0o700;

#[derive(Debug, clap::Args)]
pub(crate) struct LaneGhWrapperArgs {
    #[arg(long)]
    check: bool,
    #[arg(long)]
    foreman_bin: PathBuf,
}

pub(crate) fn run(json_mode: bool, args: LaneGhWrapperArgs) -> Result<i32, CliError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| CliError::usage("HOME must name an absolute directory"))?;
    let result = manage(&home, &args.foreman_bin, args.check)?;
    emit_json_or(json_mode, &json!({"status": result}), || result.to_owned())
}

#[derive(Clone, Copy)]
enum Wrapper {
    Missing,
    Drifted(&'static str),
    Current,
}

impl Wrapper {
    fn finding(self) -> Option<&'static str> {
        match self {
            Self::Missing => Some("~/.local/bin/gh is missing"),
            Self::Drifted(reason) => Some(reason),
            Self::Current => None,
        }
    }
}

fn manage(home: &Path, foreman_bin: &Path, check: bool) -> Result<&'static str, CliError> {
    let foreman_bin = validate_absolute_path("--foreman-bin", foreman_bin)?;
    let foreman_bin = foreman_bin
        .to_str()
        .ok_or_else(|| CliError::usage("--foreman-bin must be valid UTF-8"))?;
    let script = format!(
        "#!/bin/sh\nexec {} relay-gh \"$@\"\n",
        quote_posix_arg(foreman_bin)
    );
    validate_absolute_path("HOME", home)?;
    if home
        .as_os_str()
        .as_encoded_bytes()
        .split(|b| *b == b'/')
        .any(|part| part == b".")
    {
        return Err(CliError::usage("HOME must not contain '.' path components"));
    }
    let home = open_trusted_dir_chain(home, Some(current_euid()))
        .map_err(|err| CliError::runtime(format!("cannot open lane HOME: {err}")))?;
    let local = open_child_dir(&home, ".local", !check)
        .map_err(|err| file_error("~/.local", err, check))?;
    let bin = open_child_dir(&local, "bin", !check)
        .map_err(|err| file_error("~/.local/bin", err, check))?;
    let wrapper = inspect_wrapper(&bin, script.as_bytes())
        .map_err(|err| file_error("~/.local/bin/gh", err, check))?;
    if check {
        if let Some(reason) = wrapper.finding() {
            return Err(CliError::runtime_coded(reason, None, EXIT_FINDINGS));
        }
        return Ok("current");
    }
    if wrapper.finding().is_some() {
        replace_regular_file_at(&bin, OsStr::new(GH), script.as_bytes(), WRAPPER_MODE)
            .map_err(|err| file_error("~/.local/bin/gh", err, false))?;
    }
    Ok(match wrapper {
        Wrapper::Missing => "installed",
        Wrapper::Drifted(_) => "refreshed",
        Wrapper::Current => "already current",
    })
}

fn file_error(path: &str, err: io::Error, check: bool) -> CliError {
    let code = if check
        && matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData
        ) {
        EXIT_FINDINGS
    } else {
        EXIT_USAGE_OR_ERROR
    };
    CliError::runtime_coded(format!("{path}: {err}"), None, code)
}

fn open_child_dir(parent: &OwnedFd, name: &str, create: bool) -> io::Result<OwnedFd> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let open = || openat(parent, name, flags, Mode::empty());
    let (fd, created) = match open() {
        Err(Errno::ENOENT) if create => {
            let created = match mkdirat(parent, name, Mode::S_IRWXU) {
                Ok(()) => true,
                Err(Errno::EEXIST) => false,
                Err(err) => return Err(err.into()),
            };
            (open(), created)
        }
        result => (result, false),
    };
    let fd = fd.map_err(|err| match err {
        Errno::ELOOP | Errno::ENOTDIR | Errno::EMLINK => io::Error::new(
            io::ErrorKind::InvalidData,
            "must be a directory without symlinks",
        ),
        _ => err.into(),
    })?;
    let stat = fstat(&fd)?;
    if (stat.st_uid != 0 && stat.st_uid != current_euid()) || stat.st_mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "must be owned by the lane user or root, with group and world write bits cleared",
        ));
    }
    if created && stat.st_mode & 0o7777 != 0o700 {
        fchmod(&fd, Mode::S_IRWXU)?;
    }
    Ok(fd)
}

fn open_regular_at(dir: &OwnedFd, name: &str) -> io::Result<Option<(File, Metadata)>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "must be a regular file without symlinks",
        )
    };
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) => return Ok(None),
        Err(Errno::ELOOP | Errno::EMLINK | Errno::ENXIO) => return Err(invalid()),
        Err(err) => return Err(err.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    Ok(Some((file, metadata)))
}

fn inspect_wrapper(dir: &OwnedFd, expected: &[u8]) -> io::Result<Wrapper> {
    let wrong_mode = Wrapper::Drifted("~/.local/bin/gh must have mode 0700");
    let (file, metadata) = match open_regular_at(dir, GH) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(Wrapper::Missing),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && fstatat(dir, GH, AtFlags::AT_SYMLINK_NOFOLLOW).is_ok_and(|st| {
                    st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_mode & 0o7777 != 0o700
                }) =>
        {
            return Ok(wrong_mode);
        }
        Err(err) => return Err(err),
    };
    if metadata.mode() & 0o7777 != WRAPPER_MODE {
        return Ok(wrong_mode);
    }
    let mut actual = Vec::with_capacity(expected.len() + 1);
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    Ok(if actual == expected {
        Wrapper::Current
    } else {
        Wrapper::Drifted("~/.local/bin/gh has unexpected content")
    })
}

#[cfg(test)]
#[path = "../tests/integration/lane_gh_wrapper.rs"]
mod tests;
