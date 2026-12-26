use serde::Serialize;
use serde_json::Value;
use strum::VariantArray as _;

use crate::child::Source;
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::request::Container;
use crate::session::Session;
use crate::text::{Fields, bounded, date};

const CI_PREFIX: &str = "ovh-vps4-";
const COMPOSE_PREFIX: &str = "prospector-monitoring-";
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
    session: &mut Session<'_>,
) -> Result<Vec<Row>, ObserveError> {
    let args = ["ps", "--all", "--format", "{{json .}}"].map(str::to_owned);
    let source = Source::spawn(config, &config.tools.docker, &args, None)?;
    let output = session.collect(source)?;
    Ok(output
        .split(|&byte| byte == b'\n')
        .filter_map(row)
        .collect())
}

/// Finds the container that now runs `container`, or else its newest one.
pub(super) fn resolve(
    config: &RuntimeConfig,
    session: &mut Session<'_>,
    container: Container,
) -> Result<String, ObserveError> {
    let mut rows = list(config, session)?;
    rows.retain(|row| row.group == Group::Monitoring && belongs_to(&row.name, container));
    let running = rows.iter().position(|row| row.state == Some("running"));
    let row = rows.into_iter().nth(running.unwrap_or(0));
    row.map(|row| row.id).ok_or(ObserveError::NotFound)
}

fn belongs_to(name: &str, container: Container) -> bool {
    let service: &str = container.into();
    let compose = name
        .strip_prefix(COMPOSE_PREFIX)
        .and_then(|rest| rest.strip_suffix("-1"));
    name == service
        || compose.is_some_and(|short| {
            short == service || Some(short) == service.strip_prefix("prospector-")
        })
}

fn group(name: &str) -> Option<Group> {
    if Container::VARIANTS
        .iter()
        .any(|&container| belongs_to(name, container))
    {
        return Some(Group::Monitoring);
    }
    let runner = name.strip_prefix(CI_PREFIX)?;
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    (!runner.is_empty() && name.len() <= 128 && runner.chars().all(valid)).then_some(Group::Ci)
}

fn row(line: &[u8]) -> Option<Row> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let fields = Fields(&value);
    let (name, group) = fields
        .text("Names")?
        .split(',')
        .find_map(|name| Some((name, group(name)?)))?;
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
    fn only_allowlisted_containers_have_a_group() {
        for (name, expected) in [
            ("vmalert", Some(Group::Monitoring)),
            ("prospector-alert-bridge", Some(Group::Monitoring)),
            (
                "prospector-monitoring-alert-bridge-1",
                Some(Group::Monitoring),
            ),
            (
                "prospector-monitoring-prospector-alert-bridge-1",
                Some(Group::Monitoring),
            ),
            ("prospector-monitoring-grafana-1", Some(Group::Monitoring)),
            ("ovh-vps4-Ab.1_x-2", Some(Group::Ci)),
            ("prospector-monitoring-postgres-1", None),
            ("prospector-monitoring-grafana-2", None),
            ("grafana2", None),
            ("ovh-ci-runner", None),
            ("ovh-vps4-", None),
            ("ovh-vps4-a b", None),
            ("x-ovh-vps4-a", None),
        ] {
            assert_eq!(group(name), expected, "{name}");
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
