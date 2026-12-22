use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use foreman_git::path_guard::{make_dir_fd_writable, open_child_dir, remove_entry_in_dir_fd};
use foreman_git::{ProvisionOptions, provision_workspace, redact_url_credentials};
use foreman_runtime::{OutputStream, OutputTailBuffer};
use nix::fcntl::AtFlags;
use nix::sys::stat::{self, Mode};
use nix::time::{ClockId, clock_gettime};
use nix::unistd::{self, UnlinkatFlags};

use crate::error::ForemandResult;

use super::paths::{errno_err, io_path, is_clean_abs_path, path_utf8, ws_err};
use super::runner::{PROVISION_STEP_PREFIX, lane_command};
use super::staging::{PROVISION_STAGE_PREFIX, STAGE_DIR_NAME, create_provision_stage};

const GIT_CANDIDATE_PATHS: &[&str] = &[
    #[cfg(target_os = "macos")]
    "/Library/Developer/CommandLineTools/usr/bin/git",
    "/usr/bin/git",
    "/opt/homebrew/bin/git",
    "/usr/local/bin/git",
];
const CHECKOUT_STDERR_BYTES: usize = 8 * 1024;
const CHECKOUT_DIAGNOSTIC_BYTES: usize = 300;

fn resolve_git_bin_path() -> ForemandResult<&'static str> {
    GIT_CANDIDATE_PATHS
        .iter()
        .copied()
        .find(|p| Path::new(p).is_file())
        .ok_or_else(|| ws_err("git binary not found in trusted system paths"))
}

fn validate_mirror_path(path: &Path) -> ForemandResult<&str> {
    let m = path_utf8(path)?;
    if m.strip_prefix('/').is_none_or(|relative| {
        relative
            .split('/')
            .any(|component| matches!(component, "" | "." | ".."))
    }) || m.ends_with("/*")
        || m.chars().any(char::is_control)
    {
        return Err(ws_err(format!("unsafe mirror path {m:?}")));
    }
    Ok(m)
}

struct CheckoutGitConfig {
    directory: PathBuf,
    path: PathBuf,
}

impl CheckoutGitConfig {
    fn create(parent: &Path) -> ForemandResult<Self> {
        let directory = parent.join(format!(".git-fetch-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|error| io_path(&directory, error))?;
        let config = Self {
            path: directory.join("config"),
            directory,
        };
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&config.path)
            .map_err(|error| io_path(&config.path, error))?;
        Ok(config)
    }
}

impl Drop for CheckoutGitConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(self.directory.join("config.lock"));
        let _ = fs::remove_dir(&self.directory);
    }
}

