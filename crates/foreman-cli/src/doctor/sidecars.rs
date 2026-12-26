use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use foreman_ipc::{PeerCredentials, SyncUnixRpcClient, is_trusted_macos_system_group_dir};
use foreman_protocol::SocketEndpoint;
use serde_json::json;

use super::control::validate_logical_ancestors;
use super::{CheckStatus, DoctorCheck, DoctorOptions, check, rpc_cfg};
use crate::posix::quote_posix_arg;

pub(super) fn probe_run_dir(run_dir: &Path, euid: u32) -> DoctorCheck {
    if let Err((detail, fix)) = validate_logical_ancestors(run_dir, euid) {
        return check("sidecars", "run_dir", CheckStatus::Fail, detail, Some(fix));
    }

    let meta = match run_dir_metadata(run_dir) {
        Ok(meta) => meta,
        Err(finding) => return finding,
    };
    let mode = meta.mode() & 0o7777;
    let uid = meta.uid();
    let gid = meta.gid();
    if uid != 0 && uid != euid {
        return check(
            "sidecars",
            "run_dir",
            CheckStatus::Fail,
            format!(
                "{} is owned by unexpected uid {uid} (expected root or {euid})",
                run_dir.display()
            ),
            Some(format!(
                "sudo chown -- root:wheel {}",
                quote_posix_arg(&run_dir.to_string_lossy())
            )),
        );
    }
    if (mode & 0o002) != 0 {
        return check(
            "sidecars",
            "run_dir",
            CheckStatus::Fail,
            format!("{} is world-writable (mode {mode:04o})", run_dir.display()),
            Some(format!(
                "chmod -- 0755 {}",
                quote_posix_arg(&run_dir.to_string_lossy())
            )),
        );
    }

    if (mode & 0o020) != 0 && !is_trusted_macos_system_group_dir(uid, gid, mode) {
        return check(
            "sidecars",
            "run_dir",
            CheckStatus::Warn,
            format!("{} is group-writable (mode {mode:04o})", run_dir.display()),
            Some(format!(
                "chmod -- 0755 {}",
                quote_posix_arg(&run_dir.to_string_lossy())
            )),
        );
    }

    check(
        "sidecars",
        "run_dir",
        CheckStatus::Pass,
        format!("{} ok (owner_uid={uid} mode={mode:04o})", run_dir.display()),
        None,
    )
}

fn run_dir_metadata(run_dir: &Path) -> Result<fs::Metadata, DoctorCheck> {
    let meta = match fs::symlink_metadata(run_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(check(
                "sidecars",
                "run_dir",
                CheckStatus::Fail,
                format!("run directory {} does not exist", run_dir.display()),
                Some(format!(
                    "sudo mkdir -m 0755 -p -- {}",
                    quote_posix_arg(&run_dir.to_string_lossy())
                )),
            ));
        }
        Err(err) => {
            return Err(check(
                "sidecars",
                "run_dir",
                CheckStatus::Fail,
                format!("unable to stat {}: {err}", run_dir.display()),
                Some(format!("verify permissions on {}", run_dir.display())),
            ));
        }
    };

    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(check(
            "sidecars",
            "run_dir",
            CheckStatus::Fail,
            format!("{} must be a non-symlink directory", run_dir.display()),
            Some(format!(
                "replace {} with a real 0755 directory",
                run_dir.display()
            )),
        ));
    }

    Ok(meta)
}

pub(super) fn sidecar_ping_check(
    spec: Sidecar,
    path: &Path,
    socket: (u32, u32),
    creds: PeerCredentials,
) -> DoctorCheck {
    let Sidecar {
        name,
        ping_op,
        daemon_name,
        ..
    } = spec;
    let (mode, socket_uid) = socket;
    let pid_str = creds
        .pid
        .map(|p| format!(" peer_pid={p}"))
        .unwrap_or_default();
    if creds.uid != socket_uid {
        return check(
            "sidecars",
            name,
            CheckStatus::Warn,
            format!(
                "{} responded to {ping_op} (peer_uid={}{pid_str} socket_uid={socket_uid} mode={mode:04o}): peer UID differs from socket owner",
                path.display(),
                creds.uid,
            ),
            Some(format!(
                "verify {daemon_name} LaunchDaemon UserName and socket ownership"
            )),
        );
    }
    check(
        "sidecars",
        name,
        CheckStatus::Pass,
        format!(
            "{} ok via {ping_op} (peer_uid={}{pid_str} mode={mode:04o})",
            path.display(),
            creds.uid,
        ),
        None,
    )
}

