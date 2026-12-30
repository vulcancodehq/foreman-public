use std::time::{Duration, Instant};

use foreman_protocol::{ERR_PR_ONLY, EXIT_OK, FOREMAN_LANE_CAP_ENV};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    EXIT_TIMEOUT, LandArgs, LandOutcome, PrStatus, PrWatchArgs, PrWatchCtx, WaitChecksArgs,
    WatchMode, evaluate_pr_chunk,
};
use crate::local::launcher_limits;
use crate::rpc_client::{SocketKind, StreamControl, map_rpc_error, trim_secret};
use crate::{
    CliError, GlobalRpcConfig, JsonView, emit_json_or, validate_git_ref, validate_repo_pr,
    validate_sha40,
};

const DEFAULT_LAND_TIMEOUT_SECS: u64 = 600;
const MAX_LAND_TIMEOUT_SECS: u64 = 86_400;

fn optional_lane_cap() -> Option<SecretString> {
    trim_secret(std::env::var(FOREMAN_LANE_CAP_ENV).ok()?)
}

fn validate_timeout_secs(secs: Option<u64>) -> Result<Duration, CliError> {
    let val = secs.unwrap_or(DEFAULT_LAND_TIMEOUT_SECS);
    if val == 0 || val > MAX_LAND_TIMEOUT_SECS {
        return Err(CliError::usage(format!(
            "--timeout-secs must be in 1..={MAX_LAND_TIMEOUT_SECS}, got {val}"
        )));
    }
    Ok(Duration::from_secs(val))
}

fn call_foremand_unary(
    cfg: &GlobalRpcConfig<'_>,
    op: &str,
    mut params: serde_json::Map<String, Value>,
    cap: Option<&SecretString>,
) -> Result<Value, CliError> {
    if let Some(secret) = cap {
        params.insert("capability".into(), json!(secret.expose_secret()));
    }
    cfg.call_secret(SocketKind::Foremand, op, Value::Object(params), cap)
}

fn read_pr_status(cfg: &GlobalRpcConfig<'_>, ctx: &PrWatchCtx<'_>) -> Result<PrStatus, CliError> {
    let cap = optional_lane_cap();
    let params = serde_json::Map::from_iter([
        ("repo".into(), json!(ctx.repo)),
        ("pr".into(), json!(ctx.pr)),
    ]);
    let res = call_foremand_unary(cfg, "pr.status", params, cap.as_ref())?;
    PrStatus::parse(ctx, &res).map_err(|reason| {
        CliError::runtime(format!("invalid foremand pr.status response: {reason}"))
    })
}

fn watch_pr(
    cfg: &GlobalRpcConfig<'_>,
    ctx: PrWatchCtx<'_>,
    since_seq: Option<u64>,
    timeout: Duration,
) -> Result<i32, CliError> {
    let since_seq = match since_seq {
        Some(seq) => seq,
        None => {
            let status = read_pr_status(cfg, &ctx)?;
            if let Some(settled) = status.settled_outcome(&ctx) {
                return emit_outcome(cfg, &settled);
            }
            status.event_cursor
        }
    };
    watch_pr_events(cfg, ctx, since_seq, timeout)
}

fn watch_pr_events(
    cfg: &GlobalRpcConfig<'_>,
    ctx: PrWatchCtx<'_>,
    since_seq: u64,
    timeout: Duration,
) -> Result<i32, CliError> {
    let deadline = Instant::now() + timeout;
    let cap = optional_lane_cap();
    let mut client = cfg.connect(SocketKind::Foremand, None, cap.as_ref())?;

    let mut params_map = serde_json::Map::from_iter([
        ("repo".into(), json!(ctx.repo)),
        ("since_seq".into(), json!(since_seq)),
    ]);
    if let Some(ref secret) = cap {
        params_map.insert("capability".into(), json!(secret.expose_secret()));
    }

    let mut outcome: Option<LandOutcome> = None;
    let stream_res = client.call_stream_until(
        "events.subscribe",
        Value::Object(params_map),
        Some(deadline),
        |chunk| {
            if let Some(found) = evaluate_pr_chunk(&ctx, &chunk) {
                outcome = Some(found);
                return Ok(StreamControl::Stop);
            }
            Ok(StreamControl::Continue)
        },
    );

    let final_outcome = match (outcome, stream_res) {
        (Some(found), _) => found,
        (None, Err(err)) if err.is_timeout() => {
            let mut o = ctx.out("timeout", EXIT_TIMEOUT, None);
            o.reason = Some("timed out waiting for PR event".to_owned());
            o
        }
        (None, Err(err)) if err.is_sink_broken_pipe() => return Err(CliError::BrokenPipe),
        (None, Err(err)) => return Err(map_rpc_error(SocketKind::Foremand, err, cap.as_ref())),
        (None, Ok(_)) => {
            return Err(CliError::runtime(
                "foremand event stream ended before a terminal PR event arrived",
            ));
        }
    };

    emit_outcome(cfg, &final_outcome)
}

