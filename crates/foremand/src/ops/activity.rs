use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, NaiveTime};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_protocol::{
    ActivityEventSummary, ActivityLaneCounts, ActivityRepoSummary, ActivityReportParams,
    ActivityReportResult, LaneState,
};
use foreman_store::format_rfc3339_utc;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

use super::normalize_repo;

const DEFAULT_ACTIVITY_LIMIT: usize = 200;
const MAX_ACTIVITY_LIMIT: usize = 1000;
const DEFAULT_ACTIVITY_WINDOW_SECS: i64 = 86_400;

fn parse_since_unix(raw: Option<&str>, now_unix: i64) -> ForemandResult<i64> {
    let Some(text) = raw else {
        return Ok(now_unix.saturating_sub(DEFAULT_ACTIVITY_WINDOW_SECS));
    };
    let trimmed = text.trim();
    let bad = || {
        ForemandError::InvalidParams(
            "since must be YYYY-MM-DD or RFC 3339 datetime with timezone".to_owned(),
        )
    };
    let ts = if trimmed.len() == 10 {
        if !is_valid_calendar_date(trimmed) {
            return Err(bad());
        }
        let d = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|_| bad())?;
        d.and_time(NaiveTime::MIN).and_utc().timestamp()
    } else {
        DateTime::parse_from_rfc3339(trimmed)
            .map_err(|_| bad())?
            .timestamp()
    };
    if ts > now_unix {
        return Err(ForemandError::InvalidParams(
            "since timestamp must not be in the future".to_owned(),
        ));
    }
    Ok(ts)
}

fn tally_lane(counts: &mut ActivityLaneCounts, state: LaneState) {
    counts.total += 1;
    match state {
        LaneState::Starting => counts.starting += 1,
        LaneState::Running => counts.running += 1,
        LaneState::ParkedArmed => counts.parked_armed += 1,
        LaneState::Resuming => counts.resuming += 1,
        LaneState::Exited => counts.exited += 1,
        LaneState::Merged => counts.merged += 1,
        LaneState::Retired => counts.retired += 1,
    }
}

pub(super) async fn handle_activity_report(
    core: &DaemonCore,
    p: ActivityReportParams,
) -> ForemandResult<ActivityReportResult> {
    let now_unix = core.clock.now_unix();
    let since_unix = parse_since_unix(p.since.as_deref(), now_unix)?;
    let repo_filter = p
        .repo
        .as_deref()
        .map(|r| Ok::<_, ForemandError>(normalize_repo(r)?.as_str().to_owned()))
        .transpose()?;
    let limit = match p.limit {
        Some(0) => {
            return Err(ForemandError::InvalidParams(
                "limit must be between 1 and 1000".to_owned(),
            ));
        }
        Some(n) => n.min(MAX_ACTIVITY_LIMIT),
        None => DEFAULT_ACTIVITY_LIMIT,
    };

    let fetch_limit = limit.saturating_add(1);
    let mut lanes = core
        .store
        .list_lanes_since(repo_filter.as_deref(), since_unix, fetch_limit)
        .await?;
    let mut events = core
        .store
        .query_events_since_time(repo_filter.as_deref(), since_unix, fetch_limit)
        .await?;

    let truncated = lanes.len() > limit || events.len() > limit;
    lanes.truncate(limit);
    events.truncate(limit);

    let mut total_lanes = ActivityLaneCounts::default();
    let mut by_repo: BTreeMap<String, ActivityRepoSummary> = BTreeMap::new();

    for lane in &lanes {
        tally_lane(&mut total_lanes, lane.state);
        let entry = by_repo
            .entry(lane.repo.clone())
            .or_insert_with(|| ActivityRepoSummary {
                repo: lane.repo.clone(),
                lanes: ActivityLaneCounts::default(),
                event_count: 0,
                event_types: BTreeMap::new(),
            });
        tally_lane(&mut entry.lanes, lane.state);
    }

    let mut event_rows = Vec::with_capacity(events.len());
    for ev in events {
        let entry = by_repo
            .entry(ev.repo.clone())
            .or_insert_with(|| ActivityRepoSummary {
                repo: ev.repo.clone(),
                lanes: ActivityLaneCounts::default(),
                event_count: 0,
                event_types: BTreeMap::new(),
            });
        entry.event_count += 1;
        *entry.event_types.entry(ev.event_type.clone()).or_insert(0) += 1;
        event_rows.push(ActivityEventSummary {
            seq: ev.seq,
            repo: ev.repo,
            event_type: ev.event_type,
            issue: ev.issue,
            pr: ev.pr,
            created_at: format_rfc3339_utc(ev.created_at),
        });
    }

    Ok(ActivityReportResult {
        since: format_rfc3339_utc(since_unix),
        until: format_rfc3339_utc(now_unix),
        repo: repo_filter,
        limit,
        truncated,
        total_lanes,
        total_events: event_rows.len(),
        repos: by_repo.into_values().collect(),
        events: event_rows,
    })
}
