use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use foreman_protocol::LaneAccount;
use foreman_runtime::seatbelt::LANE_TOOLCHAIN_CACHES;
use foreman_runtime::{PrivilegeStrategy, SUDO_BIN_PATH, SudoSignalAuthority};
use foreman_store::IssueRecord;
use foreman_store::test_support::{make_issue, make_repo};
use foreman_test_support::{TestGitRepo, create_fifo, git};
use foremand::test_support::test_daemon_config;
#[cfg(target_os = "macos")]
use foremand::workspace_access::ProvisionStages;
use foremand::workspace_access::{
    CredentialMode, LaneFiles, LaneFilesRequest, LaneResultFile, LaneResultFileError,
    LauncherRequest, PrepareFailure, PrepareStage, RestrictedLaunch, RestrictedResume,
    WorkspaceOpStatus, run_workspace_op, run_workspace_op_with_output,
};
use foremand::{
    CommandOutput, CommandRunner, ForemandBuilder, ForemandDaemon, ForemandError, ForemandResult,
    InMemoryBrokerClient, LaneIdentityPolicy, LaunchBatchResult, LaunchRequest, MirrorAuthProvider,
    OsCommandRunner, OsRestrictedWorkspaceDeleter, OsWorkspaceAccessPreparer,
    RestrictedGitCheckout, RestrictedWorkspaceDeleter, WorkspaceAccessPreparer,
    WorkspaceProvisioningMode, WorkspaceReclaimManager,
};
use nix::fcntl::{Flock, FlockArg};
use nix::sys::stat::{Mode, umask};
use nix::unistd;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};
use uuid::Uuid;

use crate::harness::names_account_path;

const ENV_BIN_PATH: &str = "/usr/bin/env";
const STAGE_DIR_NAME: &str = ".trash";
const MAX_COMMAND_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_COMMAND_STDERR_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
struct Call {
    program: String,
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
    timeout: Option<Duration>,
}

impl Call {
    fn lane_args(&self) -> &[String] {
        assert_eq!(self.program, SUDO_BIN_PATH);
        assert_eq!(self.args[..2], ["-n", "-u"]);
        assert_eq!(self.args[3..5], ["--", ENV_BIN_PATH]);
        assert_eq!(self.args[6], "workspace-op");
        &self.args[7..]
    }
}

type Run = dyn Fn(&Call) -> ForemandResult<CommandOutput> + Send + Sync;

struct FakeRunner {
    calls: Mutex<Vec<(Call, bool)>>,
    run: Box<Run>,
}

impl FakeRunner {
    fn new(
        run: impl Fn(&Call) -> ForemandResult<CommandOutput> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::default(),
            run: Box::new(run),
        })
    }

    fn lane() -> Arc<Self> {
        Self::new(run_lane)
    }

    fn recording() -> Arc<Self> {
        Self::new(|_| Ok(command_output(true, "")))
    }

    fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(call, _)| call.clone())
            .collect()
    }

    fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
            .into_iter()
            .map(|(call, _)| call)
            .collect()
    }

    fn invoke(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> ForemandResult<CommandOutput> {
        let call = Call {
            program: program.to_owned(),
            args: args.to_vec(),
            stdin: stdin.map(<[u8]>::to_vec),
            timeout,
        };
        let result = (self.run)(&call);
        self.calls
            .lock()
            .unwrap()
            .push((call, result.as_ref().is_ok_and(|out| out.success)));
        result
    }
}

impl CommandRunner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> ForemandResult<CommandOutput> {
        self.invoke(program, args, None, None)
    }

    fn run_with_stdin(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
    ) -> ForemandResult<CommandOutput> {
        self.invoke(program, args, Some(stdin), None)
    }

    fn run_with_stdin_timeout(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
        timeout: Duration,
    ) -> ForemandResult<CommandOutput> {
        self.invoke(program, args, Some(stdin), Some(timeout))
    }
}

fn command_output(success: bool, stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        success,
        exit_code: Some(i32::from(!success)),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn run_lane(call: &Call) -> ForemandResult<CommandOutput> {
    let args = call.lane_args();
    let input = call.stdin.as_deref().unwrap_or_default();
    if args[0].starts_with("prepare-") {
        let runner = call
            .timeout
            .map(OsCommandRunner::with_timeout)
            .unwrap_or_default();
        return runner.run_with_stdin(env!("CARGO_BIN_EXE_foremand"), &call.args[6..], input);
    }
    let mut output = Vec::new();
    let result = run_workspace_op_with_output(args, input, &mut output);
    match result {
        Ok(WorkspaceOpStatus::Done) => Ok(command_output(true, String::from_utf8(output).unwrap())),
        Ok(WorkspaceOpStatus::Staged) => {
            output.extend_from_slice(b"staged\n");
            Ok(command_output(true, String::from_utf8(output).unwrap()))
        }
        Ok(WorkspaceOpStatus::Missing) => Ok(command_output(false, "missing\n")),
        Err(err) => Ok(CommandOutput {
            exit_code: Some(if matches!(err, ForemandError::WorkspaceEntryExists(_)) {
                3
            } else {
                2
            }),
            stderr: err.to_string(),
            ..command_output(false, "")
        }),
    }
}

fn sudo_lane() -> PrivilegeStrategy {
    PrivilegeStrategy::SudoOnce {
        target_user: "foreman-lane".into(),
        wrapper_path: None,
        signal_authority: SudoSignalAuthority::default(),
    }
}

fn edit_request(call: &mut Call, edit: impl FnOnce(&mut Value)) {
    let stdin = call.stdin.as_mut().unwrap();
    let mut request = serde_json::from_slice(stdin).unwrap();
    edit(&mut request);
    *stdin = serde_json::to_vec(&request).unwrap();
}

fn restricted_launch(workspace: &Path, files: LaneFilesRequest) -> RestrictedLaunch {
    RestrictedLaunch {
        id: Uuid::new_v4(),
        workspace: workspace.to_path_buf(),
        files,
    }
}

fn prepare_one(
    access: &OsWorkspaceAccessPreparer,
    root: &Path,
    git: Option<RestrictedGitCheckout<'_>>,
    (workspace, files): (&Path, LaneFilesRequest),
) -> Result<LaneFiles, PrepareFailure> {
    let launch = restricted_launch(workspace, files);
    let mut results = access.prepare_restricted_launches(root, &sudo_lane(), git, &[launch])?;
    assert_eq!(results.len(), 1);
    results.remove(0)
}

fn resume_one(
    access: &OsWorkspaceAccessPreparer,
    root: &Path,
    (workspace, mode, files): (&Path, WorkspaceProvisioningMode, LaneFilesRequest),
) -> Result<LaneFiles, PrepareFailure> {
    let resume = RestrictedResume {
        account: LaneAccount::Primary,
        workspace: workspace.to_path_buf(),
        mode,
        files,
    };
    access.prepare_restricted_resume(root, &sudo_lane(), &resume)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn paths(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_string()).collect()
}

fn run_op(args: &[&str], input: &[u8]) -> ForemandResult<(WorkspaceOpStatus, String)> {
    let mut output = Vec::new();
    let status = run_workspace_op_with_output(&paths(args), input, &mut output)?;
    Ok((status, String::from_utf8(output).unwrap()))
}

fn prepare_checkout_fixture(base: &Path, mirror: &Path) -> String {
    fs::create_dir(base).unwrap();
    fs::create_dir(mirror).unwrap();
    fs::write(base.join("tracked"), b"fixture").unwrap();
    git(mirror, &["init", "-b", "main"]);
    fs::copy(base.join("tracked"), mirror.join("tracked")).unwrap();
    git(mirror, &["add", "tracked"]);
    git(mirror, &["commit", "-m", "fixture"]);
    fs::set_permissions(base.join("tracked"), Permissions::from_mode(0o444)).unwrap();
    git(mirror, &["rev-parse", "HEAD"])
}

fn install_provision_helper(root: &Path) -> PathBuf {
    let helper = root.join("provision-helper");
    fs::write(
        &helper,
        r#"#!/bin/sh
/bin/cp -RP "$@" || exit
case "$3" in
  */racing)
    dest="${2%/*}/ws/primary/acme/app/racing"
    /bin/mkdir -m 0700 -- "$dest" || exit
    printf 'reserved' > "$dest/keep"
    ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, Permissions::from_mode(0o700)).unwrap();
    helper
}

#[test]
fn restricted_provision_creates_private_checkouts_in_one_sudo_and_rolls_back_failures() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (ws_root, base, mirror) = (root.join("ws"), root.join("base"), root.join("mirror"));
    fs::create_dir(&ws_root).unwrap();
    let sha = prepare_checkout_fixture(&base, &mirror);
    let checkout = RestrictedGitCheckout {
        base_tree: &base,
        mirror_path: &mirror,
        origin_url: "https://example.invalid/acme/app.git",
        base_sha: &sha,
    };

    let account = ws_root.join("primary");
    let ws = account.join("acme/app/issue-7");
    fs::create_dir(&account).unwrap();
    fs::set_permissions(&account, Permissions::from_mode(0o755)).unwrap();
    let runner = FakeRunner::lane();
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None);
    let provision = |ws: &Path, git| prepare_one(&prep, &ws_root, git, (ws, Default::default()));
    assert!(provision(&ws, Some(checkout)).is_err());
    assert!(runner.calls().is_empty());

    fs::set_permissions(&account, Permissions::from_mode(0o700)).unwrap();
    provision(&ws, Some(checkout)).unwrap();
    provision(&ws.with_file_name(".tmp-7"), None).unwrap();
    let calls = runner.take_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].timeout, Some(Duration::from_secs(450)));
    assert_eq!(calls[1].timeout, None);
    for call in &calls {
        assert_eq!(
            call.lane_args(),
            ["prepare-launch", account.to_str().unwrap()]
        );
    }
    for dir in [
        &account,
        &account.join("acme"),
        ws.parent().unwrap(),
        &ws,
        &ws.with_file_name(".tmp-7"),
    ] {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), sha);
    assert_eq!(
        git(&ws, &["remote", "get-url", "origin"]),
        checkout.origin_url
    );
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(mode(&ws.join("tracked")), 0o644);
    assert_eq!(mode(&base.join("tracked")), 0o444);

    let short_tmp = account.join(".123abc42");
    provision(&short_tmp, None).unwrap();
    assert_eq!(mode(&short_tmp), 0o700);
    fs::write(short_tmp.join("keep"), b"reserved").unwrap();
    let duplicate = std::process::Command::new(env!("CARGO_BIN_EXE_foremand"))
        .args(["workspace-op", "provision"])
        .arg(&account)
        .arg(&short_tmp)
        .output()
        .unwrap();
    assert_eq!(duplicate.status.code(), Some(3), "{duplicate:?}");
    assert_eq!(fs::read(short_tmp.join("keep")).unwrap(), b"reserved");

    let dangling = ws.with_file_name("dangling");
    symlink("missing", &dangling).unwrap();
    for existing in [&ws, &dangling] {
        let failure = provision(existing, Some(checkout)).unwrap_err();
        assert!(matches!(
            failure.error,
            ForemandError::WorkspaceEntryExists(_)
        ));
        assert_eq!(
            (failure.stage, failure.may_leave_files),
            (PrepareStage::Workspace, false)
        );
    }
    assert!(dangling.is_symlink());
    assert_eq!(fs::read(ws.join("tracked")).unwrap(), b"fixture");

    for bad_mirror in [root.as_path(), &root.join("missing")] {
        let failed = ws.with_file_name("failed");
        assert!(
            provision(
                &failed,
                Some(RestrictedGitCheckout {
                    mirror_path: bad_mirror,
                    ..checkout
                })
            )
            .is_err()
        );
        assert!(!failed.exists());
    }
    let helper = install_provision_helper(&root);
    let helper_prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner, Some(helper));
    let via_helper = |ws: &Path| {
        prepare_one(
            &helper_prep,
            &ws_root,
            Some(checkout),
            (ws, Default::default()),
        )
    };
    let copied = ws.with_file_name("copied");
    via_helper(&copied).unwrap();
    assert_eq!(fs::read(copied.join("tracked")).unwrap(), b"fixture");
    let racing = ws.with_file_name("racing");
    let raced = via_helper(&racing).unwrap_err();
    assert!(matches!(
        raced.error,
        ForemandError::WorkspaceEntryExists(_)
    ));
    assert_eq!(
        (raced.stage, raced.may_leave_files),
        (PrepareStage::Workspace, false)
    );
    assert_eq!(fs::read(racing.join("keep")).unwrap(), b"reserved");
    assert_eq!(
        fs::read_dir(account.join(STAGE_DIR_NAME)).unwrap().count(),
        0
    );
}

#[test]
fn restricted_provision_refuses_to_publish_after_the_founder_deadline() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let account = root.join("primary");
    private_dir(&account);
    let ws = account.join("acme/app/issue-9");
    let (base, mirror) = (root.join("base"), root.join("mirror"));
    let sha = prepare_checkout_fixture(&base, &mirror);
    let checkout = RestrictedGitCheckout {
        base_tree: &base,
        mirror_path: &mirror,
        origin_url: "https://example.invalid/acme/app.git",
        base_sha: &sha,
    };
    let runner = FakeRunner::new(|call| {
        let mut call = call.clone();
        edit_request(&mut call, |request| {
            assert!(request["checkout"]["deadline_ms"].is_u64());
            request["checkout"]["deadline_ms"] = json!(0);
        });
        run_lane(&call)
    });
    let prepare = |runner| {
        let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner, None);
        prepare_one(&prep, &root, Some(checkout), (&ws, Default::default()))
    };
    let failure = prepare(runner).unwrap_err();
    assert_eq!(
        (failure.stage, failure.may_leave_files),
        (PrepareStage::Workspace, false)
    );
    assert!(!ws.exists());
    assert_eq!(
        fs::read_dir(account.join(STAGE_DIR_NAME)).unwrap().count(),
        0
    );
    prepare(FakeRunner::lane()).unwrap();
    assert!(ws.join("tracked").is_file());
}

#[test]
fn restricted_provision_git_failure_names_fetch_and_redacts_checkout_arguments()
-> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let account = root.join("primary");
    private_dir(&account);
    let (base, mirror) = (root.join("base"), root.join("mirror"));
    let sha = prepare_checkout_fixture(&base, &mirror);
    let non_repo = root.join("not-a-git-repo");
    fs::create_dir(&non_repo)?;
    let ws = account.join("acme/app/check-out");
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(FakeRunner::lane(), None);
    let result = prepare_one(
        &prep,
        &root,
        Some(RestrictedGitCheckout {
            base_tree: &base,
            mirror_path: &non_repo,
            origin_url: "https://user:synthetic-secret@example.invalid/acme/app.git",
            base_sha: &sha,
        }),
        (&ws, Default::default()),
    )
    .map_err(|failure| failure.error);
    assert!(
        matches!(result, Err(ForemandError::WorkspaceProvision { ref reason })
        if reason.contains("git fetch") && reason.contains("arguments redacted")
            && reason.contains("does not appear to be a git repository")
            && !reason.contains("synthetic-secret"))
    );
    assert!(!ws.exists());
    assert_eq!(fs::read_dir(account.join(STAGE_DIR_NAME))?.count(), 0);
    Ok(())
}

#[test]
fn restricted_provision_never_follows_a_symlink_in_the_workspace_parent() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let account = root.join("primary");
    let outside = root.join("outside");
    private_dir(&account);
    private_dir(&outside);
    symlink(&outside, account.join("owner")).unwrap();
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(FakeRunner::lane(), None);
    let ws = account.join("owner/repo/ws");
    assert!(prepare_one(&prep, root, None, (&ws, Default::default())).is_err());
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[cfg(target_os = "macos")]
const ROOT_GRANT: &str = "user:foreman-lane allow list,search,readattr,readextattr,readsecurity";
#[cfg(target_os = "macos")]
const DIR_GRANT: &str = "user:foreman-lane allow list,search,readattr,readextattr,readsecurity,file_inherit,directory_inherit";
#[cfg(target_os = "macos")]
const FILE_GRANT: &str = "user:foreman-lane allow read,readattr,readextattr,readsecurity";
#[cfg(not(target_os = "macos"))]
const ROOT_GRANT: &str = "u:foreman-lane:rX";
#[cfg(not(target_os = "macos"))]
const DIR_GRANT: &str = "u:foreman-lane:rX,d:u:foreman-lane:rX";
#[cfg(not(target_os = "macos"))]
const FILE_GRANT: &str = "u:foreman-lane:rX";

type Hook = (PathBuf, Box<dyn FnOnce() + Send>);

