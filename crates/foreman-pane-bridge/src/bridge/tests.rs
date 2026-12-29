use std::sync::Mutex;

use uuid::Uuid;

use super::*;
use crate::model::{LaneRow, SequencedEvent, SidecarSnapshot, SidecarTranscript, StatusSnapshot};
use crate::process::Invocation;

#[derive(Default)]
struct Flaky(Mutex<Option<&'static str>>);

impl Flaky {
    fn answer<T>(&self, value: T) -> Result<T, SourceError> {
        let reason = *self.0.lock().unwrap();
        reason.map_or(Ok(value), |reason| {
            Err(SourceError::Sidecar(reason.to_owned()))
        })
    }
}

impl ForemanSource for Flaky {
    fn invocation(&self, _: &Query) -> Option<Invocation> {
        None
    }

    fn event_parser(&self) -> fn(&[u8]) -> Option<SequencedEvent> {
        |_| None
    }

    fn status(&self) -> Result<StatusSnapshot, SourceError> {
        self.answer(StatusSnapshot {
            event_cursor: 1,
            repos: Vec::new(),
            lanes: Vec::new(),
            open_notices: 0,
            complete: true,
        })
    }

    fn lanes(&self, _: &str) -> Result<Vec<LaneRow>, SourceError> {
        self.answer(Vec::new())
    }

    fn coordinator_health(&self) -> Result<CoordinatorHealth, SourceError> {
        self.answer(serde_json::from_str(HEALTH).unwrap())
    }

    fn sidecars(&self, _: Option<&str>) -> Result<SidecarSnapshot, SourceError> {
        Err(SourceError::Absent)
    }

    fn sidecar_transcript(
        &self,
        _: SidecarKind,
        _: Uuid,
        _: Option<&str>,
    ) -> Result<SidecarTranscript, SourceError> {
        Err(SourceError::Absent)
    }
}

const HEALTH: &str = r#"{"loop_heartbeat_at": 1, "daemon_sync_age": 5,
    "oldest_undelivered_alert_age": null, "draining": false, "emergency_stopped": false,
    "wakes_today": 3, "open_judges": 0, "open_lanes": 1, "undelivered_alerts": 0,
    "uncertain_alerts": 0, "oldest_undelivered_at": null}"#;

#[test]
fn a_lasting_failure_of_a_query_is_told_once_until_it_changes_or_ends() {
    for (query, what) in [
        (Query::Status, "no status"),
        (Query::Lanes("acme/app".to_owned()), "no lanes"),
        (Query::Health, "no coordinator health"),
    ] {
        let source = Arc::new(Flaky::default());
        let (told, warnings) = mpsc::channel();
        let warn = move |what: &str, _: &dyn std::fmt::Display| told.send(what.to_owned()).unwrap();
        let mut answer = answerer(Arc::<Flaky>::clone(&source), None, warn);
        for (reason, is_told) in [
            (Some("down"), true),
            (Some("down"), false),
            (Some("denied"), true),
            (Some("denied"), false),
            (None, false),
            (Some("denied"), true),
        ] {
            *source.0.lock().unwrap() = reason;
            let input = answer(query.clone()).unwrap();
            let has_failed = matches!(
                input,
                Input::Status(None) | Input::Lanes(_, None) | Input::Health(None)
            );
            assert_eq!(has_failed, reason.is_some(), "{input:?}");
            let expected: &[_] = if is_told { &[what] } else { &[] };
            assert_eq!(warnings.try_iter().collect::<Vec<_>>(), expected);
        }
    }
}

#[test]
fn a_failure_for_one_repository_is_not_ended_by_another() {
    let mut failures = Failures::default();
    let mut told = Vec::new();
    for (repo, result) in [
        ("acme/a", Err("down")),
        ("acme/b", Ok(())),
        ("acme/a", Err("down")),
        ("acme/b", Err("down")),
    ] {
        failures.check(("no lanes", repo), result, &mut |_, _| told.push(repo));
    }
    assert_eq!(told, ["acme/a", "acme/b"]);
}
