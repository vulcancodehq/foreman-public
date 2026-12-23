use std::path::Path;

use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, LaunchdProcessType, LaunchdSession, LaunchdSpec, render_launchd_plist,
};
use plist::Dictionary;

use super::super::services::ServiceTarget;
use super::{adjust_program_path, parse_plist};

const BROKER: &str = "/var/run/foreman/broker.sock";
const DIAG: &str = "/var/run/foreman/diag.sock";
const TOOL_PATH: &[(&str, &str)] = &[("PATH", DEFAULT_LAUNCHD_PATH)];

pub(super) fn template(
    service: &ServiceTarget,
    prefix: &Path,
) -> Result<Option<Dictionary>, String> {
    let Some(sidecar) = service.sidecar() else {
        return Ok(None);
    };
    let (options, env, session): (&[&str], _, _) = match sidecar.log_dir {
        "brokerd" => (&["--socket", BROKER], &[][..], LaunchdSession::Inherit),
        "relayd" => (
            &[
                "--socket",
                "/var/run/foreman/relay.sock",
                "--broker-socket",
                BROKER,
            ],
            &[][..],
            LaunchdSession::Inherit,
        ),
        "reviewerd" => (
            &[
                "--socket",
                "/var/run/foreman/reviewer.sock",
                "--broker-socket",
                BROKER,
            ],
            TOOL_PATH,
            LaunchdSession::Inherit,
        ),
        "qad" => (
            &[
                "--config",
                "/etc/pair/qad.json",
                "--lane-socket",
                "/var/run/foreman/qa-lane.sock",
                "--founder-socket",
                "/var/run/foreman/qa-founder.sock",
                "--broker-socket",
                BROKER,
                "--diag-socket",
                DIAG,
            ],
            TOOL_PATH,
            LaunchdSession::Inherit,
        ),
        "diagd" => (&["--socket", DIAG], TOOL_PATH, LaunchdSession::Create),
        _ => return Ok(None),
    };
    let name = sidecar.log_dir;
    let program = format!("/usr/local/bin/foreman-{name}");
    let mut args = vec![program.as_str()];
    if name == "reviewerd" {
        args.extend(["--config", "/etc/pair/reviewerd.json"]);
    }
    args.extend(["--run-as", sidecar.user]);
    args.extend(options);
    let xml = render_launchd_plist(&LaunchdSpec {
        label: &service.label,
        user_name: None,
        throttle_interval: None,
        program_args: &args,
        process_type: LaunchdProcessType::Standard,
        session,
        env,
        stdout_path: &format!("/var/log/foreman/{name}.log"),
        stderr_path: &format!("/var/log/foreman/{name}.err.log"),
    });
    let mut plist = parse_plist(xml.as_bytes())?;
    adjust_program_path(&mut plist, prefix);
    Ok(Some(plist))
}