/// Initializes the checkout with an absolute, caller-owned directory for temporary Git config.
pub(crate) fn init_git_checkout_with(
    mirror_path: &Path,
    origin_url: &str,
    base_sha: &str,
    config_directory: &Path,
    mut git_command: impl FnMut(&str, &[&str]) -> Command,
) -> ForemandResult<()> {
    validate_mirror_path(mirror_path)?;
    let canonical = mirror_path
        .canonicalize()
        .map_err(|error| io_path(mirror_path, error))?;
    let mirror = validate_mirror_path(&canonical)?;
    let config = CheckoutGitConfig::create(config_directory)?;
    let config_path = path_utf8(&config.path)?;
    let no_global_config = "/dev/null";
    let mut run_git = |step: &str, args: &[&str], global_config: &str, allow_fail| {
        let mut command = git_command(step, args);
        run_checkout_command(
            command.env("GIT_CONFIG_GLOBAL", global_config),
            step,
            allow_fail,
        )
    };
    let fetch = [
        "-c",
        "protocol.file.allow=always",
        "fetch",
        "--quiet",
        "--no-tags",
        "--",
        mirror,
    ];
    run_git("git init", &["init", "--quiet"], no_global_config, false)?;
    run_git(
        "git remote add",
        &["remote", "add", "origin", "--", origin_url],
        no_global_config,
        false,
    )?;
    // Local upload-pack inherits GIT_CONFIG_GLOBAL when Git clears command-line configuration.
    run_git(
        "git config",
        &["config", "--file", config_path, "safe.directory", mirror],
        no_global_config,
        false,
    )?;
    let mut heads = fetch.to_vec();
    heads.push("+refs/heads/*:refs/remotes/origin/*");
    run_git("git fetch", &heads, config_path, false)?;
    let probe = format!("{base_sha}^{{commit}}");
    if !run_git(
        "git cat-file",
        &["cat-file", "-e", &probe],
        no_global_config,
        true,
    )? {
        let mut by_sha = fetch.to_vec();
        by_sha.push(base_sha);
        run_git("git fetch", &by_sha, config_path, false)?;
    }
    run_git(
        "git update-ref",
        &["update-ref", "--no-deref", "HEAD", base_sha],
        no_global_config,
        false,
    )?;
    run_git(
        "git read-tree",
        &["read-tree", base_sha],
        no_global_config,
        false,
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct RestrictedGitCheckout<'a> {
    pub base_tree: &'a Path,
    pub mirror_path: &'a Path,
    pub origin_url: &'a str,
    pub base_sha: &'a str,
}

pub(super) struct CheckoutRequest<'a> {
    pub(super) git: RestrictedGitCheckout<'a>,
    pub(super) helper: Option<&'a Path>,
    pub(super) deadline_ms: Option<u128>,
}

pub(super) fn validate_helper_path(helper: &Path) -> ForemandResult<&str> {
    if !is_clean_abs_path(helper) || helper.as_os_str().as_bytes().contains(&b'=') {
        return Err(ws_err(format!(
            "invalid workspace_provision_helper path {}",
            helper.display()
        )));
    }
    path_utf8(helper)
}

pub(super) fn provision_checkout(
    account: &Path,
    account_fd: OwnedFd,
    (parent, name, ws): (&OwnedFd, &OsStr, &Path),
    CheckoutRequest {
        git,
        helper,
        deadline_ms,
    }: CheckoutRequest<'_>,
) -> ForemandResult<()> {
    let staging = format!("{PROVISION_STAGE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let trash_path = account.join(STAGE_DIR_NAME);
    let stage_path = trash_path.join(&staging);
    let (trash, stage) = create_provision_stage(&account_fd, &staging)?;
    let result = (|| {
        let fd = clone_writable(
            account,
            (&stage, name, ws),
            &stage_path.join(name),
            git.base_tree,
            helper,
        )?;
        init_lane_git(&fd, ws, &stage_path, git)?;
        if let Some(deadline) = deadline_ms
            && monotonic_ms()? >= deadline
        {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "workspace provision expired").into(),
            );
        }
        publish_checkout(&fd, &stage, parent, name, ws)
    })();
    if result.is_err() {
        let _ = unistd::fchdir(&account_fd);
        let _ = remove_entry_in_dir_fd(trash, &trash_path, OsStr::new(&staging));
    } else {
        let _ = unistd::unlinkat(&trash, staging.as_str(), UnlinkatFlags::RemoveDir);
    }
    result
}

fn clone_writable(
    account: &Path,
    (stage, name, ws): (&OwnedFd, &OsStr, &Path),
    dest: &Path,
    base: &Path,
    helper: Option<&Path>,
) -> ForemandResult<OwnedFd> {
    report_provision_step("clone/writable");
    let result = (|| {
        clone_checkout(account, dest, base, helper)?;
        let fd = open_child_dir(stage, name).map_err(|e| io_path(ws, e.into()))?;
        stat::fchmod(&fd, Mode::S_IRWXU).map_err(|e| errno_err("fchmod", ws, e))?;
        make_dir_fd_writable(fd.try_clone().map_err(|e| io_path(ws, e))?, ws)?;
        Ok(fd)
    })();
    result.map_err(|err: crate::error::ForemandError| {
        ws_err(format!("clone/writable (workspace copy): {err}"))
    })
}