impl FakeRunner {
    fn acl(fail_on: Option<PathBuf>, hook: Option<Hook>) -> Arc<Self> {
        let hook = Mutex::new(hook);
        Self::new(move |call| {
            let paths: Vec<&Path> = call.args[3..].iter().map(Path::new).collect();
            let mut hook = hook.lock().unwrap();
            if hook
                .as_ref()
                .is_some_and(|(path, _)| paths.contains(&path.as_path()))
            {
                let (_, act) = hook.take().unwrap();
                act();
            }
            let fail = fail_on
                .as_ref()
                .is_some_and(|p| paths.contains(&p.as_path()))
                || paths.iter().any(|p| fs::symlink_metadata(p).is_err());
            Ok(CommandOutput {
                stderr: if fail {
                    "injected".into()
                } else {
                    String::new()
                },
                ..command_output(!fail, "")
            })
        })
    }

    fn grants(&self) -> BTreeSet<(PathBuf, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ok)| *ok)
            .flat_map(|(call, _)| {
                let grant = &call.args[if cfg!(target_os = "macos") { 2 } else { 1 }];
                call.args[3..]
                    .iter()
                    .map(|p| (PathBuf::from(p), grant.clone()))
            })
            .collect()
    }
}

#[tokio::test]
async fn lane_code_grant_keeps_roots_private_and_lets_lane_read_code_created_later() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap().join("git");
    let (mirrors, bases) = (root.join("mirrors"), root.join("bases"));
    let pack_dir = mirrors.join("acme/app.git/objects/pack");
    let pack = pack_dir.join("pack-1.pack");
    fs::create_dir_all(&pack_dir).unwrap();
    fs::create_dir_all(root.join(".auth")).unwrap();
    fs::write(&pack, "pack").unwrap();
    symlink(dir.path(), mirrors.join("acme/escape")).unwrap();
    fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
    for d in [&mirrors, &mirrors.join("acme")] {
        fs::set_permissions(d, Permissions::from_mode(0o755)).unwrap();
    }
    let user = "foreman-lane";
    let pairs = |v: &[(&Path, &str)]| -> std::collections::BTreeSet<(PathBuf, String)> {
        v.iter()
            .map(|(p, g)| (p.to_path_buf(), (*g).to_owned()))
            .collect()
    };

    let r = FakeRunner::acl(None, None);
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(r.clone(), None);
    prep.grant_lane_code_access(user, &[&mirrors, &bases])
        .unwrap();
    let app = mirrors.join("acme/app.git");
    assert_eq!(
        r.grants(),
        pairs(&[
            (&root, ROOT_GRANT),
            (&mirrors, DIR_GRANT),
            (&mirrors.join("acme"), DIR_GRANT),
            (&app, DIR_GRANT),
            (&app.join("objects"), DIR_GRANT),
            (&pack_dir, DIR_GRANT),
            (&pack, FILE_GRANT),
            (&bases, DIR_GRANT),
        ])
    );
    assert_eq!(
        fs::symlink_metadata(&bases).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&root).unwrap().permissions().mode() & 0o7777,
        0o700
    );

    r.calls.lock().unwrap().clear();
    let other = mirrors.join("acme/other.git");
    fs::create_dir_all(&other).unwrap();
    prep.grant_lane_code_access(user, &[&mirrors, &bases])
        .unwrap();
    assert_eq!(r.grants(), pairs(&[(&other, DIR_GRANT)]));

    fs::set_permissions(&root, Permissions::from_mode(0o750)).unwrap();
    prep.grant_lane_code_access(user, &[&mirrors, &bases])
        .unwrap();
    r.calls.lock().unwrap().clear();
    fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
    prep.grant_lane_code_access(user, &[&mirrors, &bases])
        .unwrap();
    assert_eq!(r.grants(), pairs(&[(&root, ROOT_GRANT)]));
}

#[test]
fn lane_code_grant_walks_again_until_complete_and_skips_vanished_entries() {
    let dir = TempDir::new().unwrap();
    let mirrors = dir.path().canonicalize().unwrap().join("git/mirrors");
    let objects = mirrors.join("acme/app.git/objects");
    fs::create_dir_all(&objects).unwrap();
    let (a, b) = (objects.join("a"), objects.join("b"));
    for f in [&a, &b] {
        fs::write(f, "obj").unwrap();
    }
    let user = "foreman-lane";
    let walked = |r: &FakeRunner| r.grants().contains(&(b.clone(), FILE_GRANT.to_owned()));

    let broken = FakeRunner::acl(Some(a.clone()), None);
    assert!(matches!(
        OsWorkspaceAccessPreparer::with_runner_for_tests(broken.clone(), None)
            .grant_lane_code_access(user, &[&mirrors]),
        Err(ForemandError::WorkspaceProvision { .. })
    ));
    assert!(
        broken
            .grants()
            .contains(&(mirrors.clone(), DIR_GRANT.to_owned()))
    );

    let gone = a.clone();
    let vanish: Hook = (a.clone(), Box::new(move || fs::remove_file(gone).unwrap()));
    let vanishing = FakeRunner::acl(None, Some(vanish));
    OsWorkspaceAccessPreparer::with_runner_for_tests(vanishing.clone(), None)
        .grant_lane_code_access(user, &[&mirrors])
        .unwrap();
    assert!(walked(&vanishing) && !a.exists());

    let again = FakeRunner::acl(None, None);
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(again.clone(), None);
    prep.grant_lane_code_access(user, &[&mirrors]).unwrap();
    assert!(walked(&again));
    again.calls.lock().unwrap().clear();
    prep.grant_lane_code_access(user, &[&mirrors]).unwrap();
    assert!(!walked(&again));
}

fn dirs_below(top: &Path) -> Vec<PathBuf> {
    let mut out = vec![top.to_path_buf()];
    let mut i = 0;
    while i < out.len() {
        for e in fs::read_dir(&out[i]).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                out.push(e.path());
            }
        }
        i += 1;
    }
    out
}

#[test]
fn lane_code_grant_reaches_directories_created_or_renamed_during_the_walk() {
    let user = "foreman-lane";
    let all_dir_granted = |r: &FakeRunner, top: &Path| {
        let grants = r.grants();
        dirs_below(top)
            .into_iter()
            .all(|d| grants.contains(&(d, DIR_GRANT.to_owned())))
    };

    let dir = TempDir::new().unwrap();
    let mirrors = dir.path().canonicalize().unwrap().join("git/mirrors");
    let acme = mirrors.join("acme");
    fs::create_dir_all(&acme).unwrap();
    let created = acme.join("new.git/objects/ab");
    let mkdir: Hook = (
        acme.clone(),
        Box::new(move || fs::create_dir_all(created).unwrap()),
    );
    let r = FakeRunner::acl(None, Some(mkdir));
    OsWorkspaceAccessPreparer::with_runner_for_tests(r.clone(), None)
        .grant_lane_code_access(user, &[&mirrors])
        .unwrap();
    assert!(all_dir_granted(&r, &mirrors), "{:?}", r.grants());

    let bases = dir.path().canonicalize().unwrap().join("git/bases");
    let staging = bases.join("acme/app/.staging-x");
    fs::create_dir_all(staging.join("src")).unwrap();
    let (from, to) = (staging.clone(), bases.join("acme/app/abc"));
    let rename: Hook = (staging, Box::new(move || fs::rename(from, to).unwrap()));
    let first = FakeRunner::acl(None, Some(rename));
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(first.clone(), None);
    prep.grant_lane_code_access(user, &[&bases]).unwrap();
    first.calls.lock().unwrap().clear();
    prep.grant_lane_code_access(user, &[&bases]).unwrap();
    assert!(all_dir_granted(&first, &bases), "{:?}", first.grants());
    first.calls.lock().unwrap().clear();
    prep.grant_lane_code_access(user, &[&bases]).unwrap();
    assert!(first.grants().is_empty());

    let imported = dir.path().join("import");
    fs::create_dir(&imported).unwrap();
    fs::write(imported.join("new"), b"data").unwrap();
    let published = bases.join("acme/app/def");
    fs::rename(imported, &published).unwrap();
    prep.grant_lane_code_access(user, &[&bases]).unwrap();
    let grants = first.grants();
    assert!(grants.contains(&(published.join("new"), FILE_GRANT.to_owned())));
    assert!(grants.iter().all(|(p, _)| p.starts_with(&published)));
}

#[test]
fn restricted_deleter_handles_readonly_subdirs_and_never_masks_sudo_failure() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let (trash, outside) = (root.join("trash"), root.join("outside"));
    let (valid, sym) = (trash.join("e1"), trash.join("sym"));
    let ro_sub = valid.join("ro");
    for d in [&outside, &ro_sub] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(ro_sub.join("locked.txt"), "secret").unwrap();
    fs::set_permissions(&ro_sub, Permissions::from_mode(0o555)).unwrap();
    symlink(&outside, &sym).unwrap();
    let r = FakeRunner::recording();
    let del = OsRestrictedWorkspaceDeleter::with_runner(r.clone() as Arc<dyn CommandRunner>);
    for bad in ["root", "ROOT", "", "-u", "a..b", "bad user"] {
        assert!(matches!(
            del.delete_trash_entry(bad, &trash, &valid),
            Err(ForemandError::LaneIdentity { .. })
        ));
    }
    for bad in [&outside, &ro_sub, &sym] {
        assert!(matches!(
            del.delete_trash_entry("foreman-lane", &trash, bad),
            Err(ForemandError::WorkspaceProvision { .. })
        ));
    }
    assert!(r.calls.lock().unwrap().is_empty());
    let shell = FakeRunner::lane();
    let del = OsRestrictedWorkspaceDeleter::with_runner(shell.clone());
    del.delete_trash_entry("foreman-lane", &trash, &valid)
        .unwrap();
    assert!(!valid.exists());
    assert_eq!(
        shell.calls()[0].args[..5],
        ["-n", "-u", "foreman-lane", "--", ENV_BIN_PATH]
    );
    let empty = trash.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let broken_sudo = OsRestrictedWorkspaceDeleter::with_runner(FakeRunner::new(|_| {
        Ok(command_output(false, ""))
    }));
    assert!(
        broken_sudo
            .delete_trash_entry("foreman-lane", &trash, &empty)
            .is_err()
    );
    assert!(empty.exists());
}

#[test]
fn lane_exec_uses_standard_umask_with_private_caches() {
    let root = TempDir::new().unwrap();
    let cache_dir = root.path().canonicalize().unwrap().join("cache");
    fs::create_dir(&cache_dir).unwrap();
    fs::set_permissions(&cache_dir, Permissions::from_mode(0o711)).unwrap();

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_foremand"));
    cmd.args(["lane-exec", "--cache-dir"])
        .arg(&cache_dir)
        .args(["--", "/bin/sh", "-c", "umask"]);
    // SAFETY: umask(2) is async-signal-safe and the hook allocates nothing and takes no locks.
    unsafe {
        cmd.pre_exec(|| {
            umask(Mode::S_IRWXG | Mode::S_IRWXO);
            Ok(())
        });
    }
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let mask = String::from_utf8(output.stdout).unwrap();
    assert_eq!(u32::from_str_radix(mask.trim(), 8), Ok(0o022));
    for (name, _) in LANE_TOOLCHAIN_CACHES {
        let dir = cache_dir.join(name);
        let metadata = fs::metadata(&dir).unwrap();
        assert!(metadata.is_dir(), "{}", dir.display());
        assert_eq!(metadata.mode() & 0o7777, 0o700, "{}", dir.display());
    }

    let bare = std::process::Command::new(env!("CARGO_BIN_EXE_foremand"))
        .args(["lane-exec", "--", "sh", "-c", "printf ok"])
        .output()
        .unwrap();
    assert!(bare.status.success(), "{bare:?}");
    assert_eq!(bare.stdout, b"ok");

    let sigpipe = std::process::Command::new(env!("CARGO_BIN_EXE_foremand"))
        .args(["lane-exec", "--", "sh", "-c", "kill -PIPE $$"])
        .output()
        .unwrap();
    assert_eq!(sigpipe.status.signal(), Some(libc::SIGPIPE), "{sigpipe:?}");
}

#[test]
fn chown_tree_pinned_enforces_0700_rejects_hardlinks_and_preserves_symlink_targets() {
    let dir = TempDir::new().unwrap();
    let ws_root = dir.path().join("workspaces");
    let ws = ws_root.join("primary/acme/app/issue-1");
    let (outside, sub) = (dir.path().join("outside.txt"), ws.join("sub"));
    fs::write(&outside, "secret").unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o400)).unwrap();
    fs::create_dir_all(&sub).unwrap();
    fs::set_permissions(&ws, Permissions::from_mode(0o755)).unwrap();
    let reg = sub.join("f.txt");
    fs::write(&reg, "hi").unwrap();
    fs::set_permissions(&reg, Permissions::from_mode(0o444)).unwrap();
    symlink(&outside, sub.join("escape")).unwrap();
    let (uid, gid) = (unistd::geteuid().as_raw(), unistd::getegid().as_raw());
    let prep = OsWorkspaceAccessPreparer::default();
    let drop_ids = PrivilegeStrategy::DropUidGid {
        uid,
        gid,
        supplementary_gids: vec![],
    };
    prep.prepare_workspace_access(&ws, &ws_root, &drop_ids)
        .unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        (mode(&ws), mode(&reg), mode(&outside)),
        (0o700, 0o644, 0o400)
    );

    fs::hard_link(&outside, sub.join("hardlink.txt")).unwrap();
    assert!(matches!(
        prep.prepare_workspace_access(&ws, &ws_root, &drop_ids),
        Err(ForemandError::WorkspaceProvision { .. })
    ));
    assert!(matches!(
        prep.prepare_workspace_access(dir.path(), &ws_root, &drop_ids),
        Err(ForemandError::WorkspaceProvision { .. })
    ));
}

