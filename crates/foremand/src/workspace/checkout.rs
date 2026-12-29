use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use foreman_git::path_guard::{
    make_dir_fd_writable, open_child_dir, open_pinned_dir, remove_entry_in_dir_fd,
};
use foreman_git::{
    ProvisionOptions, clone_git_snapshot, git_snapshot_digest, git_snapshot_path,
    provision_workspace, redact_url_credentials,
};
use foreman_runtime::{OutputStream, OutputTailBuffer};
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{self, Mode};
use nix::time::{ClockId, clock_gettime};
use nix::unistd::{self, UnlinkatFlags};

use crate::error::ForemandResult;

use super::paths::{create_err, errno_err, io_path, is_clean_abs_path, path_utf8, ws_err};
use super::prepare::CheckoutTimings;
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

fn quoted_config_value(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', r"\\").replace('"', "\\\""))
}

fn validate_origin_url(url: &str) -> ForemandResult<()> {
    if url.chars().any(char::is_control) {
        return Err(ws_err("unsafe origin URL"));
    }
    Ok(())
}

fn add_origin_remote(git: &OwnedFd, git_directory: &Path, url: &str) -> ForemandResult<()> {
    let section = format!(
        "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        quoted_config_value(url)
    );
    let path = git_directory.join("config");
    let flags = OFlag::O_WRONLY | OFlag::O_APPEND | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    openat(git, c"config", flags, Mode::empty())
        .map_err(io::Error::from)
        .and_then(|config| fs::File::from(config).write_all(section.as_bytes()))
        .map_err(|error| io_path(&path, error))
}

struct CheckoutGitConfig {
    directory: PathBuf,
    path: PathBuf,
}

impl CheckoutGitConfig {
    fn trusting(mirror: &str, parent: &Path) -> ForemandResult<Self> {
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
            .and_then(|mut file| {
                let section = format!("[safe]\n\tdirectory = {}\n", quoted_config_value(mirror));
                file.write_all(section.as_bytes())
            })
            .map_err(|error| io_path(&config.path, error))?;
        Ok(config)
    }
}

impl Drop for CheckoutGitConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.directory);
    }
}

