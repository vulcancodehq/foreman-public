mod root_launched;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use foreman_ipc::privilege::rundir::PRIVATE_RUN_DIR;
use foreman_ipc::{TrustedFilePolicy, read_trusted_json};
use foreman_protocol::{RUN_DIR, SocketEndpoint};
use plist::{Dictionary, Value};
use tempfile::NamedTempFile;

use super::distribution::is_regular_non_symlink_file;
use super::install::{
    SharedAssets, SystemAsset, open_asset, read_asset, replace_installed, stage_asset,
};
use super::services::{
    BROKER_NOT_RESTARTED, BROKERD_LAUNCHD_LABEL, ManifestChanges, ServiceMode, ServiceTarget,
    SidecarRefresh,
};
use super::sidecars::Sidecar;
use super::{Preview, UpgradeRun, UpgradeStep};
use crate::posix::quote_posix_argv;

const BUNDLED_LAUNCHD: &str = "share/foreman/launchd";
const DEFAULT_PREFIX: &str = "/usr/local";
const DEFAULT_BIN: &str = "/usr/local/bin/";
const PLIST_MODE: u32 = 0o644;
const DEFERRED_PLIST: &str = "If its template changed in this release, the next run reports `differs` and prints the commands that update it by hand";

struct Template {
    value: Dictionary,
    bytes: Vec<u8>,
}

impl Template {
    fn read(assets: &SharedAssets, label: &str, prefix: &Path) -> Result<Option<Self>, String> {
        let name = format!("{label}.plist");
        let Some(bytes) = assets.read("launchd", &name)? else {
            return Ok(None);
        };
        let mut value = parse_plist(&bytes).map_err(|err| format!("{name}: {err}"))?;
        adjust_program_path(&mut value, prefix);
        Ok(Some(Self { value, bytes }))
    }

    fn render(&self, prefix: &Path) -> Result<Cow<'_, [u8]>, String> {
        if prefix == Path::new(DEFAULT_PREFIX) {
            Ok(Cow::Borrowed(&self.bytes))
        } else {
            encode_plist(self.value.clone()).map(Cow::Owned)
        }
    }
}

struct SidecarUpdate<'a> {
    service: &'a ServiceTarget,
    previous: Vec<Dictionary>,
}

#[derive(Default)]
pub(super) struct ManifestUpdate<'a> {
    mode: ServiceMode,
    sidecars: Vec<SidecarUpdate<'a>>,
    pub(super) blocked_sidecars: BTreeMap<String, String>,
    agent: Option<(&'a ServiceTarget, NamedTempFile)>,
}

pub(super) fn prepare<'a>(
    run: &'a UpgradeRun<'_>,
    assets: &SharedAssets,
    stage: &Path,
    mode: ServiceMode,
) -> Result<ManifestUpdate<'a>, String> {
    let mut update = ManifestUpdate {
        mode,
        ..ManifestUpdate::default()
    };
    let mut services = run
        .services
        .iter()
        .filter(|svc| installed_launchd(svc))
        .peekable();
    if run.args.skip_services || services.peek().is_none() {
        return Ok(update);
    }
    let previous_assets = (mode == ServiceMode::Upgrade).then(|| SharedAssets::open(&run.prefix));
    for svc in services {
        let previous = match &previous_assets {
            Some(Ok(assets)) => Template::read(assets, &svc.label, &run.prefix),
            Some(Err(error)) => Err(error.clone()),
            None => Ok(None),
        };
        if svc.use_sudo {
            update.sidecars.push(SidecarUpdate {
                service: svc,
                previous: previous
                    .ok()
                    .flatten()
                    .map(|template| template.value)
                    .into_iter()
                    .chain(root_launched::template(svc, &run.prefix)?)
                    .collect(),
            });
        } else {
            update.agent =
                prepare_agent(run, assets, stage, svc, previous)?.map(|file| (svc, file));
        }
    }
    Ok(update)
}