#[tokio::test]
async fn restricted_reclaim_moves_entries_aside_as_the_lane_user_within_its_account_root() {
    let dir = TempDir::new().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let ws_root = base.join("workspaces");
    let trash_root = base.join("trash");
    let account_root = ws_root.join("primary");
    let stage = account_root.join(STAGE_DIR_NAME);
    let repo = account_root.join("acme/app");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&trash_root).unwrap();
    fs::set_permissions(&trash_root, Permissions::from_mode(0o755)).unwrap();
    let read_only_tree = |root: &Path| {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file"), b"lane").unwrap();
        fs::set_permissions(root.join("sub"), Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(root, Permissions::from_mode(0o500)).unwrap();
    };
    read_only_tree(&stage.join("crashed"));
    let ws = repo.join("issue-1-a");
    read_only_tree(&ws);
    let sibling = repo.join("issue-2-b");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("keep"), b"sibling").unwrap();
    let swapped = repo.join("issue-3-c");
    symlink(&sibling, &swapped).unwrap();
    read_only_tree(&repo.join(".tmp-a-orphan"));
    fs::create_dir(repo.join(".tmp-a-live")).unwrap();
    symlink(&sibling, repo.join(".tmp-a-link")).unwrap();
    fs::create_dir(repo.join(".tmp-b-other")).unwrap();
    let outside = base.join("outside");
    fs::create_dir(&outside).unwrap();
    let routed_ws = ws_root.join("routed/acme/app/issue-5-e");
    fs::create_dir_all(&routed_ws).unwrap();
    symlink(&outside, ws_root.join("routed").join(STAGE_DIR_NAME)).unwrap();

    let shell = FakeRunner::lane();
    let deleter = Arc::new(OsRestrictedWorkspaceDeleter::with_runner(
        Arc::clone(&shell) as Arc<dyn CommandRunner>,
    ));
    let mgr = WorkspaceReclaimManager::start(
        &ws_root,
        &trash_root,
        &restricted_policy(),
        deleter.clone(),
    )
    .unwrap();
    mgr.drain().await.unwrap();
    assert!(fs::symlink_metadata(stage.join("crashed")).is_err());
    fs::remove_dir(&stage).unwrap();

    for (refused, account) in [
        (
            ws_root.join("routed/acme/app/issue-1-a"),
            LaneAccount::Primary,
        ),
        (repo.join("issue-1-a"), LaneAccount::Routed),
        (account_root.clone(), LaneAccount::Primary),
        (account_root.join("acme"), LaneAccount::Primary),
        (account_root.join(".123abc420"), LaneAccount::Primary),
        (account_root.join(".123abc4F"), LaneAccount::Primary),
        (account_root.join(".123abc42"), LaneAccount::Routed),
        (repo.clone(), LaneAccount::Primary),
        (ws.join("sub"), LaneAccount::Primary),
        (stage.join("acme/crashed"), LaneAccount::Primary),
    ] {
        let before = shell.calls().len();
        assert!(
            mgr.reclaim(&refused, account).await.is_err(),
            "{} as {account:?}",
            refused.display()
        );
        assert_eq!(shell.calls().len(), before, "{}", refused.display());
    }
    assert!(mgr.reclaim(&routed_ws, LaneAccount::Routed).await.is_err());
    assert!(routed_ws.is_dir());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

    assert!(mgr.reclaim(&ws, LaneAccount::Primary).await.unwrap());
    assert_eq!(
        fs::metadata(&stage).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(mgr.reclaim(&swapped, LaneAccount::Primary).await.is_err());
    assert!(swapped.is_symlink());
    assert!(
        mgr.reclaim_restricted_siblings(
            &ws,
            LaneAccount::Primary,
            ".tmp-a-",
            vec![".tmp-a-live".into()]
        )
        .await
        .unwrap()
        .is_err()
    );
    assert!(repo.join(".tmp-a-link").is_symlink());
    fs::remove_file(repo.join(".tmp-a-link")).unwrap();
    assert!(repo.join(".tmp-a-orphan").exists());
    assert!(
        !mgr.reclaim(&repo.join("issue-4-missing"), LaneAccount::Primary)
            .await
            .unwrap()
    );
    for expected in [true, false] {
        let keep = vec![".tmp-a-live".to_owned()];
        let res = mgr
            .reclaim_restricted_siblings(&ws, LaneAccount::Primary, ".tmp-a-", keep)
            .await;
        assert_eq!(res.map(Result::unwrap), Some(expected));
    }
    mgr.drain().await.unwrap();

    for gone in [&ws, &repo.join(".tmp-a-orphan")] {
        assert!(fs::symlink_metadata(gone).is_err(), "{}", gone.display());
    }
    assert!(repo.join(".tmp-a-live").is_dir());
    assert!(repo.join(".tmp-b-other").is_dir());
    let single = account_root.join(".123abc42");
    private_dir(&single);
    fs::write(single.join("result.json"), b"lane result").unwrap();
    assert_eq!(
        mgr.reclaim_and_read_file(&single, LaneAccount::Primary, "result.json")
            .await
            .unwrap(),
        LaneResultFile::Present("lane result".into())
    );
    assert!(!single.exists());
    private_dir(&single);
    assert!(mgr.reclaim(&single, LaneAccount::Primary).await.unwrap());
    assert!(!single.exists());

    let sweep_target = stage.join("short-tmp-sweep");
    let orphan = account_root.join(".123abc01");
    private_dir(&orphan);
    let kept = [
        ".123abc02",
        ".123abcxyz",
        ".123abc003",
        ".123abd01",
        "123abc03",
    ];
    for name in kept {
        private_dir(&account_root.join(name));
    }
    for prefix in ["", ".123ab", ".123abc0"] {
        assert!(
            deleter
                .stage_matching(
                    "foreman-lane-a",
                    &stage,
                    &sweep_target,
                    (&account_root, prefix, &[]),
                )
                .is_err()
        );
        assert!(orphan.is_dir());
    }
    assert!(
        deleter
            .stage_matching(
                "foreman-lane-a",
                &stage,
                &sweep_target,
                (&account_root, ".123abc", &[".123abc02"]),
            )
            .unwrap()
    );
    assert!(!orphan.exists());
    assert!(sweep_target.join(".123abc01").is_dir());
    for name in kept {
        assert!(account_root.join(name).is_dir());
    }
    deleter
        .delete_staged("foreman-lane-a", &[&sweep_target])
        .unwrap();
    mgr.drain().await.unwrap();
    assert_eq!(fs::read(sibling.join("keep")).unwrap(), b"sibling");
    assert_eq!(fs::read_dir(&stage).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&trash_root).unwrap().count(), 0);
    for call in shell.calls() {
        let args = &call.args;
        let user = if args
            .iter()
            .any(|a| names_account_path(&ws_root, "routed", a))
        {
            "foreman-lane-b"
        } else {
            "foreman-lane-a"
        };
        let lane_prefix = ["-n", "-u", user, "--", ENV_BIN_PATH];
        assert_eq!(&args[..lane_prefix.len()], lane_prefix, "{args:?}");
    }
    mgr.shutdown().await.unwrap();
}

#[test]
fn restricted_trash_deleter_unlinks_regular_files_and_rejects_special_files() {
    let dir = TempDir::new().unwrap();
    let trash_root = dir.path().join("trash");
    fs::create_dir_all(&trash_root).unwrap();
    fs::set_permissions(&trash_root, Permissions::from_mode(0o755)).unwrap();
    let runner = FakeRunner::recording();
    let deleter =
        OsRestrictedWorkspaceDeleter::with_runner(Arc::clone(&runner) as Arc<dyn CommandRunner>);

    let trash_reg = trash_root.join("orphan-reg");
    fs::write(&trash_reg, b"orphan").unwrap();
    deleter
        .delete_trash_entry("foreman-lane-a", &trash_root, &trash_reg)
        .unwrap();
    assert!(!trash_reg.exists());

    let trash_fifo = trash_root.join("orphan-fifo");
    unistd::mkfifo(&trash_fifo, Mode::from_bits_truncate(0o600)).unwrap();
    assert!(matches!(
        deleter.delete_trash_entry("foreman-lane-a", &trash_root, &trash_fifo),
        Err(ForemandError::WorkspaceProvision { .. })
    ));
    assert!(fs::symlink_metadata(&trash_fifo).is_ok());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[test]
fn write_lane_private_file_enforces_0600_confinement_and_stdin_sudo() {
    let dir = TempDir::new().unwrap();
    let ws_root = dir.path().join("workspaces");
    let lane_tmp = ws_root.join("primary/acme/app/.tmp-1");
    fs::create_dir_all(&lane_tmp).unwrap();
    let payload = br#"{"config":{"auto_merge":"squash"},"implementer":{"model":"gemini-4-neon"}}"#;

    let prep = OsWorkspaceAccessPreparer::new(None);
    let written = prep
        .write_lane_private_file(
            (&lane_tmp, "pair-launcher.json", payload),
            &ws_root,
            &PrivilegeStrategy::CurrentUser,
        )
        .unwrap();
    assert_eq!(written, lane_tmp.join("pair-launcher.json"));
    let meta = fs::symlink_metadata(&written).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&written).unwrap(), payload);

    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    assert!(
        prep.write_lane_private_file(
            (&outside, "pair-launcher.json", payload),
            &ws_root,
            &PrivilegeStrategy::CurrentUser,
        )
        .is_err()
    );
    for bad_name in ["", ".", "..", "../evil", "a/b", "-flag", "bad space"] {
        assert!(
            prep.write_lane_private_file(
                (&lane_tmp, bad_name, payload),
                &ws_root,
                &PrivilegeStrategy::CurrentUser,
            )
            .is_err(),
            "expected bad filename {bad_name:?} to be rejected"
        );
    }
    let symlink_dir = ws_root.join("primary/acme/app/.tmp-sym");
    std::os::unix::fs::symlink(&outside, &symlink_dir).unwrap();
    assert!(
        prep.write_lane_private_file(
            (&symlink_dir, "pair-launcher.json", payload),
            &ws_root,
            &PrivilegeStrategy::CurrentUser,
        )
        .is_err()
    );
    let outside_sub = outside.join("sub");
    fs::create_dir_all(&outside_sub).unwrap();
    let inter_sym = ws_root.join("primary/acme/inter-sym");
    std::os::unix::fs::symlink(&outside, &inter_sym).unwrap();
    assert!(
        prep.write_lane_private_file(
            (&inter_sym.join("sub"), "pair-launcher.json", payload),
            &ws_root,
            &PrivilegeStrategy::CurrentUser,
        )
        .is_err()
    );

    assert!(
        prep.write_lane_private_file((&lane_tmp, LAUNCHER, payload), &ws_root, &sudo_lane())
            .is_err()
    );
    let account = ws_root.canonicalize().unwrap().join("primary");
    let write_as_lane = |dir: &str, filename: &str| {
        let (dir, length) = (account.join(dir), payload.len().to_string());
        let (account, path) = (account.to_str().unwrap(), dir.to_str().unwrap());
        run_op(&["private", account, path, filename, &length], payload).map(|_| dir.join(filename))
    };
    symlink(&written, lane_tmp.join("trap")).unwrap();
    assert!(write_as_lane("acme/inter-sym/sub", LAUNCHER).is_err());
    assert!(write_as_lane("acme/app/.tmp-1", "trap").is_err());
    let shell_out = write_as_lane("acme/app/.tmp-1", "pair-launcher-2.json").unwrap();
    let meta = fs::symlink_metadata(&shell_out).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&shell_out).unwrap(), payload);
}

#[test]
fn code_grants_validate_all_roots_before_exposing_any_code() {
    for (mirrors_root, bases_root, allowed) in [
        ("git", "git", true),
        ("a/git", "b/git", true),
        ("git/bases", "git", false),
        ("git", "git/mirrors/owner", false),
        ("git", "git/.auth", false),
        ("alias/bases", "git", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("git")).unwrap();
        symlink(root.join("git"), root.join("alias")).unwrap();
        let mirror = root.join(mirrors_root);
        let bases = root.join(bases_root).join("bases");
        let auth = mirror.join(".auth");
        fs::create_dir_all(&auth).unwrap();
        fs::write(auth.join("synthetic"), b"fixture").unwrap();
        fs::create_dir_all(&bases).unwrap();
        let runner = FakeRunner::acl(None, None);
        let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None);
        let result =
            prep.grant_lane_code_access("foreman-lane", &[&mirror.join("mirrors"), &bases]);
        let grants = runner.grants();
        assert_eq!(result.is_ok(), allowed, "{mirrors_root} and {bases_root}");
        assert_eq!(grants.is_empty(), !allowed);
        assert!(grants.iter().all(|(p, _)| !p.starts_with(&auth)));
    }
}

#[test]
fn code_grants_reject_identity_aliases_before_running_commands() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let mirrors = base.join("store/parent/mirrors");
    let auth = base.join("store/parent/.auth");
    let bases = base.join("data/bases");
    for path in [&mirrors, &auth, &bases] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(auth.join("private"), b"fixture").unwrap();

    for (alias, original) in [
        (base.join("store/parent"), bases.clone()),
        (base.join("store"), bases.clone()),
        (mirrors.clone(), bases.clone()),
        (bases.clone(), auth.clone()),
        (base.join("data"), auth.clone()),
    ] {
        let runner = FakeRunner::acl(None, None);
        let location = alias.clone();
        let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None)
            .with_code_directory_identity_for_tests(move |path| {
                let meta = fs::metadata(if path == location { &original } else { path })?;
                Ok((meta.dev(), meta.ino()))
            });
        assert!(
            prep.grant_lane_code_access("foreman-lane", &[&mirrors, &bases])
                .is_err(),
            "{}",
            alias.display()
        );
        assert!(runner.calls().is_empty(), "{}", alias.display());
    }
}

#[test]
fn checkout_repair_never_changes_a_hard_link_or_symlink_target() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let ws = root.join("owner/repo/ws");
    let external = root.join("external");
    fs::create_dir_all(ws.join("sub")).unwrap();
    fs::write(&external, b"keep").unwrap();
    fs::set_permissions(&external, Permissions::from_mode(0o400)).unwrap();
    symlink(&external, ws.join("symlink")).unwrap();
    let file = ws.join("sub/file");
    fs::write(&file, b"local").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o444)).unwrap();
    let repair = || {
        run_workspace_op(
            &[
                "writable".into(),
                root.display().to_string(),
                ws.display().to_string(),
            ],
            io::empty(),
        )
    };
    repair().unwrap();
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644);
    assert_eq!(fs::metadata(&external).unwrap().mode() & 0o777, 0o400);
    fs::hard_link(&external, ws.join("sub/hard-link")).unwrap();
    let refused = repair().is_err();
    assert_eq!(fs::metadata(&external).unwrap().mode() & 0o777, 0o400);
    assert!(refused);
}

#[test]
fn grant_coalesces_concurrent_walks_and_detects_imported_repositories() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let code = root.join("mirrors");
    let alias = root.join("alias");
    symlink(&root, &alias).unwrap();
    let file = code.join("acme/one.git/HEAD");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"ref").unwrap();
    let runner = FakeRunner::acl(None, None);
    let prep = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None);
    let gate = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for path in [code.clone(), alias.join("mirrors")]
            .into_iter()
            .cycle()
            .take(4)
        {
            let (gate, prep) = (&gate, prep.clone());
            scope.spawn(move || {
                gate.wait();
                prep.grant_lane_code_access("foreman-lane", &[&path])
                    .unwrap();
            });
        }
    });
    let calls = runner.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.args.iter().any(|v| v.ends_with("/one.git/HEAD")))
            .count(),
        1
    );
    assert!(
        prep.grant_lane_code_access("foreman-lane", &[&code])
            .unwrap()
    );
    assert_eq!(runner.calls().len(), calls.len());
    runner.take_calls();
    for path in ["acme/two.git", "new/three.git", "acme/one.git"] {
        let dest = code.join(path);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        if dest.exists() {
            fs::rename(&dest, root.join("old")).unwrap();
        }
        let import = root.join("import");
        fs::create_dir(&import).unwrap();
        fs::write(import.join("HEAD"), b"import").unwrap();
        fs::rename(import, &dest).unwrap();
        assert!(
            !prep
                .grant_lane_code_access("foreman-lane", &[&code])
                .unwrap()
        );
        assert!(
            runner
                .grants()
                .contains(&(dest.join("HEAD"), FILE_GRANT.to_owned()))
        );
    }
}

#[test]
fn restricted_reclaim_rejects_linked_components() {
    let del = OsRestrictedWorkspaceDeleter::with_runner(FakeRunner::lane());
    let user = "foreman-lane";
    for link in [
        "primary/owner",
        "primary/owner/repo",
        "primary/owner/repo/ws",
        "primary",
        "primary/.trash",
        "primary/.trash/entry",
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ws = root.join("primary/owner/repo/ws");
        let stage = root.join("primary/.trash");
        let entry = stage.join("entry");
        let outside = root.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&entry).unwrap();
        fs::write(ws.join("keep"), b"safe").unwrap();
        fs::write(entry.join("keep"), b"safe").unwrap();
        let path = root.join(link);
        fs::rename(&path, &outside).unwrap();
        symlink(&outside, &path).unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o750)).unwrap();
        let independent = stage.join("unrelated");
        if path == entry {
            fs::create_dir(&independent).unwrap();
        }
        let refused = if link.contains(".trash") {
            del.delete_staged(user, &[&entry]).is_err() && del.sweep_stage(user, &stage).is_err()
        } else {
            del.stage_workspace(user, &stage, &ws, &stage.join("fresh"))
                .is_err()
                && del
                    .stage_matching(
                        user,
                        &stage,
                        &stage.join("other"),
                        (ws.parent().unwrap(), "ws", &[]),
                    )
                    .is_err()
        };
        let mode = fs::metadata(&outside).unwrap().mode() & 0o777;
        fs::set_permissions(&outside, Permissions::from_mode(0o700)).unwrap();
        assert!(refused, "{link}");
        if path == entry {
            assert!(
                !independent.exists(),
                "sweep must continue after a refused entry"
            );
        }
        assert_eq!(mode, 0o750);
        assert!(fs::symlink_metadata(path).unwrap().is_symlink());
        assert!(ws.join("keep").exists() && entry.join("keep").exists());
    }
}

