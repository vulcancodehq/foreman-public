use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use foreman_ipc::cli::JsonView;
use foreman_ipc::privilege::rundir::{Accounts, DirOwner, RundirRoots};
use foreman_ipc::{
    IpcError, SyncRpcConfig, SyncUnixRpcClient, is_trusted_ancestor_meta, open_trusted_dir_chain,
};
use serde_json::{Value, json};

use super::{CheckStatus, DoctorCheck, DoctorOptions, check, rpc_cfg};
use crate::posix::quote_posix_arg;
use crate::rpc_client::resolve_socket_path;
use crate::upgrade::rundir::{HELPER_PATH, REPAIR, Rundir, discover_lane_socket};

pub(super) fn validate_logical_ancestors(target: &Path, euid: u32) -> Result<(), (String, String)> {
    if !target.is_absolute() || target.components().any(|c| c == Component::ParentDir) {
        return Err((
            format!(
                "path {} must be absolute and must not contain '..' traversal segments",
                target.display()
            ),
            format!(
                "configure a normalized absolute path for {}",
                target.display()
            ),
        ));
    }
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    match open_trusted_dir_chain(parent, Some(euid)) {
        Ok(_) => Ok(()),
        Err(IpcError::UnsafePath { path, reason }) => {
            if reason == "untrusted leaf directory ownership or permissions"
                && (path == parent
                    || fs::canonicalize(parent).is_ok_and(|resolved| resolved == path))
                && fs::symlink_metadata(&path).is_ok_and(|meta| {
                    meta.is_dir()
                        && is_trusted_ancestor_meta(meta.uid(), meta.gid(), meta.mode(), Some(euid))
                })
            {
                return Ok(());
            }
            Err((
                format!(
                    "unsafe ancestor {} above {}: {reason}",
                    path.display(),
                    target.display()
                ),
                format!("verify ownership and permissions on {}", path.display()),
            ))
        }
        Err(err) => Err((
            err.to_string(),
            format!("verify permissions and existence of {}", parent.display()),
        )),
    }
}

pub(super) fn probe_foremand_socket(
    opts: &DoctorOptions,
    euid: u32,
) -> (DoctorCheck, Option<Value>) {
    let path = match resolve_socket_path(opts.socket.as_deref()) {
        Ok(p) => p,
        Err(err) => {
            return (
                check(
                    "control_plane",
                    "foremand_socket",
                    CheckStatus::Fail,
                    err.to_string(),
                    Some("pass --socket <PATH> or set FOREMAN_SOCKET / HOME".to_owned()),
                ),
                None,
            );
        }
    };

    let (mode, perm_issues, remediations) = match control_socket_metadata(&path, euid) {
        Ok(meta) => meta,
        Err(finding) => return (finding, None),
    };

    let (ping, status) = match ping_and_status(&path, rpc_cfg(opts.timeout, euid)) {
        Ok((ping, status)) => (ping, Some(status)),
        Err(finding) => return (finding, None),
    };

    if !perm_issues.is_empty() {
        return (
            check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                perm_issues.join("; "),
                Some(remediations.join(" && ")),
            ),
            status,
        );
    }

    let pv = JsonView(&ping);
    (
        check(
            "control_plane",
            "foremand_socket",
            CheckStatus::Pass,
            format!(
                "{} ok (version={} pid={} uptime={}s peer_uid={euid} mode={mode:04o})",
                path.display(),
                pv.str("version", "?"),
                pv.u64("pid"),
                pv.u64("uptime_secs"),
            ),
            None,
        ),
        status,
    )
}

