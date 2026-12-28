use std::sync::Arc;

use foreman_contract::body::amendments;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::admin::FounderNoticeAckParams;
use foreman_protocol::{
    AlertAction, AlertChannel, AlertCheckParams, AlertDeliveredParams, AlertListParams,
    AlertRecordParams, ApprovalAction, ApprovalKind, ApprovalState, AuthorityAction,
    AuthorityCheckParams, AuthorityDecisionKind, AuthorityGrantParams, AuthorityMutationStatus,
    AuthorityReadinessParams, AuthorityReadinessProfile, AuthorityRefusalReason,
    AuthorityRevokeParams, AuthorityRole, AuthorityRoleClearParams, AuthorityRoleSetParams,
    AuthorityShowParams, AuthorityUpdateParams, CapacityClearParams, CapacityClearRole,
    CapacityStatusParams, ERR_FORBIDDEN, FindingAction, FindingAddParams, FindingListParams,
    FounderApprovalIdParams, FounderApprovalListParams, FounderApprovalRequestParams,
    FounderNoticeAction, FounderNoticeCause, FounderNoticeListParams, FounderNoticeRecordParams,
    MAX_CONTROL_FRAME_BYTES, MergeableLocal, NoticeKind, Recorded, RetiredAuthorityAction,
    RetiredFounderNoticeCause, RouteExhaustionReportParams, StagingReason,
};
use foreman_store::{
    ApprovalRecord, AuthorityGrantRecord, NoticeRecord, PullRecord, RepoRecord,
    RouteExhaustionRecord, SchemaProfile, Store, StoreConfig, format_rfc3339_utc,
};
use foreman_test_support::AtomicClock as TestClock;
use foremand::admin::{
    ApprovalLifecycleOp, handle_alert_check, handle_alert_delivered, handle_alert_list,
    handle_alert_record, handle_authority_check, handle_authority_grant,
    handle_authority_readiness, handle_authority_revoke, handle_authority_role_clear,
    handle_authority_role_set, handle_authority_show, handle_authority_update,
    handle_capacity_clear, handle_capacity_status, handle_finding_add, handle_finding_list,
    handle_founder_approval_list, handle_founder_approval_op, handle_founder_approval_request,
    handle_founder_notice_ack, handle_founder_notice_list, handle_founder_notice_record,
};
use foremand::test_support::test_daemon_config;
use foremand::{
    Clock, DaemonCore, ForemandBuilder, ForemandError, InMemoryBrokerClient, SidecarEndpoints,
};
use serde_json::json;
use tempfile::TempDir;

fn check_req(repo: &str, action: AuthorityAction) -> AuthorityCheckParams {
    AuthorityCheckParams {
        repo: repo.into(),
        action,
        subject: None,
        destination: None,
        environment: None,
        workload: None,
        staging_reason: None,
    }
}

fn make_core(dir: &TempDir, clock: Arc<TestClock>) -> DaemonCore {
    let cfg = test_daemon_config(dir.path(), None);
    let store = Store::open_with_config(
        &cfg.db_path,
        StoreConfig {
            initial_now_unix: Some(clock.now_unix()),
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Foremand)
        },
    )
    .unwrap();
    DaemonCore::new(
        cfg,
        store,
        Arc::new(InMemoryBrokerClient::new()),
        clock,
        SidecarEndpoints::with_broker(dir.path().join("broker.sock")),
    )
    .unwrap()
}