#[test]
fn restricted_reclaim_repairs_locked_stage_and_nested_directories() {
    let del = OsRestrictedWorkspaceDeleter::with_runner(FakeRunner::lane());
    let user = "foreman-lane";
    for mode in [0o000, 0o500] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("primary");
        let ws = root.join("owner/repo/ws");
        let stage = root.join(".trash");
        let entry = stage.join("entry");
        fs::create_dir_all(&stage).unwrap();
        fs::create_dir_all(ws.join("sub/deep")).unwrap();
        fs::write(ws.join("sub/deep/file"), b"locked").unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        symlink(&outside, ws.join("escape")).unwrap();
        for dir in [
            ws.join("sub/deep"),
            ws.join("sub"),
            ws.clone(),
            stage.clone(),
        ] {
            fs::set_permissions(dir, Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(fs::metadata(&ws).unwrap().mode() & 0o777, mode);
        assert!(del.stage_workspace(user, &stage, &ws, &entry).unwrap());
        assert_eq!(fs::metadata(&stage).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&stage, Permissions::from_mode(mode)).unwrap();
        del.delete_staged(user, &[&entry]).unwrap();
        assert_eq!(fs::metadata(&stage).unwrap().mode() & 0o777, 0o700);
        assert!(!entry.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        fs::remove_dir(&stage).unwrap();
    }
}

const LANE_KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const ROUTE_KEY: &str = "OPENROUTER_API_KEY";
const LANE_TOKEN: &str = "synthetic-token-8b5d";
const LAUNCHER: &str = "pair-launcher.json";

struct RestrictedAccount {
    _tmp: TempDir,
    root: PathBuf,
    account: PathBuf,
    home: PathBuf,
    runner: Arc<FakeRunner>,
    access: OsWorkspaceAccessPreparer,
}

impl RestrictedAccount {
    fn new(run: impl Fn(&Call) -> ForemandResult<CommandOutput> + Send + Sync + 'static) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let account = root.join("primary");
        private_dir(&account);
        let home = root.join("home");
        let credentials = home.join(".config/foreman-lanes/model-env.json");
        fs::create_dir_all(credentials.parent().unwrap()).unwrap();
        fs::write(&credentials, format!(r#"{{"{LANE_KEY}":"{LANE_TOKEN}"}}"#)).unwrap();
        fs::set_permissions(&credentials, Permissions::from_mode(0o600)).unwrap();
        let runner = FakeRunner::new(run);
        let access = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None)
            .with_lane_home_for_tests(home.clone());
        Self {
            _tmp: tmp,
            root,
            account,
            home,
            runner,
            access,
        }
    }

    fn workspace(&self, name: &str) -> PathBuf {
        self.account.join("acme/app").join(name)
    }

    fn tmpdirs(&self, names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|name| self.account.join(name)).collect()
    }

    fn entries(&self) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for dir in [
            &self.account,
            &self.account.join("acme/app"),
            &self.account.join(".trash"),
        ] {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name().into_string().unwrap();
                if !matches!(name.as_str(), "acme" | ".trash") {
                    found.insert(name);
                }
            }
        }
        found
    }
}

fn launcher(key: &str, contents: &str) -> Option<LauncherRequest> {
    let credential_mode = match key {
        ROUTE_KEY => CredentialMode::Required,
        _ => CredentialMode::Optional,
    };
    Some(LauncherRequest {
        filename: LAUNCHER.into(),
        contents: contents.into(),
        credential_keys: vec![key.into()],
        credential_mode,
    })
}

#[test]
fn one_lane_command_creates_the_workspace_tmpdir_and_launcher() {
    let lane = RestrictedAccount::new(run_lane);
    let ws = lane.workspace("ws");
    let contents = r#"{"model":"gemini-4-neon"}"#;
    private_dir(&lane.account.join(".aaaaaa01"));
    let files = |names: &[&str]| LaneFilesRequest {
        tmpdirs: lane.tmpdirs(names),
        launcher: launcher(LANE_KEY, contents),
    };
    let launched = prepare_one(
        &lane.access,
        &lane.root,
        None,
        (&ws, files(&[".aaaaaa01", ".aaaaaa02", ".aaaaaa03"])),
    )
    .unwrap();
    let resumed = resume_one(
        &lane.access,
        &lane.root,
        (
            &ws,
            WorkspaceProvisioningMode::GitCow,
            files(&[".aaaaaa02", ".aaaaaa04"]),
        ),
    )
    .unwrap();
    for (created, name) in [(launched, ".aaaaaa02"), (resumed, ".aaaaaa04")] {
        let tmpdir = lane.account.join(name);
        let path = tmpdir.join(LAUNCHER);
        assert_eq!((mode(&tmpdir), mode(&path)), (0o700, 0o600));
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        assert_eq!(created.tmpdir, Some(tmpdir));
        assert_eq!(created.launcher, Some((path, Some(lane.home.clone()))));
    }
    assert!(!lane.account.join(".aaaaaa03").exists());

    let calls = lane.runner.calls();
    let ops: Vec<_> = calls.iter().map(|call| call.lane_args()).collect();
    let account = lane.account.to_str().unwrap();
    assert_eq!(
        ops,
        [["prepare-launch", account], ["prepare-resume", account]]
    );
    for call in &calls {
        let stdin = String::from_utf8(call.stdin.clone().unwrap()).unwrap();
        assert!(stdin.contains(LANE_KEY) && stdin.contains("gemini-4-neon"));
        assert!(!stdin.contains(LANE_TOKEN));
        assert!(!call.args.iter().any(|arg| arg.contains("gemini-4-neon")));
    }
}

#[test]
fn failed_lane_preparation_removes_only_what_it_created() {
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        MissingCredential,
        UnsafeLauncherPath,
        TmpdirsOccupied,
        WorkspaceOccupied,
        LauncherWithoutTmpdir,
    }
    use Fault::*;
    for (fault, stage) in [
        (MissingCredential, PrepareStage::LaneFiles),
        (UnsafeLauncherPath, PrepareStage::LaneFiles),
        (TmpdirsOccupied, PrepareStage::LaneFiles),
        (LauncherWithoutTmpdir, PrepareStage::LaneFiles),
        (WorkspaceOccupied, PrepareStage::Workspace),
    ] {
        for resume in [false, true] {
            if resume && fault == WorkspaceOccupied {
                continue;
            }
            let lane = RestrictedAccount::new(move |call| {
                let mut call = call.clone();
                if fault == UnsafeLauncherPath {
                    edit_request(&mut call, |request| {
                        request["files"]["launcher"]["filename"] = json!("../escape");
                    });
                }
                run_lane(&call)
            });
            let ws = lane.workspace("ws");
            if resume || fault == WorkspaceOccupied {
                fs::create_dir_all(&ws).unwrap();
                fs::write(ws.join("keep"), b"lane work").unwrap();
            }
            if fault == TmpdirsOccupied {
                private_dir(&lane.account.join(".aaaaaa01"));
                fs::write(lane.account.join(".aaaaaa01/keep"), b"other lane").unwrap();
            }
            let before = lane.entries();
            let key = if fault == MissingCredential {
                ROUTE_KEY
            } else {
                LANE_KEY
            };
            let files = LaneFilesRequest {
                tmpdirs: match fault {
                    LauncherWithoutTmpdir => Vec::new(),
                    _ => lane.tmpdirs(&[".aaaaaa01"]),
                },
                launcher: launcher(key, "{}"),
            };
            let result = if resume {
                resume_one(
                    &lane.access,
                    &lane.root,
                    (&ws, WorkspaceProvisioningMode::GitCow, files),
                )
            } else {
                prepare_one(&lane.access, &lane.root, None, (&ws, files))
            };
            let failure = result.unwrap_err();
            let occupied = matches!(fault, TmpdirsOccupied | WorkspaceOccupied);
            assert_eq!(
                matches!(failure.error, ForemandError::WorkspaceEntryExists(_)),
                occupied,
                "{failure:?}"
            );
            assert_eq!((failure.stage, failure.may_leave_files), (stage, false));
            assert!(!failure.error.to_string().contains(LANE_TOKEN));
            assert_eq!(lane.entries(), before, "resume={resume} {failure:?}");
            if before.contains("ws") {
                assert_eq!(fs::read(ws.join("keep")).unwrap(), b"lane work");
            }
        }
    }
}

fn failed_reply(kind: &str) -> Value {
    json!({"status": "failed", "stage": "workspace", "kind": kind, "message": "late"})
}

#[test]
fn unusable_helper_replies_leave_the_outcome_unknown() {
    type Tamper = fn(CommandOutput) -> ForemandResult<CommandOutput>;
    fn also_failed(out: &CommandOutput, kind: &str) -> ForemandResult<CommandOutput> {
        let failed = failed_reply(kind);
        Ok(command_output(true, format!("{}{failed}\n", out.stdout)))
    }
    let cases: [(&str, Tamper); 9] = [
        ("timed out", |_| {
            Err(io::Error::new(io::ErrorKind::TimedOut, "timed out").into())
        }),
        ("truncated", |out| {
            let half = out.stdout.len() / 2;
            Ok(command_output(true, &out.stdout[..half]))
        }),
        ("no output", |_| Ok(command_output(true, ""))),
        ("killed after the reply", |out| {
            Ok(command_output(false, out.stdout))
        }),
        ("ready twice", |out| {
            Ok(command_output(true, out.stdout.repeat(2)))
        }),
        ("ready, then failed", |out| also_failed(&out, "other")),
        ("ready, then already exists", |out| {
            also_failed(&out, "already_exists")
        }),
        ("foreign tmpdir", |out| {
            Ok(command_output(
                true,
                out.stdout.replace(".aaaaaa01", ".bbbbbb01"),
            ))
        }),
        ("foreign launcher", |out| {
            Ok(command_output(
                true,
                out.stdout.replace(LAUNCHER, "other.json"),
            ))
        }),
    ];
    for (case, tamper) in cases {
        let lane = RestrictedAccount::new(move |call| tamper(run_lane(call)?));
        let files = LaneFilesRequest {
            tmpdirs: lane.tmpdirs(&[".aaaaaa01"]),
            launcher: launcher(LANE_KEY, "{}"),
        };
        let ws = lane.workspace("ws");
        let launched = prepare_one(&lane.access, &lane.root, None, (&ws, files.clone()));
        fs::remove_dir_all(lane.account.join(".aaaaaa01")).unwrap();
        let mode = WorkspaceProvisioningMode::GitCow;
        let resumed = resume_one(&lane.access, &lane.root, (&ws, mode, files));
        for result in [launched, resumed] {
            let failure = result.expect_err(case);
            assert!(failure.may_leave_files, "{case}: {failure:?}");
        }
    }
}

#[test]
fn a_repeated_refusal_is_conclusive_only_for_an_existing_workspace() {
    for (occupied, conclusive) in [("acme/app/ws", true), (".aaaaaa01", false)] {
        let lane = RestrictedAccount::new(|call| {
            let mut out = run_lane(call)?;
            assert_eq!(out.exit_code, Some(3));
            out.stdout = out.stdout.repeat(2);
            Ok(out)
        });
        fs::create_dir_all(lane.account.join(occupied)).unwrap();
        let files = LaneFilesRequest {
            tmpdirs: lane.tmpdirs(&[".aaaaaa01"]),
            launcher: launcher(LANE_KEY, "{}"),
        };
        let ws = lane.workspace("ws");
        let failure = prepare_one(&lane.access, &lane.root, None, (&ws, files)).unwrap_err();
        let already_exists = matches!(failure.error, ForemandError::WorkspaceEntryExists(_));
        assert_eq!(
            (already_exists, failure.may_leave_files),
            (conclusive, !conclusive),
            "{occupied}: {failure:?}"
        );
    }
}

#[test]
fn a_ready_reply_without_the_requested_launcher_leaves_the_outcome_unknown() {
    let lane = RestrictedAccount::new(|_| {
        let ready = json!({"status": "ready", "tmpdir": null, "launcher_path": null});
        Ok(command_output(true, ready.to_string()))
    });
    let ws = lane.workspace("ws");
    let mode = WorkspaceProvisioningMode::GitCow;
    for (launcher, accepted) in [(launcher(LANE_KEY, "{}"), false), (None, true)] {
        let files = LaneFilesRequest {
            tmpdirs: Vec::new(),
            launcher,
        };
        for result in [
            prepare_one(&lane.access, &lane.root, None, (&ws, files.clone())),
            resume_one(&lane.access, &lane.root, (&ws, mode, files)),
        ] {
            match result {
                Ok(files) => assert!(accepted && files.tmpdir.is_none(), "{files:?}"),
                Err(failure) => assert!(!accepted && failure.may_leave_files, "{failure:?}"),
            }
        }
    }
}

#[test]
fn untrusted_batch_replies_leave_the_outcome_unknown_except_for_an_existing_workspace() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Outcome {
        Ready,
        Unknown,
        Refused(PrepareStage),
    }
    use Outcome::*;
    const WORKSPACE: Outcome = Refused(PrepareStage::Workspace);
    const TMPDIR: Outcome = Refused(PrepareStage::LaneFiles);
    type Tamper = fn(&mut CommandOutput);
    fn edit(out: &mut CommandOutput, edit: impl FnOnce(&mut Vec<Value>)) {
        let mut replies = serde_json::from_str(&out.stdout).unwrap();
        edit(&mut replies);
        out.stdout = json!(replies).to_string();
    }
    fn repeat(out: &mut CommandOutput, lane: usize) {
        edit(out, |replies| replies.push(replies[lane].clone()));
    }
    fn also_failed(out: &mut CommandOutput, lane: usize, kind: &str) {
        edit(out, |replies| {
            replies.push(json!({"id": replies[lane]["id"], "lane": failed_reply(kind)}));
        });
    }
    fn unexpected_lane(out: &mut CommandOutput) {
        let lane = json!({"status": "ready", "tmpdir": null, "launcher_path": null});
        edit(out, |replies| {
            replies.push(json!({"id": Uuid::new_v4(), "lane": lane}));
        });
    }
    let occupied = [None, Some("acme/app/second"), Some(".aaaaaa02")];
    let cases: [(&str, Tamper, Outcome, [Outcome; 3]); 13] = [
        ("intact", |_| {}, Ready, [Ready, WORKSPACE, TMPDIR]),
        (
            "failed exit",
            |out| out.success = false,
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "failed exit, truncated",
            |out| {
                out.success = false;
                out.stdout.truncate(out.stdout.len() / 2);
            },
            Unknown,
            [Unknown; 3],
        ),
        (
            "unexpected lane",
            unexpected_lane,
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "first missing",
            |out| edit(out, |replies| drop(replies.remove(0))),
            Unknown,
            [Ready, WORKSPACE, TMPDIR],
        ),
        (
            "first also failed",
            |out| also_failed(out, 0, "other"),
            Unknown,
            [Ready, WORKSPACE, TMPDIR],
        ),
        (
            "first also already exists",
            |out| also_failed(out, 0, "already_exists"),
            Unknown,
            [Ready, WORKSPACE, TMPDIR],
        ),
        (
            "failed exit, first also already exists",
            |out| {
                also_failed(out, 0, "already_exists");
                out.success = false;
            },
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "whole reply twice",
            |out| out.stdout = out.stdout.repeat(2),
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "second twice",
            |out| repeat(out, 1),
            Ready,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "failed exit, second twice",
            |out| {
                repeat(out, 1);
                out.success = false;
            },
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "unexpected lane, second twice",
            |out| {
                repeat(out, 1);
                unexpected_lane(out);
            },
            Unknown,
            [Unknown, WORKSPACE, Unknown],
        ),
        (
            "second also failed",
            |out| also_failed(out, 1, "other"),
            Ready,
            [Unknown; 3],
        ),
    ];
    for (case, tamper, first, second) in cases {
        for (occupied, second) in occupied.into_iter().zip(second) {
            let lane = RestrictedAccount::new(move |call| {
                let mut out = run_lane(call)?;
                tamper(&mut out);
                Ok(out)
            });
            if let Some(path) = occupied {
                fs::create_dir_all(lane.account.join(path)).unwrap();
            }
            let launches =
                [("first", ".aaaaaa01"), ("second", ".aaaaaa02")].map(|(name, tmpdir)| {
                    let files = LaneFilesRequest {
                        tmpdirs: lane.tmpdirs(&[tmpdir]),
                        launcher: launcher(LANE_KEY, "{}"),
                    };
                    restricted_launch(&lane.workspace(name), files)
                });
            let results = lane
                .access
                .prepare_restricted_launches(&lane.root, &sudo_lane(), None, &launches)
                .unwrap();
            let outcomes: Vec<_> = results
                .iter()
                .map(|result| match result {
                    Ok(_) => Ready,
                    Err(failure) if failure.may_leave_files => Unknown,
                    Err(failure) => {
                        assert!(matches!(
                            failure.error,
                            ForemandError::WorkspaceEntryExists(_)
                        ));
                        Refused(failure.stage)
                    }
                })
                .collect();
            assert_eq!(outcomes, [first, second], "{case}, occupied: {occupied:?}");
        }
    }
}

