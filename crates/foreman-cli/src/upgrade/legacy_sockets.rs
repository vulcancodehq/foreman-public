use std::collections::BTreeSet;
use std::path::PathBuf;

use foreman_protocol::{SidecarDirs, SocketEndpoint};

use super::services::ServiceTarget;
use super::{Preview, UpgradeRun, UpgradeStep, manifests};

const STEP: &str = "legacy-sockets";

fn sidecars(run: &UpgradeRun<'_>, selected: impl Fn(&ServiceTarget) -> bool) -> Vec<SidecarDirs> {
    run.services
        .iter()
        .filter(|service| service.program == "launchctl" && selected(service))
        .filter_map(ServiceTarget::sidecar)
        .collect()
}

fn existing_paths(run: &UpgradeRun<'_>, sidecars: &[SidecarDirs]) -> Vec<PathBuf> {
    let owned = |endpoint: &SocketEndpoint| {
        sidecars
            .iter()
            .any(|dirs| endpoint.socket_subdir() == Some(dirs.socket_dir))
    };
    SocketEndpoint::SIDECARS
        .into_iter()
        .filter(owned)
        .map(|endpoint| endpoint.path_in(&run.env.rundir_roots.run_dir))
        .flat_map(|socket| [socket.with_extension("sock.lock"), socket])
        .filter(|path| path.symlink_metadata().is_ok())
        .collect()
}

fn list(paths: &[PathBuf]) -> String {
    let paths: Vec<_> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    paths.join(", ")
}

pub(super) fn preview(run: &UpgradeRun<'_>, out: &mut Preview) {
    if run.args.skip_services {
        return;
    }
    let managed = sidecars(run, |service| {
        service.installed && !manifests::keeps_edited_plist(run, service)
    });
    let found = existing_paths(run, &managed);
    if !found.is_empty() {
        out.step(
            STEP,
            "planned",
            format!("remove once unused: {}", list(&found)),
        );
        out.sudo(STEP, "sockets from an earlier release remain");
    }
}

pub(super) fn remove(
    run: &UpgradeRun<'_>,
    current_sidecars: &BTreeSet<String>,
    steps: &mut Vec<UpgradeStep>,
) {
    let sidecars = sidecars(run, |service| current_sidecars.contains(&service.label));
    let found = existing_paths(run, &sidecars);
    let (Some(rundir), false) = (&run.rundir, found.is_empty()) else {
        return;
    };
    let result = rundir.remove_flat_sockets(run, sidecars);
    let (kept, removed): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|path| path.symlink_metadata().is_ok());
    let mut details = Vec::from_iter(result.as_ref().err().cloned());
    if !removed.is_empty() {
        details.push(format!("removed {}", list(&removed)));
    }
    if !kept.is_empty() {
        details.push(format!(
            "kept {}, which is in use or not a stale Foreman socket",
            list(&kept)
        ));
    }
    let status = match result {
        Err(_) => "failed",
        Ok(()) if removed.is_empty() => "skipped",
        Ok(()) => "ok",
    };
    steps.push(UpgradeStep::new(STEP, status, details.join(". ")));
}
