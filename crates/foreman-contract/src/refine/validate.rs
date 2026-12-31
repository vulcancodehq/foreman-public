use super::choices::{classify_choices, contradiction_gaps, own_section_text};
use super::coverage::coverage_gaps;
use super::draft::{ParsedDraft, is_valid_dated_decision_heading, parse_draft};
use super::evidence::{
    draft_structural_gaps, is_bug, lane_path_checks, lane_tree_paths, preflight_warnings,
    production_effects_gap,
};
use super::visual::is_design_directory;
use crate::body::{heading_matches, headings};
use crate::config::{LanesConfig, VisualQaPolicy};
use crate::sha256::sha256_hex;
use foreman_protocol::{
    RefineBriefContext, RefineChoiceChanges, RefineDraftGap, RefineDraftValidation,
    RefineGapSection, is_sha40, is_sha256_hex,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Checks that only `foremand` can decide. The live preview and apply stay authoritative.
const DEFERRED_CHECKS: [&str; 8] = [
    "scope-amendment-authority: grants and receipts for narrowed or changed Done-when items",
    "design-issue: existing design issues for Design needed elements and approved designs",
    "visual-evidence: scenario files, references, recipes and required design scenarios",
    "performance-staging: grants for staged performance obligations",
    "issue-revision: the live issue body, its state and its labels",
    "base-freshness: changes to the lane's paths since lane.base",
    "lane-anchors: symbol and heading anchors in touches and reads",
    "contract-lint: contract rules and decision merges on the edited issue body",
];

/// Reads a context file, refusing one that could misstate the attempt.
pub fn parse_brief_context(bytes: &[u8]) -> Result<RefineBriefContext, String> {
    let context: RefineBriefContext =
        serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
    let initial = context.initial_draft_sha256.as_deref();
    for (field, valid) in [
        ("issue", context.issue > 0),
        ("main", is_sha40(&context.main)),
        ("initial_draft_sha256", initial.is_none_or(is_sha256_hex)),
        (
            "body_revision",
            context.body_revision == sha256_hex(context.body.as_bytes()),
        ),
        ("visual_qa", visual_policy(&context).is_ok()),
    ] {
        if !valid {
            return Err(format!("invalid {field}"));
        }
    }
    Ok(context)
}

fn visual_policy(context: &RefineBriefContext) -> serde_json::Result<Option<VisualQaPolicy>> {
    let policy = context.visual_qa.clone();
    policy.map(serde_json::from_value).transpose()
}

/// Says why `draft` cannot come from the attempt that `context` describes, if it cannot.
pub fn leftover_draft(context: &RefineBriefContext, draft: &str) -> Option<String> {
    let digest = sha256_hex(draft.as_bytes());
    (context.initial_draft_sha256.as_ref() == Some(&digest)).then(|| {
        format!(
            "draft-leftover: draft {digest} was already there when the current brief was written; revise it for that brief first"
        )
    })
}

/// Runs the checks that need no daemon. `pinned_tree` maps each given path that exists at the
/// brief's commit to whether it is a directory.
pub fn validate_draft(
    context: &RefineBriefContext,
    text: &str,
    pinned_tree: impl FnOnce(&BTreeSet<String>) -> Result<BTreeMap<String, bool>, String>,
) -> Result<RefineDraftValidation, serde_json::Error> {
    let policy = visual_policy(context)?;
    let lanes: LanesConfig =
        serde_json::from_value(json!({ "unsupported_commands": context.unsupported_commands }))?;
    let reading = parse_draft(text, context.design);
    let mut findings: Vec<_> = leftover_draft(context, text).into_iter().collect();
    let (mut gaps, mut warnings) = (Vec::new(), Vec::new());
    warnings.extend(reading.design_needed.iter().map(|element| {
        format!("design-needed: {element}; the coordinator files or finds its design issue")
    }));
    match &reading.draft {
        Err(unparsed) => extend_unique(&mut findings, unparsed.iter().cloned()),
        Ok(draft) => {
            let is_owned_design = |path: &str| {
                let directory = path.rsplit_once('/').map(|(directory, _)| directory);
                let policy = directory.zip(policy.as_ref());
                policy.is_some_and(|(directory, policy)| {
                    is_design_directory(directory, &policy.scenario_dir, context.issue)
                })
            };
            gaps = draft_structural_gaps(
                draft,
                is_bug(context.issue_type.as_deref()),
                policy.as_ref(),
                &is_owned_design,
            );
            gaps.extend(production_effects_gap(
                &draft.lane.touches,
                &context.body,
                &context.production_effect_paths,
            ));
            match pinned_tree(&lane_tree_paths(draft)) {
                Ok(tree) => {
                    let (missing, unverified, _) = lane_path_checks(draft, &context.main, &tree);
                    extend_unique(&mut gaps, missing);
                    warnings.extend(unverified);
                }
                Err(error) => warnings.push(format!(
                    "lane-path-unverified: cannot read the tree at {}: {error}",
                    context.main
                )),
            }
            warnings.extend(preflight_warnings(draft, &context.body, &lanes));
            check_body_choices(&context.body, draft, &mut findings, &mut gaps);
        }
    }
    extend_unique(&mut findings, reading.changed_read_only(&context.body));
    extend_unique(&mut findings, reading.open_question);
    extend_unique(&mut findings, gaps.iter().map(gap_finding));
    Ok(RefineDraftValidation {
        issue: context.issue,
        valid: findings.is_empty(),
        findings,
        gaps,
        warnings,
        deferred_checks: DEFERRED_CHECKS.map(str::to_owned).to_vec(),
    })
}

pub fn gap_finding(gap: &RefineDraftGap) -> String {
    format!("{}: {}", gap.section.as_str(), gap.message)
}

pub fn extend_unique<T: PartialEq>(list: &mut Vec<T>, items: impl IntoIterator<Item = T>) {
    for item in items {
        if !list.contains(&item) {
            list.push(item);
        }
    }
}

pub fn check_body_choices(
    body: &str,
    draft: &ParsedDraft,
    findings: &mut Vec<String>,
    gaps: &mut Vec<RefineDraftGap>,
) -> Option<RefineChoiceChanges> {
    let live_headings = headings(body);
    let mut ambiguous = false;
    for name in ["Choices made", "Foreman"] {
        if live_headings
            .iter()
            .filter(|h| h.level == 2 && heading_matches(&h.text, name))
            .count()
            > 1
        {
            findings.push(format!("ambiguous {name} sections"));
            ambiguous = true;
        }
    }
    if ambiguous {
        return None;
    }

    if let Some(dw) = draft.done_when.as_ref()
        && !draft
            .decisions
            .iter()
            .any(|decision| is_valid_dated_decision_heading(&decision.heading))
        && own_section_text(body, "Done when").unwrap_or_default() != *dw
    {
        gaps.push(RefineDraftGap {
            section: RefineGapSection::DoneWhen,
            rule: "done-when-decision".to_owned(),
            message: "changed Done when needs a dated Decision".to_owned(),
        });
    }

    let existing = own_section_text(body, "Choices made").unwrap_or_default();
    let (choices, missing) = classify_choices(&existing, &draft.own_choices);
    findings.extend(missing.into_iter().map(|t| {
        format!(
            r#"missing existing choice: "{t}"; keep it or declare a Dropped choice with a reason"#
        )
    }));

    let dw_source = draft.done_when.as_ref().map(|dw| {
        format!(
            "## Done when
{dw}"
        )
    });
    let uncovered = coverage_gaps(
        dw_source.as_deref().unwrap_or(body),
        &draft.own_choices,
        &draft.lane,
        body,
    );
    extend_unique(gaps, uncovered);
    gaps.extend(contradiction_gaps(&choices));
    Some(choices)
}

#[cfg(test)]
mod tests {
    use super::super::draft::parse_draft;
    use super::{parse_brief_context, sha256_hex, validate_draft};
    use serde_json::json;
    use std::collections::BTreeMap;

    const MAIN: &str = "abcdef1abcdef1abcdef1abcdef1abcdef1abcde";
    const BODY: &str = "## Done when\n- [ ] It loads.\n\n## Choices made\n- Keep the format.\n";
    const QUESTION: &str = "open questions: ";
    const HEADING: &str = "malformed decision heading: ";
    const DATED: &str = "Decisions needs dated";
    const DUPLICATE: &str = "duplicate section: Open questions";

    fn draft(choices_tail: &str, footer: &str) -> String {
        format!(
            "## Choices made\n- Keep the format.\n- Refinement path: bug\n- Callers: none (isolated loader)\n- Evidence plan (bug): the loader test fails first\n- Done-when coverage:\n  - Item 1: the loader\n{choices_tail}\n## Foreman\n```yaml\nlane:\n  base: \"{MAIN}\"\n  touches: [docs/a.md]\n  reads: []\n  resources: []\n  run_surface: none\n```\n{footer}"
        )
    }

    #[test]
    fn unresolved_questions_are_reported_whether_or_not_the_draft_parses() {
        let asked = "\n## Open questions\n- Which cache?\n";
        let none = "\n## Open questions\nNone.\n";
        let design = "\n## Open questions\n- Design needed: panel\n";
        let other_design = "\n## Open questions\n- Design needed: dialog\n";
        let undecided = "\n### Decision needed, 2025-02-28 (Q1; founder)\n\nWhich cache?\n";
        let decided =
            format!("{undecided}\n### Decision, 2025-02-28 (founder; D1; answers Q1)\n\nNone.\n");
        let impossible = undecided.replace("02-28", "02-30");
        let answer = "\n### Decision, 2025-02-30 (founder; D1)\n\nNo cache.\n";
        let q = undecided;
        let answered = |date: &str, detail: &str| {
            format!("\n### Decision, 2025-02-{date} ({detail})\n\nNo cache.\n")
        };
        let bad = answered("30", "founder; D1; answers Q1");
        let bad_super = answered("30", "founder; D2; supersedes D1");
        let good = answered("28", "founder; D1; answers Q1");
        let good2 = answered("28", "founder; D2; answers Q1");
        let good_super = answered("28", "founder; D2; answers Q1; supersedes D1");
        let parked = format!("{q}\n<!-- foreman-parked: spec-ruling -->\n");
        let ruled = answered("28", "coordinator; D1; answers Q1");
        let grant = "Authority: grant g-1 revision 1, action spec-ruling, decision";
        let bad_authority =
            answered("30", "coordinator; D2") + &format!("{grant} {}\n", "a".repeat(64));
        let under = |decisions: &str| format!("\n## Decisions\n{decisions}");
        for (name, choices_tail, footer, parses, expected, designs) in [
            ("asked", "", asked.to_owned(), true, &[QUESTION][..], 0),
            ("undecided", "", under(undecided), true, &[QUESTION], 0),
            (
                "undecided in Choices",
                undecided,
                String::new(),
                true,
                &[QUESTION],
                0,
            ),
            (
                "asked and undecided",
                "",
                under(undecided) + asked,
                true,
                &[QUESTION],
                0,
            ),
            ("decided", "", under(&decided), true, &[], 0),
            ("none", "", none.to_owned(), true, &[], 0),
            (
                "bare none",
                "",
                "\n## Open questions\nNone\n".to_owned(),
                true,
                &[],
                0,
            ),
            ("design only", "", design.to_owned(), true, &[], 1),
            (
                "design and asked",
                "",
                format!("{design}- Which cache?\n"),
                true,
                &[QUESTION],
                1,
            ),
            (
                "asked second",
                "",
                format!("{none}{asked}"),
                false,
                &[QUESTION, DUPLICATE],
                0,
            ),
            (
                "asked first",
                "",
                format!("{asked}{none}"),
                false,
                &[QUESTION, DUPLICATE],
                0,
            ),
            (
                "two designs",
                "",
                format!("{design}{other_design}"),
                false,
                &[DUPLICATE],
                2,
            ),
            (
                "fenced second section",
                "",
                format!("{none}\n## Decisions\n### Resolved by #7\n```\n{asked}```\n"),
                true,
                &[],
                0,
            ),
            (
                "impossible date",
                &impossible,
                String::new(),
                false,
                &[QUESTION, HEADING],
                0,
            ),
            (
                "impossible answer date",
                answer,
                String::new(),
                false,
                &[HEADING],
                0,
            ),
            (
                "question with an impossible answer",
                "",
                under(&format!("{q}{bad}")),
                false,
                &[QUESTION, HEADING, DATED],
                0,
            ),
            (
                "question with impossible and valid answers",
                "",
                under(&format!("{q}{bad}{good2}")),
                false,
                &[HEADING, DATED],
                0,
            ),
            (
                "impossible and valid answers of one identity",
                "",
                under(&format!("{q}{bad}{good}")),
                false,
                &[HEADING, DATED],
                0,
            ),
            (
                "impossible answer supersedes a valid one",
                "",
                under(&format!("{q}{good}{bad_super}")),
                false,
                &[HEADING, DATED],
                0,
            ),
            (
                "valid answer supersedes an impossible one",
                "",
                under(&format!("{q}{bad}{good_super}")),
                false,
                &[QUESTION, HEADING, DATED],
                0,
            ),
            (
                "impossible question with a valid answer",
                "",
                under(&format!("{impossible}{good}")),
                false,
                &[HEADING, DATED],
                0,
            ),
            (
                "authority under an impossible answer",
                "",
                under(&format!("{parked}{ruled}{bad_authority}")),
                false,
                &[QUESTION, HEADING, DATED],
                0,
            ),
            (
                "unclosed fence",
                "",
                under(undecided) + "\n```\n## Open questions\n",
                false,
                &[QUESTION, "unclosed fence"],
                0,
            ),
        ] {
            let text = draft(choices_tail, &footer);
            assert_eq!(parse_draft(&text, true).draft.is_ok(), parses, "{name}");
            let context = json!({
                "repo": "acme/app", "issue": 1, "issue_type": "Bug",
                "body": BODY,
                "body_revision": sha256_hex(BODY.as_bytes()), "main": MAIN, "design": true,
                "visual_qa": null, "unsupported_commands": [], "initial_draft_sha256": null
            });
            let context = parse_brief_context(context.to_string().as_bytes()).unwrap();
            let tree = BTreeMap::from([("docs/a.md".to_owned(), false)]);
            let result = validate_draft(&context, &text, |_| Ok(tree)).unwrap();
            assert_eq!(result.valid, expected.is_empty(), "{name}: {result:?}");
            assert_eq!(result.findings.len(), expected.len(), "{name}: {result:?}");
            for text in expected {
                let mut found = result.findings.iter();
                assert!(
                    found.any(|finding| finding.contains(text)),
                    "{name}: {result:?}"
                );
            }
            assert_eq!(result.warnings.len(), designs, "{name}: {result:?}");
        }
    }

    #[test]
    fn non_routine_drafts_need_cited_callers_or_a_reasoned_absence() {
        let context = json!({
            "repo": "acme/app", "issue": 1, "issue_type": "Task", "body": BODY,
            "body_revision": sha256_hex(BODY.as_bytes()), "main": MAIN, "design": false,
            "visual_qa": null, "unsupported_commands": [], "initial_draft_sha256": null
        });
        let context = parse_brief_context(context.to_string().as_bytes()).unwrap();
        let filed = "- Callers: none (isolated loader)\n";
        for (callers, accepted) in [
            ("", false),
            ("- Callers:\n", false),
            ("- Callers: none\n", false),
            ("- Callers: None.\n", false),
            ("- Callers: `none`\n", false),
            ("- Callers: none ()\n", false),
            ("- Callers: n/a\n", false),
            ("- Callers: TBD\n", false),
            ("- Callers: nonexistent helper\n", false),
            ("- Callers: see #12\n", false),
            ("- Callers: acme/app#12\n", false),
            ("- Callers: none (<reason>)\n", false),
            ("- Callers: none (<why>)\n", false),
            ("- Callers: `none (<reason>)`.\n", false),
            ("- Callers: none, because <reason>\n", false),
            ("- Callers: none (TBD)\n", false),
            ("- Callers: none: todo.\n", false),
            ("- Callers: none (n/a)\n", false),
            ("- Callers: none (NA)\n", false),
            ("- Callers: none (none)\n", false),
            ("- Callers:\n  none\n", false),
            ("- Callers:\n  none (<reason>)\n", false),
            ("- Callers:\n  - none (TBD)\n", false),
            ("- Callers: path#symbol\n", false),
            ("- Callers: `path#symbol`\n", false),
            ("- Callers: <path>#<symbol>\n", false),
            ("- Callers:\n  <path>#<symbol>\n", false),
            (filed, true),
            ("- Callers:\n  none (isolated loader)\n", true),
            ("- Callers:\n  - none (isolated loader)\n", true),
            ("- Callers:\n  `none`\n  (isolated loader)\n", true),
            ("- Callers: none (Foo<T> is a new type)\n", true),
            ("- Callers: none (no reason to share: a new module)\n", true),
            ("- Callers:\n  src/foo.rs#bar\n", true),
            ("- Callers:\n  the reader\n  `src/foo.rs#bar`\n", true),
            ("- Callers: src/foo.tsx#Table<Row>\n", true),
            ("- Callers: none, because the module is new\n", true),
            ("- Callers: `none` (isolated new module)\n", true),
            ("- Callers: src/foo.rs#bar\n", true),
            (
                "- Callers: the reader `src/foo.rs#bar`, and its parity\n",
                true,
            ),
            (
                "- Callers:\n  - `src/foo.go#Bar`\n  - `src/foo.ts#bar`\n",
                true,
            ),
        ] {
            for (path, evidence, rule) in [
                ("feature", "other", Some("callers-required")),
                ("bug", "bug", Some("callers-required")),
                ("refactor", "refactor", Some("callers-required")),
                ("routine", "other", None),
                ("architecture", "risky change", Some("architecture-callers")),
            ] {
                let text = draft("", "")
                    .replace(filed, callers)
                    .replace("path: bug", &format!("path: {path}"))
                    .replace("plan (bug)", &format!("plan ({evidence})"));
                let result = validate_draft(&context, &text, |paths| {
                    Ok(paths.iter().map(|path| (path.clone(), false)).collect())
                })
                .unwrap();
                let found: Vec<_> = result
                    .gaps
                    .iter()
                    .map(|gap| gap.rule.as_str())
                    .filter(|rule| rule.contains("callers"))
                    .collect();
                let refused = if path == "architecture" {
                    matches!(callers, "" | "- Callers:\n")
                } else {
                    !accepted
                };
                let expected: Vec<_> = rule.into_iter().filter(|_| refused).collect();
                assert_eq!(found, expected, "{path} {callers:?}: {result:?}");
                if path != "architecture" {
                    assert_eq!(result.valid, expected.is_empty(), "{path}: {result:?}");
                }
            }
        }
    }

    #[test]
    fn a_gated_touch_needs_production_effects_that_only_the_issue_can_state() {
        let text = draft("", "").replace("docs/a.md", "./db/x/../a.sql#t");
        let undeclared = "production-effects-undeclared";
        let sign_off = "production-effects-sign-off";
        let gated = json!(["db/**"]);
        let intake = format!("<!-- foreman-intake: {} -->", "a".repeat(64));
        let stated = |text: &str| format!("\n## Production effects\n{text}\n");
        let hidden = |text: &str| format!("\n<!--{}-->\n", stated(text));
        let absent = String::new();
        for (section, globs, copied, expected) in [
            (absent.clone(), &gated, false, &[undeclared][..]),
            (stated(" \n"), &gated, false, &[undeclared]),
            (stated("-\n"), &gated, false, &[undeclared, sign_off]),
            (stated(&intake), &gated, false, &[undeclared]),
            (
                stated("<!-- Name the\neffects. -->"),
                &gated,
                false,
                &[undeclared],
            ),
            (hidden("Describe it."), &gated, false, &[undeclared]),
            (
                hidden("Describe it.") + &stated("None."),
                &gated,
                false,
                &[],
            ),
            (stated(&format!("None.\n\n{intake}")), &gated, false, &[]),
            (
                stated(&format!("Runs SQL.\n\n{intake}")),
                &gated,
                false,
                &[sign_off],
            ),
            (stated("None."), &gated, false, &[]),
            (stated("- None."), &gated, false, &[]),
            (
                stated("EXPLAIN on M4 before merge."),
                &gated,
                false,
                &[sign_off],
            ),
            (absent.clone(), &json!(["docs/**"]), false, &[]),
            (absent.clone(), &json!([]), false, &[]),
            (absent, &gated, true, &["Production effects", undeclared]),
        ] {
            let name = format!("{section:?} {globs} {copied}");
            let body = format!("{BODY}{section}");
            let mut context = json!({
                "repo": "acme/app", "issue": 1, "issue_type": "Bug", "body": body,
                "body_revision": sha256_hex(body.as_bytes()), "main": MAIN, "design": false,
                "visual_qa": null, "unsupported_commands": [], "initial_draft_sha256": null
            });
            if globs != &json!([]) {
                context["production_effect_paths"] = globs.clone();
            }
            let parsed = parse_brief_context(context.to_string().as_bytes()).unwrap();
            assert_eq!(serde_json::to_value(&parsed).unwrap(), context, "{name}");
            let own = if copied {
                stated("None.")
            } else {
                String::new()
            };
            let result = validate_draft(&parsed, &format!("{text}{own}"), |paths| {
                Ok(paths.iter().map(|path| (path.clone(), false)).collect())
            })
            .unwrap();
            let mut found = result.findings.clone();
            found.retain(|text| !text.contains("lane-path-missing"));
            found.extend(result.warnings.clone());
            assert_eq!(found.len(), expected.len(), "{name}: {result:?}");
            for rule in expected {
                assert!(
                    found.iter().any(|text| text.contains(rule)),
                    "{name}: {found:?}"
                );
            }
            let refused = result.gaps.iter().any(|gap| gap.rule == undeclared);
            assert_eq!(refused, expected.contains(&undeclared), "{name}");
        }
    }
}