#[test]
fn batch_preparation_isolates_a_failed_lane_from_its_siblings() {
    let lane = RestrictedAccount::new(run_lane);
    for (case, tmpdir, key) in [
        ("credential", ".aaaaaa02", ROUTE_KEY),
        ("occupied", ".cccccc01", LANE_KEY),
    ] {
        let _ = fs::create_dir(lane.account.join(".cccccc01"));
        let before = lane.entries();
        let launches: Vec<_> = [
            (".aaaaaa01", LANE_KEY),
            (tmpdir, key),
            (".aaaaaa03", LANE_KEY),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (tmpdir, key))| {
            let files = LaneFilesRequest {
                tmpdirs: lane.tmpdirs(&[tmpdir]),
                launcher: launcher(key, "{}"),
            };
            restricted_launch(&lane.workspace(&format!("{case}-{index}")), files)
        })
        .collect();
        let results = lane
            .access
            .prepare_restricted_launches(&lane.root, &sudo_lane(), None, &launches)
            .unwrap();
        let calls = lane.runner.take_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].lane_args()[0], "prepare-batch");

        let [first, Err(failure), third] = results.as_slice() else {
            panic!("{case}: {results:?}");
        };
        assert_eq!(
            (failure.stage, failure.may_leave_files),
            (PrepareStage::LaneFiles, false)
        );
        assert_eq!(
            matches!(failure.error, ForemandError::WorkspaceEntryExists(_)),
            case == "occupied"
        );
        let mut expected = before;
        for (index, sibling, tmpdir) in [(0, first, ".aaaaaa01"), (2, third, ".aaaaaa03")] {
            let tmpdir = lane.account.join(tmpdir);
            assert_eq!(sibling.as_ref().unwrap().tmpdir.as_ref(), Some(&tmpdir));
            assert_eq!(fs::read(tmpdir.join(LAUNCHER)).unwrap(), b"{}");
            expected.insert(format!("{case}-{index}"));
            expected.insert(tmpdir.file_name().unwrap().to_str().unwrap().to_owned());
        }
        assert_eq!(lane.entries(), expected, "{case}");
        for tmpdir in [".aaaaaa01", ".aaaaaa03"] {
            fs::remove_dir_all(lane.account.join(tmpdir)).unwrap();
        }
    }
}

#[test]
fn batch_checks_out_different_repositories_at_once_within_a_low_open_file_limit() {
    const LANES: usize = 8;
    let lane = RestrictedAccount::new(run_lane);
    let deep: PathBuf = std::iter::repeat_n("d", 60).collect();
    let repositories: Vec<_> = ["one", "two"]
        .map(|name| {
            let (base, mirror) = (
                lane.root.join(format!("base-{name}")),
                lane.root.join(format!("mirror-{name}")),
            );
            prepare_checkout_fixture(&base, &mirror);
            for tree in [&base, &mirror] {
                fs::create_dir_all(tree.join(&deep)).unwrap();
                fs::write(tree.join(&deep).join("name"), name).unwrap();
            }
            git(&mirror, &["add", "."]);
            git(&mirror, &["commit", "-m", name]);
            let sha = git(&mirror, &["rev-parse", "HEAD"]);
            (name, base, mirror, sha)
        })
        .into();
    let spec = |tag: &str, index: usize| {
        let (_, base, mirror, sha) = &repositories[index % 2];
        json!({
            "workspace": lane.workspace(&format!("{tag}-{index}")),
            "checkout": {
                "base_tree": base, "mirror_path": mirror, "base_sha": sha,
                "origin_url": "https://example.invalid/acme/app.git",
            },
            "files": {"tmpdirs": [], "launcher": null},
        })
    };
    let run = |op: &str, request: &Value| {
        let mut helper = std::process::Command::new("/bin/sh")
            .args(["-c", "ulimit -Sn 48 && exec \"$@\"", "sh"])
            .args([env!("CARGO_BIN_EXE_foremand"), "workspace-op", op])
            .arg(&lane.account)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let stdin = helper.stdin.take().unwrap();
        serde_json::to_writer(stdin, request).unwrap();
        let output = helper.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };

    let batch: Vec<_> = (0..LANES)
        .map(|index| json!({"id": Uuid::new_v4(), "lane": spec("batch", index)}))
        .collect();
    let started = Instant::now();
    let replies = run("prepare-batch", &json!(batch));
    let elapsed = started.elapsed();
    eprintln!("prepare-batch: {LANES} checkouts in one command took {elapsed:?}");

    for (index, (entry, reply)) in batch.iter().zip(replies.as_array().unwrap()).enumerate() {
        assert_eq!(reply["id"], entry["id"]);
        assert_eq!(reply["lane"]["status"], "ready", "{reply}");
        let (name, _, _, sha) = &repositories[index % 2];
        let ws = lane.workspace(&format!("batch-{index}"));
        assert_eq!(git(&ws, &["rev-parse", "HEAD"]), *sha);
        assert_eq!(git(&ws, &["status", "--porcelain"]), "");
        assert_eq!(
            fs::read_to_string(ws.join(&deep).join("name")).unwrap(),
            *name
        );
    }
    assert_eq!(replies.as_array().unwrap().len(), LANES);
    assert_eq!(lane.entries().len(), LANES);
}

#[test]
fn malformed_prepare_requests_are_refused_without_echoing_them() {
    let lane = RestrictedAccount::new(run_lane);
    let account = lane.account.to_str().unwrap();
    for op in ["prepare-launch", "prepare-resume", "prepare-batch"] {
        for request in [
            r#"{"workspace":"secret-4d1c""#,
            r#"{"mode":"secret-4d1c"}"#,
            "7",
        ] {
            let error = run_op(&[op, account], request.as_bytes()).unwrap_err();
            assert!(!error.to_string().contains("secret-4d1c"), "{op}: {error}");
        }
    }
    assert!(lane.entries().is_empty());
}

struct CredentialHome {
    _tmp: TempDir,
    home: PathBuf,
    path: PathBuf,
    account: PathBuf,
    ws: PathBuf,
}

impl CredentialHome {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let account = home.join("workspaces/primary");
        fs::create_dir(home.join("workspaces")).unwrap();
        private_dir(&account);
        let ws = account.join("acme/app");
        fs::create_dir_all(&ws).unwrap();
        let path = home.join(".config/foreman-lanes/model-env.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        Self {
            _tmp: tmp,
            home,
            path,
            account,
            ws,
        }
    }

    fn write(&self, text: &str, mode: u32) {
        let _ = fs::remove_file(&self.path);
        fs::write(&self.path, text).unwrap();
        fs::set_permissions(&self.path, Permissions::from_mode(mode)).unwrap();
    }

    fn lane_exec(&self, flags: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_foremand"))
            .env_clear()
            .args(["lane-exec", "--home"])
            .arg(&self.home)
            .args(flags)
            .args(["--", ENV_BIN_PATH])
            .output()
            .unwrap()
    }

    /// Asserts that the three preparation paths and the real `lane-exec` agree.
    fn check(&self, mode: &str, key: &str, accepted: bool) {
        let label = format!("{mode} {key} accepted={accepted}");
        let args = [
            "private",
            self.account.to_str().unwrap(),
            self.ws.to_str().unwrap(),
            LAUNCHER,
            "2",
            self.home.to_str().unwrap(),
            mode,
            key,
        ];
        let request = LauncherRequest {
            filename: LAUNCHER.into(),
            contents: "{}".into(),
            credential_keys: vec![key.into()],
            credential_mode: serde_json::from_value(json!(mode)).unwrap(),
        };
        let tmpdir = self.account.join(".aaaaaa01");
        let _ = fs::remove_dir_all(&tmpdir);
        let resume_request = json!({
            "workspace": self.ws, "mode": "existing", "lane_home": self.home,
            "files": {
                "tmpdirs": [tmpdir],
                "launcher": request,
            },
        });
        let prepared = run_op(
            &["prepare-resume", self.account.to_str().unwrap()],
            resume_request.to_string().as_bytes(),
        );
        let direct = OsWorkspaceAccessPreparer::default()
            .with_lane_home_for_tests(self.home.clone())
            .write_launcher_file(
                &self.ws,
                &request,
                &self.home.join("workspaces"),
                &PrivilegeStrategy::DropUidGid {
                    uid: unistd::geteuid().as_raw(),
                    gid: unistd::getegid().as_raw(),
                    supplementary_gids: vec![],
                },
            );
        let flag = match mode {
            "required" => "--required-credential",
            _ => "--credential",
        };
        let started = self.lane_exec(&[flag, &format!("{key}=LANE_TARGET")]);
        assert_eq!(started.status.success(), accepted, "{label}: {started:?}");
        let mut errors = vec![String::from_utf8(started.stderr).unwrap()];
        for result in [
            run_op(&args, b"{}").map(drop),
            prepared.map(drop),
            direct.map(drop),
        ] {
            assert_eq!(result.is_ok(), accepted, "{label}: {result:?}");
            errors.extend(result.err().map(|err| err.to_string()));
        }
        for error in errors {
            assert!(!error.contains("5f1c"), "{label}: {error}");
        }
    }
}

#[test]
fn preparation_and_lane_exec_apply_the_same_credential_file_rules() {
    const CLAUDE: &str = "CLAUDE_CODE_OAUTH_TOKEN";
    const ROUTED: &str = "OPENROUTER_API_KEY";
    const OPENCODE: &str = "OPENCODE_API_KEY";
    let lane = CredentialHome::new();
    lane.check("optional", CLAUDE, true);
    assert_eq!(fs::read(lane.ws.join(LAUNCHER)).unwrap(), b"{}");
    lane.check("required", ROUTED, false);

    let mixed = r#"{"CLAUDE_CODE_OAUTH_TOKEN":"tok-5f1c","OPENROUTER_API_KEY":"or-5f1c"}"#;
    let single = r#"{"OPENROUTER_API_KEY":"or-5f1c"}"#;
    let multi = r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENCODE_API_KEY":"oc-5f1c"}"#;
    let duplicate = r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENROUTER_API_KEY":"or2-5f1c"}"#;
    for (text, file_mode, mode, key, accepted) in [
        (mixed, 0o600, "optional", CLAUDE, true),
        (single, 0o600, "optional", CLAUDE, true),
        (duplicate, 0o600, "optional", ROUTED, true),
        (mixed, 0o640, "optional", CLAUDE, false),
        (r#""tok-5f1c""#, 0o600, "optional", CLAUDE, false),
        (single, 0o600, "required", ROUTED, true),
        (multi, 0o600, "required", ROUTED, true),
        (multi, 0o600, "required", OPENCODE, true),
        (single, 0o600, "required", OPENCODE, false),
        (single, 0o644, "required", ROUTED, false),
        (duplicate, 0o600, "required", ROUTED, false),
        (r#"["or-5f1c"]"#, 0o600, "required", ROUTED, false),
        (
            r#"{"OPENROUTER_API_KEY":"or-5f1c""#,
            0o600,
            "required",
            ROUTED,
            false,
        ),
    ] {
        lane.write(text, file_mode);
        lane.check(mode, key, accepted);
    }
    for value in [
        r#""""#,
        r#"" ""#,
        r#""5f1c 5f1c""#,
        r#""5f1c\n""#,
        r#"["5f1c"]"#,
        "null",
    ] {
        for (mode, key) in [("optional", CLAUDE), ("required", ROUTED)] {
            lane.write(&format!(r#"{{"{key}":{value}}}"#), 0o600);
            lane.check(mode, key, false);
        }
    }
    for primary in foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV {
        for name in [(*primary).to_owned(), primary.to_ascii_lowercase()] {
            let text = json!({ROUTED: "or-5f1c", name: "tok-5f1c"}).to_string();
            lane.write(&text, 0o600);
            lane.check("required", ROUTED, false);
        }
    }

    let target = lane.home.join("elsewhere");
    lane.write(single, 0o600);
    fs::rename(&lane.path, &target).unwrap();
    symlink(&target, &lane.path).unwrap();
    lane.check("optional", ROUTED, false);
    lane.check("required", ROUTED, false);
}

#[test]
fn lane_exec_accepts_only_provider_keys_in_an_optional_routed_file() {
    let lane = CredentialHome::new();
    let absent = lane.lane_exec(&["--provider-keys-only"]);
    assert!(absent.status.success(), "{absent:?}");
    let valid = r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENCODE_API_KEY":"oc-5f1c"}"#;
    let primary = r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENAI_API_KEY":"tok-5f1c"}"#;
    let lowercase = r#"{"openai_api_key":"tok-5f1c"}"#;
    let duplicate = r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENROUTER_API_KEY":"or2-5f1c"}"#;
    let malformed = r#"{"OPENROUTER_API_KEY":"or-5f1c""#;
    for (text, file_mode, routed, optional) in [
        (valid, 0o600, true, true),
        ("{}", 0o600, true, true),
        (primary, 0o600, false, true),
        (lowercase, 0o600, false, true),
        (duplicate, 0o600, false, true),
        (malformed, 0o600, false, false),
        (r#"["or-5f1c"]"#, 0o600, false, false),
        ("", 0o600, false, false),
        (valid, 0o644, false, false),
    ] {
        lane.write(text, file_mode);
        for (flags, accepted) in [(&["--provider-keys-only"][..], routed), (&[], optional)] {
            let output = lane.lane_exec(flags);
            let expected = if accepted { 0 } else { 2 };
            assert_eq!(output.status.code(), Some(expected), "{text} {flags:?}");
            let shown = [output.stdout, output.stderr].concat();
            assert!(
                !String::from_utf8(shown).unwrap().contains("5f1c"),
                "{text}"
            );
        }
    }
    let target = lane.home.join("elsewhere");
    lane.write(valid, 0o600);
    fs::rename(&lane.path, &target).unwrap();
    symlink(&target, &lane.path).unwrap();
    let linked = lane.lane_exec(&["--provider-keys-only"]);
    assert_eq!(linked.status.code(), Some(2));
}

#[test]
fn lane_exec_injects_only_the_requested_provider_key() {
    let lane = CredentialHome::new();
    lane.write(
        r#"{"OPENROUTER_API_KEY":"or-5f1c","OPENCODE_API_KEY":"oc-5f1c","OPENKODO_API_KEY":"ok-5f1c"}"#,
        0o600,
    );
    for (key, value) in [
        ("OPENROUTER_API_KEY", "or-5f1c"),
        ("OPENCODE_API_KEY", "oc-5f1c"),
        ("OPENKODO_API_KEY", "ok-5f1c"),
    ] {
        for var in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            let output = lane.lane_exec(&["--required-credential", &format!("{key}={var}")]);
            assert!(output.status.success(), "{output:?}");
            let env = String::from_utf8(output.stdout).unwrap();
            let secrets: Vec<_> = env.lines().filter(|line| line.contains("5f1c")).collect();
            assert_eq!(secrets, [format!("{var}={value}")]);
            assert!(!env.contains("OPEN"), "{env}");
        }
    }
}

#[test]
fn lane_exec_refuses_invalid_or_contradictory_credential_mappings() {
    let lane = CredentialHome::new();
    lane.write(r#"{"OPENROUTER_API_KEY":"or-5f1c"}"#, 0o600);
    for mapping in [
        "OPENROUTER_API_KEY",
        "openrouter_api_key=ANTHROPIC_AUTH_TOKEN",
        "OPENROUTER_API_KEY=anthropic_auth_token",
        "=ANTHROPIC_AUTH_TOKEN",
        "OPENROUTER_API_KEY=",
        "1KEY=ANTHROPIC_AUTH_TOKEN",
        "OPENROUTER_API_KEY=A=B",
    ] {
        for flag in ["--credential", "--required-credential"] {
            let output = lane.lane_exec(&[flag, mapping]);
            assert_eq!(output.status.code(), Some(2), "{flag} {mapping}");
            assert!(output.stdout.is_empty(), "{flag} {mapping}");
        }
    }
    let mapping = "OPENROUTER_API_KEY=ANTHROPIC_AUTH_TOKEN";
    let mixed = lane.lane_exec(&["--credential", mapping, "--required-credential", mapping]);
    assert_eq!(mixed.status.code(), Some(2));
    assert!(mixed.stdout.is_empty());
}

#[test]
fn workspace_op_resume_distinguishes_missing_existing_and_creating() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let account = root.join("primary");
    private_dir(&account);
    let runner = FakeRunner::new(|call| {
        let mut out = run_lane(call)?;
        out.stdout = format!("sudo banner\n{}  \n", out.stdout);
        Ok(out)
    });
    let access = OsWorkspaceAccessPreparer::with_runner_for_tests(runner.clone(), None);
    let ws = account.join("owner/repo/ws");
    let resume = |mode: WorkspaceProvisioningMode| {
        resume_one(&access, &root, (&ws, mode, Default::default())).map_err(|failure| failure.error)
    };

    let run = |account: &Path, mode: &str, ws: &Path| {
        run_op(
            &[
                "resume",
                account.to_str().unwrap(),
                mode,
                ws.to_str().unwrap(),
            ],
            b"",
        )
    };
    assert_eq!(
        run(&account, "existing", &ws).unwrap(),
        (WorkspaceOpStatus::Missing, String::new())
    );
    let missing = resume(WorkspaceProvisioningMode::GitCow).unwrap_err();
    assert!(
        matches!(missing, ForemandError::WorkspaceProvision { reason } if reason.ends_with("no longer exists"))
    );
    assert!(!account.join("owner").exists());
    resume(WorkspaceProvisioningMode::EmptyDirForTests).unwrap();
    for dir in [
        account.join("owner"),
        account.join("owner/repo"),
        ws.clone(),
    ] {
        assert_eq!(mode(&dir), 0o700);
    }
    let git = ws.join(".git");
    private_dir(&git);
    resume(WorkspaceProvisioningMode::GitCow).unwrap();
    assert_eq!(runner.calls().len(), 3);
    if !unistd::geteuid().is_root() {
        for locked in [&ws, &git] {
            fs::set_permissions(locked, Permissions::from_mode(0o500)).unwrap();
            let denied = run(&account, "existing", &ws).is_err();
            fs::set_permissions(locked, Permissions::from_mode(0o700)).unwrap();
            assert!(denied, "{}", locked.display());
        }
    }

    #[cfg(target_os = "macos")]
    {
        let alias = root.join("alias");
        symlink(&root, &alias).unwrap();
        private_dir(&root.join("workspaces"));
        let account = alias.join("workspaces/primary");
        private_dir(&account);
        let ws = account.join("owner/repo/ws");
        assert_eq!(
            account.canonicalize().unwrap(),
            root.join("workspaces/primary")
        );
        assert_eq!(
            run(&account, "create", &ws).unwrap().0,
            WorkspaceOpStatus::Done
        );
        assert_eq!(
            run(&account, "existing", &ws).unwrap().0,
            WorkspaceOpStatus::Done
        );
    }
}

#[test]
fn resuming_a_missing_workspace_exits_1_and_prints_only_the_reply_of_that_operation() {
    let lane = RestrictedAccount::new(run_lane);
    let (account, ws) = (lane.account.to_str().unwrap(), lane.workspace("absent"));
    let request = json!({"workspace": ws, "mode": "existing", "files": {"tmpdirs": []}});
    let run = |args: &[&str]| {
        let args = [&["workspace-op"], args].concat();
        OsCommandRunner::default()
            .run_with_stdin(
                env!("CARGO_BIN_EXE_foremand"),
                &paths(&args),
                request.to_string().as_bytes(),
            )
            .unwrap()
    };
    let prepared = run(&["prepare-resume", account]);
    assert_eq!(prepared.exit_code, Some(1));
    assert_eq!(
        serde_json::from_str::<Value>(&prepared.stdout).unwrap(),
        json!({"status": "missing"})
    );
    let resumed = run(&["resume", account, "existing", ws.to_str().unwrap()]);
    assert_eq!(
        (resumed.exit_code, resumed.stdout.as_str()),
        (Some(1), "missing\n")
    );
    assert!(lane.entries().is_empty());
}

#[test]
fn restricted_resume_refuses_symlinks_and_other_partitions_before_creating_directories() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let access = OsWorkspaceAccessPreparer::with_runner_for_tests(FakeRunner::lane(), None);
    for account in ["primary", "routed"] {
        private_dir(&root.join(account));
    }
    let outside = root.join("routed");
    symlink(&outside, root.join("primary/linked")).unwrap();
    let repo = root.join("primary/acme/app");
    fs::create_dir_all(&repo).unwrap();
    symlink(&outside, repo.join("leaf")).unwrap();
    fs::create_dir(repo.join("git-link")).unwrap();
    symlink(outside.join("missing"), repo.join("git-link/.git")).unwrap();
    fs::create_dir(repo.join("git-file")).unwrap();
    fs::write(repo.join("git-file/.git"), b"worktree pointer").unwrap();
    for rel in [
        "primary/linked/app/ws",
        "primary/acme/app/leaf",
        "primary/acme/app/git-link",
        "primary/acme/app/git-file",
        "routed/acme/app/ws",
        "primary/../routed/app/ws",
        "primary/.trash/app/ws",
        "primary/.TRASH/app/ws",
    ] {
        for mode in [
            WorkspaceProvisioningMode::EmptyDirForTests,
            WorkspaceProvisioningMode::GitCow,
        ] {
            assert!(
                resume_one(&access, &root, (&root.join(rel), mode, Default::default())).is_err(),
                "{rel}",
            );
        }
    }
    assert!(fs::read_dir(outside).unwrap().next().is_none());
}

#[test]
fn workspace_op_exists_includes_dangling_symlinks_and_rejects_missing_paths() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let file = root.join("file name ending in carriage return\r");
    let directory = root.join("dir");
    let missing = root.join("missing");
    let link = root.join("link");
    let dangling = root.join("dangling");
    fs::write(&file, b"fixture").unwrap();
    fs::create_dir(&directory).unwrap();
    symlink(&file, &link).unwrap();
    symlink(&missing, &dangling).unwrap();
    let present = [&file, &directory, &link, &dangling];
    let input = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        file.display(),
        directory.display(),
        link.display(),
        missing.display(),
        dangling.display()
    );
    let (status, found) = run_op(&["exists"], input.as_bytes()).unwrap();
    assert_eq!(status, WorkspaceOpStatus::Done);
    assert_eq!(
        found
            .split_terminator('\n')
            .map(Path::new)
            .collect::<Vec<_>>(),
        present
    );

    let runner = FakeRunner::lane();
    let deleter = OsRestrictedWorkspaceDeleter::with_runner(runner.clone());
    let asked = [&file, &directory, &link, &missing, &dangling].map(PathBuf::as_path);
    let returned: HashSet<_> = deleter
        .existing_paths("foreman-lane", &asked)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(returned, present.into_iter().cloned().collect());
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].lane_args(), ["exists"]);
}

