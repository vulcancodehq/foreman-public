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
use crate::io::Streams;
use crate::policy::{self, Transcript};
use crate::request::{Request, SidecarKind};
use crate::session::Session;
use crate::slots::{self, Pool, Slot};
use crate::text::push_record;

/// Answers `request`. Summaries keep the admission slot, and streams trade it for a stream slot.
pub(crate) fn answer(
    config: &RuntimeConfig,
    streams: &Streams<'_>,
    request: Request,
    admission: Slot,
) -> Result<(), ObserveError> {
    let mut session = Session::new(config, streams)?;
    let stream = |pool, transcript: Option<Transcript>| {
        if transcript.is_some_and(|transcript| !policy::grants(config, transcript)) {
            return Err(ObserveError::TranscriptDisabled);
        }
        let slot = slots::acquire(config, pool)?;
        drop(admission);
        Ok(slot)
    };
    match request {
        Request::DockerPs {} => {
            let containers = docker::list(config, &mut session)?;
            reply(&mut session, &docker::Summary { containers })
        }
        Request::UnitStatus {} => {
            let status = units::status(config, &mut session)?;
            reply(&mut session, &status)
        }
        Request::HostHealth {} => reply(&mut session, &host::health(config)?),
        Request::CoordHealth {} => {
            let health = health::coordinator(config, &mut session)?;
            reply(&mut session, &health)
        }
        Request::ForemanStatus {} => {
            let status = foreman::status(config, &mut session)?;
            reply(&mut session, &status)
        }
        Request::ForemanLanes {} => {
            let lanes = foreman::lanes(config, &mut session)?;
            reply(&mut session, &lanes)
        }
        Request::ForemanSidecars {} => {
            let sidecars = sidecar::summary(config, &mut session)?;
            reply(&mut session, &sidecars)
        }
        Request::ForemanLogReview { job_id } => {
            sidecar::transcript(config, &mut session, SidecarKind::Review, &job_id)
        }
        Request::ForemanLogQa { assessment_id } => {
            sidecar::transcript(config, &mut session, SidecarKind::Qa, &assessment_id)
        }
        Request::ForemanEvents { since } => {
            let _slot = stream(Pool::Events, None)?;
            foreman::events(config, &mut session, since)
        }
        Request::DockerLogs { container, tail } => {
            let _slot = stream(Pool::Tails, Some(Transcript::Docker(container)))?;
            transcript::docker_logs(config, &mut session, container, tail)
        }
        Request::UnitLogs { unit, tail } => {
            let _slot = stream(Pool::Tails, Some(Transcript::Unit(unit)))?;
            transcript::unit_logs(config, &mut session, unit, tail)
        }
        Request::ForemanLogLane { attempt_id } => {
            let _slot = stream(Pool::Lane, Some(Transcript::Lane))?;
            transcript::lane(config, &mut session, &attempt_id)
        }
    }
}

fn reply(session: &mut Session<'_>, answer: &impl Serialize) -> Result<(), ObserveError> {
    let mut record = Vec::new();
    push_record(&mut record, answer);
    session.send(&record, None)
}
