use std::io;
use std::time::Duration;

use serde_json::Value;

use super::{BoundedCmdOutput, CheckStatus, DoctorCheck, DoctorOptions, check};
use crate::posix::quote_posix_arg;

pub(super) const TAILSCALE_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_WEBHOOK_BIND: &str = "127.0.0.1:7432";
const WEBHOOK_PATH: &str = "/foreman/webhooks";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FunnelRoute {
    Missing,
    WrongTarget(Option<String>),
    Active,
}

fn webhook_target(bind: &str) -> String {
    format!("http://{bind}{WEBHOOK_PATH}")
}

impl FunnelRoute {
    fn consider(&mut self, mount: &str, proxy: Option<&str>, expected: &str) {
        if mount.strip_suffix('/').unwrap_or(mount) != WEBHOOK_PATH {
            return;
        }
        let target = proxy.filter(|p| !p.trim().is_empty());
        if target.is_some_and(|p| p.strip_suffix('/').unwrap_or(p) == expected) {
            *self = Self::Active;
        } else if *self == Self::Missing {
            *self = Self::WrongTarget(target.map(str::to_owned));
        }
    }
}

pub(super) fn funnel_webhook_route_json(val: &Value, bind: &str) -> FunnelRoute {
    let Some(allow_funnel) = val.get("AllowFunnel").and_then(Value::as_object) else {
        return FunnelRoute::Missing;
    };
    let Some(web) = val.get("Web").and_then(Value::as_object) else {
        return FunnelRoute::Missing;
    };
    let expected = webhook_target(bind);
    let mut route = FunnelRoute::Missing;
    for (host_port, enabled) in allow_funnel {
        if enabled.as_bool() != Some(true) {
            continue;
        }
        let Some(handlers) = web
            .get(host_port)
            .and_then(|h| h.get("Handlers"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (mount, cfg) in handlers {
            route.consider(mount, cfg.get("Proxy").and_then(Value::as_str), &expected);
        }
    }
    route
}

/// Older clients print handlers below each host. Only trust the current host's header.
pub(super) fn funnel_webhook_route_text(stdout: &str, bind: &str) -> FunnelRoute {
    fn take_field(line: &str) -> (&str, &str) {
        match line.split_once(char::is_whitespace) {
            Some((field, rest)) => (field, rest.trim_start()),
            None => (line, ""),
        }
    }

    let expected = webhook_target(bind);
    let mut route = FunnelRoute::Missing;
    let mut public = false;
    for line in stdout.lines().map(str::trim) {
        if line.starts_with("https://") || line.starts_with("http://") {
            public = line.contains("(Funnel on)");
        } else if public {
            let (mount, handler) = match take_field(line) {
                ("|--" | "|──" | "└──" | "├──", rest) => take_field(rest),
                fields => fields,
            };
            let (kind, target) = take_field(handler);
            route.consider(mount, (kind == "proxy").then_some(target), &expected);
        }
    }
    route
}

pub(super) fn probe_tailscale_funnel(
    opts: &DoctorOptions,
    status_json: Option<&Value>,
    tailscale: impl Fn(&[&str]) -> io::Result<BoundedCmdOutput>,
) -> DoctorCheck {
    if opts.skip_tailscale {
        return check(
            "webhooks",
            "tailscale_funnel",
            CheckStatus::Skip,
            "skipped via --skip-tailscale",
            None,
        );
    }

    let webhook_configured = status_json
        .and_then(|s| s.get("webhook_configured"))
        .and_then(Value::as_bool);
    let webhook_bind = status_json
        .and_then(|s| s.get("webhook_bind_addr"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_WEBHOOK_BIND);
    let expected = webhook_target(webhook_bind);
    let remediation = format!(
        "tailscale funnel --bg --set-path {WEBHOOK_PATH} {}",
        quote_posix_arg(&expected)
    );
    let deliveries = status_json
        .and_then(|s| s.pointer("/webhook_stats/deliveries_total"))
        .and_then(Value::as_u64);
    let webhook_note = match (webhook_configured, deliveries) {
        (Some(true), Some(d)) => {
            format!("foremand webhook listener={webhook_bind} deliveries={d}")
        }
        (Some(false), _) => "foremand webhook secret not configured".to_owned(),
        _ => "foremand status unavailable".to_owned(),
    };

    let warn = |detail: String| {
        check(
            "webhooks",
            "tailscale_funnel",
            CheckStatus::Warn,
            format!("{detail} ({webhook_note})"),
            Some(remediation),
        )
    };
    if let Err(detail) = check_tailscale_backend(&tailscale) {
        return warn(detail);
    }

    let route = match tailscale(&["funnel", "status", "--json"]) {
        Ok(o) if o.status_ok => match serde_json::from_str::<Value>(&o.stdout) {
            Ok(parsed) => funnel_webhook_route_json(&parsed, webhook_bind),
            Err(_) => funnel_webhook_route_text(&o.stdout, webhook_bind),
        },
        Ok(_) => match tailscale(&["funnel", "status"]) {
            Ok(o) if o.status_ok => funnel_webhook_route_text(&o.stdout, webhook_bind),
            Ok(_) | Err(_) => FunnelRoute::Missing,
        },
        Err(err) => return warn(format!("tailscale funnel status failed: {err}")),
    };

    match route {
        FunnelRoute::Missing => warn(format!(
            "Tailscale Funnel route {WEBHOOK_PATH} is not active"
        )),
        FunnelRoute::WrongTarget(found) => warn(format!(
            "Tailscale Funnel route {WEBHOOK_PATH} proxy target is {}, expected {expected}",
            found.as_deref().unwrap_or("unreadable")
        )),
        FunnelRoute::Active if webhook_configured == Some(false) => check(
            "webhooks",
            "tailscale_funnel",
            CheckStatus::Warn,
            format!("Tailscale Funnel routes {WEBHOOK_PATH}, but {webhook_note}"),
            Some("configure webhook.secret in foremand config".to_owned()),
        ),
        FunnelRoute::Active => check(
            "webhooks",
            "tailscale_funnel",
            CheckStatus::Pass,
            format!("Tailscale Funnel active for {WEBHOOK_PATH} ({webhook_note})"),
            None,
        ),
    }
}

fn check_tailscale_backend(
    tailscale: impl Fn(&[&str]) -> io::Result<BoundedCmdOutput>,
) -> Result<(), String> {
    let status_out = match tailscale(&["status", "--peers=false", "--json"]) {
        Ok(o) => o,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err("tailscale binary not found in PATH".to_owned());
        }
        Err(err) => {
            return Err(format!(
                "tailscale status --peers=false --json failed: {err}"
            ));
        }
    };

    if !status_out.status_ok {
        return Err(format!(
            "tailscale status returned non-zero: {}",
            status_out.stderr.trim()
        ));
    }

    let backend_state = serde_json::from_str::<Value>(&status_out.stdout)
        .ok()
        .and_then(|v| {
            v.get("BackendState")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Unknown".to_owned());
    if !backend_state.eq_ignore_ascii_case("Running") {
        return Err(format!("tailscale BackendState={backend_state}"));
    }

    Ok(())
}