#[test]
fn existence_queries_bound_echoed_bytes_and_collect_every_batch() {
    let echo = FakeRunner::new(|call| {
        assert_eq!(call.lane_args(), ["exists"]);
        let input = call.stdin.as_ref().unwrap();
        assert!(input.len() < MAX_COMMAND_STDOUT_BYTES);
        Ok(command_output(
            true,
            String::from_utf8(input.clone()).unwrap(),
        ))
    });
    let del = OsRestrictedWorkspaceDeleter::with_runner(echo.clone());
    let files: Vec<_> = (0..4096)
        .map(|i| PathBuf::from(format!("/primary/org/repo/{i:04}-{}", "é".repeat(117))))
        .collect();
    let refs: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    for set in [&refs[..2], &refs[..]] {
        let found = del.existing_paths("foreman-lane", set).unwrap();
        assert_eq!(found.len(), set.len());
        let found: HashSet<_> = found.iter().map(PathBuf::as_path).collect();
        assert!(set.iter().all(|p| found.contains(p)));
        assert_eq!(echo.take_calls().len() == 1, set.len() == 2);
    }
}

#[test]
fn command_rejects_oversized_stdout_and_stderr() {
    let runner = OsCommandRunner::default();
    let oversized = |limit: usize| paths(&["-c", &(limit + 1).to_string(), "/dev/zero"]);
    assert!(
        runner
            .run("/usr/bin/head", &oversized(MAX_COMMAND_STDOUT_BYTES))
            .is_err()
    );

    let tmp = TempDir::new().unwrap();
    let program = tmp.path().join("write-stderr");
    fs::write(&program, "#!/bin/sh\nexec /usr/bin/head \"$@\" >&2\n").unwrap();
    fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
    let stderr = runner.run(
        program.to_str().unwrap(),
        &oversized(MAX_COMMAND_STDERR_BYTES),
    );
    assert!(matches!(stderr, Err(ForemandError::Io(e)) if e.kind() == io::ErrorKind::InvalidData));
}

fn restricted_policy() -> LaneIdentityPolicy {
    LaneIdentityPolicy::RestrictedUsers {
        primary_user: "foreman-lane-a".to_owned(),
        routed_user: "foreman-lane-b".to_owned(),
        wrapper_path: None,
        signal_authority: SudoSignalAuthority::default(),
    }
}

struct LookupDeleter {
    primary: Result<Option<u32>, ()>,
    routed: Result<Option<u32>, ()>,
    inner: OsRestrictedWorkspaceDeleter,
}

impl RestrictedWorkspaceDeleter for LookupDeleter {
    fn resolve_user_uid(&self, user: &str) -> Result<Option<u32>, foreman_ipc::IpcError> {
        match user {
            "foreman-lane-a" => self.primary,
            "foreman-lane-b" => self.routed,
            _ => panic!("unexpected user {user}"),
        }
        .map_err(|()| foreman_ipc::IpcError::Io(io::Error::other("lookup failed")))
    }

    fn delete_trash_entry(&self, user: &str, root: &Path, entry: &Path) -> ForemandResult<()> {
        self.inner.delete_trash_entry(user, root, entry)
    }

    fn stage_workspace(
        &self,
        user: &str,
        stage: &Path,
        ws: &Path,
        dest: &Path,
    ) -> ForemandResult<bool> {
        self.inner.stage_workspace(user, stage, ws, dest)
    }

    fn stage_matching(
        &self,
        user: &str,
        stage: &Path,
        dest: &Path,
        entries: (&Path, &str, &[&str]),
    ) -> ForemandResult<bool> {
        self.inner.stage_matching(user, stage, dest, entries)
    }

    fn delete_staged(&self, user: &str, entries: &[&Path]) -> ForemandResult<()> {
        self.inner.delete_staged(user, entries)
    }

    fn sweep_stage(&self, user: &str, stage: &Path) -> ForemandResult<()> {
        self.inner.sweep_stage(user, stage)
    }

    fn sweep_stage_excluding(&self, user: &str, stage: &Path, prefix: &str) -> ForemandResult<()> {
        self.inner.sweep_stage_excluding(user, stage, prefix)
    }

    fn existing_paths(&self, user: &str, paths: &[&Path]) -> ForemandResult<Vec<PathBuf>> {
        self.inner.existing_paths(user, paths)
    }
}

#[tokio::test]
async fn restricted_reclaimer_requires_only_primary_and_rejects_untrusted_accounts() {
    let founder = unistd::geteuid().as_raw();
    let valid = Ok(Some(if founder == 1 { 2 } else { 1 }));
    for (case, primary, routed, allowed) in [
        ("primary only", valid, Ok(None), true),
        ("primary missing", Ok(None), valid, false),
        ("primary lookup error", Err(()), valid, false),
        ("primary root", Ok(Some(0)), valid, false),
        ("routed lookup error", valid, Err(()), false),
        ("routed root", valid, Ok(Some(0)), false),
        ("routed founder", valid, Ok(Some(founder)), false),
        ("both present", valid, valid, true),
    ] {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("workspaces");
        let primary_ws = root.join("primary/acme/app/ws");
        let routed_ws = root.join("routed/acme/app/ws");
        let staged = root.join("routed").join(STAGE_DIR_NAME).join("leftover");
        for path in [&primary_ws, &routed_ws, &staged] {
            fs::create_dir_all(path).unwrap();
        }
        let shell = FakeRunner::lane();
        let result = WorkspaceReclaimManager::start(
            &root,
            &base.join("trash"),
            &restricted_policy(),
            Arc::new(LookupDeleter {
                primary,
                routed,
                inner: OsRestrictedWorkspaceDeleter::with_runner(shell.clone()),
            }),
        );
        if !allowed {
            assert!(
                matches!(result, Err(ForemandError::LaneIdentity { .. })),
                "{case}"
            );
            continue;
        }
        let manager = result.unwrap_or_else(|err| panic!("{case}: {err}"));
        manager.drain().await.unwrap();
        let found = manager
            .existing_workspaces(&[
                (primary_ws.clone(), LaneAccount::Primary),
                (routed_ws.clone(), LaneAccount::Routed),
            ])
            .await;
        assert!(found.contains(&primary_ws));
        let has_routed = routed == valid;
        assert_eq!(found.contains(&routed_ws), has_routed);
        assert_eq!(staged.exists(), !has_routed);
        let reclaim = manager.reclaim(&routed_ws, LaneAccount::Routed).await;
        if has_routed {
            assert!(reclaim.unwrap());
        } else {
            assert!(matches!(reclaim, Err(ForemandError::LaneIdentity { .. })));
            assert!(matches!(
                manager
                    .reclaim_restricted_siblings(&routed_ws, LaneAccount::Routed, ".tmp-", vec![])
                    .await,
                Some(Err(ForemandError::LaneIdentity { .. }))
            ));
            assert!(
                shell
                    .calls()
                    .iter()
                    .all(|call| !call.args.iter().any(|a| a == "foreman-lane-b"))
            );
        }
        manager.shutdown().await.unwrap();
    }
}

#[test]
fn restricted_stage_reads_only_bounded_regular_lane_results() {
    use LaneResultFile::{Absent, Invalid, Present};
    use LaneResultFileError::{InvalidKind, InvalidUtf8, Oversize};

    let filename = "foreman-result.json";
    let text = format!("\nstaged\n{}", "x".repeat(65_536 - "\nstaged\n".len()));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let stage = root.join(".trash");
    let runner = FakeRunner::lane();
    let deleter = OsRestrictedWorkspaceDeleter::with_runner(runner.clone());
    let outside = root.join("outside");
    fs::write(&outside, "outside").unwrap();
    for (name, expected) in [
        ("present", Present(text.clone())),
        ("absent", Absent),
        ("symlink", Invalid(InvalidKind)),
        ("fifo", Invalid(InvalidKind)),
        ("directory", Invalid(InvalidKind)),
        ("oversize", Invalid(Oversize)),
        ("invalid-utf8", Invalid(InvalidUtf8)),
    ] {
        let ws = root.join("owner/repo").join(name);
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join(filename);
        match name {
            "present" => fs::write(&file, &text).unwrap(),
            "symlink" => symlink(&outside, &file).unwrap(),
            "fifo" => create_fifo(&file).unwrap(),
            "directory" => fs::create_dir(&file).unwrap(),
            "oversize" => fs::write(&file, format!("{text}x")).unwrap(),
            "invalid-utf8" => fs::write(&file, [0xff]).unwrap(),
            _ => {}
        }
        let dest = stage.join(name);
        let result = deleter
            .stage_workspace_and_read_file("foreman-lane", &stage, &dest, (&ws, filename))
            .unwrap();
        assert_eq!(result, Some(expected), "{name}");
        assert!(!ws.exists() && dest.is_dir());
        let calls = runner.take_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].lane_args()[0], "stage-read");
    }
    assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
}

#[tokio::test]
async fn blocked_stage_allows_shutdown_to_take_the_backend() {
    let tmp = TempDir::new().unwrap();
    let (entered, wait) = oneshot::channel();
    let entered = Mutex::new(Some(entered));
    let release = Arc::new(Barrier::new(2));
    let gate = release.clone();
    let runner = FakeRunner::new(move |call| {
        if call.lane_args()[0] == "stage" {
            entered.lock().unwrap().take().unwrap().send(()).unwrap();
            gate.wait();
        }
        run_lane(call)
    });
    let root = tmp.path().join("ws");
    let mgr = Arc::new(
        WorkspaceReclaimManager::start(
            &root,
            &tmp.path().join("trash"),
            &restricted_policy(),
            Arc::new(OsRestrictedWorkspaceDeleter::with_runner(runner)),
        )
        .unwrap(),
    );
    mgr.drain().await.unwrap();
    let ws = root.join("primary/owner/repo/ws");
    fs::create_dir_all(&ws).unwrap();
    let handle = mgr.clone();
    let stage_ws = ws.clone();
    let stage = tokio::spawn(async move { handle.reclaim(&stage_ws, LaneAccount::Primary).await });
    wait.await.unwrap();
    let shutdown = mgr.shutdown();
    tokio::pin!(shutdown);
    let pending = tokio::select! {
        biased;
        _ = &mut shutdown => false,
        _ = std::future::ready(()) => true,
    };
    let released_backend = tokio::select! {
        biased;
        result = mgr.reclaim(&ws, LaneAccount::Primary) => matches!(result, Ok(false)),
        _ = std::future::ready(()) => false,
    };
    release.wait();
    assert!(pending && released_backend);
    assert!(stage.await.unwrap().unwrap());
    shutdown.await.unwrap();
}

