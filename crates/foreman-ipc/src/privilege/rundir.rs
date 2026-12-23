//! Boot-time socket and log directories shared by the root rundir helper, `foreman upgrade`
//! and `foreman doctor`.

mod flat_sockets;

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use foreman_protocol::{RUN_DIR, SIDECAR_DIRS};
use nix::errno::Errno;
use nix::fcntl::openat;
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, mkdirat};
use nix::unistd::{Gid, Uid, User, fchown};

use super::acl::ExpectedAcl;
use super::fs_trust::{DIR_FLAGS, open_trusted_parent, permissions, refuse_write_acl, st_mode};
use super::{TargetUser, io_path, unsafe_path};
use crate::daemon::DEFAULT_LOG_DIR;
use crate::error::IpcError;

/// Canonical macOS path of [`RUN_DIR`].
pub const PRIVATE_RUN_DIR: &str = "/private/var/run/foreman";
/// Canonical macOS path of [`DEFAULT_LOG_DIR`].
pub const PRIVATE_LOG_DIR: &str = "/private/var/log/foreman";
const PUBLIC_MODE: u32 = 0o755;
const PRIVATE_MODE: u32 = 0o700;
const NAME_MAX: usize = 255;
const USAGE: &str = "expected --run-dir PATH --log-dir PATH [--lane-dir PATH] --uid UID --gid GID";

pub use flat_sockets::FlatSocketRequest;

/// Operations that the root helper accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperRequest {
    Provision(RundirRequest),
    RemoveFlatSockets(FlatSocketRequest),
}