fn stat_sidecar_socket(
    name: &str,
    path: &Path,
    daemon_name: &str,
) -> Result<(u32, u32), DoctorCheck> {
    let fail =
        |detail: String, fix: String| check("sidecars", name, CheckStatus::Fail, detail, Some(fix));
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(fail(
                format!("socket missing at {}", path.display()),
                format!("start {daemon_name} LaunchDaemon / service"),
            ));
        }
        Err(err) => {
            return Err(fail(
                format!("unable to stat {}: {err}", path.display()),
                format!("verify permissions for {daemon_name} at {}", path.display()),
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(fail(
            format!("{} is not a Unix domain socket", path.display()),
            format!(
                "remove stale entry at {} and restart {daemon_name}",
                path.display()
            ),
        ));
    }
    let mode = meta.mode() & 0o7777;
    if (mode & 0o7000) != 0 {
        return Err(fail(
            format!(
                "{} has unsafe special mode bits ({mode:04o})",
                path.display()
            ),
            format!("rebind {} by restarting {daemon_name}", path.display()),
        ));
    }
    Ok((mode, meta.uid()))
}

pub(super) fn probe_sidecar_socket(
    spec: Sidecar,
    path: &Path,
    euid: u32,
    timeout: Duration,
) -> (DoctorCheck, Option<serde_json::Value>) {
    let Sidecar {
        name,
        endpoint,
        ping_op,
        daemon_name,
    } = spec;
    let fail = |detail: String, fix: String| {
        (
            check("sidecars", name, CheckStatus::Fail, detail, Some(fix)),
            None,
        )
    };
    let (mode, socket_uid) = match stat_sidecar_socket(name, path, daemon_name) {
        Ok(v) => v,
        Err(failed) => return (failed, None),
    };
    let expected_uid = match foreman_ipc::peer::resolve_sidecar_expected_peer_uid_with(
        path,
        endpoint,
        None,
        euid,
        &foreman_ipc::resolve_user_uid,
    ) {
        Ok(uid) => uid,
        Err(err) => {
            return fail(
                format!("{daemon_name}: {err}"),
                format!("verify service account for {daemon_name}"),
            );
        }
    };
    let mut client = match SyncUnixRpcClient::connect(path, rpc_cfg(timeout, expected_uid)) {
        Ok(c) => c,
        Err(err) => {
            return fail(
                format!("unable to connect to {}: {err}", path.display()),
                format!("start or restart {daemon_name}"),
            );
        }
    };
    let creds = match client.peer_credentials() {
        Ok(c) => c,
        Err(err) => {
            return fail(
                format!(
                    "LOCAL_PEERCRED/SO_PEERCRED failed on {}: {err}",
                    path.display()
                ),
                format!("restart {daemon_name}"),
            );
        }
    };
    match client.call(ping_op, json!({})) {
        Ok(ping) => {
            let mut finding = sidecar_ping_check(spec, path, (mode, socket_uid), creds);
            if endpoint == SocketEndpoint::Diag {
                let Some(root) = ping["mirror_root"]
                    .as_str()
                    .filter(|root| Path::new(root).is_absolute())
                else {
                    return fail(
                        "diag.ping did not report an absolute mirror_root".into(),
                        "update foreman-diagd and verify its mirror_root configuration".into(),
                    );
                };
                finding.detail.push_str(&format!(" mirror_root={root}"));
            }
            (finding, Some(ping))
        }
        Err(err) => fail(
            format!(
                "{ping_op} failed on {} (peer_uid={}): {err}",
                path.display(),
                creds.uid
            ),
            format!("inspect {daemon_name} logs and peer UID allowlist"),
        ),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Sidecar {
    pub name: &'static str,
    pub endpoint: SocketEndpoint,
    pub ping_op: &'static str,
    pub daemon_name: &'static str,
}

/// Probes every sidecar, but skips the `foreman-qad` sockets without `visual_qa`.
pub(super) fn probe_sidecars(
    opts: &DoctorOptions,
    euid: u32,
    visual_qa: bool,
) -> impl Iterator<Item = (DoctorCheck, Option<serde_json::Value>)> + '_ {
    [
        (
            "sidecar_broker",
            SocketEndpoint::Broker,
            "broker.ping",
            "foreman-brokerd",
        ),
        (
            "sidecar_relay",
            SocketEndpoint::Relay,
            "relay.ping",
            "foreman-relayd",
        ),
        (
            "sidecar_reviewer",
            SocketEndpoint::Reviewer,
            "reviewer.ping",
            "foreman-reviewerd",
        ),
        (
            "sidecar_qa_lane",
            SocketEndpoint::QaLane,
            "qa.ping",
            "foreman-qad",
        ),
        (
            "sidecar_qa_founder",
            SocketEndpoint::QaFounder,
            "qa.ping",
            "foreman-qad",
        ),
        (
            "sidecar_diag",
            SocketEndpoint::Diag,
            "diag.ping",
            "foreman-diagd",
        ),
    ]
    .into_iter()
    .map(move |(name, endpoint, ping_op, daemon_name)| {
        let spec = Sidecar {
            name,
            endpoint,
            ping_op,
            daemon_name,
        };
        if !visual_qa && matches!(endpoint, SocketEndpoint::QaLane | SocketEndpoint::QaFounder) {
            let detail = "not needed because disable_visual_qa is set in foremand";
            let skipped = check("sidecars", name, CheckStatus::Skip, detail, None);
            return (skipped, None);
        }
        probe_sidecar_socket(
            spec,
            &endpoint.sidecar_path_in(&opts.run_dir),
            euid,
            opts.timeout,
        )
    })
}
