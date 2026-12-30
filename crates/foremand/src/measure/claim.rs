use super::authority::{ProductionMeasurement, check_production_authority};
use super::github::{is_commit_sha, pr_target_matches};
use super::private_store;
use super::ticket_state::{
    StoredTicketPayload, latest_parameter_set, parse_ticket_payload, refuse_ticket, ticket_result,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_ops::{invalid, load_pull_for_write_detailed, load_repo, norm_repo};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{MeasureAction, MeasureClaimParams, MeasureStage, MeasureTicketResult};
use foreman_store::{
    MeasureTicketClaimOutcome, MeasureTicketClaimRequest, MeasureTicketRecord, MeasureTicketStatus,
    StoreError, StoreResult, format_rfc3339_utc, parse_rfc3339_to_unix,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

pub(super) fn is_identifier_slug(s: &str) -> bool {
    if s.is_empty() || s.len() > 200 {
        return false;
    }
    let bytes = s.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    let mut prev_sep = false;
    for &b in bytes {
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_sep = false;
        } else if matches!(b, b'.' | b'_' | b'-') && !prev_sep {
            prev_sep = true;
        } else {
            return false;
        }
    }
    !prev_sep
}

fn build_claim_environment(
    ticket: &StoredTicketPayload,
    claim_nonce: &str,
    parameters_path: &Path,
    output_path: &Path,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("FOREMAN_MEASURE_CLAIM".to_owned(), claim_nonce.to_owned());
    env.insert(
        "FOREMAN_MEASURE_INPUT_CLASS".to_owned(),
        ticket.input_class.clone(),
    );
    env.insert(
        "FOREMAN_MEASURE_WARMUP".to_owned(),
        ticket.cohort.warmup.to_string(),
    );
    env.insert(
        "FOREMAN_MEASURE_SAMPLES".to_owned(),
        ticket.cohort.samples.to_string(),
    );
    env.insert("FOREMAN_MEASURE_TICKET".to_owned(), ticket.id.clone());
    env.insert(
        "FOREMAN_MEASURE_PARAMETERS".to_owned(),
        parameters_path.to_string_lossy().into_owned(),
    );
    env.insert(
        "FOREMAN_MEASURE_OUTPUT".to_owned(),
        output_path.to_string_lossy().into_owned(),
    );
    env
}

/// Atomically claims a single-use measurement ticket (`measure.claim`).
pub async fn handle_measure_claim(
    core: &Arc<DaemonCore>,
    p: MeasureClaimParams,
) -> ForemandResult<MeasureTicketResult> {
    let repo = norm_repo(&p.repo)?;
    if !is_identifier_slug(&p.ticket_id) {
        return Err(invalid(format!("invalid ticket_id: {:?}", p.ticket_id)));
    }
    private_store::purge_live(core, p.dry_run)?;
    let parameter_bytes = private_store::read_parameters(core, &p.ticket_id);
    let Some(record) = core
        .store
        .get_measure_ticket(&p.ticket_id)
        .await?
        .filter(|record| record.repo.eq_ignore_ascii_case(&repo))
    else {
        return Ok(refuse_ticket(
            repo,
            p.dry_run,
            None,
            vec!["ticket-unavailable".to_owned()],
        ));
    };
    let observed = parse_ticket_payload(&record)?;
    let reject = |reasons| {
        Ok(refuse_ticket(
            repo.clone(),
            p.dry_run,
            Some(observed.view()?),
            reasons,
        ))
    };
    if record.status != MeasureTicketStatus::Issued || observed.claims_spent > 0 {
        return reject(vec!["budget-spent".to_owned()]);
    }
    if let Err(reason) = verify_parameter_bytes(parameter_bytes, &observed) {
        return reject(vec![reason.to_owned()]);
    }

    let pre_io_unix = core.clock.now_unix();
    if is_claim_expired(&observed, pre_io_unix, i64::MAX) {
        return reject(vec!["expired".to_owned()]);
    }
    let grant_expires = match check_production_authority(
        core,
        &repo,
        observed.production.then_some(ProductionMeasurement {
            issue: observed.root_issue,
            environment: &observed.environment,
            workload: &observed.workload,
        }),
    )
    .await?
    {
        Ok((_, expires)) => expires,
        Err(reasons) => return reject(reasons),
    };
    if grant_expires <= pre_io_unix {
        return reject(vec!["expired".to_owned()]);
    }
    if observed.stage == MeasureStage::Candidate
        && let Some(reason) = candidate_claim_refusal(core, &repo, &observed, p.dry_run).await?
    {
        return reject(vec![reason.to_owned()]);
    }

    let claim_unix = core.clock.now_unix();
    if is_claim_expired(&observed, claim_unix, grant_expires) {
        return reject(vec!["expired".to_owned()]);
    }
    let observed_digest = match verify_parameter_bytes(
        private_store::read_parameters(core, &p.ticket_id),
        &observed,
    ) {
        Ok(digest) => digest,
        Err(reason) => return reject(vec![reason.to_owned()]),
    };
    let stamp = ClaimStamp::new(&p, claim_unix, observed_digest);
    if p.dry_run {
        return claimed_result(core, repo, true, stamp.apply(observed));
    }
    drop(private_store::ensure_private_subdir(core, "observations")?);
    commit_claim(core, repo, &p.ticket_id, stamp, claim_unix).await
}

fn is_claim_expired(ticket: &StoredTicketPayload, now: i64, grant_expires: i64) -> bool {
    grant_expires <= now
        || parse_rfc3339_to_unix(&ticket.expires_at).is_none_or(|expires| expires <= now)
}

async fn candidate_claim_refusal(
    core: &DaemonCore,
    repo: &str,
    ticket: &StoredTicketPayload,
    dry_run: bool,
) -> ForemandResult<Option<&'static str>> {
    let record = load_repo(core, repo).await?;
    let Some(pr) = ticket.pr else {
        return Ok(Some("pr-not-open"));
    };
    let Some((pull, live)) = load_pull_for_write_detailed(core, repo, pr, dry_run).await? else {
        return Ok(Some("pr-not-open"));
    };
    if live
        .as_ref()
        .is_some_and(|live| !pr_target_matches(live, repo, &record.default_branch))
    {
        return Ok(Some("pr-target-mismatch"));
    }
    if !is_commit_sha(&pull.head_sha) || ticket.head.as_deref() != Some(pull.head_sha.as_str()) {
        return Ok(Some("head-moved"));
    }
    if !pull.state.eq_ignore_ascii_case("open") {
        return Ok(Some("pr-not-open"));
    }
    if dry_run {
        let tickets = core.store.list_measure_tickets(repo, None).await?;
        if parameter_set_changed(&tickets, ticket) {
            return Ok(Some("parameter-set-changed"));
        }
    }
    Ok(None)
}