pub(super) fn probe_foremand_lane_socket(
    opts: &DoctorOptions,
    status_json: Option<&Value>,
    euid: u32,
) -> DoctorCheck {
    let configured = status_json
        .and_then(|s| s.get("lane_socket_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let fallback = opts.run_dir.join("foremand-lane.sock");
    let path = match configured {
        Some(p) => p,
        None if fs::symlink_metadata(&fallback).is_ok() => fallback,
        None => {
            return check(
                "control_plane",
                "foremand_lane_socket",
                CheckStatus::Skip,
                "foremand-lane.sock is not configured or present in run_dir",
                None,
            );
        }
    };

    let mode = match lane_socket_mode(&path) {
        Ok(mode) => mode,
        Err(finding) => return finding,
    };

    let mut client = match SyncUnixRpcClient::connect(&path, rpc_cfg(opts.timeout, euid)) {
        Ok(c) => c,
        Err(err) => {
            return check(
                "control_plane",
                "foremand_lane_socket",
                CheckStatus::Fail,
                format!("connect/peer-UID check failed on {}: {err}", path.display()),
                Some(
                    "ensure foremand is listening on foremand-lane.sock as the founder UID"
                        .to_owned(),
                ),
            );
        }
    };
    match client.call("ping", json!({})) {
        Ok(resp) => {
            let v = JsonView(&resp);
            check(
                "control_plane",
                "foremand_lane_socket",
                CheckStatus::Pass,
                format!(
                    "{} ok (pid={} peer_uid={euid} mode={mode:04o})",
                    path.display(),
                    v.u64("pid"),
                ),
                None,
            )
        }
        Err(err) => check(
            "control_plane",
            "foremand_lane_socket",
            CheckStatus::Fail,
            format!("ping failed on {}: {err}", path.display()),
            Some("inspect foremand lane RPC server logs".to_owned()),
        ),
    }
}

pub(super) fn discover_boot_rundir(
    status: Option<&Value>,
    euid: u32,
    system_launchd_dir: &Path,
) -> Rundir {
    let home = std::env::home_dir();
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    Rundir::new(
        discover_lane_socket(status, home.as_deref(), xdg.as_deref(), euid),
        DirOwner {
            uid: euid,
            gid: foreman_ipc::current_egid(),
        },
        RundirRoots::system(),
        Path::new(HELPER_PATH),
        system_launchd_dir,
    )
}

pub(super) fn probe_rundir(
    rundir: &Rundir,
    owner: DirOwner,
    accounts: &dyn Accounts,
) -> DoctorCheck {
    let findings = rundir.findings(owner, accounts);
    let (status, detail, remediation) = if !findings.is_empty() {
        (
            CheckStatus::Warn,
            findings.join(". "),
            Some(format!(
                "To repair the root-owned boot job and its directories, {REPAIR}."
            )),
        )
    } else if let Some(reason) = rundir.unmanaged_reason() {
        (CheckStatus::Skip, reason, None)
    } else {
        (
            CheckStatus::Pass,
            "the boot job, its root-owned helper and the provisioned directories are current"
                .to_owned(),
            None,
        )
    };
    check("sidecars", "rundir", status, detail, remediation)
}

pub(super) fn report_rundir_findings(
    foremand: &mut DoctorCheck,
    lane: &mut DoctorCheck,
    rundir: &Rundir,
    plist_owner: DirOwner,
) {
    if !rundir.manages_lane() {
        return;
    }
    if foremand.status == CheckStatus::Fail {
        let differences = rundir.lane_differences();
        if !differences.is_empty() {
            foremand.detail.push_str(". ");
            foremand.detail.push_str(&differences.join(". "));
            foremand.remediation = Some(format!(
                "To restore the macOS lane directory after a reboot, {REPAIR}."
            ));
        }
    }
    if lane.status == CheckStatus::Pass
        && let Err(detail) = rundir.check_boot_plist(plist_owner)
    {
        lane.status = CheckStatus::Warn;
        lane.detail.push_str(". ");
        lane.detail.push_str(&detail);
        lane.remediation = Some(format!(
            "To install the rundir LaunchDaemon so foremand can start after macOS reboots, {REPAIR}."
        ));
    }
}

pub(super) fn probe_github_sync(status_json: Option<&Value>) -> DoctorCheck {
    let (status, detail, remediation) = match status_json {
        None => (CheckStatus::Skip, "foremand status unavailable", None),
        Some(value) => match value.get("github_sync_configured").and_then(Value::as_bool) {
            Some(true) => (CheckStatus::Pass, "GitHub sync is configured", None),
            Some(false) => (
                CheckStatus::Fail,
                "foremand has no GitHub sync client",
                Some("Set FOREMAN_GITHUB_TOKEN for foremand (or use --github-token-env) per docs/setup.md step 4 and restart the LaunchAgent.".to_owned()),
            ),
            None => (
                CheckStatus::Warn,
                "foremand did not report GitHub sync configuration",
                Some("Restart foremand on the installed version.".to_owned()),
            ),
        },
    };
    check("control_plane", "github_sync", status, detail, remediation)
}

pub(super) fn visual_qa_disabled(status: Option<&Value>) -> bool {
    status.is_some_and(|status| status["disable_visual_qa"] == true)
}

/// Checks PR-only mode and the backend-only profile, each only while `foremand` runs with it.
pub(super) fn probe_host_profile(status: Option<&Value>) -> Vec<DoctorCheck> {
    let Some(status) = status else {
        return Vec::new();
    };
    let pr_only = status["disable_auto_merge"] == true;
    let mut checks = Vec::new();
    if pr_only {
        let (result, detail, fix) = match status.get("relay_policy_error") {
            Some(Value::Null) => (
                CheckStatus::Pass,
                "foremand and foreman-relayd both refuse to merge or arm auto-merge".to_owned(),
                None,
            ),
            error => (
                CheckStatus::Fail,
                error
                    .and_then(Value::as_str)
                    .unwrap_or("foremand did not report the relay policy")
                    .to_owned(),
                Some("start the installed foreman-relayd with --pr-only, or set pr_only in relayd.json".to_owned()),
            ),
        };
        checks.push(check("control_plane", "pr_only", result, detail, fix));
    }
    if visual_qa_disabled(Some(status)) {
        let required = status["visual_qa_required_by"].as_array();
        let required: Vec<_> = required
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let repos = required.join(", ");
        let (result, detail, fix) = if required.is_empty() {
            (
                CheckStatus::Pass,
                "Visual QA is intentionally disabled".to_owned(),
                None,
            )
        } else if pr_only {
            (
                CheckStatus::Pass,
                format!(
                    "Visual QA is intentionally disabled. Note: {repos} requires it to merge, so another host must publish it before the founder merges"
                ),
                None,
            )
        } else {
            (
                CheckStatus::Fail,
                format!(
                    "Visual QA is disabled, but {repos} requires it to merge, so auto-merge waits forever"
                ),
                Some(
                    "set disable_auto_merge too, or stop requiring the Visual QA check".to_owned(),
                ),
            )
        };
        checks.push(check("control_plane", "visual_qa", result, detail, fix));
    }
    checks
}

pub(super) fn probe_recent_launch_failures(status_json: Option<&Value>) -> DoctorCheck {
    let summary = status_json.and_then(|s| s.get("recent_launch_failures"));
    let (status, detail, remediation) = match summary
        .and_then(|s| Some((s, s.get("count")?.as_u64()?)))
    {
        Some((_, 0)) => (
            CheckStatus::Pass,
            "no launch failures in the last 24h".to_owned(),
            None,
        ),
        Some((summary, count)) => {
            let issue = JsonView(summary).str("latest_issue", "unknown");
            let repo = issue
                .rsplit_once('#')
                .map_or_else(|| "<repo>".to_owned(), |(repo, _)| quote_posix_arg(repo));
            let suffix = if count == 1 { "" } else { "s" };
            let mut detail = format!(
                "{count} pre-spawn launch failure{suffix} in the last 24h (latest issue: {issue})"
            );
            if let Some(cause) = summary.get("latest_cause").and_then(Value::as_str) {
                detail.push_str(". Latest cause was ");
                detail.push_str(cause);
            }
            (
                CheckStatus::Warn,
                detail,
                Some(format!(
                    "inspect with foreman lanes {repo} --all or foreman reconcile {repo}"
                )),
            )
        }
        None => (
            CheckStatus::Skip,
            "launch failure summary unavailable".to_owned(),
            None,
        ),
    };
    check(
        "control_plane",
        "recent_launch_failures",
        status,
        detail,
        remediation,
    )
}

fn control_dir_findings(path: &Path, euid: u32) -> (Vec<String>, Vec<String>) {
    let mut perm_issues = Vec::new();
    let mut remediations = Vec::new();
    if let Some(parent) = path.parent() {
        if let Err((detail, fix)) = validate_logical_ancestors(parent, euid) {
            perm_issues.push(detail);
            remediations.push(fix);
        }
        match fs::symlink_metadata(parent) {
            Ok(pm) => {
                if pm.file_type().is_symlink() || !pm.is_dir() {
                    perm_issues.push(format!(
                        "control directory {} must be a non-symlink directory",
                        parent.display()
                    ));
                    remediations.push(format!(
                        "replace {} with a real mode-0700 founder-owned directory",
                        parent.display()
                    ));
                } else {
                    let pmode = pm.mode() & 0o7777;
                    if pm.uid() != euid {
                        perm_issues.push(format!(
                            "control directory {} is owned by uid {}, expected founder uid {euid}",
                            parent.display(),
                            pm.uid()
                        ));
                        remediations.push(format!(
                            "chown -- {euid} {}",
                            quote_posix_arg(&parent.to_string_lossy())
                        ));
                    }
                    if pmode != 0o700 {
                        perm_issues.push(format!(
                            "control directory {} has unsafe mode {pmode:04o} (must be owner-only 0700)",
                            parent.display()
                        ));
                        remediations.push(format!(
                            "chmod -- 0700 {}",
                            quote_posix_arg(&parent.to_string_lossy())
                        ));
                    }
                }
            }
            Err(err) => {
                perm_issues.push(format!(
                    "unable to stat control directory {}: {err}",
                    parent.display()
                ));
                remediations.push(format!(
                    "mkdir -m 0700 -p -- {}",
                    quote_posix_arg(&parent.to_string_lossy())
                ));
            }
        }
    }

    (perm_issues, remediations)
}

fn control_socket_metadata(
    path: &Path,
    euid: u32,
) -> Result<(u32, Vec<String>, Vec<String>), DoctorCheck> {
    let (mut perm_issues, mut remediations) = control_dir_findings(path, euid);

    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                format!("socket missing at {}", path.display()),
                Some("start foremand (LaunchAgent or `foremand serve`)".to_owned()),
            ));
        }
        Err(err) => {
            return Err(check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                format!("unable to stat {}: {err}", path.display()),
                Some(
                    "verify ownership and permissions on the foremand control directory".to_owned(),
                ),
            ));
        }
    };

    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(check(
            "control_plane",
            "foremand_socket",
            CheckStatus::Fail,
            format!("{} is not a regular Unix domain socket", path.display()),
            Some(format!(
                "remove stale file at {} and restart foremand",
                path.display()
            )),
        ));
    }

    let mode = meta.mode() & 0o7777;
    if meta.uid() != euid {
        perm_issues.push(format!(
            "socket {} is owned by uid {}, expected founder uid {euid}",
            path.display(),
            meta.uid()
        ));
        remediations.push(format!(
            "chown -- {euid} {}",
            quote_posix_arg(&path.to_string_lossy())
        ));
    }
    if mode != 0o600 {
        perm_issues.push(format!(
            "socket {} has unsafe mode {mode:04o} (must be owner-only 0600)",
            path.display()
        ));
        remediations.push(format!(
            "chmod -- 0600 {}",
            quote_posix_arg(&path.to_string_lossy())
        ));
    }

    Ok((mode, perm_issues, remediations))
}