/// Initializes the checkout with an absolute, caller-owned directory for temporary Git config.
pub(crate) fn init_git_checkout_with(
    RestrictedGitCheckout {
        mirror_path,
        origin_url,
        base_sha,
        ..
    }: RestrictedGitCheckout<'_>,
    git_directory: &Path,
    config_directory: &Path,
    mut git_command: impl FnMut(&str, &[&str]) -> Command,
) -> ForemandResult<()> {
    validate_mirror_path(mirror_path)?;
    validate_origin_url(origin_url)?;
    let canonical = mirror_path
        .canonicalize()
        .map_err(|error| io_path(mirror_path, error))?;
    let mirror = validate_mirror_path(&canonical)?;
    let config = CheckoutGitConfig::trusting(mirror, config_directory)?;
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
    add_origin_remote(&open_pinned_dir(git_directory)?, git_directory, origin_url)?;
    // Local upload-pack inherits GIT_CONFIG_GLOBAL when Git clears command-line configuration.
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
    /// Digest of the base tree's Git snapshot that the founder checked for this launch.
    pub(super) snapshot_digest: Option<&'a str>,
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
        snapshot_digest,
        helper,
        deadline_ms,
    }: CheckoutRequest<'_>,
) -> ForemandResult<CheckoutTimings> {
    let staging = format!("{PROVISION_STAGE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let trash_path = account.join(STAGE_DIR_NAME);
    let stage_path = trash_path.join(&staging);
    let (trash, stage) = create_provision_stage(&account_fd, &staging)?;
    let result = (|| {
        let (fd, mut timings) = clone_writable(
            account,
            (&stage, name, ws),
            &stage_path.join(name),
            git.base_tree,
            helper,
        )?;
        let setup = Instant::now();
        let snapshot = snapshot_digest.map(|digest| (account, digest));
        init_lane_git(snapshot, &fd, (&stage_path, name, ws), git)?;
        if let Some(deadline) = deadline_ms
            && monotonic_ms()? >= deadline
        {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "workspace provision expired").into(),
            );
        }
        publish_checkout(&fd, &stage, parent, name, ws)?;
        timings.git_setup = setup.elapsed();
        Ok(timings)
    })();
    if result.is_err() {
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
) -> ForemandResult<(OwnedFd, CheckoutTimings)> {
    report_provision_step("clone/writable");
    let result = (|| {
        let started = Instant::now();
        clone_checkout(account, dest, base, helper)?;
        let clone = started.elapsed();
        let restoring = Instant::now();
        let fd = open_child_dir(stage, name).map_err(|e| io_path(ws, e.into()))?;
        stat::fchmod(&fd, Mode::S_IRWXU).map_err(|e| errno_err("fchmod", ws, e))?;
        make_dir_fd_writable(fd.try_clone().map_err(|e| io_path(ws, e))?, ws)?;
        let timings = CheckoutTimings {
            clone,
            mode_restore: restoring.elapsed(),
            ..CheckoutTimings::default()
        };
        Ok((fd, timings))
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
    rename_checkout(stage, parent, name).map_err(|e| create_err(ws, e))?;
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
    snapshot: Option<(&Path, &str)>,
    workspace: &OwnedFd,
    (stage_path, name, ws): (&Path, &OsStr, &Path),
    git: RestrictedGitCheckout<'_>,
) -> ForemandResult<()> {
    let git_directory = stage_path.join(name).join(".git");
    let bin = resolve_git_bin_path()?;
    let git_command = |step: &str, args: &[&str]| {
        report_provision_step(step);
        let mut command = lane_command(bin);
        command
            .current_dir(&git_directory)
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
    };
    if let Some(snapshot) = snapshot {
        if adopt_git_snapshot(snapshot, (workspace, &git_directory), git).is_ok() {
            return Ok(());
        }
        remove_entry_in_dir_fd(workspace, ws, OsStr::new(".git"))?;
    }
    stat::mkdirat(workspace, c".git", Mode::S_IRWXU)
        .map_err(|e| io_path(&ws.join(".git"), e.into()))?;
    init_git_checkout_with(git, &git_directory, stage_path, git_command)
}

/// Copies the founder's prepared Git directory, which needs no fetch from the mirror.
fn adopt_git_snapshot(
    (account, digest): (&Path, &str),
    (workspace, git_directory): (&OwnedFd, &Path),
    git: RestrictedGitCheckout<'_>,
) -> ForemandResult<()> {
    validate_origin_url(git.origin_url)?;
    clone_git_snapshot(
        &git_snapshot_path(git.base_tree)?,
        workspace,
        git_directory,
        &ProvisionOptions::new(account),
    )?;
    let pinned = pin_private_git(workspace, git_directory)?;
    if git_snapshot_digest(&pinned, git_directory)? != digest {
        return Err(ws_err(
            "the Git snapshot is not the one the founder checked",
        ));
    }
    add_origin_remote(&pinned, git_directory, git.origin_url)?;
    let identity = |fd: &OwnedFd| {
        stat::fstat(fd)
            .map(|st| (st.st_dev, st.st_ino))
            .map_err(|e| errno_err("fstat", git_directory, e))
    };
    if identity(&pinned)? != identity(&pin_private_git(workspace, git_directory)?)? {
        return Err(ws_err("the Git directory changed during provisioning"));
    }
    Ok(())
}

fn pin_private_git(workspace: &OwnedFd, git_directory: &Path) -> ForemandResult<OwnedFd> {
    let git = open_child_dir(workspace, OsStr::new(".git"))
        .map_err(|e| io_path(git_directory, e.into()))?;
    stat::fchmod(&git, Mode::S_IRWXU).map_err(|e| errno_err("fchmod", git_directory, e))?;
    Ok(git)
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
    use std::os::unix::fs::symlink;

    use foreman_test_support::TestGitRepo;

    use super::*;

    const BASE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const ORIGIN: &str = r#"https://example.invalid/acme/a"p\p;x #1.git"#;

    #[test]
    fn checkout_upload_pack_inherits_only_the_canonical_mirror() -> ForemandResult<()> {
        let fixture = TestGitRepo::named("acme", r#"app "mirror" \1"#);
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
ls -ld "${GIT_CONFIG_GLOBAL%/*}" "$GIT_CONFIG_GLOBAL" | cut -c1-10 >> "$FOREMAN_CHECKOUT_PROBE_LOG"
test "$FOREMAN_CHECKOUT_PROBE_FAIL" = 0
exec "$FOREMAN_CHECKOUT_GIT" upload-pack "$@"
"#,
        )?;
        let bin = resolve_git_bin_path()?;

        const SETUP: [&str; 3] = ["git init", "git fetch", "git cat-file"];
        const CHECKOUT: [&str; 2] = ["git update-ref", "git read-tree"];
        for (case, source, sha, fail, expected_steps) in [
            (
                "heads",
                &mirror,
                &heads,
                "0",
                [&SETUP[..], &CHECKOUT].concat(),
            ),
            (
                "fallback",
                &alias,
                &fallback,
                "0",
                [&SETUP[..], &["git fetch"], &CHECKOUT].concat(),
            ),
            ("failure", &mirror, &heads, "1", SETUP[..2].to_vec()),
        ] {
            let destination = root.join(case);
            fs::create_dir(&destination)?;
            let log = root.join(format!("{case}.log"));
            let checkout = RestrictedGitCheckout {
                base_tree: &root,
                mirror_path: source,
                origin_url: ORIGIN,
                base_sha: sha,
            };
            let mut steps = Vec::new();
            let git_directory = destination.join(".git");
            let result = init_git_checkout_with(checkout, &git_directory, &root, |step, args| {
                steps.push(step.to_owned());
                let mut command = lane_command(bin);
                command.current_dir(&destination).envs([
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("FOREMAN_CHECKOUT_GIT", bin),
                    ("FOREMAN_CHECKOUT_PROBE_FAIL", fail),
                ]);
                if args.contains(&"fetch") {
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
            assert_eq!(steps, expected_steps, "{case}: {result:?}");
            let fetches = steps.iter().filter(|step| *step == "git fetch").count();
            assert_eq!(
                fs::read_to_string(&log)?.lines().collect::<Vec<_>>(),
                [path_utf8(&mirror)?, "drwx------", "-rw-------"].repeat(fetches),
                "{case}: {result:?}"
            );
            assert!(
                fs::read_dir(&root)?
                    .flatten()
                    .all(|entry| { !entry.file_name().as_bytes().starts_with(b".git-fetch-") }),
                "{case}: retained config directory"
            );
            if fail == "0" {
                result?;
                for (args, expected) in [
                    (&["rev-parse", "HEAD"][..], sha.as_str()),
                    (&["remote", "get-url", "origin"], ORIGIN),
                    (
                        &["config", "--get-all", "remote.origin.fetch"],
                        "+refs/heads/*:refs/remotes/origin/*",
                    ),
                ] {
                    assert_eq!(
                        foreman_test_support::git(&destination, args),
                        expected,
                        "{case}"
                    );
                }
            } else {
                assert!(result.is_err(), "{case}: upload-pack failure was ignored");
            }
        }
        Ok(())
    }

    #[test]
    fn a_linked_git_directory_is_refused_without_touching_its_target() -> ForemandResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (workspace, target) = (root.join("ws"), root.join("target"));
        for dir in [&workspace, &target] {
            fs::create_dir(dir)?;
        }
        fs::write(target.join("config"), b"[core]\n")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o751))?;
        let git_directory = workspace.join(".git");
        symlink(&target, &git_directory)?;
        let pinned = open_pinned_dir(&workspace)?;
        assert!(pin_private_git(&pinned, &git_directory).is_err());
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o751);
        assert_eq!(fs::read(target.join("config"))?, b"[core]\n");

        fs::remove_file(&git_directory)?;
        fs::rename(&target, &git_directory)?;
        pin_private_git(&pinned, &git_directory)?;
        let mode = fs::metadata(&git_directory)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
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
            let error = refused_checkout(tmp.path(), mirror, ORIGIN);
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
    fn checkout_rejects_origin_urls_that_could_inject_git_config() -> ForemandResult<()> {
        let tmp = tempfile::tempdir()?;
        let mirror = tmp.path().canonicalize()?;
        for control in ['\n', '\r', '\0', '\t'] {
            let origin = format!("https://user:example-secret@example.invalid/{control}[core]");
            let error = refused_checkout(&mirror, &mirror, &origin).to_string();
            for leak in ["example-secret", "example.invalid"] {
                assert!(!error.contains(leak), "{error}");
            }
        }
        assert_eq!(fs::read_dir(&mirror)?.count(), 0);
        Ok(())
    }

    fn refused_checkout(root: &Path, mirror: &Path, origin: &str) -> crate::error::ForemandError {
        let checkout = RestrictedGitCheckout {
            base_tree: root,
            mirror_path: mirror,
            origin_url: origin,
            base_sha: BASE_SHA,
        };
        init_git_checkout_with(checkout, root, root, |step, _| {
            panic!("unexpected {step} for {mirror:?}")
        })
        .expect_err("unsafe checkout passed validation")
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