pub(super) fn apply(
    run: &UpgradeRun<'_>,
    assets: &SharedAssets,
    stage: &Path,
    saved: ManifestUpdate<'_>,
    steps: &mut Vec<UpgradeStep>,
) -> Result<ManifestChanges, String> {
    let mut changes = ManifestChanges {
        mode: saved.mode,
        blocked_sidecars: saved.blocked_sidecars,
        ..ManifestChanges::default()
    };
    for sidecar in &saved.sidecars {
        let service = sidecar.service;
        let result = refresh_sidecar(run, assets, stage, sidecar, &mut changes);
        let (step, refresh) = match result {
            Ok(result) => result,
            Err(error) => (
                UpgradeStep::new(step_name(service), "failed", error),
                Some(SidecarRefresh::Failed),
            ),
        };
        if let Some(refresh) = refresh {
            changes.sidecars.insert(service.label.clone(), refresh);
        }
        if step.status == "ok" && !changes.blocked_sidecars.contains_key(&service.label) {
            changes.current_sidecars.insert(service.label.clone());
        }
        steps.push(step);
    }
    if let Some((service, staged)) = saved.agent {
        changes.foremand = replace_installed(
            staged.path(),
            &service.manifest_path,
            PLIST_MODE,
            foreman_ipc::current_euid(),
        )?;
    }
    changes.foremand |= !changes.kept_previous_broker()
        && changes
            .sidecars
            .values()
            .any(|refresh| !matches!(refresh, SidecarRefresh::Failed));
    Ok(changes)
}

fn installed_launchd(service: &ServiceTarget) -> bool {
    service.program == "launchctl" && is_regular_non_symlink_file(&service.manifest_path)
}

fn step_name(service: &ServiceTarget) -> String {
    format!("plist-{}", service.step_name.trim_start_matches("service-"))
}

fn template_path(root: &Path, service: &ServiceTarget) -> PathBuf {
    root.join(BUNDLED_LAUNCHD)
        .join(format!("{}.plist", service.label))
}

fn installed_bytes(service: &ServiceTarget) -> Result<Vec<u8>, String> {
    let path = &service.manifest_path;
    let file =
        open_asset(path)?.ok_or_else(|| format!("no installed plist at {}", path.display()))?;
    read_asset(path, file)
}

#[derive(Debug, PartialEq, Eq)]
enum PlistDecision {
    Missing,
    Current,
    Replace,
    Differs,
}

fn decide(installed: &[u8], previous: &[Dictionary], latest: Option<&Dictionary>) -> PlistDecision {
    let Some(latest) = latest else {
        return PlistDecision::Missing;
    };
    match parse_plist(installed) {
        Ok(value) if &value == latest => PlistDecision::Current,
        Ok(value) if previous.contains(&value) => PlistDecision::Replace,
        _ => PlistDecision::Differs,
    }
}

fn refresh_sidecar(
    run: &UpgradeRun<'_>,
    assets: &SharedAssets,
    stage: &Path,
    sidecar: &SidecarUpdate<'_>,
    changes: &mut ManifestChanges,
) -> Result<(UpgradeStep, Option<SidecarRefresh>), String> {
    let svc = sidecar.service;
    let next = Template::read(assets, &svc.label, &run.prefix)?;
    let installed = if next.is_some() {
        installed_bytes(svc)?
    } else {
        Vec::new()
    };
    let name = step_name(svc);
    match decide(
        &installed,
        &sidecar.previous,
        next.as_ref().map(|t| &t.value),
    ) {
        PlistDecision::Missing => Ok((
            UpgradeStep::new(name, "skipped", "the release has no template"),
            None,
        )),
        PlistDecision::Current => Ok((
            UpgradeStep::new(
                name,
                "ok",
                format!("already current: {}", svc.manifest_path.display()),
            ),
            None,
        )),
        PlistDecision::Differs => Ok((
            UpgradeStep::new(name, "differs", manual_update(&run.prefix, svc)),
            None,
        )),
        PlistDecision::Replace => {
            if let Some(reason) = changes.blocked_sidecars.get(&svc.label) {
                return Err(format!(
                    "Kept the previous plist and left the service alone because {reason}. Correct this and run `foreman upgrade` again. {DEFERRED_PLIST}."
                ));
            }
            if svc.label != BROKERD_LAUNCHD_LABEL && !changes.restart_broker_first(run)? {
                let detail = format!(
                    "kept the previous plist because {BROKER_NOT_RESTARTED}. {DEFERRED_PLIST}"
                );
                return Ok((UpgradeStep::new(name, "skipped", detail), None));
            }
            let next = next.ok_or("missing release template")?;
            let refresh = replace_sidecar(run, stage, svc, &installed, &next.render(&run.prefix)?)?;
            let action = match refresh {
                SidecarRefresh::Restarted(_) => "refreshed and reloaded",
                _ => "refreshed",
            };
            Ok((
                UpgradeStep::new(
                    name,
                    "ok",
                    format!("{action} {}", svc.manifest_path.display()),
                ),
                Some(refresh),
            ))
        }
    }
}