fn parameter_set_changed(tickets: &[MeasureTicketRecord], ticket: &StoredTicketPayload) -> bool {
    latest_parameter_set(tickets, &ticket.workload, &ticket.input_class).is_some_and(|latest| {
        latest.parameter_set.version != ticket.parameter_set.version
            || latest.parameter_set.digest != ticket.parameter_set.digest
    })
}

fn verify_parameter_bytes(
    bytes: Option<Vec<u8>>,
    ticket: &StoredTicketPayload,
) -> Result<String, &'static str> {
    let Some(bytes) = bytes else {
        return Err("parameters-unavailable");
    };
    let Some(expected_digest) = ticket.parameter_set.digest.as_deref() else {
        return Err("parameters-unavailable");
    };
    let digest = sha256_hex(&bytes);
    if digest != expected_digest {
        return Err("parameter-set-changed");
    }
    Ok(digest)
}

#[derive(Clone)]
struct ClaimStamp {
    nonce: String,
    claimer: String,
    at: String,
    lease_expires: Option<String>,
    observed_parameter_digest: String,
}

impl ClaimStamp {
    fn new(p: &MeasureClaimParams, unix: i64, observed_parameter_digest: String) -> Self {
        Self {
            nonce: Uuid::new_v4().to_string(),
            claimer: p
                .claimer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("founder")
                .to_owned(),
            at: format_rfc3339_utc(unix),
            lease_expires: p
                .ttl_secs
                .filter(|&s| s > 0)
                .map(|s| format_rfc3339_utc(unix.saturating_add(i64::try_from(s).unwrap_or(3600)))),
            observed_parameter_digest,
        }
    }

