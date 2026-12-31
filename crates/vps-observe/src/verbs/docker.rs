use serde::Serialize;
use serde_json::Value;

use crate::child::Source;
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::{DockerConfig, DockerContainerSpec};
use crate::session::Session;
use crate::text::{Fields, bounded, date};

const STATES: &[&str] = &[
    "created",
    "running",
    "paused",
    "restarting",
    "removing",
    "exited",
    "dead",
];

#[derive(Serialize)]
pub(super) struct Summary {
    pub(super) containers: Vec<Row>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Group {
    Monitoring,
    Ci,
}

#[derive(Serialize)]
pub(super) struct Row {
    id: String,
    name: String,
    /// Repository name and tag, without registry, path and digest.
    image: Option<String>,
    state: Option<&'static str>,
    status_summary: Option<String>,
    created_at: Option<String>,
    group: Group,
}

pub(super) fn list(
    config: &RuntimeConfig,
    docker: &DockerConfig,
    session: &mut Session<'_>,
) -> Result<Vec<Row>, ObserveError> {
    let args = ["ps", "--all", "--format", "{{json .}}"].map(str::to_owned);
    let source = Source::spawn(config, &config.tools.docker, &args, None)?;
    let output = session.collect(source)?;
    Ok(output
        .split(|&byte| byte == b'\n')
        .filter_map(|line| row(docker, line))
        .collect())
}

/// Finds the container that now runs `container`, or else its newest one.
pub(super) fn resolve(
    config: &RuntimeConfig,
    docker: &DockerConfig,
    session: &mut Session<'_>,
    container: &DockerContainerSpec,
) -> Result<String, ObserveError> {
    let mut rows = list(config, docker, session)?;
    let names = container.docker_names(docker);
    rows.retain(|row| names.contains(&row.name));
    let running = rows.iter().position(|row| row.state == Some("running"));
    let row = rows.into_iter().nth(running.unwrap_or(0));
    row.map(|row| row.id).ok_or(ObserveError::NotFound)
}

fn group(docker: &DockerConfig, name: &str) -> Option<Group> {
    let mut containers = docker.containers.iter().map(|one| &one.0);
    if containers.any(|one| one.docker_names(docker).iter().any(|known| known == name)) {
        return Some(Group::Monitoring);
    }
    let runner = name.strip_prefix(docker.ci_prefix.as_deref()?)?;
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    (!runner.is_empty() && name.len() <= 128 && runner.chars().all(valid)).then_some(Group::Ci)
}

fn row(docker: &DockerConfig, line: &[u8]) -> Option<Row> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let fields = Fields(&value);
    let (name, group) = fields
        .text("Names")?
        .split(',')
        .find_map(|name| Some((name, group(docker, name)?)))?;
    let state = fields.text("State");
    Some(Row {
        id: bounded(fields.text("ID")?, 64, |c| c.is_ascii_hexdigit())?,
        name: name.to_owned(),
        image: fields.text("Image").and_then(image),
        state: STATES.iter().copied().find(|known| state == Some(known)),
        status_summary: fields.text("Status").and_then(|status| {
            bounded(status, 64, |c| {
                c.is_ascii_alphanumeric() || " ():".contains(c)
            })
        }),
        created_at: fields.text("CreatedAt").and_then(date),
        group,
    })
}

fn image(reference: &str) -> Option<String> {
    let (_, short) = reference.rsplit_once('/').unwrap_or(("", reference));
    let short = short.split('@').next()?;
    bounded(short, 128, |c| {
        c.is_ascii_alphanumeric() || "._-:".contains(c)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_configured_containers_have_a_group() {
        let docker: DockerConfig = serde_json::from_str(
            r#"{"ci_prefix":"ovh-vps4-","compose_prefix":"acme-monitoring-","containers":[
                {"name":"acme-alert-bridge","aliases":["alert-bridge"]},
                {"name":"vmalert"},{"name":"grafana"}]}"#,
        )
        .unwrap();
        for (name, expected) in [
            ("vmalert", Some(Group::Monitoring)),
            ("alert-bridge", None),
            ("acme-alert-bridge", Some(Group::Monitoring)),
            ("acme-monitoring-alert-bridge-1", Some(Group::Monitoring)),
            (
                "acme-monitoring-acme-alert-bridge-1",
                Some(Group::Monitoring),
            ),
            ("acme-monitoring-grafana-1", Some(Group::Monitoring)),
            ("ovh-vps4-Ab.1_x-2", Some(Group::Ci)),
            ("acme-monitoring-postgres-1", None),
            ("acme-monitoring-grafana-2", None),
            ("grafana2", None),
            ("ovh-ci-runner", None),
            ("ovh-vps4-", None),
            ("ovh-vps4-a b", None),
            ("x-ovh-vps4-a", None),
        ] {
            assert_eq!(group(&docker, name), expected, "{name}");
            assert_eq!(group(&DockerConfig::default(), name), None, "{name}");
        }
    }

    #[test]
    fn an_image_shows_neither_registry_nor_digest() {
        for (reference, shown) in [
            ("grafana/grafana:13.0.2", Some("grafana:13.0.2")),
            ("host:5000/team/app@sha256:00ff", Some("app")),
            ("caddy", Some("caddy")),
            ("bad image", None),
        ] {
            assert_eq!(image(reference).as_deref(), shown);
        }
    }
}
