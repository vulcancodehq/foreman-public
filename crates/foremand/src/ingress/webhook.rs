mod checks;
mod issues;
mod pulls;
mod server;
mod wire;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use foreman_git::{RepoSlug, validate_commit_sha};
use foreman_protocol::MergeableLocal;
use foreman_store::RepoRecord;
use foreman_store::events::WebhookDeliveryClaim;
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use sha2::Sha256;
use tracing::warn;

use crate::error::{ForemandError, ForemandResult};

use self::checks::{
    handle_check_run, handle_check_suite, handle_commit_status, handle_pull_request_review,
};
use self::issues::{handle_issue_comment, handle_issues, handle_sub_issues};
use self::pulls::PullEventLog;
use self::wire::{FieldPatch, WhPayload};
use super::pr_check::schedule_pr_check;
use super::visual_qa::{DefaultHead, cancel_closed_visual_qa, reconcile_default_visual_qa};
use super::watch::WatchSource;
use super::{DeltaPullMergeState, SyncContext, is_zero_sha};

pub(crate) use self::server::WebhookDeliveries;
pub use self::server::WebhookServer;
use self::server::{Admission, DeliveryEnd};

type HmacSha256 = Hmac<Sha256>;

const HEADER_EVENT: &str = "x-github-event";
const HEADER_DELIVERY: &str = "x-github-delivery";
const HEADER_SIGNATURE_256: &str = "x-hub-signature-256";
const MAX_DELIVERY_ID_LEN: usize = 256;
const PROCESSING_FAILED: &str = "webhook_processing_failed";

/// Computes a `sha256=<64-hex>` GitHub webhook signature header for `body`.
pub fn compute_github_signature(secret: &SecretString, body: &[u8]) -> String {
    github_mac(secret, body)
        .map(|mac| {
            format!(
                "sha256={}",
                data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
            )
        })
        .unwrap_or_default()
}

/// Verifies `X-Hub-Signature-256` (`sha256=<64-hex>`) in constant time via `hmac::Mac::verify_slice`.
/// Rejects empty or whitespace-only secrets fail-closed.
pub fn verify_github_signature(secret: &SecretString, body: &[u8], header_value: &str) -> bool {
    if secret.expose_secret().trim().is_empty() {
        return false;
    }
    let Some(hex_sig) = header_value.strip_prefix("sha256=") else {
        return false;
    };
    let Some(expected_bytes) = decode_hex_32(hex_sig) else {
        return false;
    };
    github_mac(secret, body).is_some_and(|mac| mac.verify_slice(&expected_bytes).is_ok())
}

fn github_mac(secret: &SecretString, body: &[u8]) -> Option<HmacSha256> {
    let mut mac = HmacSha256::new_from_slice(secret.expose_secret().as_bytes()).ok()?;
    mac.update(body);
    Some(mac)
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    data_encoding::HEXLOWER_PERMISSIVE
        .decode(hex.as_bytes())
        .ok()?
        .try_into()
        .ok()
}

#[derive(Clone)]
struct WebhookState {
    ctx: Arc<SyncContext>,
    deliveries: Arc<WebhookDeliveries>,
}

/// Builds the Axum router serving GitHub webhook deliveries with a strict body size cap.
/// An accepted delivery runs to its end even if the request or the router is dropped.
pub fn build_webhook_router(ctx: Arc<SyncContext>) -> Router {
    let limit = ctx.core.config.max_rpc_connections;
    build_webhook_router_with_deliveries(ctx, Arc::new(WebhookDeliveries::new(limit)))
}

pub(super) fn build_webhook_router_with_deliveries(
    ctx: Arc<SyncContext>,
    deliveries: Arc<WebhookDeliveries>,
) -> Router {
    let wh = &ctx.core.config.webhook;
    Router::new()
        .route(&wh.path, post(handle_webhook))
        .layer(DefaultBodyLimit::max(wh.max_body_bytes))
        .with_state(WebhookState { ctx, deliveries })
}