#[tokio::test]
async fn startup_sweep_precedes_staging() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("ws");
    let ws = root.join("primary/owner/repo/ws");
    let sibling = ws.with_file_name(".tmp-old");
    fs::create_dir_all(&sibling).unwrap();
    let (entered, wait) = oneshot::channel();
    let entered = Mutex::new(Some(entered));
    let release = Arc::new(Barrier::new(2));
    let gate = release.clone();
    let runner = FakeRunner::new(move |call| {
        if call.lane_args()[0] == "sweep" {
            entered.lock().unwrap().take().unwrap().send(()).unwrap();
            gate.wait();
        }
        run_lane(call)
    });
    let mgr = WorkspaceReclaimManager::start(
        &root,
        &tmp.path().join("trash"),
        &restricted_policy(),
        Arc::new(OsRestrictedWorkspaceDeleter::with_runner(runner.clone())),
    )
    .unwrap();
    wait.await.unwrap();
    let stage = mgr.reclaim_restricted_siblings(&ws, LaneAccount::Primary, ".tmp-", vec![]);
    tokio::pin!(stage);
    let pending = tokio::select! {
        biased;
        _ = &mut stage => false,
        _ = std::future::ready(()) => true,
    };
    let still_exists = sibling.exists();
    let shutdown = mgr.shutdown();
    tokio::pin!(shutdown);
    let shutdown_pending = tokio::select! {
        biased;
        _ = &mut shutdown => false,
        _ = std::future::ready(()) => true,
    };
    let released_backend = tokio::select! {
        biased;
        result = mgr.reclaim(&ws, LaneAccount::Primary) => matches!(result, Ok(false)),
        _ = std::future::ready(()) => false,
    };
    release.wait();
    assert!(pending && still_exists && shutdown_pending);
    assert!(
        released_backend,
        "staging held the backend while waiting for the sweep"
    );
    assert!(stage.await.unwrap().unwrap());
    shutdown.await.unwrap();
    assert!(!sibling.exists());
    let ops: Vec<_> = runner
        .calls()
        .into_iter()
        .map(|call| call.lane_args()[0].clone())
        .collect();
    assert_eq!(ops, ["sweep", "stage", "delete"]);
}

#[tokio::test]
async fn startup_sweep_reaps_abandoned_provisions_and_preserves_a_live_checkout() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspaces");
    let stage = root.join("primary/.trash");
    let abandoned = stage.join(format!("provision-{}", uuid::Uuid::new_v4().simple()));
    let live = stage.join(format!("provision-{}", uuid::Uuid::new_v4().simple()));
    for path in [&abandoned, &live] {
        fs::create_dir_all(path.join("checkout/.git")).unwrap();
        fs::write(path.join("checkout/.git/HEAD"), b"fixture").unwrap();
    }
    let lock = Flock::lock(fs::File::open(&live).unwrap(), FlockArg::LockExclusive).unwrap();
    let start = || {
        WorkspaceReclaimManager::start(
            &root,
            &tmp.path().join("trash"),
            &restricted_policy(),
            Arc::new(OsRestrictedWorkspaceDeleter::with_runner(FakeRunner::lane())),
        )
        .unwrap()
    };
    let manager = start();
    manager.drain().await.unwrap();
    assert!(!abandoned.exists());
    assert!(live.join("checkout/.git/HEAD").exists());
    manager.shutdown().await.unwrap();

    drop(lock);
    let restarted = start();
    restarted.drain().await.unwrap();
    assert!(!live.exists());
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn detached_helpers_cannot_reap_live_staging_containers() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("ws");
    let trash = tmp.path().join("trash");
    let ws = root.join("primary/owner/repo/ws");
    let old = root.join("primary/.trash/legacy");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(ws.with_file_name(".tmp-old")).unwrap();
    let (sweep_tx, sweep_rx) = oneshot::channel();
    let (stage_tx, stage_rx) = oneshot::channel();
    let (sweep_tx, stage_tx) = (Mutex::new(Some(sweep_tx)), Mutex::new(Some(stage_tx)));
    let deletes = Arc::new(AtomicUsize::new(0));
    let tally = deletes.clone();
    let delayed = FakeRunner::new(move |call| {
        let op = call.lane_args();
        match op[0].as_str() {
            "sweep" => sweep_tx
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(op.to_vec())
                .unwrap(),
            "stage" if op.len() == 4 => {
                run_workspace_op(op, io::empty())?;
                return Ok(command_output(false, ""));
            }
            "stage" => {
                run_workspace_op(op, io::empty())?;
                stage_tx
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(Path::new(&op[1]).join(&op[2]))
                    .unwrap();
            }
            "delete" => {
                tally.fetch_add(1, Ordering::Relaxed);
                return run_lane(call);
            }
            _ => unreachable!(),
        }
        Err(io::Error::from(io::ErrorKind::TimedOut).into())
    });
    let start = |runner: Arc<dyn CommandRunner>| {
        WorkspaceReclaimManager::start(
            &root,
            &trash,
            &restricted_policy(),
            Arc::new(OsRestrictedWorkspaceDeleter::with_runner(runner)),
        )
        .unwrap()
    };
    let manager = start(delayed);
    let (resume_sweep, wait_sweep) = oneshot::channel();
    let sweep = tokio::spawn(async move {
        let args = sweep_rx.await.unwrap();
        wait_sweep.await.unwrap();
        run_workspace_op(&args, io::empty()).unwrap();
    });
    let (resume_stage, wait_stage) = oneshot::channel();
    let stage = tokio::spawn(async move {
        let dest = stage_rx.await.unwrap();
        wait_stage.await.unwrap();
        fs::write(dest.join("last"), b"finished").map(|_| dest)
    });
    assert!(
        manager
            .reclaim_restricted_siblings(&ws, LaneAccount::Primary, ".tmp-", vec![])
            .await
            .unwrap()
            .is_err()
    );
    manager.drain().await.unwrap();
    resume_sweep.send(()).unwrap();
    sweep.await.unwrap();
    resume_stage.send(()).unwrap();
    let dest = stage.await.unwrap().unwrap();
    assert_eq!(deletes.load(Ordering::Relaxed), 0);
    assert!(!old.exists());
    fs::create_dir(&ws).unwrap();
    assert!(manager.reclaim(&ws, LaneAccount::Primary).await.is_err());
    manager.drain().await.unwrap();
    assert_eq!(deletes.load(Ordering::Relaxed), 1);
    assert!(dest.join("last").exists());
    manager.shutdown().await.unwrap();
    start(FakeRunner::lane()).shutdown().await.unwrap();
    assert!(!dest.exists());
}

#[cfg(target_os = "macos")]
type BeforeLane = Box<dyn FnOnce(&mut Call) + Send>;

#[cfg(target_os = "macos")]
struct SnapshotFixture {
    _bases: SealedBases,
    lane: RestrictedAccount,
    repo: TestGitRepo,
    git_root: PathBuf,
    mirror: PathBuf,
    base: PathBuf,
    sha: String,
    before_lane: Arc<Mutex<Option<BeforeLane>>>,
    lane_stderr: Arc<Mutex<String>>,
    stages: Mutex<Vec<ProvisionStages>>,
}

#[cfg(target_os = "macos")]
impl SnapshotFixture {
    const ORIGIN: &str = "https://example.invalid/acme/app.git";

    async fn new() -> Arc<Self> {
        let lane_stderr = Arc::new(Mutex::new(String::new()));
        let before_lane = Arc::new(Mutex::new(None::<BeforeLane>));
        let (seen, hook) = (Arc::clone(&lane_stderr), Arc::clone(&before_lane));
        let lane = RestrictedAccount::new(move |call| {
            let mut call = call.clone();
            if let Some(hook) = hook.lock().unwrap().take() {
                hook(&mut call);
            }
            let out = run_lane(&call)?;
            *seen.lock().unwrap() = out.stderr.clone();
            Ok(out)
        });
        let repo = TestGitRepo::empty();
        repo.write_exec_file("bin/run", b"#!/bin/sh\n");
        repo.add_symlink("link", "tracked");
        let sha = repo.commit_file("tracked", b"fixture", "fixture");
        repo.push_ref("main");
        let git_root = lane.root.join("git");
        let mirror = foreman_git::MirrorManager::new(&git_root)
            .ensure_mirror(&Self::slug(), repo.origin_url())
            .await
            .unwrap();
        let base = foreman_git::BaseTreeManager::new(&git_root)
            .ensure_base_tree(&mirror, &Self::slug(), &sha)
            .await
            .unwrap();
        Arc::new(Self {
            _bases: SealedBases(git_root.join("bases")),
            lane,
            repo,
            git_root,
            mirror,
            base,
            sha,
            before_lane,
            lane_stderr,
            stages: Mutex::default(),
        })
    }

    fn slug() -> foreman_git::RepoSlug {
        foreman_git::RepoSlug::parse("acme/app").unwrap()
    }

    fn snapshot(&self) -> PathBuf {
        foreman_git::git_snapshot_path(&self.base).unwrap()
    }

    fn before_lane(&self, hook: impl FnOnce(&mut Call) + Send + 'static) {
        *self.before_lane.lock().unwrap() = Some(Box::new(hook));
    }

    fn launch(&self, base_tree: &Path, names: &[&str]) -> Vec<PathBuf> {
        let workspaces: Vec<_> = names.iter().map(|name| self.lane.workspace(name)).collect();
        let launches: Vec<_> = workspaces
            .iter()
            .map(|ws| restricted_launch(ws, LaneFilesRequest::default()))
            .collect();
        let git = RestrictedGitCheckout {
            base_tree,
            mirror_path: &self.mirror,
            origin_url: Self::ORIGIN,
            base_sha: &self.sha,
        };
        let results = self
            .lane
            .access
            .prepare_restricted_launches(&self.lane.root, &sudo_lane(), Some(git), &launches)
            .unwrap();
        *self.stages.lock().unwrap() = results
            .into_iter()
            .map(|result| result.unwrap().stages)
            .collect();
        workspaces
    }