fn replace_sidecar(
    run: &UpgradeRun<'_>,
    stage: &Path,
    svc: &ServiceTarget,
    previous: &[u8],
    next: &[u8],
) -> Result<SidecarRefresh, String> {
    let publish = |source: &Path| {
        run.ops.replace_system_asset(
            source,
            &svc.manifest_path,
            SystemAsset::Existing(PLIST_MODE),
            run.rpc.json,
        )
    };
    let next = stage_asset(stage, next)?;
    let loaded = run.ops.is_service_loaded(svc)?;
    let backup = loaded.then(|| stage_asset(stage, previous)).transpose()?;
    let running = Sidecar::of(run, svc)
        .filter(|_| loaded)
        .and_then(|sidecar| sidecar.running(run));
    publish(next.path())?;
    let Some(backup) = backup else {
        return Ok(SidecarRefresh::Inactive);
    };
    let Err(error) = svc.reload_launchd(run) else {
        let step = Sidecar::confirm_reload(run, svc, running.as_ref());
        return Ok(SidecarRefresh::Restarted(step));
    };
    if let Err(err) = publish(backup.path()) {
        return Err(format!(
            "{error}. Rollback failed ({err}).\n{}",
            manual_update(&run.prefix, svc)
        ));
    }
    Err(match svc.bootstrap_restored_sidecar(run) {
        Ok(()) => format!(
            "{error}. Rollback succeeded. Restored the previous plist and bootstrapped the service. {DEFERRED_PLIST}."
        ),
        Err(err) => format!(
            "{error}. Rollback incomplete. Restored the previous plist. {err}.\n{}",
            manual_recovery(svc),
        ),
    })
}

/// The default socket that the installed plist serves, relative to the run directory, or `None` if
/// its flags or a `--config` file that the sidecar accepts name another one.
pub(super) fn default_socket(
    run: &UpgradeRun<'_>,
    service: &ServiceTarget,
    endpoint: SocketEndpoint,
) -> Option<PathBuf> {
    let default = endpoint.sidecar_path_in(Path::new(""));
    let plist = installed_bytes(service).and_then(|bytes| parse_plist(&bytes));
    let named = plist
        .ok()
        .and_then(|plist| named_socket(run, service, &plist, endpoint));
    let Some(named) = named else {
        return Some(default);
    };
    let named = [RUN_DIR, PRIVATE_RUN_DIR]
        .iter()
        .find_map(|run_dir| named.strip_prefix(run_dir).ok())?;
    let earlier = endpoint.path_in(Path::new(""));
    [default, earlier].into_iter().find(|path| path == named)
}

fn named_socket(
    run: &UpgradeRun<'_>,
    service: &ServiceTarget,
    plist: &Dictionary,
    endpoint: SocketEndpoint,
) -> Option<PathBuf> {
    let (flag, key) = match endpoint {
        SocketEndpoint::QaFounder => ("--founder-socket", "founder_socket_path"),
        _ => ("--socket", "socket_path"),
    };
    let configured = || {
        let path = Path::new(argument(plist, "--config")?);
        let policy = config_policy(run, service, plist, endpoint)?;
        let config: serde_json::Value = read_trusted_json(path, &policy).ok()??;
        let socket = config[key].as_str().filter(|path| !path.is_empty())?;
        Some(PathBuf::from(socket))
    };
    argument(plist, flag).map(PathBuf::from).or_else(configured)
}

/// The policy that the sidecar itself applies to its `--config` file.
fn config_policy(
    run: &UpgradeRun<'_>,
    service: &ServiceTarget,
    plist: &Dictionary,
    endpoint: SocketEndpoint,
) -> Option<TrustedFilePolicy<'static>> {
    let account_uid = || {
        let user = match plist.get("UserName") {
            Some(user) => user.as_string()?,
            None => service.sidecar()?.user,
        };
        let account = run.ops.accounts().service(user).ok()??;
        Some(account.uid)
    };
    Some(match endpoint {
        SocketEndpoint::Broker => TrustedFilePolicy::private_secret(account_uid()?),
        SocketEndpoint::Relay => TrustedFilePolicy::private_user(account_uid()?)
            .allow_root_owner(true)
            .max_bytes(1024 * 1024),
        _ => TrustedFilePolicy::system(run.ops.system_asset_owner().uid),
    })
}

fn argument<'a>(plist: &'a Dictionary, flag: &str) -> Option<&'a str> {
    let args = plist.get("ProgramArguments")?.as_array()?;
    let mut args = args.iter().filter_map(Value::as_string);
    while let Some(arg) = args.next() {
        match arg.strip_prefix(flag) {
            Some("") => return args.next(),
            Some(value) if value.starts_with('=') => return Some(&value[1..]),
            _ => {}
        }
    }
    None
}