    fn apply(self, ticket: StoredTicketPayload) -> StoredTicketPayload {
        StoredTicketPayload {
            claim: Some(self.nonce),
            claimed_at: Some(self.at),
            claimed_by: Some(self.claimer),
            lease_expires_at: self.lease_expires,
            claims_spent: 1,
            state: MeasureTicketStatus::Claimed,
            ..ticket
        }
    }

    fn validate_and_encode(
        self,
        raw: &str,
        repo_tickets: &[MeasureTicketRecord],
    ) -> StoreResult<Result<String, &'static str>> {
        let invalid = |detail: String| StoreError::InvalidValue {
            field: "measure_tickets.payload_json",
            detail,
        };
        let ticket: StoredTicketPayload =
            serde_json::from_str(raw).map_err(|e| invalid(e.to_string()))?;
        if ticket.claims_spent != 0 {
            return Ok(Err("budget-spent"));
        }
        let Some(expected_digest) = ticket.parameter_set.digest.as_deref() else {
            return Ok(Err("parameters-unavailable"));
        };
        if self.observed_parameter_digest != expected_digest {
            return Ok(Err("parameter-set-changed"));
        }
        if ticket.stage == MeasureStage::Candidate && parameter_set_changed(repo_tickets, &ticket) {
            return Ok(Err("parameter-set-changed"));
        }
        let encoded = self
            .apply(ticket)
            .to_json()
            .map_err(|e| invalid(e.to_string()))?
            .to_string();
        Ok(Ok(encoded))
    }
}

fn claimed_result(
    core: &DaemonCore,
    repo: String,
    dry_run: bool,
    ticket: StoredTicketPayload,
) -> ForemandResult<MeasureTicketResult> {
    let nonce = ticket
        .claim
        .as_deref()
        .ok_or_else(|| ForemandError::Plan("claimed ticket lacks its claim nonce".to_owned()))?;
    let parameters_path = private_store::evidence_path(core, "parameters", &ticket.id);
    let output_path = private_store::evidence_path(core, "observations", &ticket.id);
    let mut result = ticket_result(repo, MeasureAction::Claimed, dry_run, Some(ticket.view()?));
    result.environment = Some(build_claim_environment(
        &ticket,
        nonce,
        &parameters_path,
        &output_path,
    ));
    result.command = Some(ticket.measure);
    Ok(result)
}

async fn commit_claim(
    core: &DaemonCore,
    repo: String,
    id: &str,
    stamp: ClaimStamp,
    unix: i64,
) -> ForemandResult<MeasureTicketResult> {
    let update = stamp.clone();
    let outcome = core
        .store
        .claim_measure_ticket_atomic(
            MeasureTicketClaimRequest {
                repo: &repo,
                ticket_id: id,
                claimer: &stamp.claimer,
                now_unix: unix,
                now_rfc3339: &stamp.at,
            },
            move |raw, repo_tickets| update.validate_and_encode(raw, repo_tickets),
        )
        .await?;
    let (observed, reason) = match outcome {
        MeasureTicketClaimOutcome::Claimed(updated) => {
            return claimed_result(core, repo, false, parse_ticket_payload(&updated)?);
        }
        MeasureTicketClaimOutcome::AlreadyClaimed(record) => (Some(record), "budget-spent"),
        MeasureTicketClaimOutcome::Expired(record) => (Some(record), "expired"),
        MeasureTicketClaimOutcome::Refused { record, reason } => (Some(record), reason),
        MeasureTicketClaimOutcome::NotFound | MeasureTicketClaimOutcome::WrongRepo => {
            (None, "ticket-unavailable")
        }
    };
    let value = observed
        .and_then(|record| parse_ticket_payload(&record).ok())
        .and_then(|ticket| ticket.view().ok());
    Ok(refuse_ticket(repo, false, value, vec![reason.to_owned()]))
}

