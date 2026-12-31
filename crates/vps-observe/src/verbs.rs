mod docker;
mod foreman;
mod health;
mod host;
mod sidecar;
mod transcript;
mod units;

use serde::Serialize;

use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::HostConfig;
use crate::io::Streams;
use crate::policy::{self, Transcript};
use crate::request::{Request, SidecarKind};
use crate::session::Session;
use crate::slots::{self, Pool, Slot};
use crate::text::push_record;

/// Answers `request`. Summaries keep the admission slot, and streams trade it for a stream slot.
pub(crate) fn answer(
    config: &RuntimeConfig,
    host: &HostConfig,
    streams: &Streams<'_>,
    request: Request,
    admission: Slot,
) -> Result<(), ObserveError> {
    let mut session = Session::new(config, host, streams)?;
    let stream = |pool, transcript: Option<Transcript<'_>>| {
        if transcript.is_some_and(|transcript| !policy::grants(config, host, transcript)) {
            return Err(ObserveError::TranscriptDisabled);
        }
        let slot = slots::acquire(config, pool)?;
        drop(admission);
        Ok(slot)
    };
    match request {
        Request::DockerPs {} => {
            let containers = docker::list(config, &host.docker.0, &mut session)?;
            reply(&mut session, &docker::Summary { containers })
        }
        Request::UnitStatus {} => {
            let status = units::status(config, &host.status_units, &mut session)?;
            reply(&mut session, &status)
        }
        Request::HostHealth { target } => {
            let health = host::health(config, host.target(target.as_ref())?)?;
            reply(&mut session, &health)
        }
        Request::CoordHealth { target } => {
            let target = host.target(target.as_ref())?;
            let health = health::coordinator(config, target, &mut session)?;
            reply(&mut session, &health)
        }
        Request::ForemanStatus { target } => {
            let target = host.target(target.as_ref())?;
            let status = foreman::status(config, target, &mut session)?;
            reply(&mut session, &status)
        }
        Request::ForemanLanes { target } => {
            let target = host.target(target.as_ref())?;
            let lanes = foreman::lanes(config, target, &mut session)?;
            reply(&mut session, &lanes)
        }
        Request::ForemanSidecars { target } => {
            let target = host.target(target.as_ref())?;
            let sidecars = sidecar::summary(config, target, &mut session)?;
            reply(&mut session, &sidecars)
        }
        Request::ForemanLogReview { job_id, target } => {
            let target = host.target(target.as_ref())?;
            sidecar::transcript(config, target, &mut session, SidecarKind::Review, &job_id)
        }
        Request::ForemanLogQa {
            assessment_id,
            target,
        } => {
            let target = host.target(target.as_ref())?;
            let kind = SidecarKind::Qa;
            sidecar::transcript(config, target, &mut session, kind, &assessment_id)
        }
        Request::ForemanEvents { since, target } => {
            let target = host.target(target.as_ref())?;
            let _slot = stream(Pool::Events(&target.name), None)?;
            foreman::events(config, target, &mut session, since)
        }
        Request::DockerLogs { container, tail } => {
            let container = host.container(&container)?;
            let _slot = stream(Pool::Tails, Some(Transcript::Docker(&container.name)))?;
            transcript::docker_logs(config, &host.docker.0, &mut session, container, tail)
        }
        Request::UnitLogs { unit, tail } => {
            let unit = host.log_unit(&unit)?;
            let _slot = stream(Pool::Tails, Some(Transcript::Unit(unit)))?;
            transcript::unit_logs(config, &mut session, unit, tail)
        }
        Request::ForemanLogLane { attempt_id, target } => {
            let target = host.target(target.as_ref())?;
            let _slot = stream(
                Pool::Lane(&target.name),
                Some(Transcript::Lane(&target.name)),
            )?;
            transcript::lane(config, target, &mut session, &attempt_id)
        }
    }
}

fn reply(session: &mut Session<'_>, answer: &impl Serialize) -> Result<(), ObserveError> {
    let mut record = Vec::new();
    push_record(&mut record, answer);
    session.send(&record, None)
}