pub(super) fn monotonic_ms() -> io::Result<u128> {
    let time = clock_gettime(ClockId::CLOCK_MONOTONIC)?;
    let seconds = u64::try_from(time.tv_sec()).map_err(io::Error::other)?;
    let nanos = u32::try_from(time.tv_nsec()).map_err(io::Error::other)?;
    Ok(Duration::new(seconds, nanos).as_millis())
}

fn publish_checkout(
    checkout: &OwnedFd,
    stage: &OwnedFd,
    parent: &OwnedFd,
    name: &OsStr,
    ws: &Path,
) -> ForemandResult<()> {
    let staged = stat::fstat(checkout).map_err(|e| errno_err("fstat", ws, e))?;
    rename_checkout(stage, parent, name).map_err(|e| io_path(ws, e.into()))?;
    let published = stat::fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|e| errno_err("fstatat", ws, e))?;
    if (staged.st_dev, staged.st_ino) != (published.st_dev, published.st_ino) {
        return Err(ws_err(format!(
            "workspace {} changed during provisioning",
            ws.display()
        )));
    }
    Ok(())
}

fn clone_checkout(
    account: &Path,
    dest: &Path,
    base: &Path,
    helper: Option<&Path>,
) -> ForemandResult<()> {
    if let Some(helper) = helper {
        let mut command = lane_command(validate_helper_path(helper)?);
        command.arg("--").arg(base).arg(dest);
        run_checkout_command(&mut command, "clone helper", false)?;
    } else {
        provision_workspace(
            base,
            dest,
            &ProvisionOptions::new(account).with_make_writable(false),
        )?;
    }
    Ok(())
}

fn init_lane_git(
    workspace: &OwnedFd,
    ws: &Path,
    config_directory: &Path,
    git: RestrictedGitCheckout<'_>,
) -> ForemandResult<()> {
    stat::mkdirat(workspace, c".git", Mode::S_IRWXU)
        .map_err(|e| io_path(&ws.join(".git"), e.into()))?;
    let git_dir = open_child_dir(workspace, OsStr::new(".git"))
        .map_err(|e| io_path(&ws.join(".git"), e.into()))?;
    unistd::fchdir(&git_dir).map_err(|e| io_path(&ws.join(".git"), e.into()))?;
    let bin = resolve_git_bin_path()?;
    init_git_checkout_with(
        git.mirror_path,
        git.origin_url,
        git.base_sha,
        config_directory,
        |step, args| {
            report_provision_step(step);
            let mut command = lane_command(bin);
            command
                .args([
                    "--git-dir=.",
                    "--work-tree=..",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "credential.helper=",
                    "-c",
                    "maintenance.auto=false",
                ])
                .envs([
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_NO_REPLACE_OBJECTS", "1"),
                    ("GIT_TERMINAL_PROMPT", "0"),
                ])
                .args(args);
            command
        },
    )
}

fn report_provision_step(step: &str) {
    let _ = writeln!(io::stderr().lock(), "{PROVISION_STEP_PREFIX}{step}");
}

fn run_checkout_command(
    command: &mut Command,
    step: &str,
    allow_fail: bool,
) -> ForemandResult<bool> {
    let summary = format!("{step} [arguments redacted]");
    let command_error = |err| ws_err(format!("{summary}: {err}"));
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(command_error)?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr pipe"))
        .and_then(read_checkout_stderr);
    let status = child.wait().map_err(command_error)?;
    let stderr = stderr.map_err(command_error)?;
    if !status.success() && !allow_fail {
        let detail = checkout_diagnostic(&stderr);
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" ({detail})")
        };
        return Err(ws_err(format!("{summary}: {status}{suffix}")));
    }
    Ok(status.success())
}

