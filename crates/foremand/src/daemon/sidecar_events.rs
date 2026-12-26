use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::events::VisualDefaultScenario;
pub(crate) use foreman_protocol::sidecar_watch::{SidecarChange, SidecarObservation};
use foreman_protocol::{SocketEndpoint, is_zero_sha, validate_commit_sha};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::ingress::{FaultKind, Sidecar, hold_reason};
use crate::sync::SyncContext;

const POLL_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct SidecarObservations {
    pub(crate) diagnostic: Option<Vec<ObservedSidecar>>,
    pub(crate) qa: Option<Vec<ObservedSidecar>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssessmentTarget {
    #[default]
    Pull,
    DefaultBranch,
}

#[derive(Deserialize)]
pub(crate) struct ObservedSidecar {
    #[serde(flatten)]
    pub(crate) observation: SidecarObservation,
    #[serde(default)]
    pub(crate) target: AssessmentTarget,
    pub(crate) run_id: Option<String>,
    #[serde(default, deserialize_with = "readable_scenarios")]
    pub(crate) scenarios: Vec<VisualDefaultScenario>,
    pub(crate) scenario: Option<String>,
    pub(crate) detail: Option<String>,
    #[serde(skip)]
    pub(crate) launched_here: bool,
}

fn readable_scenarios<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<VisualDefaultScenario>, D::Error> {
    let rows = Option::<Vec<Value>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            serde_json::from_value(row)
                .inspect_err(|error| warn!(%error, "skipping unreadable Visual QA scenario"))
                .ok()
        })
        .collect())
}

impl ObservedSidecar {
    fn read(value: Value, sidecar: Sidecar) -> serde_json::Result<Self> {
        serde_json::from_value(value.clone()).or_else(|error| {
            let entry: UnknownObservation = serde_json::from_value(value)?;
            warn!(?sidecar, repo = %entry.repo, pr = entry.pr, %error, "unknown sidecar observation");
            Ok(entry.held(hold_reason(sidecar, FaultKind::UnknownAnswer)))
        })
    }
}

/// The subject of an observation whose state is unknown.
#[derive(Deserialize)]
struct UnknownObservation {
    id: Uuid,
    repo: String,
    pr: u64,
    head_sha: String,
    ts_unix: i64,
    #[serde(default)]
    target: AssessmentTarget,
    run_id: Option<String>,
}

impl UnknownObservation {
    fn held(self, reason: &str) -> ObservedSidecar {
        ObservedSidecar {
            observation: SidecarObservation {
                id: self.id,
                repo: self.repo,
                pr: self.pr,
                head_sha: self.head_sha,
                ts_unix: self.ts_unix,
                change: SidecarChange::Held {
                    reason: reason.to_owned(),
                    status: None,
                },
            },
            target: self.target,
            run_id: self.run_id,
            scenarios: Vec::new(),
            scenario: None,
            detail: None,
            launched_here: false,
        }
    }
}

#[derive(Default)]
struct ObservedIds {
    diagnostic: Option<Vec<Uuid>>,
    qa: Option<Vec<Uuid>>,
}

pub(super) struct SidecarWatcher {
    diagnostic: SidecarFeed,
    qa: Option<SidecarFeed>,
    observed: BTreeMap<String, ObservedIds>,
}

impl SidecarWatcher {
    pub(super) fn new(core: &DaemonCore) -> Self {
        let endpoints = core.sidecar_endpoints();
        Self {
            diagnostic: SidecarFeed::new(&endpoints.diag, SocketEndpoint::Diag),
            qa: (!core.config.visual_qa.is_disabled())
                .then(|| SidecarFeed::new(&endpoints.qa_founder, SocketEndpoint::QaFounder)),
            observed: BTreeMap::new(),
        }
    }

