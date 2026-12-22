use std::path::{Path, PathBuf};

use foreman_ipc::{
    IpcError, default_foreman_state_dir, ensure_owned_dir_traversable, ensure_private_dir,
    ensure_private_leaf_dir_tree, ensure_traversable_dir_tree, normalize_lexical,
};

use super::{DaemonConfig, LaneIdentityPolicy, cfg_err};
use crate::error::{ForemandError, ForemandResult};

pub fn default_state_dir() -> PathBuf {
    default_foreman_state_dir()
}

impl DaemonConfig {
    fn control_file_paths(&self) -> [&Path; 2] {
        [&self.socket_path, &self.db_path]
    }

    fn shared_root_paths(&self) -> [&Path; 4] {
        [
            &self.workspaces_root,
            &self.mirrors_root,
            &self.bases_root,
            &self.trash_root,
        ]
    }

    fn control_dirs(&self) -> impl Iterator<Item = &Path> {
        self.control_file_paths()
            .into_iter()
            .filter_map(|path| path.parent().filter(|dir| !dir.as_os_str().is_empty()))
    }

    pub(super) fn validate_directories(&self) -> ForemandResult<()> {
        for path in self
            .control_file_paths()
            .into_iter()
            .chain(self.shared_root_paths())
        {
            if path.as_os_str().is_empty() {
                return Err(cfg_err("configured paths must not be empty"));
            }
        }
        validate_socket_path("socket_path", &self.socket_path)?;
        if let Some(path) = self.lane_socket_path.as_deref() {
            validate_socket_path("lane_socket_path", path)?;
            if normalize_lexical(path) == normalize_lexical(&self.socket_path) {
                return Err(cfg_err(
                    "lane_socket_path must be distinct from founder socket_path",
                ));
            }
        }

        let workspaces = normalize_lexical(&self.workspaces_root);
        let trash = normalize_lexical(&self.trash_root);
        if paths_overlap(&workspaces, &trash) {
            return Err(cfg_err(
                "workspaces_root and trash_root must be disjoint non-nested directories",
            ));
        }

        let lane_roots = [workspaces, trash];
        let control_dirs: Vec<_> = self.control_dirs().map(normalize_lexical).collect();
        if control_dirs
            .iter()
            .any(|dir| lane_roots.iter().any(|root| dir.starts_with(root)))
        {
            return Err(cfg_err(
                "founder control directories must not sit inside workspaces_root or trash_root",
            ));
        }

        let lane_dir = self
            .lane_socket_path
            .as_deref()
            .and_then(Path::parent)
            .map(normalize_lexical);
        if let Some(dir) = lane_dir.as_deref() {
            validate_lane_socket_dir(dir, &lane_roots, &control_dirs)?;
        }
        self.validate_shared_roots(&lane_roots, lane_dir.as_deref(), &control_dirs)
    }