/// Whether the installed plist names an account other than root for `launchd` to use.
pub(super) fn runs_as_service_user(service: &ServiceTarget) -> bool {
    installed_bytes(service)
        .and_then(|bytes| parse_plist(&bytes))
        .is_ok_and(|plist| {
            plist
                .get("UserName")
                .and_then(Value::as_string)
                .is_some_and(|user| !matches!(user, "" | "root"))
        })
}

pub(super) fn starts_as_root(run: &UpgradeRun<'_>, service: &ServiceTarget) -> bool {
    let matches_root_template = || -> Result<bool, String> {
        let installed = parse_plist(&installed_bytes(service)?)?;
        Ok(root_launched::template(service, &run.prefix)?.as_ref() == Some(&installed))
    };
    matches_root_template().unwrap_or(false)
}

/// Whether the plist differs from every template that the upgrade replaces.
pub(super) fn keeps_edited_plist(run: &UpgradeRun<'_>, service: &ServiceTarget) -> bool {
    !starts_as_root(run, service)
        && matches!(
            compare_installed(&run.prefix, service),
            Ok(PlistDecision::Differs)
        )
}

pub(super) fn preview(run: &UpgradeRun<'_>, out: &mut Preview) {
    if run.args.skip_services {
        return;
    }
    for svc in run.services.iter().filter(|svc| installed_launchd(svc)) {
        let name = if svc.use_sudo {
            step_name(svc)
        } else {
            format!("refresh-{}", svc.step_name)
        };
        let path = svc.manifest_path.display();
        if svc.use_sudo && starts_as_root(run, svc) {
            out.sudo(
                &name,
                format!(
                    "{path} starts the sidecar as root, so the upgrade replaces and reloads it"
                ),
            );
        }
        let edited = if svc.use_sudo && keeps_edited_plist(run, svc) {
            ". It has local edits, so unless it matches that template, the upgrade leaves it in place and prints the commands that update it"
        } else {
            ""
        };
        out.step(
            name,
            "planned",
            format!("compare {path} with the verified release template{edited}"),
        );
    }
}

pub(super) fn inspect(run: &UpgradeRun<'_>, steps: &mut Vec<UpgradeStep>) {
    for svc in run.services.iter().filter(|svc| installed_launchd(svc)) {
        if svc.use_sudo {
            steps.push(inspect_sidecar(&run.prefix, svc));
        } else if !run.args.skip_services {
            steps.push(UpgradeStep::new(
                format!("refresh-{}", svc.step_name),
                "present",
                svc.manifest_path.display().to_string(),
            ));
        }
    }
}

fn compare_installed(prefix: &Path, svc: &ServiceTarget) -> Result<PlistDecision, String> {
    let path = template_path(prefix, svc);
    let assets = SharedAssets::open(prefix)?;
    let template = Template::read(&assets, &svc.label, prefix)?
        .ok_or_else(|| format!("no installed release template at {}", path.display()))?;
    let previous = Vec::from_iter(root_launched::template(svc, prefix)?);
    Ok(decide(
        &installed_bytes(svc)?,
        &previous,
        Some(&template.value),
    ))
}

fn inspect_sidecar(prefix: &Path, svc: &ServiceTarget) -> UpgradeStep {
    let (status, detail) = match compare_installed(prefix, svc) {
        Ok(PlistDecision::Current) => ("current", svc.manifest_path.display().to_string()),
        Ok(PlistDecision::Replace) => (
            "differs",
            format!(
                "{} still starts the sidecar as root. Run `foreman upgrade` to replace it.",
                svc.manifest_path.display()
            ),
        ),
        Ok(_) => ("differs", manual_update(prefix, svc)),
        Err(error) => ("unknown", error),
    };
    UpgradeStep::new(step_name(svc), status, detail)
}

fn manual_update(prefix: &Path, svc: &ServiceTarget) -> String {
    let share = template_path(prefix, svc);
    let installed = svc.manifest_path.display().to_string();
    let service = svc.step_name.trim_start_matches("service-");
    let path = prefix.join("bin").join(format!("foreman-{service}"));
    let mut commands = vec![quoted_command(&[
        "sudo",
        "install",
        "-o",
        "0",
        "-g",
        "0",
        "-m",
        "0644",
        "--",
        &share.display().to_string(),
        &installed,
    ])];
    if prefix != Path::new(DEFAULT_PREFIX) {
        commands.extend([
            quoted_command(&[
                "sudo",
                "plutil",
                "-remove",
                "ProgramArguments.0",
                "--",
                &installed,
            ]),
            quoted_command(&[
                "sudo",
                "plutil",
                "-insert",
                "ProgramArguments.0",
                "-string",
                &path.display().to_string(),
                "--",
                &installed,
            ]),
        ]);
    }
    commands.extend(launchd_commands(svc));
    format!(
        "Update {installed} from {} with the commands below. The install command discards host edits. Reapply them before reloading.\n{}",
        share.display(),
        commands.join("\n")
    )
}