#[cfg(test)]
mod tests {
    use super::{ClaimStamp, commit_claim};
    use crate::core::DaemonCore;
    use crate::test_support::test_daemon_config;
    use crate::{Clock, InMemoryBrokerClient, SidecarEndpoints};
    use foreman_protocol::{MeasureAction, MeasureClaimParams, MeasureStage};
    use foreman_store::{
        MeasureTicketRecord, MeasureTicketStatus, SchemaProfile, Store, StoreConfig,
        format_rfc3339_utc,
    };
    use foreman_test_support::AtomicClock;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[tokio::test]
    async fn atomic_confirmation_claim_refusals_return_only_public_ticket_fields() {
        let dir = TempDir::new().unwrap();
        let cfg = test_daemon_config(dir.path(), None);
        let store = Store::open_with_config(
            &cfg.db_path,
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )
        .unwrap();
        let clock = AtomicClock::arc(1_760_000_000);
        let core = DaemonCore::new(
            cfg,
            store,
            Arc::new(InMemoryBrokerClient::new()),
            clock.clone(),
            SidecarEndpoints::in_dir(dir.path()),
        )
        .unwrap();
        let now = clock.now_unix();
        let at = format_rfc3339_utc(now);
        let sha = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
        for (status, reason) in [
            (MeasureTicketStatus::Imported, "budget-spent"),
            (MeasureTicketStatus::Expired, "expired"),
        ] {
            let id = format!("confirm-{reason}");
            let payload = json!({
                "id": id, "stage": MeasureStage::Confirm, "issue": 2, "root_issue": 1,
                "obligation": "query", "workload": "hot-query", "input_class": "medium",
                "environment": "isolated", "source_revision": sha,
                "declaration_identity": "declaration", "spec_digest": "spec",
                "parameter_set": {"id": "parameters-query", "version": 1},
                "production": false, "measure": ["./bench.sh"], "issued_at": at,
                "expires_at": at, "execution_budget": {"claims": 1},
                "cohort": {"warmup": 0, "samples": 1}, "state": status, "claims_spent": 1,
                "budget": {
                    "metric": "latency", "unit": "ms", "statistic": "p95", "ceiling": 200,
                    "samples": 1, "warmup": 0, "load": "quiet"
                },
                "confirmation_policy": "fix-forward",
                "confirmation_receipt": {"id": 8, "verdict": "failed"}
            });
            core.store
                .create_measure_ticket(MeasureTicketRecord {
                    ticket_id: id.clone(),
                    repo: "acme/app".into(),
                    pr: Some(3),
                    issue: Some(2),
                    head_sha: sha.into(),
                    status,
                    claimed_by: None,
                    payload_json: payload.to_string(),
                    created_at: at.clone(),
                    updated_at: at.clone(),
                })
                .await
                .unwrap();
            let params = MeasureClaimParams {
                repo: "acme/app".into(),
                ticket_id: id.clone(),
                claimer: None,
                ttl_secs: None,
                dry_run: false,
            };
            let result = commit_claim(
                &core,
                params.repo.clone(),
                &id,
                ClaimStamp::new(&params, now, String::new()),
                now,
            )
            .await
            .unwrap();
            assert_eq!(result.action, MeasureAction::Refused);
            assert_eq!(result.reasons, [reason]);
            let ticket = result.ticket.unwrap();
            assert_eq!(ticket["id"], id);
            assert_eq!(ticket["stage"], "confirm");
            assert!(ticket.get("confirmation_policy").is_none());
            assert!(ticket.get("confirmation_receipt").is_none());
        }
    }
}