    async fn launch_as_founder(
        self: &Arc<Self>,
        base_tree: &Path,
        names: &'static [&'static str],
    ) -> Vec<PathBuf> {
        let (fixture, base_tree) = (Arc::clone(self), base_tree.to_path_buf());
        tokio::task::spawn_blocking(move || fixture.launch(&base_tree, names))
            .await
            .unwrap()
    }

    fn launch_with_skipped_refresh(self: &Arc<Self>, name: &'static str) -> PathBuf {
        let fixture = Arc::clone(self);
        std::thread::spawn(move || fixture.launch(&fixture.base, &[name]).remove(0))
            .join()
            .unwrap()
    }

    fn lane_fetched(&self) -> bool {
        self.lane_stderr.lock().unwrap().contains("git fetch")
    }

    fn assert_checkout(&self, ws: &Path) {
        let head = fs::read_to_string(ws.join(".git/HEAD")).unwrap();
        assert_eq!(head.trim(), self.sha);
        assert_eq!(git(ws, &["status", "--porcelain"]), "");
        assert_eq!(git(ws, &["diff", "HEAD"]), "");
        assert_eq!(
            git(ws, &["remote", "get-url", "--all", "origin"]),
            Self::ORIGIN
        );
        assert_eq!(
            git(ws, &["config", "--get-all", "remote.origin.fetch"]),
            "+refs/heads/*:refs/remotes/origin/*"
        );
        assert_eq!(git(ws, &["rev-parse", "origin/main"]), self.sha);
        assert_eq!(mode(&ws.join(".git")), 0o700);
        for control in [
            "commondir",
            "objects/info/alternates",
            "objects/info/http-alternates",
        ] {
            assert!(!ws.join(".git").join(control).exists(), "{control}");
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn confirmed_git_snapshot_gives_lanes_isolated_checkouts_without_a_fetch() {
    let fixture = SnapshotFixture::new().await;
    let no_repository = fixture.lane.root.join("empty");
    fs::create_dir(&no_repository).unwrap();
    let mut checkouts = Vec::new();
    for names in [&["single"][..], &["one", "two", "three", "four"]] {
        let unusable_mirror = json!(no_repository);
        fixture.before_lane(move |call| {
            edit_request(call, |request| match request.as_array_mut() {
                Some(lanes) => {
                    for entry in lanes {
                        entry["lane"]["checkout"]["mirror_path"] = unusable_mirror.clone();
                    }
                }
                None => request["checkout"]["mirror_path"] = unusable_mirror,
            });
        });
        checkouts.extend(fixture.launch_as_founder(&fixture.base, names).await);
        assert!(!fixture.lane_fetched());
        for stages in fixture.stages.lock().unwrap().iter() {
            assert_eq!(stages.snapshot_cache_hit, Some(names != ["single"]));
            let checkout = stages.checkout;
            assert!(!stages.git_refresh.is_zero() && !checkout.clone.is_zero());
            assert!(!checkout.mode_restore.is_zero() && !checkout.git_setup.is_zero());
        }
    }
    let calls = fixture.lane.runner.calls();
    let ops: Vec<_> = calls
        .iter()
        .map(|call| call.lane_args()[0].as_str())
        .collect();
    assert_eq!(ops, ["prepare-launch", "prepare-batch"]);
    for ws in &checkouts {
        fixture.assert_checkout(ws);
        let config = fs::read_to_string(ws.join(".git/config")).unwrap();
        assert!(!config.contains(fixture.lane.root.to_str().unwrap()));
    }

    let snapshot = fixture.snapshot();
    let [changed, siblings @ ..] = checkouts.as_slice() else {
        panic!("no checkouts");
    };
    fs::write(changed.join("tracked"), b"lane edit").unwrap();
    git(changed, &["commit", "-am", "lane commit"]);
    git(changed, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(changed, &["pack-refs", "--all"]);
    let commit = git(changed, &["rev-parse", "HEAD"]);
    assert_ne!(commit, fixture.sha);
    for ws in siblings {
        fixture.assert_checkout(ws);
    }
    for repository in siblings.iter().chain([&snapshot, &fixture.mirror]) {
        let found = std::process::Command::new("git")
            .current_dir(repository)
            .args(["cat-file", "-e", &commit])
            .output()
            .unwrap();
        assert!(!found.status.success(), "{}", repository.display());
    }
    let head = fs::read_to_string(snapshot.join("HEAD")).unwrap();
    assert_eq!(head.trim(), fixture.sha);
    assert_eq!(mode(&snapshot.join("config")), 0o444);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_snapshot_damaged_after_the_founder_check_falls_back_to_a_fetch() {
    let fixture = SnapshotFixture::new().await;
    let other = fixture.repo.commit_file("tracked", b"other", "other");
    for (index, damage) in [
        "none",
        "missing",
        "snapshot-link",
        "nested-link",
        "alternates",
        "Alternates",
        "http-alternates",
        "HTTP-alternates",
        "commondir",
        "Commondir",
        "loose-ref",
        "truncated-pack",
        "unexpected-pack-entry",
        "hooks",
        "another-commit",
        "missing-objects",
        "corrupt-index",
        "stale-origin",
        "missing-packed-refs",
        "foreign-packed-ref",
    ]
    .into_iter()
    .enumerate()
    {
        let (snapshot, mirror) = (fixture.snapshot(), fixture.mirror.clone());
        let (sha, other) = (fixture.sha.clone(), other.clone());
        let outside = fixture.lane.root.join(format!("outside-{index}"));
        fixture.before_lane(move |_| {
            let dir = foreman_git::path_guard::open_pinned_dir(&snapshot).unwrap();
            foreman_git::path_guard::make_dir_fd_writable(dir, &snapshot).unwrap();
            let append = |file: &str, extra: &str| {
                let path = snapshot.join(file);
                let contents = fs::read_to_string(&path).unwrap();
                fs::write(path, contents + extra).unwrap();
            };
            let info = snapshot.join("objects/info");
            let objects = mirror.join("objects");
            match damage {
                "none" => {}
                "missing" => fs::rename(&snapshot, outside).unwrap(),
                "snapshot-link" => {
                    fs::rename(&snapshot, &outside).unwrap();
                    symlink(&outside, &snapshot).unwrap();
                }
                "nested-link" => {
                    fs::rename(snapshot.join("objects"), &outside).unwrap();
                    symlink(&outside, snapshot.join("objects")).unwrap();
                }
                "alternates" | "Alternates" | "http-alternates" | "HTTP-alternates" => {
                    fs::write(info.join(damage), objects.to_str().unwrap()).unwrap();
                }
                "commondir" | "Commondir" => {
                    fs::write(snapshot.join(damage), mirror.to_str().unwrap()).unwrap();
                }
                "loose-ref" => {
                    let origin = snapshot.join("refs/remotes/origin");
                    fs::create_dir_all(&origin).unwrap();
                    fs::write(origin.join("main"), "1".repeat(40) + "\n").unwrap();
                }
                "unexpected-pack-entry" => {
                    fs::write(snapshot.join("objects/pack/unexpected.txt"), b"stray").unwrap();
                }
                "truncated-pack" => {
                    let pack = fs::read_dir(snapshot.join("objects/pack"))
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
                        .unwrap();
                    let len = fs::metadata(&pack).unwrap().len();
                    let file = fs::OpenOptions::new().write(true).open(pack).unwrap();
                    file.set_len(len - 1).unwrap();
                }
                "hooks" => fs::create_dir(snapshot.join(damage)).unwrap(),
                "another-commit" => {
                    fs::write(snapshot.join("HEAD"), format!("{other}\n")).unwrap();
                }
                "missing-objects" => fs::remove_dir_all(snapshot.join("objects/pack")).unwrap(),
                "corrupt-index" => fs::write(snapshot.join("index"), b"DIRC").unwrap(),
                "stale-origin" => append(
                    "config",
                    "[remote \"origin\"]\n\turl = https://stale.invalid/a.git\n",
                ),
                "missing-packed-refs" => fs::remove_file(snapshot.join("packed-refs")).unwrap(),
                "foreign-packed-ref" => {
                    append("packed-refs", &format!("{sha} refs/replace/{sha}\n"));
                }
                other => panic!("unknown damage {other}"),
            }
        });
        let name: &'static [&'static str] =
            Vec::leak(vec![&*String::leak(format!("lane-{index}"))]);
        let ws = fixture
            .launch_as_founder(&fixture.base, name)
            .await
            .remove(0);
        assert_eq!(fixture.lane_fetched(), damage != "none", "{damage}");
        fixture.assert_checkout(&ws);
        assert!(!ws.join(".git/objects").is_symlink(), "{damage}");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_skipped_or_failed_founder_refresh_makes_lanes_fetch_the_advanced_mirror() {
    let fixture = SnapshotFixture::new().await;
    fixture.launch_as_founder(&fixture.base, &["warm"]).await;
    assert!(!fixture.lane_fetched());

    fixture.repo.checkout_new_branch("topic", None);
    let topic = fixture
        .repo
        .commit_on_branch("topic", "topic", b"topic", "topic");
    foreman_git::MirrorManager::new(&fixture.git_root)
        .fetch(&SnapshotFixture::slug())
        .await
        .unwrap();
    let alias = fixture.lane.root.join("alias");
    symlink(fixture.base.parent().unwrap(), &alias).unwrap();
    let aliased_base = alias.join(&fixture.sha);

    let skipped = fixture.launch_with_skipped_refresh("skipped");
    assert!(fixture.lane_fetched());
    let failed = fixture
        .launch_as_founder(&aliased_base, &["failed"])
        .await
        .remove(0);
    assert!(fixture.lane_fetched());
    let refreshed = fixture
        .launch_as_founder(&fixture.base, &["refreshed"])
        .await
        .remove(0);
    assert!(!fixture.lane_fetched());
    for ws in [&skipped, &failed, &refreshed] {
        fixture.assert_checkout(ws);
        assert_eq!(git(ws, &["rev-parse", "origin/topic"]), topic);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_racing_a_snapshot_build_reuses_one_sealed_snapshot() {
    let fixture = SnapshotFixture::new().await;
    let (warmed, checkouts) = tokio::join!(
        foreman_git::refresh_git_snapshot(&fixture.base, &fixture.mirror, &fixture.sha),
        fixture.launch_as_founder(&fixture.base, &["racing"]),
    );
    let launch_hit = fixture.stages.lock().unwrap()[0].snapshot_cache_hit;
    assert_ne!(Some(warmed.unwrap().cache_hit), launch_hit);
    assert!(!fixture.lane_fetched());
    fixture.assert_checkout(&checkouts[0]);
    let snapshot = fixture.snapshot();
    assert_eq!(mode(&snapshot), 0o555);
    assert_eq!(mode(&snapshot.join("HEAD")), 0o444);
}

type LogFields = BTreeMap<String, String>;
type PendingLaunch = JoinHandle<ForemandResult<LaunchBatchResult>>;

struct FinishedWork(mpsc::UnboundedSender<LogFields>);

struct FieldText(LogFields);

impl Visit for FieldText {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl Subscriber for FinishedWork {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target().starts_with("foremand::")
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = FieldText(LogFields::new());
        event.record(&mut fields);
        let _ = self.0.send(fields.0);
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Reports each request for credentials, then waits for a permit to answer it.
struct GatedMirrorAuth {
    asked: mpsc::UnboundedSender<()>,
    permits: Arc<Semaphore>,
}

impl MirrorAuthProvider for GatedMirrorAuth {
    fn http_auth_for(
        &self,
        _: &foreman_git::RepoSlug,
        _: &str,
    ) -> foreman_runtime::BoxFuture<'_, ForemandResult<Option<foreman_git::GitHttpAuth>>> {
        Box::pin(async {
            let _ = self.asked.send(());
            self.permits.acquire().await.unwrap().forget();
            Ok(None)
        })
    }
}

struct PrewarmRig {
    _bases: SealedBases,
    _tmp: TempDir,
    remote: TestGitRepo,
    first: String,
    daemon: ForemandDaemon,
    log: mpsc::UnboundedReceiver<LogFields>,
    asked: mpsc::UnboundedReceiver<()>,
    permits: Arc<Semaphore>,
    _logging: tracing::subscriber::DefaultGuard,
}

impl PrewarmRig {
    const REPO: &str = "acme/app";
    const FINISHED: &str = "base pre-warm finished";
    const FAILED: &str = "base pre-warm failed; the next launch builds the base";

    async fn start(permits: usize, identity: LaneIdentityPolicy, acl: Arc<FakeRunner>) -> Self {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let (send, log) = mpsc::unbounded_channel();
        let logging = tracing::subscriber::set_default(FinishedWork(send));
        let remote = TestGitRepo::empty();
        let first = remote.commit_file("a.txt", b"0", "first");
        remote.push_ref("main");
        let tmp = TempDir::new().unwrap();
        let mut config = test_daemon_config(tmp.path(), None);
        config.workspace_provisioning = WorkspaceProvisioningMode::GitCow;
        config.lane_identity = identity;
        let permits = Arc::new(Semaphore::new(permits));
        let (ask, asked) = mpsc::unbounded_channel();
        let daemon = ForemandBuilder::new(config)
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_mirror_auth(Arc::new(GatedMirrorAuth {
                asked: ask,
                permits: permits.clone(),
            }))
            .with_workspace_access(Arc::new(OsWorkspaceAccessPreparer::with_runner_for_tests(
                acl.clone(),
                None,
            )))
            .with_workspace_deleter(Arc::new(OsRestrictedWorkspaceDeleter::with_runner(acl)))
            .start()
            .await
            .unwrap();
        let mut repo = make_repo(Self::REPO);
        repo.checkout_path = Some(remote.origin_url().to_owned());
        repo.config_yaml = Some("contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 3\n".into());
        daemon.core().store.upsert_repo(repo).await.unwrap();
        Self {
            _bases: SealedBases(daemon.core().config.bases_root.join("bases")),
            _tmp: tmp,
            remote,
            first,
            daemon,
            log,
            asked,
            permits,
            _logging: logging,
        }
    }

    async fn unrestricted(permits: usize) -> Self {
        let identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
        Self::start(permits, identity, FakeRunner::recording()).await
    }

    async fn advance(&self, sha: &str) {
        let core = self.daemon.core();
        core.update_repo_default_sha(Self::REPO, sha).await.unwrap();
    }

    async fn logged(&mut self, message: &str) -> LogFields {
        loop {
            let fields = self.log.recv().await.unwrap();
            if fields.get("message").is_some_and(|text| text == message) {
                return fields;
            }
        }
    }

    fn base(&self, sha: &str) -> PathBuf {
        let bases = &self.daemon.core().config.bases_root;
        bases.join("bases/acme/app").join(sha)
    }

    async fn start_launch(&self, issue: u64, base: &str) -> PendingLaunch {
        let body = format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Ok\n\n## Out of scope\nNone\n\n## Choices made\nDefault\n\n## Foreman\n```yaml\nlane:\n  base: {base}\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [src/{issue}.rs]\n```\n"
        );
        let record = IssueRecord {
            body,
            issue_type: Some("Task".into()),
            labels: paths(&["area: core", "priority: p1", "spec: ready"]),
            foreman_block_json: None,
            ..make_issue(Self::REPO, issue, "open")
        };
        let core = self.daemon.core();
        core.store.upsert_issue(record).await.unwrap();
        let request: LaunchRequest =
            serde_json::from_value(json!({"repo": Self::REPO, "issues": [issue]})).unwrap();
        let lifecycle = Arc::clone(self.daemon.try_lifecycle().unwrap());
        tokio::spawn(async move { lifecycle.launch_batch(request).await })
    }

    async fn finish_launch(&mut self, launch: PendingLaunch, base: &str) -> LogFields {
        let launched = launch.await.unwrap().unwrap().launched;
        let workspace = &launched[0].workspace_path;
        assert_eq!(git(workspace, &["rev-parse", "HEAD"]), base);
        assert_eq!(git(workspace, &["status", "--porcelain"]), "");
        self.logged("lane batch launch finished").await
    }

    async fn launch(&mut self, issue: u64, base: &str) -> LogFields {
        let launch = self.start_launch(issue, base).await;
        self.finish_launch(launch, base).await
    }
}

/// Lets the temporary directory remove sealed base trees.
struct SealedBases(PathBuf);

impl Drop for SealedBases {
    fn drop(&mut self) {
        if let Ok(dir) = foreman_git::path_guard::open_pinned_dir(&self.0) {
            let _ = foreman_git::path_guard::make_dir_fd_writable(dir, &self.0);
        }
    }
}

#[tokio::test]
async fn a_moved_default_head_warms_the_base_that_the_next_launch_uses() {
    let mut rig = PrewarmRig::unrestricted(Semaphore::MAX_PERMITS).await;
    let first = rig.first.clone();
    let store = &rig.daemon.core().store;
    store
        .update_repo_default_sha(PrewarmRig::REPO, &first)
        .await
        .unwrap();
    let cold = rig.launch(1, &first).await;
    assert_eq!(cold["base_cache_hit"], "false");

    let second = rig.remote.commit_on_branch("main", "a.txt", b"1", "second");
    let core = rig.daemon.core();
    core.update_repo_default_sha_if_expected(PrewarmRig::REPO, Some(&first), &second)
        .await
        .unwrap();
    let warmed = rig.logged(PrewarmRig::FINISHED).await;
    assert_eq!(warmed["base_cache_hit"], "false");
    assert_eq!(mode(&rig.base(&second)), 0o555);
    assert_eq!(mode(&rig.base(&second).join("a.txt")), 0o444);
    let inode = fs::metadata(rig.base(&second)).unwrap().ino();

    rig.advance(&second).await;
    let repeated = rig.logged(PrewarmRig::FINISHED).await;
    assert_eq!(repeated["base_cache_hit"], "true");
    let warm = rig.launch(2, &second).await;
    assert_eq!(warm["base_cache_hit"], "true");
    assert_eq!(fs::metadata(rig.base(&second)).unwrap().ino(), inode);
    let timed = |stage: &str| warm[stage].parse::<f64>().unwrap() > 0.0;
    assert!(timed("git_refresh_ms") && timed("clone_ms"));
    assert!(timed("mode_restore_ms") && timed("git_setup_ms"));
    assert!(!warm.contains_key("acl_cache_hit"));
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_prewarm_leaves_the_next_head_and_launch_working() {
    let mut rig = PrewarmRig::unrestricted(Semaphore::MAX_PERMITS).await;
    let absent = "d".repeat(40);
    rig.advance(&absent).await;
    rig.logged(PrewarmRig::FAILED).await;
    assert!(!rig.base(&absent).exists());

    let first = rig.first.clone();
    let origin = Path::new(rig.remote.origin_url()).to_path_buf();
    let away = origin.with_extension("away");
    fs::rename(&origin, &away).unwrap();
    fs::remove_dir_all(rig.daemon.core().config.mirrors_root.join("mirrors/acme")).unwrap();
    rig.advance(&first).await;
    rig.logged(PrewarmRig::FAILED).await;
    fs::rename(&away, &origin).unwrap();
    let launched = rig.launch(1, &first).await;
    assert_eq!(launched["base_cache_hit"], "false");

    rig.advance(&first).await;
    let warmed = rig.logged(PrewarmRig::FINISHED).await;
    assert_eq!(warmed["base_cache_hit"], "true");
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn heads_that_move_during_a_prewarm_collapse_to_the_latest_and_shutdown_cancels_it() {
    let mut rig = PrewarmRig::unrestricted(0).await;
    let first = rig.first.clone();
    let [second, third] = ["second", "third"].map(|message| {
        rig.remote
            .commit_on_branch("main", "a.txt", message.as_bytes(), message)
    });
    rig.advance(&first).await;
    rig.asked.recv().await.unwrap();
    rig.advance(&second).await;
    rig.advance(&third).await;
    rig.permits.add_permits(2);
    for sha in [&first, &third] {
        let warmed = rig.logged(PrewarmRig::FINISHED).await;
        assert_eq!(warmed["base_sha"], *sha);
    }
    assert!(!rig.base(&second).exists());
    rig.asked.recv().await.unwrap();
    assert!(rig.asked.try_recv().is_err());

    rig.advance(&second).await;
    rig.asked.recv().await.unwrap();
    let base = rig.base(&second);
    rig.daemon.shutdown().await.unwrap();
    assert!(!base.exists());
    assert!(rig.asked.recv().await.is_none());
}

#[tokio::test]
async fn prewarms_keep_the_newest_three_bases_and_the_current_default_head() {
    let mut rig = PrewarmRig::unrestricted(Semaphore::MAX_PERMITS).await;
    let mut heads = vec![rig.first.clone()];
    for message in ["second", "third", "fourth", "fifth"] {
        let head = rig
            .remote
            .commit_on_branch("main", "a.txt", message.as_bytes(), message);
        heads.push(head);
    }
    let existing = |rig: &PrewarmRig| -> Vec<usize> {
        let kept = |index: &usize| rig.base(&heads[*index]).exists();
        (0..heads.len()).filter(kept).collect()
    };
    let steps: [(usize, &[usize]); 6] = [
        (0, &[0]),
        (1, &[0, 1]),
        (2, &[0, 1, 2]),
        (3, &[1, 2, 3]),
        (1, &[1, 2, 3]),
        (4, &[2, 3, 4]),
    ];
    for (head, kept) in steps {
        rig.advance(&heads[head]).await;
        let warmed = rig.logged(PrewarmRig::FINISHED).await;
        assert_eq!(warmed["base_sha"], heads[head]);
        assert_eq!(existing(&rig), kept, "after head {head}");
    }

    rig.launch(1, &heads[4]).await;
    rig.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_launch_overtaken_by_a_prewarm_of_the_same_head_reuses_its_base() {
    let mut rig = PrewarmRig::unrestricted(0).await;
    let first = rig.first.clone();
    rig.advance(&first).await;
    rig.asked.recv().await.unwrap();
    let launch = rig.start_launch(1, &first).await;
    rig.asked.recv().await.unwrap();
    assert!(!rig.base(&first).exists());

    rig.permits.add_permits(1);
    let warmed = rig.logged(PrewarmRig::FINISHED).await;
    assert_eq!(warmed["base_cache_hit"], "false");
    let inode = fs::metadata(rig.base(&first)).unwrap().ino();
    rig.permits.add_permits(1);
    let launched = rig.finish_launch(launch, &first).await;
    assert_eq!(launched["base_cache_hit"], "true");
    assert_eq!(fs::metadata(rig.base(&first)).unwrap().ino(), inode);
    rig.daemon.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_prewarm_for_restricted_lanes_also_readies_the_snapshot_and_grants() {
    let acl = FakeRunner::recording();
    let mut rig = PrewarmRig::start(Semaphore::MAX_PERMITS, restricted_policy(), acl.clone()).await;
    let first = rig.first.clone();
    rig.advance(&first).await;
    let warmed = rig.logged(PrewarmRig::FINISHED).await;
    assert_eq!(warmed["snapshot_cache_hit"], "false");
    let base = rig.base(&first);
    let snapshot = foreman_git::git_snapshot_path(&base).unwrap();
    let granted: BTreeSet<_> = acl.grants().into_iter().map(|(path, _)| path).collect();
    for path in [&base, &snapshot] {
        assert!(granted.contains(path), "{}", path.display());
    }

    let mirror = rig
        .daemon
        .core()
        .config
        .mirrors_root
        .join("mirrors/acme/app.git");
    let reused = foreman_git::refresh_git_snapshot(&base, &mirror, &first)
        .await
        .unwrap();
    assert!(reused.cache_hit);
    acl.take_calls();
    let lifecycle = rig.daemon.try_lifecycle().unwrap();
    lifecycle.grant_lane_code_access().await;
    assert!(acl.calls().is_empty());
    rig.daemon.shutdown().await.unwrap();
}
