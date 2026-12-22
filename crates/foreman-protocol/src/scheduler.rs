//! Resource governor, build semaphore, per-repo quota, and route exhaustion wire contracts.
//!
//! All parameter and view structs use `#[serde(deny_unknown_fields)]` directly
//! (never combined with `#[serde(flatten)]`).

use std::fmt;

use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr};
use zeroize::ZeroizeOnDrop;

use crate::types::ParseEnumError;

/// Host memory/VM pressure classification reported by the native OS pressure probe.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum PressureLevel {
    #[default]
    Normal,
    Warn,
    Critical,
}

impl PressureLevel {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Resource slot category guarded by the daemon's durable semaphore.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum SlotKind {
    Build,
}

impl SlotKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Parameters for `slot.acquire`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct SlotAcquireParams {
    #[zeroize(skip)]
    pub kind: SlotKind,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_id: Option<String>,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ttl_secs: Option<u64>,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

impl fmt::Debug for SlotAcquireParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("SlotAcquireParams")
            .field("kind", &self.kind)
            .field("holder_id", &self.holder_id)
            .field("repo", &self.repo)
            .field("lease_ttl_secs", &self.lease_ttl_secs)
            .field("wait_timeout_ms", &self.wait_timeout_ms)
            .field("capability", &capability)
            .finish()
    }
}

/// Parameters for `slot.release`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct SlotReleaseParams {
    #[zeroize(skip)]
    pub lease_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

impl fmt::Debug for SlotReleaseParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("SlotReleaseParams")
            .field("lease_id", &self.lease_id)
            .field("capability", &capability)
            .finish()
    }
}

/// Parameters for `slot.heartbeat`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct SlotHeartbeatParams {
    #[zeroize(skip)]
    pub lease_id: String,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

impl fmt::Debug for SlotHeartbeatParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("SlotHeartbeatParams")
            .field("lease_id", &self.lease_id)
            .field("lease_ttl_secs", &self.lease_ttl_secs)
            .field("capability", &capability)
            .finish()
    }
}

/// Parameters for `slot.status`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct SlotStatusParams {
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SlotKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

impl fmt::Debug for SlotStatusParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("SlotStatusParams")
            .field("kind", &self.kind)
            .field("capability", &capability)
            .finish()
    }
}

/// Parameters for `route.exhaust` reporting a model/harness route exhaustion window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteExhaustionReportParams {
    pub route: String,
    pub reason: String,
    pub retry_after_secs: u64,
}

/// Parameters for `quota.set` configuring per-repository admission caps and fairness weight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoQuotaParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lanes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_builds: Option<u32>,
}

/// Wire view of an active durable resource slot lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotLeaseView {
    pub lease_id: String,
    pub kind: SlotKind,
    pub slot_index: u32,
    pub holder_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub acquired_at: String,
    pub heartbeat_at: String,
    pub expires_at: String,
}

/// Wire view of build/resource slot pool utilization and active leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotStatusView {
    pub kind: SlotKind,
    pub max_slots: u32,
    pub active_count: u32,
    pub available_count: u32,
    pub leases: Vec<SlotLeaseView>,
}

/// Wire view of the latest host pressure reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPressureView {
    pub level: PressureLevel,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub free_ratio: f64,
    pub swap_used_bytes: u64,
    pub raw_level: i32,
    pub sampled_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_load_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
}

/// Wire view of an active cross-repo route exhaustion record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteExhaustionView {
    pub route: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    pub marked_at: i64,
}

/// Wire view of a persisted per-repository quota configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoQuotaView {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lanes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_builds: Option<u32>,
    pub weight: u32,
    pub updated_at: String,
}