impl HelperRequest {
    pub fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let args: Vec<_> = args.into_iter().collect();
        if args.first().is_some_and(|arg| arg == flat_sockets::FLAG) {
            FlatSocketRequest::from_args(args).map(Self::RemoveFlatSockets)
        } else {
            RundirRequest::from_args(args).map(Self::Provision)
        }
    }

    pub fn run(&self, roots: &RundirRoots, accounts: &dyn Accounts) -> Result<(), IpcError> {
        match self {
            Self::Provision(request) => {
                RundirLayout::resolve(roots, request, accounts)?.provision()
            }
            Self::RemoveFlatSockets(request) => request.remove(roots),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirOwner {
    pub uid: u32,
    pub gid: u32,
}

pub trait Accounts {
    fn user_exists(&self, uid: u32) -> Result<bool, IpcError>;

    /// Resolves a service account to its UID and primary GID. Returns `Ok(None)` only when the
    /// account does not exist, and refuses an account with UID 0.
    fn service(&self, name: &str) -> Result<Option<DirOwner>, IpcError>;
}

pub struct SystemAccounts;

impl Accounts for SystemAccounts {
    fn user_exists(&self, uid: u32) -> Result<bool, IpcError> {
        User::from_uid(Uid::from_raw(uid))
            .map(|user| user.is_some())
            .map_err(|source| IpcError::UserLookup {
                user: uid.to_string(),
                source,
            })
    }

    fn service(&self, name: &str) -> Result<Option<DirOwner>, IpcError> {
        optional_account(TargetUser::resolve(name))
    }
}

fn optional_account(user: Result<TargetUser, IpcError>) -> Result<Option<DirOwner>, IpcError> {
    match user {
        Ok(TargetUser { uid, gid, .. }) => Ok(Some(DirOwner { uid, gid })),
        Err(IpcError::UserNotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Returns whether a sidecar socket directory uses `name` on a case-insensitive filesystem.
pub fn is_reserved_child(name: &str) -> bool {
    SIDECAR_DIRS
        .iter()
        .any(|dirs| dirs.socket_dir.eq_ignore_ascii_case(name))
}

/// Returns the last component of `dir` if it is a direct child of `run_dir` with a safe name.
/// The name can still be reserved for a sidecar.
pub fn direct_child<'a>(run_dir: &str, dir: &'a str) -> Option<&'a str> {
    let child = dir.strip_prefix(run_dir)?.strip_prefix('/')?;
    (!child.is_empty()
        && child.len() <= NAME_MAX
        && !child.starts_with('-')
        && child
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(child)
}

fn utf8_args(args: impl IntoIterator<Item = OsString>) -> Result<Vec<String>, String> {
    args.into_iter()
        .map(OsString::into_string)
        .collect::<Result<_, _>>()
        .map_err(|_| "arguments must be UTF-8".to_owned())
}

fn require_system_dir(flag: &str, dir: &str, allowed: [&str; 2]) -> Result<(), String> {
    if allowed.contains(&dir) {
        return Ok(());
    }
    let [public, private] = allowed;
    Err(format!("{flag} must be {public} or {private}"))
}

/// Directories to provision for `founder`, with or without a lane directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RundirRequest {
    child: Option<String>,
    founder: DirOwner,
}

impl RundirRequest {
    /// Covers the shared and sidecar directories but no lane directory.
    pub fn without_lane(founder: DirOwner) -> Result<Self, String> {
        if [0, u32::MAX].contains(&founder.uid) || founder.gid == u32::MAX {
            return Err("--uid must be a non-root UID and --gid must be a valid GID".to_owned());
        }
        Ok(Self {
            child: None,
            founder,
        })
    }

    pub fn new(run_dir: &str, lane_dir: &str, founder: DirOwner) -> Result<Self, String> {
        require_system_dir("--run-dir", run_dir, [RUN_DIR, PRIVATE_RUN_DIR])?;
        let child = direct_child(run_dir, lane_dir).filter(|child| !is_reserved_child(child));
        let child = child.ok_or_else(|| {
            format!(
                "--lane-dir must be a direct child with a safe, unreserved name under {run_dir}"
            )
        })?;
        Ok(Self {
            child: Some(child.to_owned()),
            ..Self::without_lane(founder)?
        })
    }

    /// Parses exactly the arguments that [`Self::to_args`] produces.
    pub fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let args = utf8_args(args)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let ["--run-dir", run_dir, "--log-dir", log_dir, ref rest @ ..] = args[..] else {
            return Err(USAGE.to_owned());
        };
        let (lane_dir, uid, gid) = match *rest {
            ["--lane-dir", lane_dir, "--uid", uid, "--gid", gid] => (Some(lane_dir), uid, gid),
            ["--uid", uid, "--gid", gid] => (None, uid, gid),
            _ => return Err(USAGE.to_owned()),
        };
        require_system_dir("--run-dir", run_dir, [RUN_DIR, PRIVATE_RUN_DIR])?;
        require_system_dir("--log-dir", log_dir, [DEFAULT_LOG_DIR, PRIVATE_LOG_DIR])?;
        let id = |flag: &str, value: &str| {
            value
                .parse::<u32>()
                .map_err(|err| format!("{flag} is invalid: {err}"))
        };
        let founder = DirOwner {
            uid: id("--uid", uid)?,
            gid: id("--gid", gid)?,
        };
        match lane_dir {
            Some(lane_dir) => Self::new(run_dir, lane_dir, founder),
            None => Self::without_lane(founder),
        }
    }

    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            "--run-dir".to_owned(),
            RUN_DIR.to_owned(),
            "--log-dir".to_owned(),
            DEFAULT_LOG_DIR.to_owned(),
        ];
        if let Some(child) = &self.child {
            args.extend(["--lane-dir".to_owned(), format!("{RUN_DIR}/{child}")]);
        }
        args.extend([
            "--uid".to_owned(),
            self.founder.uid.to_string(),
            "--gid".to_owned(),
            self.founder.gid.to_string(),
        ]);
        args
    }

    fn lane(&self, acl: &Rc<ExpectedAcl>) -> Vec<Directory> {
        self.child
            .iter()
            .map(|child| Directory::public(child, self.founder, acl))
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct RundirRoots {
    pub run_dir: PathBuf,
    pub log_dir: PathBuf,
    pub owner: DirOwner,
}

impl RundirRoots {
    pub fn system() -> Self {
        Self {
            run_dir: PathBuf::from(RUN_DIR),
            log_dir: PathBuf::from(DEFAULT_LOG_DIR),
            owner: DirOwner { uid: 0, gid: 0 },
        }
    }
}

pub struct RundirLayout {
    trees: Vec<Tree>,
}

impl RundirLayout {
    /// Requires the founder's account and includes socket and log directories for each sidecar
    /// account that exists. A lookup error fails.
    pub fn resolve(
        roots: &RundirRoots,
        request: &RundirRequest,
        accounts: &dyn Accounts,
    ) -> Result<Self, IpcError> {
        let founder = request.founder;
        if !accounts.user_exists(founder.uid)? {
            return Err(IpcError::UserNotFound(founder.uid.to_string()));
        }
        let no_acl = Rc::new(ExpectedAcl::none()?);
        let founder_read = Rc::new(ExpectedAcl::read_by(founder.uid)?);
        let mut sockets = request.lane(&no_acl);
        let mut logs = Vec::new();
        for dirs in SIDECAR_DIRS {
            let Some(owner) = accounts.service(dirs.user)? else {
                continue;
            };
            sockets.push(Directory::public(dirs.socket_dir, owner, &no_acl));
            logs.push(Directory {
                name: dirs.log_dir.to_owned(),
                owner,
                mode: PRIVATE_MODE,
                acl: Rc::clone(&founder_read),
            });
        }
        Ok(Self {
            trees: vec![
                Tree::new(&roots.run_dir, roots.owner, sockets, &no_acl)?,
                Tree::new(&roots.log_dir, roots.owner, logs, &no_acl)?,
            ],
        })
    }

    /// Limits the layout to the runtime directory and the founder's lane directory, if any.
    pub fn lane_only(roots: &RundirRoots, request: &RundirRequest) -> Result<Self, IpcError> {
        let no_acl = Rc::new(ExpectedAcl::none()?);
        let lane = request.lane(&no_acl);
        Ok(Self {
            trees: vec![Tree::new(&roots.run_dir, roots.owner, lane, &no_acl)?],
        })
    }

    /// Creates missing directories and repairs drift. Refuses a symlink, an untrusted owner or a
    /// directory that its mode or ACL lets others write before it changes anything.
    pub fn provision(&self) -> Result<(), IpcError> {
        self.trees.iter().try_for_each(Tree::validate)?;
        self.trees.iter().try_for_each(Tree::provision)
    }

    /// Describes each directory that is missing or differs, without changing anything.
    pub fn differences(&self) -> Vec<String> {
        self.trees.iter().flat_map(Tree::differences).collect()
    }
}

struct Tree {
    parent: PathBuf,
    root: Directory,
    children: Vec<Directory>,
}

impl Tree {
    fn new(
        path: &Path,
        owner: DirOwner,
        children: Vec<Directory>,
        acl: &Rc<ExpectedAcl>,
    ) -> Result<Self, IpcError> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
        else {
            return Err(unsafe_path(path, "expected a named UTF-8 directory"));
        };
        Ok(Self {
            parent: parent.to_owned(),
            root: Directory::public(name, owner, acl),
            children,
        })
    }

    fn path(&self) -> PathBuf {
        self.parent.join(&self.root.name)
    }

    fn open_parent(&self) -> Result<OwnedFd, IpcError> {
        open_trusted_parent(&self.parent, Some(self.root.owner.uid))
    }

    fn validate(&self) -> Result<(), IpcError> {
        let root_uid = self.root.owner.uid;
        let path = self.path();
        let Some((root, _)) = self
            .root
            .open_trusted(&self.open_parent()?, &path, root_uid)?
        else {
            return Ok(());
        };
        for child in &self.children {
            child.open_trusted(&root, &path.join(&child.name), root_uid)?;
        }
        Ok(())
    }

    fn provision(&self) -> Result<(), IpcError> {
        let root_uid = self.root.owner.uid;
        let path = self.path();
        let root = self.root.provision(&self.open_parent()?, &path, root_uid)?;
        for child in &self.children {
            child.provision(&root, &path.join(&child.name), root_uid)?;
        }
        Ok(())
    }

    fn differences(&self) -> Vec<String> {
        let path = self.path();
        let opened = self
            .open_parent()
            .and_then(|parent| self.root.open(&parent, &path));
        let (root, stat) = match opened {
            Ok(Some(opened)) => opened,
            Ok(None) => return vec![format!("{} is missing", path.display())],
            Err(err) => return vec![err.to_string()],
        };
        let children = self.children.iter().filter_map(|child| {
            let path = path.join(&child.name);
            match child.open(&root, &path) {
                Ok(Some((dir, stat))) => child.difference(&dir, &stat, &path),
                Ok(None) => Some(format!("{} is missing", path.display())),
                Err(err) => Some(err.to_string()),
            }
        });
        self.root
            .difference(&root, &stat, &path)
            .into_iter()
            .chain(children)
            .collect()
    }
}

struct Directory {
    name: String,
    owner: DirOwner,
    mode: u32,
    acl: Rc<ExpectedAcl>,
}

impl Directory {
    fn public(name: &str, owner: DirOwner, acl: &Rc<ExpectedAcl>) -> Self {
        Self {
            name: name.to_owned(),
            owner,
            mode: PUBLIC_MODE,
            acl: Rc::clone(acl),
        }
    }

    fn open(&self, parent: &OwnedFd, path: &Path) -> Result<Option<(OwnedFd, FileStat)>, IpcError> {
        let dir = match openat(parent, self.name.as_str(), DIR_FLAGS, Mode::empty()) {
            Ok(dir) => dir,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::ELOOP | Errno::ENOTDIR) => {
                return Err(unsafe_path(path, "expected a non-symlink directory"));
            }
            Err(err) => return Err(io_path(path, err)),
        };
        let stat = fstat(&dir).map_err(|err| io_path(path, err))?;
        Ok(Some((dir, stat)))
    }

    fn open_trusted(
        &self,
        parent: &OwnedFd,
        path: &Path,
        root_uid: u32,
    ) -> Result<Option<(OwnedFd, FileStat)>, IpcError> {
        let Some((dir, stat)) = self.open(parent, path)? else {
            return Ok(None);
        };
        if ![root_uid, self.owner.uid].contains(&stat.st_uid) || st_mode(&stat) & 0o022 != 0 {
            return Err(unsafe_path(
                path,
                "untrusted directory ownership or permissions",
            ));
        }
        refuse_write_acl(path, &dir, Some(self.owner.uid))?;
        Ok(Some((dir, stat)))
    }

    fn provision(&self, parent: &OwnedFd, path: &Path, root_uid: u32) -> Result<OwnedFd, IpcError> {
        let error = |err: Errno| io_path(path, err);
        match mkdirat(parent, self.name.as_str(), Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(err) => return Err(error(err)),
        }
        let (dir, stat) = self
            .open_trusted(parent, path, root_uid)?
            .ok_or_else(|| error(Errno::ENOENT))?;
        let DirOwner { uid, gid } = self.owner;
        if (stat.st_uid, stat.st_gid) != (uid, gid) {
            fchown(&dir, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))).map_err(error)?;
        }
        if st_mode(&stat) & 0o7777 != self.mode {
            fchmod(&dir, permissions(self.mode)).map_err(error)?;
        }
        if !self.acl.matches(&dir).map_err(|err| io_path(path, err))? {
            self.acl.apply(&dir).map_err(|err| io_path(path, err))?;
        }
        Ok(dir)
    }

    fn difference(&self, dir: &OwnedFd, stat: &FileStat, path: &Path) -> Option<String> {
        let path = path.display();
        let DirOwner { uid, gid } = self.owner;
        let mode = st_mode(stat) & 0o7777;
        if (stat.st_uid, stat.st_gid, mode) != (uid, gid, self.mode) {
            return Some(format!(
                "{path} has owner {}:{} and mode {mode:04o}, expected {uid}:{gid} and {:04o}",
                stat.st_uid, stat.st_gid, self.mode
            ));
        }
        match self.acl.matches(dir) {
            Ok(true) => None,
            Ok(false) => Some(format!("{path} has an unexpected or missing ACL")),
            Err(err) => Some(format!("{path}: {err}")),
        }
    }
}

#[cfg(test)]
mod tests;