    pub(super) async fn check_once(&mut self, ctx: &SyncContext) -> ForemandResult<()> {
        ctx.retry_pr_checks();
        ctx.announce_ended_assessments().await;
        let (mut diagnostic, mut qa) = tokio::join!(
            self.diagnostic
                .poll("diag.watch_events", Sidecar::Diagnostic),
            async {
                match &mut self.qa {
                    Some(feed) => feed.poll("qa.watch_events", Sidecar::Qa).await,
                    None => None,
                }
            },
        );
        if diagnostic.is_none() && qa.is_none() {
            return Ok(());
        }
        for record in ctx.core.store.list_repos().await? {
            let repo = record.repo;
            let observed = self.observed.entry(repo.clone()).or_default();
            let (diag_ids, diag) = new_observations(&mut diagnostic, &repo, &observed.diagnostic);
            let (qa_ids, qa) = new_observations(&mut qa, &repo, &observed.qa);
            if diag.is_none() && qa.is_none() {
                continue;
            }
            let feeds = SidecarObservations {
                diagnostic: diag.map(|mut entries| {
                    for entry in &mut entries {
                        entry.launched_here = entry
                            .run_id
                            .as_deref()
                            .is_some_and(|id| ctx.launched_pr_check(id));
                    }
                    entries
                }),
                qa: qa.map(|mut entries| {
                    for entry in &mut entries {
                        entry.launched_here = entry
                            .run_id
                            .as_deref()
                            .is_some_and(|id| ctx.launched_visual_qa(id));
                    }
                    entries
                }),
            };
            match ctx.reconcile_sidecar_observations(&repo, feeds).await {
                Ok(true) => {
                    observed.diagnostic = diag_ids.or(observed.diagnostic.take());
                    observed.qa = qa_ids.or(observed.qa.take());
                }
                Ok(false) => (),
                Err(error) => warn!(repo, %error, "could not reconcile sidecar observations"),
            }
        }
        Ok(())
    }
}

struct SidecarFeed {
    path: PathBuf,
    endpoint: SocketEndpoint,
    pool: Option<UnixRpcPool>,
}

type ObservationsByRepo = BTreeMap<String, Vec<ObservedSidecar>>;

impl SidecarFeed {
    fn new(path: &Path, endpoint: SocketEndpoint) -> Self {
        Self {
            path: path.to_owned(),
            endpoint,
            pool: None,
        }
    }

    fn pool(&mut self) -> Option<&UnixRpcPool> {
        if self.pool.is_none() {
            let endpoint = self.endpoint;
            let uid = resolve_sidecar_expected_peer_uid(&self.path, endpoint, None)
                .inspect_err(|error| debug!(?endpoint, %error, "sidecar watch peer unavailable"))
                .ok()?;
            self.pool = Some(UnixRpcPool::new(
                self.path.clone(),
                UnixRpcPoolConfig {
                    max_idle: 1,
                    timeout: POLL_TIMEOUT,
                    expected_peer_uid: Some(uid),
                    ..UnixRpcPoolConfig::default()
                },
            ));
        }
        self.pool.as_ref()
    }

    async fn poll(&mut self, op: &str, sidecar: Sidecar) -> Option<ObservationsByRepo> {
        let entries: Vec<Value> = match self.pool()?.call_typed(op, json!({})).await {
            Ok(entries) => entries,
            Err(error) => {
                debug!(op, %error, "sidecar observations unavailable");
                self.pool = None;
                return None;
            }
        };
        let mut repos = ObservationsByRepo::new();
        for value in entries {
            let Ok(entry) = ObservedSidecar::read(value, sidecar)
                .inspect_err(|error| debug!(op, %error, "skipping unreadable sidecar observation"))
            else {
                continue;
            };
            let obs = &entry.observation;
            if obs.pr > 0
                && validate_commit_sha(&obs.head_sha).is_some()
                && !is_zero_sha(&obs.head_sha)
            {
                repos
                    .entry(obs.repo.to_ascii_lowercase())
                    .or_default()
                    .push(entry);
            }
        }
        Some(repos)
    }
}

fn new_observations(
    grouped: &mut Option<ObservationsByRepo>,
    repo: &str,
    seen: &Option<Vec<Uuid>>,
) -> (Option<Vec<Uuid>>, Option<Vec<ObservedSidecar>>) {
    let Some(grouped) = grouped else {
        return (None, None);
    };
    let entries = grouped.remove(repo).unwrap_or_default();
    let ids = entries.iter().map(|entry| entry.observation.id).collect();
    if seen.as_ref() == Some(&ids) {
        (None, None)
    } else {
        (Some(ids), Some(entries))
    }
}