/// Typed resource governor summary included in `foremand` `status` responses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorStatusView {
    pub pressure: HostPressureView,
    pub max_lanes: u32,
    pub active_lanes: u32,
    pub max_active_coding: u32,
    pub active_coding_lanes: u32,
    pub build_slots: SlotStatusView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_route_exhaustions: Vec<RouteExhaustionView>,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;

    use super::*;

    #[test]
    fn capability_debug_redacts_slot_params() {
        const TOKEN: &str = "fixture-slot-capability";
        let acquire: SlotAcquireParams =
            serde_json::from_value(json!({ "kind": "build", "capability": TOKEN })).unwrap();
        let release: SlotReleaseParams =
            serde_json::from_value(json!({ "lease_id": "lease-1", "capability": TOKEN })).unwrap();
        let heartbeat: SlotHeartbeatParams =
            serde_json::from_value(json!({ "lease_id": "lease-1", "capability": TOKEN })).unwrap();
        let status: SlotStatusParams =
            serde_json::from_value(json!({ "capability": TOKEN })).unwrap();
        for debug in [
            format!("{acquire:?}"),
            format!("{release:?}"),
            format!("{heartbeat:?}"),
            format!("{status:?}"),
        ] {
            assert!(debug.contains("[REDACTED]"));
            assert!(!debug.contains(TOKEN));
        }
    }

    #[test]
    fn pressure_and_slot_enums_and_strict_params_roundtrip() {
        assert_eq!(PressureLevel::Normal.as_str(), "normal");
        assert_eq!(PressureLevel::Warn.as_str(), "warn");
        assert_eq!(PressureLevel::Critical.as_str(), "critical");
        assert_eq!(PressureLevel::from_str("warn"), Ok(PressureLevel::Warn));
        assert!(PressureLevel::from_str("high").is_err());
        assert!(PressureLevel::Normal < PressureLevel::Warn);
        assert!(PressureLevel::Warn < PressureLevel::Critical);

        assert_eq!(SlotKind::Build.as_str(), "build");
        assert_eq!(SlotKind::from_str("build"), Ok(SlotKind::Build));
        assert!(SlotKind::from_str("gpu").is_err());

        let acq: SlotAcquireParams = serde_json::from_value(json!({
            "kind": "build",
            "holder_id": "attempt-1",
            "repo": "acme/app",
            "lease_ttl_secs": 120,
            "wait_timeout_ms": 5000
        }))
        .unwrap();
        assert_eq!(acq.kind, SlotKind::Build);
        assert!(
            serde_json::from_value::<SlotAcquireParams>(json!({
                "kind": "build",
                "unexpected": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<SlotReleaseParams>(json!({
                "lease_id": "l-1",
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RouteExhaustionReportParams>(json!({
                "route": "claude",
                "reason": "429",
                "retry_after_secs": 300,
                "bogus": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RepoQuotaParams>(json!({
                "repo": "acme/app",
                "max_lanes": 4,
                "max_builds": 2,
                "weight": 3
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<RepoQuotaParams>(json!({
                "repo": "acme/app",
                "extra": true
            }))
            .is_err()
        );

        let hb: SlotHeartbeatParams = serde_json::from_value(json!({
            "lease_id": "l-1",
            "lease_ttl_secs": 60,
            "capability": "v1.a.b"
        }))
        .unwrap();
        assert_eq!(hb.lease_id, "l-1");
        assert!(
            serde_json::from_value::<SlotHeartbeatParams>(json!({
                "lease_id": "l-1",
                "bogus": 1
            }))
            .is_err()
        );

        let st: SlotStatusParams = serde_json::from_value(json!({ "kind": "build" })).unwrap();
        assert_eq!(st.kind, Some(SlotKind::Build));
        assert!(serde_json::from_value::<SlotStatusParams>(json!({ "extra": 1 })).is_err());

        // Round-trip & deny_unknown_fields on all typed *View response structs.
        let lease_view = SlotLeaseView {
            lease_id: "lease-1".into(),
            kind: SlotKind::Build,
            slot_index: 0,
            holder_id: "att-1".into(),
            repo: Some("acme/app".into()),
            acquired_at: "2026-12-12T00:00:00Z".into(),
            heartbeat_at: "2026-12-12T00:00:00Z".into(),
            expires_at: "2026-12-12T00:02:00Z".into(),
        };
        let slot_status = SlotStatusView {
            kind: SlotKind::Build,
            max_slots: 6,
            active_count: 1,
            available_count: 5,
            leases: vec![lease_view.clone()],
        };
        let pressure_view = HostPressureView {
            level: PressureLevel::Normal,
            total_bytes: 36 * 1024 * 1024 * 1024,
            available_bytes: 18 * 1024 * 1024 * 1024,
            free_ratio: 0.5,
            swap_used_bytes: 0,
            raw_level: 1,
            sampled_at: "2026-12-12T00:00:00Z".into(),
            cpu_load_1m: Some(5.2),
            cpu_cores: Some(12),
        };
        let route_view = RouteExhaustionView {
            route: "claude".into(),
            reason: "429".into(),
            reset_at: Some(1_800_000_000),
            marked_at: 1_799_999_700,
        };
        let quota_view = RepoQuotaView {
            repo: "acme/app".into(),
            max_lanes: Some(4),
            max_builds: Some(2),
            weight: 2,
            updated_at: "2026-12-12T00:00:00Z".into(),
        };
        let gov_view = GovernorStatusView {
            pressure: pressure_view.clone(),
            max_lanes: 30,
            active_lanes: 2,
            max_active_coding: 14,
            active_coding_lanes: 1,
            build_slots: slot_status.clone(),
            active_route_exhaustions: vec![route_view.clone()],
        };

        assert_eq!(
            serde_json::from_value::<SlotLeaseView>(serde_json::to_value(&lease_view).unwrap())
                .unwrap(),
            lease_view
        );
        assert_eq!(
            serde_json::from_value::<SlotStatusView>(serde_json::to_value(&slot_status).unwrap())
                .unwrap(),
            slot_status
        );
        assert_eq!(
            serde_json::from_value::<HostPressureView>(
                serde_json::to_value(&pressure_view).unwrap()
            )
            .unwrap(),
            pressure_view
        );
        assert_eq!(
            serde_json::from_value::<RouteExhaustionView>(
                serde_json::to_value(&route_view).unwrap()
            )
            .unwrap(),
            route_view
        );
        assert_eq!(
            serde_json::from_value::<RepoQuotaView>(serde_json::to_value(&quota_view).unwrap())
                .unwrap(),
            quota_view
        );
        assert_eq!(
            serde_json::from_value::<GovernorStatusView>(serde_json::to_value(&gov_view).unwrap())
                .unwrap(),
            gov_view
        );

        let mut bad_gov = serde_json::to_value(&gov_view).unwrap();
        bad_gov
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!(1));
        assert!(serde_json::from_value::<GovernorStatusView>(bad_gov).is_err());
    }
}
