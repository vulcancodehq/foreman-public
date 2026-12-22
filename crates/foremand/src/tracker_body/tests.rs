use super::decisions::{next_decision_id, next_question_id};
use super::*;
use foreman_protocol::{
    AuthorityAction, AuthorityCheckResult, AuthorityDecisionKind, AuthorityRefusalEntry,
    AuthorityRefusalReason, DecisionAuthor, QuestionOwner,
};

fn allow_scope_check(decision_id: &str) -> AuthorityCheckResult {
    AuthorityCheckResult {
        repo: "acme/app".to_owned(),
        action: AuthorityAction::ScopeAmendment,
        subject: Some(1),
        destination: None,
        decision: AuthorityDecisionKind::Allow,
        grant_id: Some("role:acme".to_owned()),
        role: None,
        expires_at: None,
        receipt: None,
        reasons: Vec::new(),
        policy_revision: 2,
        decision_id: decision_id.to_owned(),
    }
}

#[test]
fn append_decision_refuses_product_choice_and_recovery_receipts() {
    let decision_id = "a".repeat(64);
    for action in [
        AuthorityAction::ProductChoice,
        AuthorityAction::RecoveryFollowup,
        AuthorityAction::MainRevert,
    ] {
        let receipt = format_authority_receipt(&AuthorityCheckResult {
            action,
            ..allow_scope_check(&decision_id)
        });
        let text = format!("Accept the ruling.\n\n{receipt}");
        let result = plan_append_decision(
            "## Choices made\n",
            AppendInput {
                repo: "acme/app",
                issue: 1,
                text: &text,
                today: "2026-04-12",
            },
            DecisionAuthor::Coordinator,
            None,
        );
        let Err(refusal) = result else {
            panic!("{action} receipt was accepted");
        };
        assert!(
            refusal.contains(&format!("decide --action {action}")),
            "{refusal}"
        );
    }
}

#[test]
fn design_foreman_block_round_trips_lane_base_and_touches_as_strings() {
    for (case, base, touch) in [
        ("hex base", "abcdef1", "design/app"),
        ("all-digit base", "1234567", "design/app"),
        ("exponent-like base", "12345e6", "design/app"),
        ("numeric touch", "abcdef1", "2026"),
    ] {
        let yaml = format_design_foreman_yaml(7, base, "2026-12-16T00:00:00Z", &[touch.to_owned()]);
        let body = replace_foreman_section("## Goal\n\nG.\n\n## Foreman\n\nold\n", &yaml).unwrap();
        let lane = foreman_contract::body::valid_foreman_block(&body)
            .and_then(|b| b.lane)
            .unwrap_or_else(|| panic!("{case}: Foreman block invalid:\n{body}"));
        assert_eq!(lane.base, base, "{case}");
        assert_eq!(lane.touches, vec![touch.to_owned()], "{case}");
    }
}

#[test]
fn non_ascii_headings_straddling_prefix_offsets_do_not_panic() {
    let body = "\
## Goal
Track non-ASCII headings.

## Done when
- [ ] Pass checks

## Out of scope
None

## Choices made

### Decision—no comma
Text

### Decision needed—12345
Text

### Decision needed, 2026—04-12
Text

### Decision, 2026-04-12—x
Text
";
    assert_eq!(next_decision_id(body), "D1");
    assert_eq!(next_question_id(body), "Q1");
    assert!(!recorded_decision_for_date(body, "2026-04-12"));
    assert!(
        plan_migrate_question(
            body,
            "### Decision needed, 2026—04-12",
            "Q1",
            QuestionOwner::Founder
        )
        .is_err()
    );
}