#[tokio::test]
async fn role_authority_receipt_is_accepted_as_scope_amendment_evidence() {
    let dir = TempDir::new().unwrap();
    let now = 1_800_000_000;
    let core = make_core(&dir, Arc::new(TestClock::new(now)));
    let timestamp = format_rfc3339_utc(now);
    let date = &timestamp[..10];

    for (scope, role, grant_id) in [
        ("acme", AuthorityRole::Routine, "role:acme"),
        ("acme/app", AuthorityRole::Autonomous, "role:acme/app"),
    ] {
        handle_authority_role_set(
            &core,
            AuthorityRoleSetParams {
                scope: scope.into(),
                role,
                actor: None,
                expires_at: None,
                retry_cap: None,
                expect_revision: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        let check = handle_authority_check(
            &core,
            AuthorityCheckParams {
                subject: Some(5),
                ..check_req("acme/app", AuthorityAction::ScopeAmendment)
            },
        )
        .await
        .unwrap();
        assert_eq!(check.decision, AuthorityDecisionKind::Allow);
        assert_eq!(check.role, Some(role));
        assert_eq!(check.grant_id.as_deref(), Some(grant_id));
        let receipt = check.receipt.as_deref().unwrap();
        let body = format!(
            "## Done when\n\n- [ ] Works end-to-end across live tracker writes.\n\n\
             ## Choices made\n\n### Decision, {date} (coordinator; D1): narrow rollout\n\n\
             Deferred \"Works end-to-end across live tracker writes.\" out of scope.\n\
             {receipt}\n"
        );
        let found = amendments(&body);
        assert_eq!(found.len(), 1, "{scope}");
        assert_eq!(found[0].receipt.as_deref(), Some(receipt), "{scope}");
    }
}

#[tokio::test]
async fn lane_socket_hard_refuses_every_admin_governance_op() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    let lane_sock = dir.path().join("run/foremand-lane.sock");
    cfg.lane_socket_path = Some(lane_sock.clone());

    let daemon = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .start()
        .await
        .unwrap();

    let admin_ops = [
        "lint",
        "authority.show",
        "authority.role.set",
        "authority.role.clear",
        "authority.readiness",
        "authority.check",
        "authority.grant",
        "authority.update",
        "authority.revoke",
        "alert.record",
        "alert.check",
        "alert.delivered",
        "alert.list",
        "founder_notice.record",
        "founder_notice.ack",
        "founder_notice.list",
        "founder_approval.request",
        "founder_approval.check",
        "founder_approval.attempted",
        "founder_approval.delivered",
        "founder_approval.authorize",
        "founder_approval.execute",
        "founder_approval.list",
        "capacity.status",
        "capacity.clear",
        "finding.add",
        "finding.list",
    ];

    let lane_sock_clone = lane_sock.clone();
    tokio::task::spawn_blocking(move || {
        for op in admin_ops {
            let mut client = SyncUnixRpcClient::connect(
                &lane_sock_clone,
                SyncRpcConfig {
                    max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
                    ..SyncRpcConfig::default()
                },
            )
            .unwrap();
            let err = client.call(op, json!({})).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(ERR_FORBIDDEN),
                "expected {ERR_FORBIDDEN} on lane socket for op {op}, got: {msg}"
            );
        }
    })
    .await
    .unwrap();

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn founder_notice_ack_only_acknowledges_founder_notices() {
    let dir = TempDir::new().unwrap();
    let now = 1_800_000_000;
    let core = make_core(&dir, Arc::new(TestClock::new(now)));
    let founder = handle_founder_notice_record(
        &core,
        FounderNoticeRecordParams {
            repo: "acme/app".into(),
            cause: FounderNoticeCause::MainCiAdvisory,
            message: "CI failed".into(),
            action: None,
            issue: None,
            pr: None,
            head: None,
            subject: None,
            dry_run: false,
        },
    )
    .await
    .unwrap()
    .notice
    .unwrap();
    let operator_id = "health:operator-notice";
    core.store
        .upsert_notice(NoticeRecord {
            notice_id: operator_id.into(),
            repo: "acme/app".into(),
            kind: NoticeKind::Health,
            message: "service unavailable".into(),
            issue: None,
            pr: None,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    for (notice_id, founder_notice) in [(founder.notice_id.as_str(), true), (operator_id, false)] {
        for dry_run in [true, false] {
            let result = handle_founder_notice_ack(
                &core,
                FounderNoticeAckParams {
                    notice_id: notice_id.into(),
                    dry_run,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                result.acknowledged, founder_notice,
                "{notice_id}, dry_run={dry_run}"
            );
            let stored = core.store.get_notice(notice_id).await.unwrap().unwrap();
            assert_eq!(
                stored.acknowledged,
                founder_notice && !dry_run,
                "{notice_id}, dry_run={dry_run}"
            );
        }
    }
}

#[tokio::test]
async fn retired_founder_notice_cause_stays_listed_and_acknowledgeable() {
    let dir = TempDir::new().unwrap();
    let now = 1_800_000_000;
    let core = make_core(&dir, Arc::new(TestClock::new(now)));
    let notice_id = "founder-notice:main-incident-step:0123456789abcdef01234567";
    core.store
        .upsert_notice(NoticeRecord {
            notice_id: notice_id.into(),
            repo: "acme/app".into(),
            kind: NoticeKind::Health,
            message: "revert merged".into(),
            issue: Some(2),
            pr: None,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    for acknowledged in [false, true] {
        let listed = handle_founder_notice_list(
            &core,
            FounderNoticeListParams {
                repo: Some("acme/app".into()),
                include_acknowledged: true,
            },
        )
        .await
        .unwrap()
        .notices;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].notice_id, notice_id);
        assert_eq!(
            listed[0].cause,
            Recorded::Retired(RetiredFounderNoticeCause::MainIncidentStep)
        );
        assert_eq!(listed[0].acknowledged, acknowledged);
        let ack = handle_founder_notice_ack(
            &core,
            FounderNoticeAckParams {
                notice_id: notice_id.into(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(ack.acknowledged, !acknowledged);
    }
}

#[tokio::test]
async fn retired_grant_actions_stay_readable_but_authorize_nothing() {
    let main_revert = Recorded::Retired(RetiredAuthorityAction::MainRevert);
    let retry = Recorded::Active(AuthorityAction::RetryExtension);
    let closure = Recorded::Active(AuthorityAction::PrClosure);
    for (case, stored, shown, updated) in [
        (
            "mixed",
            json!(["retry-extension", "main-revert"]),
            Some(vec![retry, main_revert]),
            vec![closure, retry],
        ),
        (
            "retired only",
            json!(["main-revert"]),
            Some(vec![main_revert]),
            vec![closure],
        ),
        (
            "unknown",
            json!(["retry-extension", "bogus-action"]),
            None,
            vec![],
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let now = 1_800_000_000;
        let core = make_core(&dir, Arc::new(TestClock::new(now)));
        let scope = json!({
            "revision": 1,
            "updated_at": format_rfc3339_utc(now),
            "actions": stored,
            "retry_allowance": 2,
        });
        core.store
            .create_authority_grant_checked(
                AuthorityGrantRecord {
                    grant_id: "legacy".into(),
                    repo: "acme/app".into(),
                    scope: scope.to_string(),
                    granted_by: "founder".into(),
                    expires_at: Some(now + 86_400),
                    revoked_at: None,
                    created_at: now,
                },
                None,
                format_rfc3339_utc(now),
            )
            .await
            .unwrap();
        let show = || {
            handle_authority_show(
                &core,
                AuthorityShowParams {
                    repo: Some("acme/app".into()),
                    include_inactive: true,
                },
            )
        };
        let allows_retry = || async {
            handle_authority_check(
                &core,
                check_req("acme/app", AuthorityAction::RetryExtension),
            )
            .await
            .unwrap()
            .decision
                == AuthorityDecisionKind::Allow
        };
        let revision = core.store.authority_revision().await.unwrap();
        let update = |add_allow| {
            handle_authority_update(
                &core,
                AuthorityUpdateParams {
                    repo: "acme/app".into(),
                    id: "legacy".into(),
                    expect_revision: revision,
                    allow: None,
                    add_allow,
                    expires: None,
                    subjects: None,
                    no_goal: false,
                    retry_allowance: None,
                    intake_org: None,
                    environment: None,
                    workload: None,
                    staging_reasons: None,
                    dry_run: false,
                },
            )
        };
        let revoke = |dry_run| {
            handle_authority_revoke(
                &core,
                AuthorityRevokeParams {
                    repo: "acme/app".into(),
                    id: "legacy".into(),
                    expect_revision: None,
                    dry_run,
                },
            )
        };

        let Some(shown) = shown else {
            assert!(show().await.is_err(), "{case}");
            assert!(!allows_retry().await, "{case}");
            assert!(
                update(vec![AuthorityAction::PrClosure]).await.is_err(),
                "{case}"
            );
            assert!(revoke(true).await.is_err(), "{case}");
            continue;
        };
        assert_eq!(show().await.unwrap().grants[0].actions, shown, "{case}");
        assert_eq!(allows_retry().await, shown.contains(&retry), "{case}");
        let preview = revoke(true).await.unwrap();
        assert_eq!(preview.status, AuthorityMutationStatus::Revoked, "{case}");
        assert_eq!(preview.grant.unwrap().actions, shown, "{case}");

        let grant = update(vec![AuthorityAction::PrClosure])
            .await
            .unwrap()
            .grant
            .unwrap();
        assert_eq!(grant.actions, updated, "{case}");
        assert_eq!(allows_retry().await, updated.contains(&retry), "{case}");

        let revoked = revoke(false).await.unwrap();
        assert_eq!(revoked.status, AuthorityMutationStatus::Revoked, "{case}");
        assert!(!allows_retry().await, "{case}");
        assert_eq!(show().await.unwrap().grants[0].actions, updated, "{case}");
    }
}

#[tokio::test]
async fn retired_action_approvals_stay_readable_but_cannot_be_used() {
    let dir = TempDir::new().unwrap();
    let now = 1_800_000_000;
    let core = make_core(&dir, Arc::new(TestClock::new(now)));
    for (id, state, action) in [
        ("pending", "pending", "main-revert"),
        ("authorized", "authorized", "main-revert"),
        ("unknown", "pending", "bogus-action"),
    ] {
        core.store
            .insert_approval(ApprovalRecord {
                approval_id: id.into(),
                repo: "acme/app".into(),
                issue: Some(5),
                pr: None,
                kind: ApprovalKind::DecidedStep.as_str().into(),
                decision: state.into(),
                decided_by: json!({
                    "action": action, "command": ["true"], "expires_at": now + 3_600
                })
                .to_string(),
                commit_sha: None,
                created_at: now,
            })
            .await
            .unwrap();
    }
    let call = |op, id: &str| {
        handle_founder_approval_op(
            &core,
            op,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: id.into(),
                dry_run: false,
            },
        )
    };
    let main_revert = Recorded::Retired(RetiredAuthorityAction::MainRevert);

    use ApprovalLifecycleOp as Op;
    for (id, op) in [
        ("pending", Op::Attempted),
        ("pending", Op::Delivered),
        ("pending", Op::Authorize),
        ("authorized", Op::Execute),
    ] {
        let refused = call(op, id).await.unwrap();
        assert_eq!(refused.action, ApprovalAction::Refused, "{id} {op:?}");
        let checked = call(Op::Check, id).await.unwrap();
        assert_eq!(checked.action, ApprovalAction::Checked, "{id} {op:?}");
        let request = checked.request.unwrap();
        assert_eq!(request.action, main_revert, "{id} {op:?}");
        assert_eq!(request.state.as_str(), id, "{op:?}");
        assert_eq!(request.push.attempts, 0, "{id} {op:?}");
    }
    assert!(call(Op::Check, "unknown").await.is_err());

    let requested = handle_founder_approval_request(
        &core,
        FounderApprovalRequestParams {
            repo: "acme/app".into(),
            action: AuthorityAction::Spend,
            kind: ApprovalKind::DecidedStep,
            issue: Some(5),
            pr: None,
            head: None,
            command: Some(vec!["true".into()]),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(requested.action, ApprovalAction::Requested);

    let listed = handle_founder_approval_list(
        &core,
        FounderApprovalListParams {
            repo: Some("acme/app".into()),
            issue: None,
            pr: None,
        },
    )
    .await
    .unwrap()
    .approvals;
    assert_eq!(listed.len(), 3);
    assert_eq!(listed.iter().filter(|a| a.action == main_revert).count(), 2);
}

#[tokio::test]
async fn authority_evaluation_roles_grants_expiry_revocation_and_revisions() {
    let dir = TempDir::new().unwrap();
    let base_ts = 1_800_000_000i64;
    let clock = Arc::new(TestClock::new(base_ts));
    let core = make_core(&dir, Arc::clone(&clock));

    let reserved = handle_authority_check(&core, check_req("Acme/App", AuthorityAction::Spend))
        .await
        .unwrap();
    assert_eq!(reserved.decision, AuthorityDecisionKind::Refuse);
    assert_eq!(
        reserved.reasons[0].reason,
        AuthorityRefusalReason::ReservedAction
    );

    let none = handle_authority_check(
        &core,
        check_req("acme/app", AuthorityAction::ImplementationChoice),
    )
    .await
    .unwrap();
    assert_eq!(none.decision, AuthorityDecisionKind::Refuse);
    assert_eq!(none.reasons[0].reason, AuthorityRefusalReason::NoGrant);

    let unready = handle_authority_readiness(
        &core,
        AuthorityReadinessParams {
            repo: "acme/app".into(),
            profile: AuthorityReadinessProfile::Routine,
            subjects: vec![],
        },
    )
    .await
    .unwrap();
    assert!(!unready.ready);

    let role_exp = format_rfc3339_utc(base_ts + 3_600);
    let preview = handle_authority_role_set(
        &core,
        AuthorityRoleSetParams {
            scope: "acme".into(),
            role: AuthorityRole::Routine,
            actor: None,
            expires_at: Some(role_exp.clone()),
            retry_cap: None,
            expect_revision: Some(1),
            dry_run: true,
        },
    )
    .await
    .unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.revision, 1);
    assert!(
        handle_authority_show(&core, AuthorityShowParams::default())
            .await
            .unwrap()
            .roles
            .is_empty()
    );

    let set = handle_authority_role_set(
        &core,
        AuthorityRoleSetParams {
            scope: "acme".into(),
            role: AuthorityRole::Routine,
            actor: None,
            expires_at: Some(role_exp),
            retry_cap: None,
            expect_revision: Some(1),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(set.status, AuthorityMutationStatus::RoleSet);
    assert_eq!(set.revision, 2);

    let ready = handle_authority_readiness(
        &core,
        AuthorityReadinessParams {
            repo: "acme/app".into(),
            profile: AuthorityReadinessProfile::Routine,
            subjects: vec![],
        },
    )
    .await
    .unwrap();
    assert!(ready.ready);

    let outside_role =
        handle_authority_check(&core, check_req("acme/app", AuthorityAction::PrClosure))
            .await
            .unwrap();
    assert_eq!(outside_role.decision, AuthorityDecisionKind::Refuse);
    assert_eq!(
        outside_role.reasons[0].reason,
        AuthorityRefusalReason::RoleNotGranted
    );

    let grant_exp = format_rfc3339_utc(base_ts + 7_200);
    let granted = handle_authority_grant(
        &core,
        AuthorityGrantParams {
            repo: "acme/app".into(),
            id: "scoped-ops".into(),
            allow: vec![
                AuthorityAction::PrClosure,
                AuthorityAction::OrganizationIssueIntake,
                AuthorityAction::ProductionMeasurement,
                AuthorityAction::StagedVerification,
            ],
            expires: grant_exp,
            actor: None,
            subjects: vec![42],
            retry_allowance: None,
            intake_org: Some("acme".into()),
            environment: Some("prod".into()),
            workload: Some("api".into()),
            staging_reasons: vec![StagingReason::AbsentOnTarget],
            expect_revision: Some(2),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(granted.status, AuthorityMutationStatus::Granted);
    assert_eq!(granted.revision, 3);

    let cases = [
        (
            "matching subject allows pr-closure",
            AuthorityCheckParams {
                subject: Some(42),
                ..check_req("acme/app", AuthorityAction::PrClosure)
            },
            AuthorityDecisionKind::Allow,
            None,
        ),
        (
            "missing subject refuses pr-closure",
            check_req("acme/app", AuthorityAction::PrClosure),
            AuthorityDecisionKind::Refuse,
            Some(AuthorityRefusalReason::SubjectRequired),
        ),
        (
            "wrong subject refuses pr-closure",
            AuthorityCheckParams {
                subject: Some(99),
                ..check_req("acme/app", AuthorityAction::PrClosure)
            },
            AuthorityDecisionKind::Refuse,
            Some(AuthorityRefusalReason::OutsideSubject),
        ),
        (
            "matching org destination allows organization-issue-intake",
            AuthorityCheckParams {
                subject: Some(42),
                destination: Some("acme/other".into()),
                ..check_req("acme/app", AuthorityAction::OrganizationIssueIntake)
            },
            AuthorityDecisionKind::Allow,
            None,
        ),
        (
            "foreign org refuses organization-issue-intake",
            AuthorityCheckParams {
                subject: Some(42),
                destination: Some("otherorg/repo".into()),
                ..check_req("acme/app", AuthorityAction::OrganizationIssueIntake)
            },
            AuthorityDecisionKind::Refuse,
            Some(AuthorityRefusalReason::OutsideIntakeOrg),
        ),
        (
            "matching production-measurement allows",
            AuthorityCheckParams {
                subject: Some(42),
                environment: Some("prod".into()),
                workload: Some("api".into()),
                ..check_req("acme/app", AuthorityAction::ProductionMeasurement)
            },
            AuthorityDecisionKind::Allow,
            None,
        ),
        (
            "wrong staging reason refuses staged-verification",
            AuthorityCheckParams {
                subject: Some(42),
                staging_reason: Some(StagingReason::ProductionOnlyBoundary),
                ..check_req("acme/app", AuthorityAction::StagedVerification)
            },
            AuthorityDecisionKind::Refuse,
            Some(AuthorityRefusalReason::OutsideStagingReason),
        ),
    ];

    for (label, params, expected_decision, expected_reason) in cases {
        let res = handle_authority_check(&core, params).await.unwrap();
        assert_eq!(res.decision, expected_decision, "case: {label}");
        if let Some(reason) = expected_reason {
            assert!(
                res.reasons.iter().any(|r| r.reason == reason),
                "case: {label}, got reasons: {:?}",
                res.reasons
            );
        }
    }

    let conflict = handle_authority_update(
        &core,
        AuthorityUpdateParams {
            repo: "acme/app".into(),
            id: "scoped-ops".into(),
            expect_revision: 1,
            allow: None,
            add_allow: vec![AuthorityAction::IssueClosure],
            expires: None,
            subjects: None,
            no_goal: false,
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: None,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(conflict, ForemandError::Conflict(_)));

    let updated = handle_authority_update(
        &core,
        AuthorityUpdateParams {
            repo: "acme/app".into(),
            id: "scoped-ops".into(),
            expect_revision: 3,
            allow: None,
            add_allow: vec![AuthorityAction::IssueClosure],
            expires: None,
            subjects: None,
            no_goal: true,
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.revision, 4);

    clock.advance(4_000);
    let role_exp_check = handle_authority_check(
        &core,
        AuthorityCheckParams {
            repo: "acme/app".into(),
            action: AuthorityAction::ImplementationChoice,
            subject: None,
            destination: None,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(role_exp_check.decision, AuthorityDecisionKind::Refuse);
    assert!(
        role_exp_check
            .reasons
            .iter()
            .any(|r| r.reason == AuthorityRefusalReason::RoleExpired)
    );

    let revoked = handle_authority_revoke(
        &core,
        AuthorityRevokeParams {
            repo: "acme/app".into(),
            id: "scoped-ops".into(),
            expect_revision: Some(4),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(revoked.status, AuthorityMutationStatus::Revoked);
    assert_eq!(revoked.revision, 5);

    let after_revoke = handle_authority_check(
        &core,
        AuthorityCheckParams {
            repo: "acme/app".into(),
            action: AuthorityAction::IssueClosure,
            subject: None,
            destination: None,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(after_revoke.decision, AuthorityDecisionKind::Refuse);
    assert!(
        after_revoke
            .reasons
            .iter()
            .any(|r| r.reason == AuthorityRefusalReason::Revoked)
    );

    let cleared = handle_authority_role_clear(
        &core,
        AuthorityRoleClearParams {
            scope: "acme".into(),
            expect_revision: Some(5),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(cleared.status, AuthorityMutationStatus::RoleCleared);
    assert_eq!(cleared.revision, 6);
}

#[tokio::test]
async fn alerts_notices_approvals_capacity_and_findings_lifecycle() {
    let dir = TempDir::new().unwrap();
    let base_ts = 1_800_000_000i64;
    let clock = Arc::new(TestClock::new(base_ts));
    let core = make_core(&dir, Arc::clone(&clock));

    let sha1 = "a".repeat(40);
    let sha2 = "b".repeat(40);
    core.store
        .upsert_repo(RepoRecord {
            repo: "acme/app".into(),
            checkout_path: None,
            default_branch: "main".into(),
            default_sha: Some(sha1.clone()),
            config_yaml: None,
            config_sha: None,
            last_sync_at: None,
            etag_issues: None,
            etag_pulls: None,
            release_source_json: None,
        })
        .await
        .unwrap();
    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 10,
            state: "open".into(),
            draft: false,
            branch: "feat/x".into(),
            head_sha: sha1.clone(),
            base_sha: sha1.clone(),
            merge_base_sha: None,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            closing_issues: vec![5],
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            updated_at: base_ts,
        })
        .await
        .unwrap();

    assert_eq!(
        handle_alert_check(
            &core,
            AlertCheckParams {
                repo: "acme/app".into(),
                key: "outage-1".into(),
            }
        )
        .await
        .unwrap()
        .action,
        AlertAction::New
    );
    assert_eq!(
        handle_alert_record(
            &core,
            AlertRecordParams {
                repo: "acme/app".into(),
                key: "outage-1".into(),
                message: "github 503".into(),
                channel: None,
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        AlertAction::Recorded
    );
    assert_eq!(
        handle_alert_delivered(
            &core,
            AlertDeliveredParams {
                repo: "acme/app".into(),
                key: "outage-1".into(),
                channel: AlertChannel::Push,
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        AlertAction::Duplicate
    );
    assert_eq!(
        handle_alert_list(
            &core,
            AlertListParams {
                repo: Some("acme/app".into()),
                include_resolved: false,
            }
        )
        .await
        .unwrap()
        .alerts
        .len(),
        1
    );

    let n1 = handle_founder_notice_record(
        &core,
        FounderNoticeRecordParams {
            repo: "acme/app".into(),
            cause: FounderNoticeCause::BlockedStep,
            message: "needs decision".into(),
            action: Some(AuthorityAction::ImplementationChoice),
            issue: Some(5),
            pr: None,
            head: None,
            subject: Some("step-1".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(n1.action, FounderNoticeAction::Recorded);
    let n2 = handle_founder_notice_record(
        &core,
        FounderNoticeRecordParams {
            repo: "acme/app".into(),
            cause: FounderNoticeCause::BlockedStep,
            message: "needs decision".into(),
            action: Some(AuthorityAction::ImplementationChoice),
            issue: Some(5),
            pr: None,
            head: None,
            subject: Some("step-1".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(n2.action, FounderNoticeAction::Duplicate);
    assert_eq!(
        handle_founder_notice_list(
            &core,
            FounderNoticeListParams {
                repo: Some("acme/app".into()),
                include_acknowledged: false,
            }
        )
        .await
        .unwrap()
        .notices
        .len(),
        1
    );

    handle_authority_role_set(
        &core,
        AuthorityRoleSetParams {
            scope: "acme/app".into(),
            role: AuthorityRole::Routine,
            actor: None,
            expires_at: None,
            retry_cap: None,
            expect_revision: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let refused_notice = handle_founder_notice_record(
        &core,
        FounderNoticeRecordParams {
            repo: "acme/app".into(),
            cause: FounderNoticeCause::BlockedStep,
            message: "should refuse".into(),
            action: Some(AuthorityAction::ImplementationChoice),
            issue: Some(5),
            pr: None,
            head: None,
            subject: Some("step-2".into()),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(refused_notice.action, FounderNoticeAction::Refused);

    let req1 = handle_founder_approval_request(
        &core,
        FounderApprovalRequestParams {
            repo: "acme/app".into(),
            action: AuthorityAction::Spend,
            kind: ApprovalKind::PublishRequiredStatus,
            issue: Some(5),
            pr: Some(10),
            head: None,
            command: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(req1.action, ApprovalAction::Requested);
    let appr_id = req1.request.as_ref().unwrap().id.clone();
    assert_eq!(
        req1.request.as_ref().unwrap().head.as_deref(),
        Some(sha1.as_str())
    );

    let req_dup = handle_founder_approval_request(
        &core,
        FounderApprovalRequestParams {
            repo: "acme/app".into(),
            action: AuthorityAction::Spend,
            kind: ApprovalKind::PublishRequiredStatus,
            issue: Some(5),
            pr: Some(10),
            head: None,
            command: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(req_dup.action, ApprovalAction::Existing);

    assert_eq!(
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Attempted,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        ApprovalAction::Attempted
    );
    assert_eq!(
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Delivered,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        ApprovalAction::Refused
    );
    clock.advance(1_800);
    assert_eq!(
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Delivered,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        ApprovalAction::Delivered
    );
    assert_eq!(
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Authorize,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        ApprovalAction::Authorized
    );

    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 10,
            state: "open".into(),
            draft: false,
            branch: "feat/x".into(),
            head_sha: sha2,
            base_sha: sha1,
            merge_base_sha: None,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            closing_issues: vec![5],
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            updated_at: clock.now_unix(),
        })
        .await
        .unwrap();
    let exec_head_changed = handle_founder_approval_op(
        &core,
        ApprovalLifecycleOp::Execute,
        FounderApprovalIdParams {
            repo: "acme/app".into(),
            id: appr_id.clone(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(exec_head_changed.action, ApprovalAction::Refused);
    assert_eq!(exec_head_changed.reason.as_deref(), Some("head-changed"));
    assert_eq!(
        exec_head_changed.request.unwrap().state,
        ApprovalState::Expired
    );
    assert_eq!(
        handle_founder_approval_list(&core, FounderApprovalListParams::default())
            .await
            .unwrap()
            .approvals
            .len(),
        1
    );

    core.governor
        .report_route_exhaustion(RouteExhaustionReportParams {
            route: "claude".into(),
            reason: "429".into(),
            retry_after_secs: 600,
        })
        .await
        .unwrap();
    let cap = handle_capacity_status(&core, CapacityStatusParams::default())
        .await
        .unwrap();
    assert_eq!(cap.route_exhaustions.len(), 1);
    assert!(matches!(
        handle_capacity_clear(
            &core,
            CapacityClearParams {
                route: "claude".into(),
                role: Some(CapacityClearRole::Implementer),
                founder: false,
                dry_run: false,
            }
        )
        .await,
        Err(ForemandError::Forbidden(_))
    ));
    let cleared = handle_capacity_clear(
        &core,
        CapacityClearParams {
            route: "claude".into(),
            role: Some(CapacityClearRole::Implementer),
            founder: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert!(cleared.cleared);
    assert_eq!(cleared.cleared_count, 1);

    let f_ok = handle_finding_add(
        &core,
        FindingAddParams {
            repo: "acme/app".into(),
            issue: Some(5),
            category: Some("review".into()),
            message: "minor follow-up".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(f_ok.action, FindingAction::Recorded);
    let f_dup = handle_finding_add(
        &core,
        FindingAddParams {
            repo: "acme/app".into(),
            issue: Some(5),
            category: None,
            message: "minor follow-up".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(f_dup.action, FindingAction::Refused);
    assert_eq!(
        handle_finding_list(
            &core,
            FindingListParams {
                repo: Some("acme/app".into()),
                issue: Some(5),
                limit: None,
            }
        )
        .await
        .unwrap()
        .findings
        .len(),
        1
    );
}

#[tokio::test]
async fn adversarial_concurrency_retention_and_fail_closed_regressions() {
    let dir = TempDir::new().unwrap();
    let base_ts = 1_800_000_000i64;
    let clock = Arc::new(TestClock::new(base_ts));
    let core = Arc::new(make_core(&dir, Arc::clone(&clock)));

    let role_set = handle_authority_role_set(
        &core,
        AuthorityRoleSetParams {
            scope: "acme/app".into(),
            role: AuthorityRole::Routine,
            actor: None,
            expires_at: None,
            retry_cap: None,
            expect_revision: Some(1),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        role_set.role.unwrap().expires_at,
        Some(format_rfc3339_utc(base_ts + 365 * 86_400))
    );

    let grant_exp = format_rfc3339_utc(base_ts + 7_200);
    handle_authority_grant(
        &core,
        AuthorityGrantParams {
            repo: "acme/app".into(),
            id: "pm-grant".into(),
            allow: vec![
                AuthorityAction::ProductionMeasurement,
                AuthorityAction::StagedVerification,
            ],
            expires: grant_exp,
            actor: None,
            subjects: vec![],
            retry_allowance: None,
            intake_org: None,
            environment: Some("prod".into()),
            workload: Some("api".into()),
            staging_reasons: vec![StagingReason::AbsentOnTarget],
            expect_revision: Some(2),
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let d1 = handle_authority_check(
        &core,
        AuthorityCheckParams {
            environment: Some("prod".into()),
            workload: Some("api".into()),
            ..check_req("acme/app", AuthorityAction::ProductionMeasurement)
        },
    )
    .await
    .unwrap();
    let d2 = handle_authority_check(
        &core,
        AuthorityCheckParams {
            environment: Some("staging".into()),
            workload: Some("api".into()),
            ..check_req("acme/app", AuthorityAction::ProductionMeasurement)
        },
    )
    .await
    .unwrap();
    assert_ne!(d1.decision_id, d2.decision_id);

    let updated = handle_authority_update(
        &core,
        AuthorityUpdateParams {
            repo: "acme/app".into(),
            id: "pm-grant".into(),
            expect_revision: 3,
            allow: Some(vec![AuthorityAction::PrClosure]),
            add_allow: vec![],
            expires: None,
            subjects: None,
            no_goal: false,
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let ug = updated.grant.unwrap();
    assert_eq!(
        ug.actions,
        vec![Recorded::Active(AuthorityAction::PrClosure)]
    );
    assert!(ug.environment.is_none() && ug.workload.is_none() && ug.staging_reasons.is_empty());

    let (u_a, u_b) = tokio::join!(
        handle_authority_update(
            &core,
            AuthorityUpdateParams {
                repo: "acme/app".into(),
                id: "pm-grant".into(),
                expect_revision: 4,
                allow: None,
                add_allow: vec![AuthorityAction::IssueClosure],
                expires: None,
                subjects: None,
                no_goal: false,
                retry_allowance: None,
                intake_org: None,
                environment: None,
                workload: None,
                staging_reasons: None,
                dry_run: false,
            },
        ),
        handle_authority_update(
            &core,
            AuthorityUpdateParams {
                repo: "acme/app".into(),
                id: "pm-grant".into(),
                expect_revision: 4,
                allow: None,
                add_allow: vec![AuthorityAction::DesignApproval],
                expires: None,
                subjects: None,
                no_goal: false,
                retry_allowance: None,
                intake_org: None,
                environment: None,
                workload: None,
                staging_reasons: None,
                dry_run: false,
            },
        ),
    );
    let ok_count = usize::from(u_a.is_ok()) + usize::from(u_b.is_ok());
    let conflict_count = usize::from(matches!(u_a, Err(ForemandError::Conflict(_))))
        + usize::from(matches!(u_b, Err(ForemandError::Conflict(_))));
    assert_eq!((ok_count, conflict_count), (1, 1));

    handle_authority_revoke(
        &core,
        AuthorityRevokeParams {
            repo: "acme/app".into(),
            id: "pm-grant".into(),
            expect_revision: Some(5),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let rev_upd = handle_authority_update(
        &core,
        AuthorityUpdateParams {
            repo: "acme/app".into(),
            id: "pm-grant".into(),
            expect_revision: 6,
            allow: None,
            add_allow: vec![],
            expires: None,
            subjects: None,
            no_goal: false,
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: None,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(rev_upd, ForemandError::Conflict(_)));

    let missing_pr = handle_founder_approval_request(
        &core,
        FounderApprovalRequestParams {
            repo: "acme/app".into(),
            action: AuthorityAction::Spend,
            kind: ApprovalKind::PublishRequiredStatus,
            issue: Some(5),
            pr: Some(77),
            head: None,
            command: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(missing_pr.action, ApprovalAction::Refused);
    assert_eq!(missing_pr.reason.as_deref(), Some("pr-not-open"));

    let sha = "c".repeat(40);
    core.store
        .upsert_repo(RepoRecord {
            repo: "acme/app".into(),
            checkout_path: None,
            default_branch: "main".into(),
            default_sha: Some(sha.clone()),
            config_yaml: None,
            config_sha: None,
            last_sync_at: None,
            etag_issues: None,
            etag_pulls: None,
            release_source_json: None,
        })
        .await
        .unwrap();
    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 77,
            state: "open".into(),
            draft: false,
            branch: "feat/y".into(),
            head_sha: sha.clone(),
            base_sha: sha.clone(),
            merge_base_sha: None,
            auto_merge: false,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            closing_issues: vec![5],
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            updated_at: base_ts,
        })
        .await
        .unwrap();

    let appr = handle_founder_approval_request(
        &core,
        FounderApprovalRequestParams {
            repo: "acme/app".into(),
            action: AuthorityAction::Spend,
            kind: ApprovalKind::PublishRequiredStatus,
            issue: Some(5),
            pr: Some(77),
            head: None,
            command: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    let appr_id = appr.request.unwrap().id;
    handle_founder_approval_op(
        &core,
        ApprovalLifecycleOp::Authorize,
        FounderApprovalIdParams {
            repo: "acme/app".into(),
            id: appr_id.clone(),
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let (e1, e2, e3) = tokio::join!(
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Execute,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        ),
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Execute,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        ),
        handle_founder_approval_op(
            &core,
            ApprovalLifecycleOp::Execute,
            FounderApprovalIdParams {
                repo: "acme/app".into(),
                id: appr_id.clone(),
                dry_run: false,
            }
        ),
    );
    let results = [e1.unwrap(), e2.unwrap(), e3.unwrap()];
    assert_eq!(
        results
            .iter()
            .filter(|r| r.action == ApprovalAction::Executed)
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| r.action == ApprovalAction::Refused)
            .count(),
        2
    );

    assert_eq!(
        handle_alert_record(
            &core,
            AlertRecordParams {
                repo: "acme/app".into(),
                key: "retention-key".into(),
                message: "first outage".into(),
                channel: None,
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        AlertAction::Recorded
    );
    clock.advance(31 * 86_400);
    assert!(
        handle_alert_list(
            &core,
            AlertListParams {
                repo: Some("acme/app".into()),
                include_resolved: false,
            }
        )
        .await
        .unwrap()
        .alerts
        .is_empty()
    );
    let reopened = handle_alert_record(
        &core,
        AlertRecordParams {
            repo: "acme/app".into(),
            key: "retention-key".into(),
            message: "second outage".into(),
            channel: None,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(reopened.action, AlertAction::Recorded);
    assert_eq!(
        handle_alert_record(
            &core,
            AlertRecordParams {
                repo: "acme/app".into(),
                key: "retention-key".into(),
                message: "second outage".into(),
                channel: None,
                dry_run: false,
            }
        )
        .await
        .unwrap()
        .action,
        AlertAction::Duplicate
    );

    let now = clock.now_unix();
    for (role, reset) in [
        ("implementer", Some(now + 600)),
        ("designer", Some(now + 600)),
        ("all", Some(now + 600)),
        ("implementer", Some(now - 10)),
    ] {
        core.store
            .upsert_route_exhaustion(RouteExhaustionRecord {
                role: role.into(),
                harness: if reset.unwrap() > now { "h1" } else { "h2" }.into(),
                route: "codex".into(),
                reason: "429".into(),
                reset_at: reset,
                marked_at: now - 20,
            })
            .await
            .unwrap();
    }
    let cleared = handle_capacity_clear(
        &core,
        CapacityClearParams {
            route: "codex".into(),
            role: Some(CapacityClearRole::All),
            founder: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert!(cleared.cleared);
    assert_eq!(cleared.cleared_count, 3);
}