fn json_resp(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn err_resp(status: StatusCode, msg: &str) -> Response {
    json_resp(status, json!({ "error": msg }))
}

fn skip(reason: &str) -> ForemandResult<Value> {
    Ok(json!({ "skipped": reason }))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn handle_webhook(
    State(WebhookState { ctx, deliveries }): State<WebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let core = &ctx.core;
    let now = core.clock.now_unix();
    let delivery =
        match authenticated_delivery(&headers, &body, core.config.webhook.secret.as_ref()) {
            Ok(delivery) => delivery,
            Err((status, message)) => return err_resp(status, message),
        };
    let Ok(raw_json) = serde_json::from_slice::<Value>(&body) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid JSON payload");
    };
    let payload: WhPayload = serde_json::from_value(raw_json).unwrap_or_default();

    let Some(repo) = payload
        .repository
        .0
        .as_ref()
        .and_then(|r| r.full_name.0.as_deref())
        .and_then(|raw| RepoSlug::parse(raw).ok())
        .map(|s| s.canonical().as_str().to_owned())
    else {
        return json_resp(
            StatusCode::OK,
            json!({ "status": "ignored", "reason": "missing_or_invalid_repository" }),
        );
    };

    let delivery_id = delivery.claim.delivery_id().to_owned();
    let store = core.store.clone();
    let recover = {
        let (ctx, repo) = (Arc::clone(&ctx), repo.clone());
        move || ctx.owe_recovery(&repo)
    };
    let work = process_delivery(Arc::clone(&ctx), repo, delivery, payload, now);
    match deliveries.start(store, delivery_id.clone(), work, recover.clone()) {
        Admission::Started(task) => task.await.unwrap_or_else(|_| processing_failed()),
        Admission::Full => {
            warn!(delivery_id, "webhook delivery refused; too many in flight");
            recover();
            err_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_many_deliveries_in_flight",
            )
        }
        Admission::Interrupted => interrupted_by_shutdown(),
    }
}

struct Delivery {
    claim: WebhookDeliveryClaim,
    event: String,
}

fn authenticated_delivery(
    headers: &HeaderMap,
    body: &[u8],
    secret: Option<&SecretString>,
) -> Result<Delivery, (StatusCode, &'static str)> {
    let secret = secret.ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "webhook_secret_not_configured",
    ))?;
    let signature = header_str(headers, HEADER_SIGNATURE_256)
        .ok_or((StatusCode::UNAUTHORIZED, "missing X-Hub-Signature-256"))?;
    if !verify_github_signature(secret, body, signature) {
        return Err((StatusCode::UNAUTHORIZED, "invalid webhook signature"));
    }
    let event = header_str(headers, HEADER_EVENT)
        .ok_or((StatusCode::BAD_REQUEST, "missing X-GitHub-Event"))?;
    let id = header_str(headers, HEADER_DELIVERY)
        .ok_or((StatusCode::BAD_REQUEST, "missing X-GitHub-Delivery"))?;
    if id.len() > MAX_DELIVERY_ID_LEN || id.chars().any(char::is_control) {
        return Err((StatusCode::BAD_REQUEST, "invalid X-GitHub-Delivery"));
    }
    Ok(Delivery {
        claim: WebhookDeliveryClaim::new(id),
        event: event.to_owned(),
    })
}

async fn process_delivery(
    ctx: Arc<SyncContext>,
    repo: String,
    delivery: Delivery,
    payload: WhPayload,
    now: i64,
) -> DeliveryEnd {
    match ctx.core.store.get_repo(&repo).await {
        Ok(Some(rec)) => apply_delivery(&ctx, &rec, delivery, payload, now).await,
        Ok(None) => DeliveryEnd::Settled(json_resp(
            StatusCode::OK,
            json!({ "status": "ignored", "reason": "untracked_repository" }),
        )),
        Err(err) => {
            let delivery_id = delivery.claim.delivery_id();
            warn!(delivery_id, repo = %repo, error = %err, "repo lookup failed");
            DeliveryEnd::Failed(err_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                "repository_lookup_failed",
            ))
        }
    }
}

async fn apply_delivery(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    delivery: Delivery,
    payload: WhPayload,
    now: i64,
) -> DeliveryEnd {
    let core = &ctx.core;
    let repo = repo_rec.repo.as_str();
    let Delivery { claim, event } = delivery;
    let is_new = match core
        .store
        .claim_webhook_delivery(&claim, Some(repo), &event, now)
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let delivery_id = claim.delivery_id();
            warn!(delivery_id, error = %err, "failed to record webhook delivery");
            return DeliveryEnd::Failed(err_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                "delivery_persistence_failed",
            ));
        }
    };
    if !is_new {
        core.webhook_stats.record_duplicate();
        return DeliveryEnd::Settled(json_resp(
            StatusCode::OK,
            json!({ "status": "duplicate", "delivery_id": claim.delivery_id() }),
        ));
    }

    let pull_event = (event == "pull_request").then(|| PullEventLog::new(&payload, now));
    let ingest = Box::pin(ingest_delivery(ctx, repo_rec, &event, payload));
    let (claim, outcome) = run_with_claim(claim, ingest).await;
    if let Some(pull_event) = pull_event {
        pull_event.record(repo, &outcome);
    }

    finish_delivery(ctx, repo, &Delivery { claim, event }, now, outcome)
}