fn emit_outcome(cfg: &GlobalRpcConfig<'_>, outcome: &LandOutcome) -> Result<i32, CliError> {
    let _ = emit_json_or(cfg.json, outcome, || {
        let mut line = format!(
            "{} {}#{} (exit={})",
            outcome.outcome, outcome.repo, outcome.pr, outcome.exit
        );
        if let Some(ref c) = outcome.failed_check {
            line.push_str(&format!(" check={c:?}"));
        }
        if let Some(ref s) = outcome.merge_sha {
            line.push_str(&format!(" merge_sha={s}"));
        }
        line
    })?;
    Ok(outcome.exit)
}

fn validate_pr_target(t: &PrWatchArgs) -> Result<(Option<String>, Duration), CliError> {
    validate_repo_pr(&t.repo, t.pr)?;
    let head = t
        .head
        .as_deref()
        .map(|h| validate_sha40("--head", h))
        .transpose()?;
    Ok((head, validate_timeout_secs(t.timeout_secs)?))
}

pub fn run_land(cfg: &GlobalRpcConfig<'_>, args: &LandArgs) -> Result<i32, CliError> {
    let t = &args.target;
    let (expected_head, timeout) = validate_pr_target(t)?;
    if let Some(ref base_ref) = args.base_ref {
        validate_git_ref("--base-ref", base_ref)?;
    }
    if args.park_armed {
        return run_park_armed(cfg, args);
    }
    if args.attempt_id.is_some() || args.issue.is_some() {
        return Err(CliError::usage(
            "--attempt-id and --issue require --park-armed",
        ));
    }
    let ctx = PrWatchCtx {
        repo: &t.repo,
        pr: t.pr,
        expected_head: expected_head.as_deref(),
        mode: WatchMode::Land {
            expected_base_ref: args.base_ref.as_deref(),
        },
    };
    watch_pr(cfg, ctx, t.since_seq, timeout)
}

fn run_park_armed(cfg: &GlobalRpcConfig<'_>, args: &LandArgs) -> Result<i32, CliError> {
    let t = &args.target;
    let cap = optional_lane_cap();
    let map = match (args.attempt_id.as_deref(), args.issue) {
        (Some(raw), None) => {
            let aid = Uuid::parse_str(raw.trim())
                .map_err(|_| CliError::usage(format!("invalid UUID --attempt-id {raw:?}")))?;
            serde_json::Map::from_iter([
                ("attempt_id".into(), json!(aid)),
                ("pr_number".into(), json!(t.pr)),
            ])
        }
        (None, Some(n)) if n > 0 => serde_json::Map::from_iter([
            ("repo".into(), json!(t.repo)),
            ("issue".into(), json!(n)),
            ("pr_number".into(), json!(t.pr)),
        ]),
        (None, Some(0)) => {
            return Err(CliError::usage("--issue must be a positive integer"));
        }
        _ => {
            return Err(CliError::usage(
                "--park-armed requires --attempt-id or --issue",
            ));
        }
    };
    if launcher_limits()?.pr_only {
        let left = json!({
            "outcome": "hand_back",
            "cause": "founder_step",
            "exit": EXIT_OK,
            "repo": t.repo,
            "pr": t.pr,
            "reason": ERR_PR_ONLY,
        });
        return emit_json_or(cfg.json, &left, || {
            format!(
                "not parked {}#{}: the host is PR-only, so hand back with cause founder_step",
                t.repo, t.pr
            )
        });
    }
    let res = call_foremand_unary(cfg, "lane.park_armed", map, cap.as_ref())?;
    emit_json_or(cfg.json, &res, || {
        format!(
            "parked {}#{} (state={})",
            t.repo,
            t.pr,
            JsonView(&res).str("state", "parked_armed")
        )
    })
}

pub fn run_wait_checks(cfg: &GlobalRpcConfig<'_>, args: &WaitChecksArgs) -> Result<i32, CliError> {
    let t = &args.target;
    let (expected_head, timeout) = validate_pr_target(t)?;
    let ctx = PrWatchCtx {
        repo: &t.repo,
        pr: t.pr,
        expected_head: expected_head.as_deref(),
        mode: WatchMode::WaitChecks,
    };
    watch_pr(cfg, ctx, t.since_seq, timeout)
}
