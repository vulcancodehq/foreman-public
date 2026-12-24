use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::{current_euid, open_trusted_dir_chain};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, readlinkat};
use nix::sys::stat::{Mode, fchmod, fstatat, mkdirat};

pub(crate) const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

pub(super) struct InstallDir {
    pub(super) path: PathBuf,
    pub(super) file: File,
    owner: u32,
}

impl InstallDir {
    pub(super) fn open_trusted(path: &Path, owner: u32) -> Result<Self, String> {
        validate_directory_path(path)?;
        let fd = open_trusted_dir_chain(path, Some(owner)).map_err(|err| err.to_string())?;
        Ok(Self {
            path: path.to_owned(),
            file: File::from(fd),
            owner,
        })
    }

    pub(super) fn create_prefix(path: &Path, owner: u32) -> Result<Self, String> {
        validate_directory_path(path)?;
        Self::walk_prefix(path, owner, |dir, name| make_child(dir, name, 0o755))
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    pub(super) fn open_prefix(path: &Path, owner: u32) -> Result<Option<Self>, String> {
        validate_directory_path(path)?;
        match Self::walk_prefix(path, owner, |_, _| Err(Errno::ENOENT.into())) {
            Ok(dir) => Ok(Some(dir)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("{}: {err}", path.display())),
        }
    }

    fn walk_prefix(
        path: &Path,
        owner: u32,
        missing: impl Fn(&File, &OsStr) -> io::Result<File>,
    ) -> io::Result<Self> {
        let root = File::from(open(Path::new("/"), DIR_FLAGS, Mode::empty())?);
        let mut here = PathBuf::from("/");
        verify_prefix_dir(&root, owner, true, &here)?;
        let mut dir = root.try_clone()?;
        let mut parts = path.components().skip(1).peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            here.push(name);
            let next = match open_child(&dir, name) {
                Ok(next) => next,
                Err(Errno::ENOENT) => missing(&dir, name)?,
                Err(Errno::ENOTDIR | Errno::ELOOP) => {
                    system_alias(&root, &dir, &here, name, owner)?
                }
                Err(other) => return Err(other.into()),
            };
            verify_prefix_dir(&next, owner, parts.peek().is_some(), &here)?;
            dir = next;
        }
        Ok(Self {
            path: path.to_owned(),
            file: dir,
            owner,
        })
    }

    pub(super) fn create_child(&self, name: &str) -> Result<Self, String> {
        let path = self.path.join(name);
        let create = || -> io::Result<File> {
            let file = match open_child(&self.file, OsStr::new(name)) {
                Ok(file) => file,
                Err(Errno::ENOENT) => make_child(&self.file, OsStr::new(name), 0o755)?,
                Err(err) => return Err(err.into()),
            };
            verify_prefix_dir(&file, self.owner, false, &path)?;
            Ok(file)
        };
        let file = create().map_err(|err| format!("{}: {err}", path.display()))?;
        Ok(Self {
            path,
            file,
            owner: self.owner,
        })
    }
}

fn validate_directory_path(path: &Path) -> Result<(), String> {
    if path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::Prefix(_)))
    {
        Ok(())
    } else {
        Err(format!(
            "{} must be an absolute installation directory without traversal",
            path.display()
        ))
    }
}

fn verify_prefix_dir(file: &File, owner: u32, ancestor: bool, path: &Path) -> io::Result<()> {
    let meta = file.metadata()?;
    let uid = meta.uid();
    let mode = meta.mode();
    let sticky_ancestor = ancestor && uid == 0 && mode & 0o1000 != 0;
    if (uid == 0 || uid == owner) && (mode & 0o002 == 0 || sticky_ancestor) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "untrusted installation directory {} (uid {uid}, mode {:04o})",
            path.display(),
            mode & 0o7777
        )))
    }
}

pub(crate) fn open_child(dir: &File, name: &OsStr) -> nix::Result<File> {
    openat(dir, name, DIR_FLAGS, Mode::empty()).map(File::from)
}

pub(super) fn make_child(dir: &File, name: &OsStr, mode: libc::mode_t) -> io::Result<File> {
    let created = match mkdirat(dir, name, Mode::from_bits_truncate(mode)) {
        Ok(()) => true,
        Err(Errno::EEXIST) => false,
        Err(err) => return Err(err.into()),
    };
    let next = open_child(dir, name)?;
    if created {
        if next.metadata()?.uid() != current_euid() {
            return Err(io::Error::other("new directory has an unexpected owner"));
        }
        fchmod(&next, Mode::from_bits_truncate(mode))?;
    }
    Ok(next)
}

/// Opens what a link of the operating system itself, such as `/tmp` on macOS, points to.
pub(crate) fn system_alias(
    root: &File,
    dir: &File,
    path: &Path,
    name: &OsStr,
    owner: u32,
) -> io::Result<File> {
    let invalid = || {
        io::Error::other(format!(
            "refusing a symlink or non-directory at {}",
            path.display()
        ))
    };
    let meta = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if meta.st_uid != 0 || meta.st_mode & libc::S_IFMT != libc::S_IFLNK {
        return Err(invalid());
    }
    let target = readlinkat(dir, name)?;
    if cfg!(target_os = "macos") && matches!(path.to_str(), Some("/tmp" | "/var" | "/etc")) {
        let relative = Path::new("private").join(name);
        if target != relative.as_os_str() && target != Path::new("/").join(relative).as_os_str() {
            return Err(invalid());
        }
        let private = open_child(root, OsStr::new("private"))?;
        verify_prefix_dir(&private, owner, true, Path::new("/private"))?;
        return Ok(open_child(&private, name)?);
    }
    if cfg!(target_os = "linux")
        && path == Path::new("/var/run")
        && (target == "/run" || target == "../run")
    {
        return Ok(open_child(root, OsStr::new("run"))?);
    }
    Err(invalid())
}