    fn validate_shared_roots(
        &self,
        lane_roots: &[PathBuf],
        lane_dir: Option<&Path>,
        control_dirs: &[PathBuf],
    ) -> ForemandResult<()> {
        for private in self.lane_private_roots() {
            let private = normalize_lexical(private);
            if lane_roots
                .iter()
                .map(PathBuf::as_path)
                .chain(lane_dir)
                .any(|dir| dir.starts_with(&private))
            {
                return Err(cfg_err(
                    "workspaces_root, trash_root and the lane_socket_path directory must not sit inside mirrors_root or bases_root",
                ));
            }
        }
        if self.lane_identity.is_restricted() {
            for root in self.shared_root_paths() {
                let normalized = normalize_lexical(root);
                if control_dirs.iter().any(|dir| normalized.starts_with(dir)) {
                    return Err(cfg_err(format!(
                        "shared root {} must not sit inside 0700 founder control directory",
                        root.display()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Roots holding repository code that only the founder and the restricted lane users may
    /// read: `foremand` keeps them at `0o700` and grants each lane user access by ACL.
    pub fn lane_private_roots(&self) -> Vec<&Path> {
        if !matches!(
            self.lane_identity,
            LaneIdentityPolicy::RestrictedUsers { .. }
        ) {
            return Vec::new();
        }
        let mut roots = vec![self.mirrors_root.as_path()];
        if normalize_lexical(&self.bases_root) != normalize_lexical(&self.mirrors_root) {
            roots.push(&self.bases_root);
        }
        roots
    }

    /// Creates shared roots with traversal permissions and keeps founder control directories
    /// and restricted lane code roots private. Preserves modes when an environment root serves
    /// as the shared state ancestor.
    pub fn ensure_directories(&self) -> ForemandResult<()> {
        self.validate()?;
        let protected = protected_env_roots();
        let shared_roots = self.shared_root_paths();
        let private_roots: Vec<PathBuf> = self
            .lane_private_roots()
            .into_iter()
            .map(normalize_lexical)
            .collect();

        for root in shared_roots {
            if private_roots.contains(&normalize_lexical(root)) {
                ensure_private_leaf_dir_tree(root)
            } else {
                ensure_traversable_dir_tree(root)
            }
            .map_err(|e| map_ipc_dir_err(e, "shared"))?;
        }

        for ctrl_dir in self.control_dirs() {
            if let Some(base) = ctrl_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                ensure_shared_ancestors(base, &shared_roots, &private_roots, &protected)?;
            }
        }
        for ctrl_dir in self.control_dirs() {
            ensure_private_dir(ctrl_dir).map_err(|e| map_ipc_dir_err(e, "control"))?;
        }
        Ok(())
    }
}

fn validate_socket_path(label: &str, path: &Path) -> ForemandResult<()> {
    if !path.is_absolute() || path.parent().is_none_or(|dir| dir.as_os_str().is_empty()) {
        return Err(cfg_err(format!(
            "{label} must be an absolute path inside a directory"
        )));
    }
    Ok(())
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn validate_lane_socket_dir(
    dir: &Path,
    lane_roots: &[PathBuf],
    control_dirs: &[PathBuf],
) -> ForemandResult<()> {
    if lane_roots.iter().any(|root| dir.starts_with(root)) {
        return Err(cfg_err(
            "lane_socket_path directory must not sit inside workspaces_root or trash_root",
        ));
    }
    if control_dirs
        .iter()
        .any(|control| paths_overlap(dir, control))
    {
        return Err(cfg_err(
            "lane_socket_path directory must not overlap with 0700 founder control directories",
        ));
    }
    Ok(())
}

fn ensure_shared_ancestors(
    base: &Path,
    shared_roots: &[&Path],
    private_roots: &[PathBuf],
    protected: &[PathBuf],
) -> ForemandResult<()> {
    let normalized_base = normalize_lexical(base);
    let mut roots = shared_roots
        .iter()
        .copied()
        .filter(|root| {
            let path = normalize_lexical(root);
            path != normalized_base && path.starts_with(&normalized_base)
        })
        .peekable();
    if roots.peek().is_none() {
        return Ok(());
    }

    let can_widen = normalized_base != Path::new("/") && !protected.contains(&normalized_base);
    ensure_owned_dir_traversable(base, can_widen, true)
        .map_err(|e| map_ipc_dir_err(e, "shared"))?;
    for root in roots {
        let mut current = Some(root);
        while let Some(dir) = current {
            let path = normalize_lexical(dir);
            if path == normalized_base {
                break;
            }
            if !private_roots.contains(&path) {
                let is_root = shared_roots
                    .iter()
                    .any(|root| normalize_lexical(root) == path);
                ensure_owned_dir_traversable(dir, true, !is_root)
                    .map_err(|e| map_ipc_dir_err(e, "shared"))?;
            }
            current = dir.parent();
        }
    }
    Ok(())
}

pub(crate) fn map_ipc_dir_err(err: IpcError, label: &str) -> ForemandError {
    match err {
        IpcError::UnsafePath { path, reason } => {
            cfg_err(format!("{label} path {}: {reason}", path.display()))
        }
        IpcError::IoPath { path, source } => ForemandError::IoPath { path, source },
        other => cfg_err(format!("{label}: {other}")),
    }
}

fn protected_env_roots() -> Vec<PathBuf> {
    ["HOME", "XDG_STATE_HOME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| !v.trim().is_empty())
        .map(|v| normalize_lexical(Path::new(&v)))
        .collect()
}