/// Runs `work` while holding `claim`. Cancelling this drops the claim before the work, so a slow
/// destructor in the work cannot keep a cancelled delivery's row owned.
async fn run_with_claim<T>(
    claim: WebhookDeliveryClaim,
    work: impl Future<Output = T>,
) -> (WebhookDeliveryClaim, T) {
    let work = pin!(work);
    let dropped_before_work = claim;
    let output = work.await;
    (dropped_before_work, output)
}

fn processing_failed() -> Response {
    err_resp(StatusCode::INTERNAL_SERVER_ERROR, PROCESSING_FAILED)
}

fn interrupted_by_shutdown() -> Response {
    err_resp(StatusCode::SERVICE_UNAVAILABLE, "webhook_interrupted")
}

async fn ingest_delivery(
    ctx: &SyncContext,
    repo: &RepoRecord,
    event: &str,
    payload: WhPayload,
) -> ForemandResult<WebhookOutcome> {
    if !matches!(
        event,
        "push"
            | "pull_request"
            | "check_run"
            | "check_suite"
            | "status"
            | "pull_request_review"
            | "issues"
            | "sub_issues"
            | "issue_comment"
    ) {
        return Box::pin(dispatch_delivery(ctx, repo, event, payload)).await;
    }
    let name = &repo.repo;
    let Some(current) = ctx.core.store.get_repo(name).await? else {
        return skip("untracked_repository").map(Into::into);
    };
    ctx.seed_repo_watch_state(&current).await?;
    let result = Box::pin(dispatch_delivery(ctx, &current, event, payload)).await;
    if let Some(syncer) = &ctx.delta_syncer {
        syncer.report_rate_limits(&ctx.core).await;
    }
    let mut outcome = result?;
    let pull = outcome.pull.take();
    let pr = pull.as_ref().map(|pull| pull.number);
    let merge_states = pull.and_then(|pull| pull.merge_state).into_iter().collect();
    ctx.reconcile_repo_transitions(name, merge_states, WatchSource::Webhook)
        .await?;
    if let Some(pr) = pr {
        schedule_pr_check(ctx, name, pr);
    }
    Ok(outcome)
}

fn finish_delivery(
    ctx: &SyncContext,
    repo: &str,
    delivery: &Delivery,
    now: i64,
    outcome: ForemandResult<WebhookOutcome>,
) -> DeliveryEnd {
    let detail = match outcome {
        Ok(outcome) => outcome.detail,
        Err(error) => return fail_delivery(delivery, &error),
    };
    let Delivery { claim, event } = delivery;
    let delivery_id = claim.delivery_id();
    if !ctx.core.store.settle_webhook_delivery(claim) {
        warn!(delivery_id, event, "webhook delivery lost its record");
        return DeliveryEnd::Failed(interrupted_by_shutdown());
    }
    ctx.core.webhook_stats.record_repo_delivery(repo, now);
    DeliveryEnd::Settled(json_resp(
        StatusCode::OK,
        json!({ "status": "processed", "delivery_id": delivery_id, "event": event, "detail": detail }),
    ))
}

fn fail_delivery(Delivery { claim, event }: &Delivery, error: &ForemandError) -> DeliveryEnd {
    let delivery_id = claim.delivery_id();
    warn!(delivery_id, event, error = %error, "webhook handler failed");
    let status = if error.is_retryable() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    DeliveryEnd::Failed(err_resp(status, PROCESSING_FAILED))
}

struct WebhookOutcome {
    detail: Value,
    pull: Option<ObservedPull>,
    /// The pull request row's time when the event was compared with it.
    stored_updated_at: Option<i64>,
}

struct ObservedPull {
    number: u64,
    merge_state: Option<DeltaPullMergeState>,
}