fn lane_socket_mode(path: &Path) -> Result<u32, DoctorCheck> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) => {
            return Err(check(
                "control_plane",
                "foremand_lane_socket",
                CheckStatus::Fail,
                format!(
                    "configured lane socket {} unavailable: {err}",
                    path.display()
                ),
                Some("restart foremand so it binds lane_socket_path".to_owned()),
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(check(
            "control_plane",
            "foremand_lane_socket",
            CheckStatus::Fail,
            format!("{} is not a Unix domain socket", path.display()),
            Some(format!(
                "remove stale file at {} and restart foremand",
                path.display()
            )),
        ));
    }
    let mode = meta.mode() & 0o7777;
    if (mode & 0o7000) != 0 {
        return Err(check(
            "control_plane",
            "foremand_lane_socket",
            CheckStatus::Fail,
            format!(
                "{} has unsafe special mode bits ({mode:04o})",
                path.display()
            ),
            Some(format!("rebind {} via foremand", path.display())),
        ));
    }

    Ok(mode)
}

fn ping_and_status(path: &Path, config: SyncRpcConfig) -> Result<(Value, Value), DoctorCheck> {
    let mut client = match SyncUnixRpcClient::connect(path, config) {
        Ok(c) => c,
        Err(err) => {
            return Err(check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                format!("connect/peer-auth failed for {}: {err}", path.display()),
                Some("ensure foremand is running as the founder account".to_owned()),
            ));
        }
    };

    let ping = match client.call("ping", json!({})) {
        Ok(v) => v,
        Err(err) => {
            return Err(check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                format!("ping failed on {}: {err}", path.display()),
                Some("inspect foremand logs and restart the service".to_owned()),
            ));
        }
    };

    let status = match client.call("status", json!({})) {
        Ok(v) => v,
        Err(err) => {
            return Err(check(
                "control_plane",
                "foremand_socket",
                CheckStatus::Fail,
                format!("status RPC failed on {}: {err}", path.display()),
                Some("inspect foremand logs and restart the service".to_owned()),
            ));
        }
    };

    Ok((ping, status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_profile_fails_only_what_would_merge_or_wait_forever() {
        use CheckStatus::{Fail, Pass};
        let qa = |pr_only: bool, required: &[&str]| {
            json!({
                "disable_auto_merge": pr_only, "relay_policy_error": null,
                "disable_visual_qa": true, "visual_qa_required_by": required
            })
        };
        for (status, expected) in [
            (json!({}), vec![]),
            (
                json!({ "disable_auto_merge": true, "relay_policy_error": null }),
                vec![("pr_only", Pass)],
            ),
            (
                json!({ "disable_auto_merge": true, "relay_policy_error": "no relay" }),
                vec![("pr_only", Fail)],
            ),
            (
                json!({ "disable_auto_merge": true }),
                vec![("pr_only", Fail)],
            ),
            (qa(false, &[]), vec![("visual_qa", Pass)]),
            (qa(false, &["acme/app"]), vec![("visual_qa", Fail)]),
            (
                qa(true, &["acme/app"]),
                vec![("pr_only", Pass), ("visual_qa", Pass)],
            ),
        ] {
            let checks = probe_host_profile(Some(&status));
            let found: Vec<_> = checks
                .iter()
                .map(|check| (check.name.as_str(), check.status))
                .collect();
            assert_eq!(found, expected, "{status}");
        }
        let advisory = probe_host_profile(Some(&qa(true, &["acme/app"])));
        assert!(advisory[1].detail.contains("acme/app"));
        assert!(probe_host_profile(None).is_empty());
    }
}