#[test]
fn scope_amendments_detect_done_when_deletions_rewrites_and_reject_spoofed_or_stale_receipts() {
    let before = "\
## Goal
Ship feature.

## Done when
- [ ] First deliverable ships cleanly and works end to end
- [ ] Second deliverable remains unchanged

## Out of scope
None

## Choices made
";
    let checked = before.replace("- [ ] First", "- [x] First");
    assert!(added_amendments(before, &checked).is_empty());

    let deleted = before.replace(
        "- [ ] First deliverable ships cleanly and works end to end\n",
        "",
    );
    let del_found = added_amendments(before, &deleted);
    assert_eq!(del_found.len(), 1);
    assert!(del_found[0].receipt.is_none());
    let check = allow_scope_check(&"a".repeat(64));
    let missing = "scope-amendment-missing-receipt";
    assert!(amendment_refusals(&del_found, Some(&check))[0].starts_with(missing));

    let stale = format_authority_receipt(&allow_scope_check(&"b".repeat(64)));
    let valid = format_authority_receipt(&check);
    let mut repo_check = check.clone();
    repo_check.repo = format!("{}/{}", "a".repeat(39), "b".repeat(100));
    repo_check.grant_id = Some(format!("role:{}", repo_check.repo));
    let repo_receipt = format_authority_receipt(&repo_check);
    for (who, receipt, refusal, authority) in [
        (
            "founder",
            "Authority: founder in session",
            Some(missing),
            &check,
        ),
        (
            "coordinator",
            "Authority: approvved",
            Some("scope-amendment-malformed-receipt"),
            &check,
        ),
        (
            "coordinator",
            stale.as_str(),
            Some("scope-amendment-stale-receipt"),
            &check,
        ),
        ("coordinator", valid.as_str(), None, &check),
        ("coordinator", repo_receipt.as_str(), None, &repo_check),
    ] {
        let after = format!(
            "{deleted}\n### Decision, 2026-04-12 ({who}; D1): narrow scope\n\n\
             Deferred \"First deliverable ships cleanly and works end to end\" out of scope.\n\n{receipt}\n"
        );
        let found = added_amendments(before, &after);
        assert!(!found.is_empty(), "{receipt}");
        let reasons = amendment_refusals(&found, Some(authority));
        match refusal {
            Some(code) => assert!(reasons.iter().any(|r| r.starts_with(code)), "{reasons:?}"),
            None => {
                assert!(reasons.is_empty(), "{reasons:?}");
                let denied = AuthorityCheckResult {
                    decision: AuthorityDecisionKind::Refuse,
                    reasons: vec![AuthorityRefusalEntry {
                        grant: None,
                        reason: AuthorityRefusalReason::NoGrant,
                    }],
                    ..authority.clone()
                };
                assert!(!amendment_refusals(&found, Some(&denied)).is_empty());
            }
        }
    }
}

#[test]
fn invalid_supersession_cannot_withdraw_a_live_amendment() {
    let item = "First deliverable ships cleanly and works end to end";
    let receipt = format_authority_receipt(&allow_scope_check(&"a".repeat(64)));
    let amendment = |decision: &str| {
        format!(
            "### Decision, 2026-04-12 (coordinator; {decision}): narrow scope\n\nDefer \"{item}\".\n\n{receipt}\n"
        )
    };
    let body = format!(
        "## Done when\n- [ ] {item}\n\n## Choices made\n\n{}",
        amendment("D1")
    );
    for (case, supersedes, third, valid) in [
        ("cycle", "D1, D3", Some("D3; supersedes D2"), false),
        ("self-cycle", "D1, D2", None, false),
        ("unknown", "D1, D99", None, false),
        ("valid", "D1", None, true),
    ] {
        let mut candidate = format!(
            "{body}\n{}",
            amendment(&format!("D2; supersedes {supersedes}"))
        );
        if let Some(third) = third {
            candidate.push_str(&format!("\n{}", amendment(third)));
            assert!(
                !has_live_decision_amendment(&candidate, "D3", item),
                "{case}"
            );
        }
        assert_eq!(
            has_live_decision_amendment(&candidate, "D1", item),
            !valid,
            "{case}"
        );
        assert_eq!(
            has_live_decision_amendment(&candidate, "D2", item),
            valid,
            "{case}"
        );
    }
}

#[test]
fn recorded_decision_for_date_edge_cases() {
    assert!(recorded_decision_for_date(
        "### Decision, 2026-04-12 (founder)\n",
        "2026-04-12"
    ));
    assert!(recorded_decision_for_date(
        "### Decision, 2026-04-12 (founder; D1): summary\n",
        "2026-04-12"
    ));
    assert!(!recorded_decision_for_date(
        "### Decision, 2026-04-12 ()\n",
        "2026-04-12"
    ));
    assert!(!recorded_decision_for_date(
        "### Decision, 2026-04-12 (founder) trailing\n",
        "2026-04-12"
    ));
    assert!(!recorded_decision_for_date(
        "### Decision, 2026-04-12 (founder):   \n",
        "2026-04-12"
    ));
}