impl From<Value> for WebhookOutcome {
    fn from(detail: Value) -> Self {
        Self {
            detail,
            pull: None,
            stored_updated_at: None,
        }
    }
}

async fn dispatch_delivery(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    event: &str,
    payload: WhPayload,
) -> ForemandResult<WebhookOutcome> {
    let detail = match event {
        "push" => handle_push(ctx, repo_rec, payload).await,
        "pull_request" => return handle_pull_request(ctx, repo_rec, payload).await,
        "check_run" => {
            handle_check_run(
                ctx,
                repo_rec,
                payload.action.0.as_deref(),
                payload.check_run.0.as_ref(),
            )
            .await
        }
        "check_suite" => handle_check_suite(ctx, repo_rec, payload).await,
        "status" => handle_commit_status(ctx, repo_rec, payload).await,
        "pull_request_review" => handle_pull_request_review(ctx, repo_rec, payload).await,
        "issues" => handle_issues(ctx, &repo_rec.repo, payload).await,
        "sub_issues" => handle_sub_issues(ctx, &repo_rec.repo, payload).await,
        "issue_comment" => handle_issue_comment(ctx, &repo_rec.repo, payload).await,
        "ping" => Ok(json!({ "status": "pong" })),
        _ => Ok(json!({ "status": "ignored", "event": event })),
    }?;
    Ok(detail.into())
}

async fn handle_pull_request(
    ctx: &SyncContext,
    repo: &RepoRecord,
    payload: WhPayload,
) -> ForemandResult<WebhookOutcome> {
    let closed = payload.action.0.as_deref() == Some("closed");
    let merge = payload
        .pull_request
        .0
        .as_ref()
        .and_then(|pull| pull.merge_commit_sha.0.clone());
    let result = Box::pin(pulls::handle_pull_request(ctx, repo, payload)).await?;
    if closed && let Some(pull) = result.pull.as_ref() {
        cancel_closed_visual_qa(ctx, &repo.repo, pull.number).await;
        if result.detail["merged"] == true
            && let Some(head) = merge
        {
            reconcile_default_visual_qa(ctx, repo, Some(DefaultHead::Merged(&head))).await;
        }
    }
    Ok(result)
}

async fn handle_push(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    ev: WhPayload,
) -> ForemandResult<Value> {
    if ev.deleted.0 == Some(true) {
        return skip("deleted_branch_push");
    }
    let repo = repo_rec.repo.as_str();
    let expected_ref = format!("refs/heads/{}", repo_rec.default_branch);
    let pushed_ref = ev.ref_name.0.as_deref().unwrap_or("");
    if pushed_ref != expected_ref {
        return Ok(json!({ "skipped": "non_default_branch", "ref": pushed_ref }));
    }
    let FieldPatch::Present(after_raw) = ev.after else {
        return skip("missing_after_sha");
    };
    let Ok(after_sha) = validate_commit_sha(&after_raw) else {
        return skip("invalid_after_sha");
    };
    if is_zero_sha(&after_sha) {
        return skip("deleted_branch_sha");
    }

    let mut current = repo_rec.clone();
    if let Some(syncer) = &ctx.delta_syncer {
        syncer.refresh_pushed_config(ctx, &mut current).await;
    }
    let repo_rec = &current;
    let mirrored = ctx
        .lifecycle
        .mirror_default_head(repo_rec, &after_sha)
        .await;
    let forced = ev.forced.0.unwrap_or(false);
    let cur_default_sha = ctx
        .core
        .store
        .get_repo(repo)
        .await?
        .and_then(|r| r.default_sha);
    if cur_default_sha
        .as_deref()
        .is_some_and(|cur| cur.eq_ignore_ascii_case(&after_sha))
    {
        reconcile_default_visual_qa(ctx, repo_rec, Some(DefaultHead::Observed(&after_sha))).await;
        mirrored?;
        return skip("no_op_same_sha");
    }
    if !forced
        && let Some(ref cur_sha) = cur_default_sha
        && is_stale_default_sha(ctx, repo, &after_sha, cur_sha).await?
    {
        return skip("stale_out_of_order_push");
    }

    ctx.core.update_repo_default_sha(repo, &after_sha).await?;
    let store = &ctx.core.store;
    let recorded = store.record_main_health_head_commit(repo, &after_sha).await;
    ctx.or_recover_later(repo, "recording the main head commit", recorded);
    reconcile_default_visual_qa(ctx, repo_rec, Some(DefaultHead::Observed(&after_sha))).await;
    mirrored?;
    let checks = ctx.run_conflict_check_for_repo(repo, &after_sha).await?;
    let conflicting: Vec<u64> = checks
        .iter()
        .filter(|c| c.mergeable == MergeableLocal::Conflicting)
        .map(|c| c.pr_number)
        .collect();
    Ok(
        json!({ "default_sha": after_sha, "checked_pulls": checks.len(), "conflicting_pulls": conflicting }),
    )
}

