//! The private state of one bridge.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use foreman_ipc::config::replace_regular_file_at;
use foreman_ipc::{
    IpcError, TrustedFileError, ensure_private_dir, ensure_private_dir_tree,
    read_regular_file_bounded_nofollow,
};
use nix::fcntl::{Flock, FlockArg, OFlag, openat};
use nix::sys::stat::Mode;
use serde::{Deserialize, Serialize};

use crate::backend::BackendKind;
use crate::fleet::PaneRecord;
use crate::model::AgentId;
use crate::observer::Ledger;

const STATE_FILE: &str = "state.json";
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("another bridge uses {0}")]
    InUse(PathBuf),
    #[error("the state directory is not usable: {0}")]
    Directory(#[from] IpcError),
    #[error("the state cannot be written: {0}")]
    Io(#[from] io::Error),
    #[error("the state cannot be encoded: {0}")]
    Json(#[from] serde_json::Error),
}

/// Which lanes are shown, and where. State of another scope is not used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub machine: String,
    pub session: String,
    pub source: String,
    /// The repository filter, in lower case.
    pub repo: Option<String>,
}

pub type PaneRecords = BTreeMap<BackendKind, BTreeMap<AgentId, PaneRecord>>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    version: u32,
    pub scope: Scope,
    pub ledger: Ledger,
    pub panes: PaneRecords,
}

/// Holds the lock of the state directory, so that it has one writer.
pub struct Store {
    dir: OwnedFd,
    path: PathBuf,
    scope: Scope,
    written: Vec<u8>,
    _lock: Flock<OwnedFd>,
}

impl Store {
    /// Opens the directory with mode `0700`. An unusable state file counts as an empty state.
    pub fn open(dir: &Path, scope: Scope) -> Result<(Self, State), StoreError> {
        let path = ensure_private_dir_tree(dir)?;
        let dir = ensure_private_dir(&path)?;
        let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let lock =
            openat(&dir, "lock", flags, Mode::S_IRUSR | Mode::S_IWUSR).map_err(io::Error::from)?;
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock)
            .map_err(|_| StoreError::InUse(path.clone()))?;
        let state = match load(&path.join(STATE_FILE)) {
            Some(state) if state.scope == scope && state.version == VERSION => state,
            _ => State::default(),
        };
        let store = Self {
            dir,
            path,
            scope,
            written: Vec::new(),
            _lock: lock,
        };
        Ok((store, state))
    }

    /// The canonical path of the state directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replaces the state file if the state changed: a new file is synced, then renamed.
    pub fn save(&mut self, ledger: &Ledger, panes: &PaneRecords) -> Result<(), StoreError> {
        #[derive(Serialize)]
        struct Saved<'a> {
            version: u32,
            scope: &'a Scope,
            ledger: &'a Ledger,
            panes: &'a PaneRecords,
        }
        let bytes = serde_json::to_vec(&Saved {
            version: VERSION,
            scope: &self.scope,
            ledger,
            panes,
        })?;
        if bytes != self.written {
            replace_regular_file_at(&self.dir, OsStr::new(STATE_FILE), &bytes, 0o600)?;
            File::from(self.dir.try_clone()?).sync_all()?;
            self.written = bytes;
        }
        Ok(())
    }
}

fn load(path: &Path) -> Option<State> {
    match read_regular_file_bounded_nofollow(path, MAX_STATE_BYTES) {
        Ok(bytes) => {
            let state = serde_json::from_slice(&bytes);
            if let Err(error) = &state {
                eprintln!("foreman-pane-bridge: starting without the unreadable state: {error}");
            }
            state.ok()
        }
        Err(TrustedFileError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            None
        }
        Err(error) => {
            eprintln!("foreman-pane-bridge: starting without the unreadable state: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn scope(machine: &str) -> Scope {
        Scope {
            machine: machine.to_owned(),
            session: "local".to_owned(),
            source: "local".to_owned(),
            repo: Some("acme/a".to_owned()),
        }
    }

    #[test]
    fn state_is_private_and_has_one_writer_and_one_scope() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("state");
        let ledger = Ledger {
            last_applied_seq: Some(7),
            ..Ledger::default()
        };
        let (mut store, state) = Store::open(&dir, scope("a")).unwrap();
        assert_eq!(state, State::default());
        store.save(&ledger, &PaneRecords::new()).unwrap();
        assert!(matches!(
            Store::open(&dir, scope("a")),
            Err(StoreError::InUse(_))
        ));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(STATE_FILE)), 0o600);
        drop(store);

        let seq = |scope| {
            let (_store, state) = Store::open(&dir, scope).unwrap();
            state.ledger.last_applied_seq
        };
        assert_eq!(seq(scope("a")), Some(7));
        assert_eq!(seq(scope("b")), None);
        let source = "vps-observe".to_owned();
        assert_eq!(
            seq(Scope {
                source,
                ..scope("a")
            }),
            None
        );
        for repo in [None, Some("acme/b".to_owned())] {
            assert_eq!(seq(Scope { repo, ..scope("a") }), None);
        }
    }

    #[test]
    fn a_state_without_the_newer_facts_keeps_its_lanes_and_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let (lane, review) = (format!("lane:{id}"), format!("review:{id}"));
        let state = serde_json::json!({
            "version": 1,
            "scope": scope("a"),
            "ledger": {
                "last_applied_seq": 7,
                "entries": {&lane: {
                    "attempt": id, "repo": "acme/a", "issue": 3, "attempt_num": 1,
                    "route": "default", "account": "primary", "model": "opus", "designer": false,
                    "pr": 9, "head": null, "armed": false,
                    "phase": {"phase": "working", "resumed": null},
                    "warning": null, "gate": null, "retained_at": null,
                }},
                "sidecars": {&review: {
                    "row": {
                        "id": id, "repo": "acme/a", "pr": 9, "model": "opus", "error": null,
                        "status": {"kind": "review", "is_discussion": false, "round": 1,
                            "state": "running", "phase": null, "verdict": null},
                    },
                    "is_lost": false, "retained_at": null,
                }},
                "history": [],
            },
            "panes": {},
        });
        fs::write(temp.path().join(STATE_FILE), state.to_string()).unwrap();
        let (_store, state) = Store::open(temp.path(), scope("a")).unwrap();
        assert_eq!(state.ledger.last_applied_seq, Some(7));
        let entry = &state.ledger.entries[&lane.parse().unwrap()];
        assert_eq!(
            (entry.model.as_deref(), entry.harness),
            (Some("opus"), None)
        );
        let row = &state.ledger.sidecars[&review.parse().unwrap()].row;
        assert_eq!(
            (row.pr, row.origin_issue, row.corr_issue, row.harness),
            (Some(9), None, None, None)
        );
    }

    #[test]
    fn a_write_cut_before_its_rename_keeps_the_last_state() {
        let temp = tempfile::tempdir().unwrap();
        let (mut store, _) = Store::open(temp.path(), scope("a")).unwrap();
        let ledger = Ledger {
            last_applied_seq: Some(7),
            ..Ledger::default()
        };
        store.save(&ledger, &PaneRecords::new()).unwrap();
        drop(store);
        fs::write(temp.path().join(".foreman-config-1-0.tmp"), "{\"vers").unwrap();
        let (store, state) = Store::open(temp.path(), scope("a")).unwrap();
        assert_eq!(state.ledger, ledger);
        drop(store);

        fs::write(temp.path().join(STATE_FILE), "{\"vers").unwrap();
        let (_store, state) = Store::open(temp.path(), scope("a")).unwrap();
        assert_eq!(state, State::default());
    }
}