fn read_checkout_stderr(mut pipe: impl Read) -> io::Result<OutputTailBuffer> {
    let tail = OutputTailBuffer::new(CHECKOUT_STDERR_BYTES);
    let mut chunk = [0; CHECKOUT_STDERR_BYTES];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return Ok(tail),
            Ok(bytes) => tail.push(OutputStream::Stderr, &chunk[..bytes]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn checkout_diagnostic(tail: &OutputTailBuffer) -> String {
    let captured = tail.snapshot_utf8_lossy(OutputStream::Stderr);
    let complete = if tail.stats().stderr_tail_truncated {
        captured.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        &captured
    };
    let sanitized = redact_url_credentials(complete);
    let mut lines = sanitized
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let mut errors = lines
        .clone()
        .filter(|line| line.starts_with("fatal:") || line.starts_with("error:"));
    let mut detail = match (errors.next(), errors.next()) {
        (Some(last), Some(previous)) => format!("{previous} | {last}"),
        (last, _) => last.or_else(|| lines.next()).unwrap_or_default().to_owned(),
    };
    detail.retain(|c| !c.is_control());
    detail.truncate(detail.floor_char_boundary(CHECKOUT_DIAGNOSTIC_BYTES));
    detail
}

#[cfg(target_os = "linux")]
fn rename_checkout(src: &OwnedFd, dest: &OwnedFd, name: &OsStr) -> nix::Result<()> {
    nix::fcntl::renameat2(
        src,
        name,
        dest,
        name,
        nix::fcntl::RenameFlags::RENAME_NOREPLACE,
    )
}

#[cfg(target_os = "macos")]
fn rename_checkout(src: &OwnedFd, dest: &OwnedFd, name: &OsStr) -> nix::Result<()> {
    use nix::{NixPath, errno::Errno};
    use std::os::fd::AsRawFd;
    name.with_nix_path(|name| {
        // SAFETY: Both descriptors are live and both path arguments are NUL-terminated.
        Errno::result(unsafe {
            libc::renameatx_np(
                src.as_raw_fd(),
                name.as_ptr(),
                dest.as_raw_fd(),
                name.as_ptr(),
                libc::RENAME_EXCL,
            )
        })
        .map(drop)
    })?
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use foreman_test_support::TestGitRepo;

    use super::*;

    const BASE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const ORIGIN: &str = "https://example.invalid/acme/app.git";

    #[test]
    fn checkout_upload_pack_inherits_only_the_canonical_mirror() -> ForemandResult<()> {
        let fixture = TestGitRepo::named("acme", "app mirror");
        let heads = fixture.commit_file("tracked", b"heads", "main fixture");
        fixture.push_ref("main");
        let fallback = fixture.commit_file("tracked", b"fallback", "fallback fixture");
        fixture.push_ref("HEAD:refs/foreman/fallback");
        let mirror = fixture.bare_dir.canonicalize()?;
        let root = fixture.root().canonicalize()?;
        let alias = root.join("mirror-alias");
        symlink(&mirror, &alias)?;
        let probe = root.join("upload-pack-probe");
        fs::write(
            &probe,
            r#"set -eu
"$FOREMAN_CHECKOUT_GIT" config --get-all safe.directory >> "$FOREMAN_CHECKOUT_PROBE_LOG"
test "$FOREMAN_CHECKOUT_PROBE_FAIL" = 0
exec "$FOREMAN_CHECKOUT_GIT" upload-pack "$@"
"#,
        )?;
        let bin = resolve_git_bin_path()?;

        for (case, source, sha, fail, fetches) in [
            ("heads", &mirror, &heads, "0", 1),
            ("fallback", &alias, &fallback, "0", 2),
            ("failure", &mirror, &heads, "1", 1),
        ] {
            let destination = root.join(case);
            fs::create_dir(&destination)?;
            let log = root.join(format!("{case}.log"));
            let mut config = None;
            let result = init_git_checkout_with(source, ORIGIN, sha, &root, |_, args| {
                let mut command = lane_command(bin);
                command.current_dir(&destination).envs([
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("FOREMAN_CHECKOUT_GIT", bin),
                    ("FOREMAN_CHECKOUT_PROBE_FAIL", fail),
                ]);
                if let ["config", "--file", path, "safe.directory", _] = args {
                    config = Some(PathBuf::from(path));
                }
                if args.contains(&"fetch") {
                    if let Some(path) = &config {
                        assert_eq!(
                            fs::metadata(path).unwrap().permissions().mode() & 0o777,
                            0o600
                        );
                        let parent = path.parent().unwrap();
                        assert_eq!(
                            fs::metadata(parent).unwrap().permissions().mode() & 0o777,
                            0o700
                        );
                    }
                    let separator = args.iter().position(|arg| *arg == "--").unwrap();
                    command
                        .args(&args[..separator])
                        .arg("--upload-pack=/bin/sh \"$FOREMAN_CHECKOUT_PROBE\"")
                        .args(&args[separator..])
                        .env("FOREMAN_CHECKOUT_PROBE", &probe)
                        .env("FOREMAN_CHECKOUT_PROBE_LOG", &log);
                } else {
                    command.args(args);
                }
                command
            });
            assert_eq!(
                fs::read_to_string(&log)?.lines().collect::<Vec<_>>(),
                vec![path_utf8(&mirror)?; fetches],
                "{case}: {result:?}"
            );
            let path = config.expect("checkout config was created");
            assert!(!path.exists(), "{case}: retained config at {path:?}");
            assert!(
                !path.parent().unwrap().exists(),
                "{case}: retained config directory"
            );
            if fail == "0" {
                result?;
                assert_eq!(
                    foreman_test_support::git(&destination, &["rev-parse", "HEAD"]),
                    *sha
                );
            } else {
                assert!(result.is_err(), "{case}: upload-pack failure was ignored");
            }
        }
        Ok(())
    }

    #[test]
    fn checkout_rejects_mirror_paths_without_exact_git_scope() -> ForemandResult<()> {
        let tmp = tempfile::tempdir()?;
        let wildcard = tmp.path().join("*");
        fs::create_dir(&wildcard)?;
        let alias = tmp.path().join("wildcard-alias");
        symlink(wildcard.canonicalize()?, &alias)?;
        for mirror in [
            Path::new("/"),
            Path::new("*"),
            Path::new("/*"),
            Path::new("relative/app.git"),
            Path::new("/mirrors/../app.git"),
            Path::new("/mirrors/*"),
            Path::new("/mirrors/*/"),
            Path::new("/mirrors/*/."),
            Path::new("/mirrors/acme/app.git/"),
            Path::new("/mirrors/./app.git"),
            Path::new("/mirrors//app.git"),
            Path::new("/mirrors/app\n.git"),
            Path::new("/mirrors/app\r.git"),
            Path::new("/mirrors/app\0.git"),
            Path::new(OsStr::from_bytes(b"/mirrors/\xff.git")),
            &alias,
        ] {
            let error = init_git_checkout_with(mirror, ORIGIN, BASE_SHA, tmp.path(), |_, _| {
                panic!("unexpected git command for {mirror:?}")
            })
            .expect_err("invalid mirror path passed validation");
            let expected = if mirror.to_str().is_some() {
                "unsafe mirror path"
            } else {
                "non-UTF-8 path"
            };
            assert!(
                matches!(error, crate::error::ForemandError::WorkspaceProvision { ref reason }
                    if reason.starts_with(expected)),
                "{mirror:?}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn checkout_diagnostics_keep_the_error_tail_and_strip_url_credentials() -> io::Result<()> {
        let mut stderr = vec![b'x'; CHECKOUT_STDERR_BYTES + 32];
        stderr.extend_from_slice(b"\nfatal: could not read https://user:example-secret@example.invalid/repo\nerror: missing object\ncheck your access rights\n");
        let tail = read_checkout_stderr(stderr.as_slice())?;
        assert!(tail.stats().stderr_tail_truncated);
        let detail = checkout_diagnostic(&tail);
        assert!(detail.contains("fatal: could not read https://[REDACTED]@example.invalid/repo"));
        assert!(detail.contains("error: missing object"));
        assert!(!detail.contains("example-secret"));
        Ok(())
    }
}