async fn is_stale_default_sha(
    ctx: &SyncContext,
    repo: &str,
    candidate_sha: &str,
    cur_sha: &str,
) -> ForemandResult<bool> {
    if cur_sha.eq_ignore_ascii_case(candidate_sha) {
        return Ok(true);
    }
    let slug = RepoSlug::parse(repo)?.canonical();
    let older_in_history = ctx
        .core
        .store
        .list_main_health_commits(repo)
        .await?
        .is_some_and(|list| {
            list.iter()
                .skip(1)
                .any(|c| c.oid.eq_ignore_ascii_case(candidate_sha))
        });
    if older_in_history {
        return Ok(true);
    }
    Ok(ctx
        .lifecycle
        .is_mirror_ancestor(&slug, candidate_sha, cur_sha)
        .await)
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use foreman_store::test_support::make_repo;

    use super::*;
    use crate::test_support::test_daemon_config;
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    #[tokio::test]
    async fn a_refused_delivery_gives_its_reason_and_is_not_recorded() {
        let secret = SecretString::from("refused-delivery-test");
        let body = json!({ "repository": { "full_name": "acme/app" } }).to_string();
        let signature = compute_github_signature(&secret, body.as_bytes());

        for (reason, recovered) in [
            ("too_many_deliveries_in_flight", true),
            ("webhook_interrupted", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let config = test_daemon_config(tmp.path(), Some(secret.expose_secret()));
            let daemon = ForemandBuilder::new(config)
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .start()
                .await
                .unwrap();
            let store = &daemon.core().store;
            store.upsert_repo(make_repo("acme/app")).await.unwrap();
            let deliveries = Arc::new(WebhookDeliveries::new(1));
            if reason == "webhook_interrupted" {
                deliveries.interrupt();
                deliveries.idle().await;
            } else {
                deliveries.start(store.clone(), "held".into(), pending(), || {});
            }
            let headers = [
                (HEADER_EVENT, "ping"),
                (HEADER_DELIVERY, reason),
                (HEADER_SIGNATURE_256, &signature),
            ]
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()));
            let ctx = Arc::clone(daemon.sync_context().unwrap());
            let response = handle_webhook(
                State(WebhookState { ctx, deliveries }),
                HeaderMap::from_iter(headers),
                Bytes::from(body.clone()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let reply = axum::body::to_bytes(response.into_body(), 1_024).await;
            let reply: Value = serde_json::from_slice(&reply.unwrap()).unwrap();
            assert_eq!(reply, json!({ "error": reason }));
            let recorded = store.record_webhook_delivery(reason, Some("acme/app"), "ping", 1_000);
            assert!(recorded.await.unwrap(), "{reason}");
            let recovery = &daemon.sync_context().unwrap().recovery;
            let owed = recovery.retry_times().contains_key("acme/app");
            assert_eq!(owed, recovered, "{reason}");
            daemon.shutdown().await.unwrap();
        }
    }

    #[test]
    fn verifies_hmac_sha256_in_constant_time_and_rejects_malformed_or_empty_secrets() {
        let secret = SecretString::from("top-secret-webhook-key");
        let body = br#"{"zen":"keep it simple"}"#;
        let valid = compute_github_signature(&secret, body);
        assert!(verify_github_signature(&secret, body, &valid));
        for bad in ["sha1=deadbeef", "sha256=not-hex", "sha256=abcd"] {
            assert!(!verify_github_signature(&secret, body, bad));
        }
        assert!(!verify_github_signature(&secret, b"tampered", &valid));
        assert!(!verify_github_signature(
            &SecretString::from("other"),
            body,
            &valid
        ));
        let empty = SecretString::from("   ");
        let empty_sig = compute_github_signature(&empty, body);
        assert!(!verify_github_signature(&empty, body, &empty_sig));
    }
}