fn manual_recovery(svc: &ServiceTarget) -> String {
    let [bootout, bootstrap] = launchd_commands(svc);
    let target = format!("system/{}", svc.label);
    let inspect = quoted_command(&["sudo", "launchctl", "print", &target]);
    format!(
        "Check whether the job is loaded with\n{inspect}\nIf it stays loaded, request unload with\n{bootout}\nOnce it has unloaded, bootstrap the restored plist with\n{bootstrap}"
    )
}

fn launchd_commands(svc: &ServiceTarget) -> [String; 2] {
    let target = format!("system/{}", svc.label);
    let installed = svc.manifest_path.display().to_string();
    [
        quoted_command(&["sudo", "launchctl", "bootout", &target]),
        quoted_command(&["sudo", "launchctl", "bootstrap", "system", &installed]),
    ]
}

fn quoted_command(argv: &[&str]) -> String {
    quote_posix_argv(&argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
}

fn prepare_agent(
    run: &UpgradeRun<'_>,
    assets: &SharedAssets,
    stage: &Path,
    service: &ServiceTarget,
    previous: Result<Option<Template>, String>,
) -> Result<Option<NamedTempFile>, String> {
    let Some(mut latest) = Template::read(assets, &service.label, &run.prefix)? else {
        return Ok(None);
    };
    let mut previous = previous?.map(|template| template.value);
    let mut installed = parse_plist(&installed_bytes(service)?)
        .map_err(|err| format!("{}: {err}", service.manifest_path.display()))?;
    let original = installed.clone();
    if program_arg(&mut installed).and_then(|arg| arg.as_string())
        == Some("/usr/local/bin/foremand")
    {
        adjust_program_path(&mut installed, &run.prefix);
    }
    for key in ["StandardOutPath", "StandardErrorPath"] {
        latest.value.remove(key);
        if let Some(old) = &mut previous {
            old.remove(key);
        }
    }
    merge_plist(&mut installed, previous.as_ref(), &latest.value);
    if installed == original {
        return Ok(None);
    }
    stage_asset(stage, &encode_plist(installed)?).map(Some)
}

fn program_arg(plist: &mut Dictionary) -> Option<&mut Value> {
    plist
        .get_mut("ProgramArguments")?
        .as_array_mut()?
        .first_mut()
}

fn adjust_program_path(plist: &mut Dictionary, prefix: &Path) {
    if prefix != Path::new(DEFAULT_PREFIX)
        && let Some(arg) = program_arg(plist)
        && let Some(binary) = arg
            .as_string()
            .and_then(|arg| arg.strip_prefix(DEFAULT_BIN))
    {
        *arg = Value::String(format!("{}/{binary}", prefix.join("bin").display()));
    }
}

fn merge_plist(installed: &mut Dictionary, previous: Option<&Dictionary>, latest: &Dictionary) {
    if let Some(previous) = previous {
        installed.retain(|key, val| latest.contains_key(key) || previous.get(key) != Some(val));
    }
    for (key, next) in latest {
        let old = previous.and_then(|m| m.get(key));
        let current = installed.get_mut(key);
        match (current, old, next) {
            (Some(current), Some(old), next) if current == old => *current = next.clone(),
            (Some(Value::Dictionary(current)), old, Value::Dictionary(next)) => {
                merge_plist(current, old.and_then(Value::as_dictionary), next);
            }
            (None, None, next) => {
                installed.insert(key.clone(), next.clone());
            }
            _ => {}
        }
    }
}

fn parse_plist(bytes: &[u8]) -> Result<Dictionary, String> {
    Value::from_reader(Cursor::new(bytes))
        .map_err(|err| err.to_string())?
        .into_dictionary()
        .ok_or_else(|| "expected a plist dictionary".to_owned())
}

fn encode_plist(value: Dictionary) -> Result<Vec<u8>, String> {
    let mut xml = Vec::new();
    Value::Dictionary(value)
        .to_writer_xml(&mut xml)
        .map_err(|err| err.to_string())?;
    Ok(xml)
}

#[cfg(test)]
#[path = "../../tests/integration/upgrade/manifests.rs"]
mod tests;
