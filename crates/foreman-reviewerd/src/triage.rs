//! Triage of a PR's risk. Its risk floors can split the first review of a loop under `auto`; its tier
//! and recommended arm are only recorded, never acted on.

use std::collections::{BTreeSet, HashSet};

use foreman_protocol::wire_enum;
use serde::{Deserialize, Serialize};

use crate::split::complexity_label;

/// Raise this whenever the same input can give another assessment.
pub const SHADOW_TRIAGE_POLICY_VERSION: u32 = 1;

const SECURITY_CRATES: [&str; 8] = [
    "foreman-brokerd",
    "foreman-relayd",
    "foreman-reviewerd",
    "foreman-qad",
    "foreman-diagd",
    "foreman-ipc",
    "foreman-runtime",
    "foreman-roles",
];
const SECURITY_FILE_WORDS: [&str; 4] = ["seatbelt", "capability", "hmac", "auth"];

wire_enum!(
    /// A reason that neither a docs-only PR nor a human label can lower the tier below medium.
    "snake_case",
    pub enum RiskFloor {
        Contract,
        Migration,
        SecurityIsolation,
        StateMachineLifecycle,
        CiReleaseInfra,
        TruncatedPaths,
    }
);
wire_enum!(
    "snake_case",
    pub enum ShadowTier {
        Low,
        Medium,
        High,
        Xhigh,
    }
);
wire_enum!(
    "snake_case",
    pub enum ShadowArm {
        Single,
        TwoSinglesOrSecondRead,
        SplitPlusSingle,
    }
);

impl From<ShadowTier> for ShadowArm {
    fn from(tier: ShadowTier) -> Self {
        match tier {
            ShadowTier::Low => Self::Single,
            ShadowTier::Medium => Self::TwoSinglesOrSecondRead,
            ShadowTier::High | ShadowTier::Xhigh => Self::SplitPlusSingle,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ShadowTriageInput<'a> {
    /// Changed files relative to the repository root, including deleted ones.
    pub paths: &'a [String],
    pub paths_truncated: bool,
    pub docs_only: bool,
    pub changed_lines: u64,
    pub labels: &'a [String],
}

/// Holds counts and fixed names only, never a path or text from the PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowTriageAssessment {
    pub policy_version: u32,
    pub tier: ShadowTier,
    pub recommended_arm: ShadowArm,
    /// Sorted, without duplicates.
    pub risk_floors: Vec<RiskFloor>,
    pub changed_files_count: u64,
    pub changed_lines: u64,
    pub changed_crates_count: u64,
    pub docs_only: bool,
    pub paths_truncated: bool,
    pub human_complexity_label: Option<String>,
}

impl ShadowTriageAssessment {
    pub fn assess(input: &ShadowTriageInput<'_>) -> Self {
        let mut floors = BTreeSet::new();
        let mut buckets = HashSet::new();
        for path in input.paths {
            let segments: Vec<_> = path
                .split('/')
                .filter(|segment| !matches!(*segment, "" | "."))
                .collect();
            floors.extend(path_floors(&segments));
            buckets.extend(bucket(&segments));
        }
        if input.paths_truncated {
            floors.insert(RiskFloor::TruncatedPaths);
        }
        let label = complexity_label(input.labels).map(|(label, _)| label);
        let label_floor = match label {
            Some("complexity: xhigh") => ShadowTier::Xhigh,
            Some("complexity: high") => ShadowTier::High,
            _ => ShadowTier::Low,
        };
        let tier = base_tier(input, floors.len(), buckets.len()).max(label_floor);
        Self {
            policy_version: SHADOW_TRIAGE_POLICY_VERSION,
            tier,
            recommended_arm: tier.into(),
            risk_floors: floors.into_iter().collect(),
            changed_files_count: input.paths.len() as u64,
            changed_lines: input.changed_lines,
            changed_crates_count: buckets.len() as u64,
            docs_only: input.docs_only,
            paths_truncated: input.paths_truncated,
            human_complexity_label: label.map(str::to_owned),
        }
    }

    /// The floors that can split a live review: none when the path list is incomplete.
    pub fn split_floors(&self) -> &[RiskFloor] {
        if self.paths_truncated {
            &[]
        } else {
            &self.risk_floors
        }
    }
}

fn base_tier(input: &ShadowTriageInput<'_>, floors: usize, buckets: usize) -> ShadowTier {
    let lines = input.changed_lines;
    if floors >= 3 || (floors > 0 && lines >= 2500) {
        ShadowTier::Xhigh
    } else if input.paths_truncated || floors >= 2 || (floors > 0 && lines >= 400) || lines >= 1000
    {
        ShadowTier::High
    } else if floors > 0 || buckets >= 3 || lines >= 300 {
        ShadowTier::Medium
    } else if input.docs_only || lines < 150 {
        ShadowTier::Low
    } else {
        ShadowTier::Medium
    }
}

fn path_floors(segments: &[&str]) -> impl Iterator<Item = RiskFloor> {
    let (name, dirs) = segments.split_last().unwrap_or((&"", &[]));
    let name = name.to_ascii_lowercase();
    let test = dirs.iter().any(|dir| matches!(*dir, "test" | "tests"))
        || name == "tests.rs"
        || name.ends_with("_tests.rs");
    let fixture = dirs
        .windows(2)
        .any(|pair| matches!(pair, ["test" | "tests", "fixtures"]));

    let contract = dirs.first() == Some(&"contract") || (dirs.is_empty() && name == "contract.md");
    let migration = dirs.contains(&"migrations") || (name.ends_with(".sql") && !fixture);
    let security = !test
        && (matches!(dirs, ["crates", krate, "src", ..] if SECURITY_CRATES.contains(krate))
            || (dirs.contains(&"src")
                && SECURITY_FILE_WORDS.iter().any(|word| name.contains(word))));
    let lifecycle = !test
        && matches!(
            dirs,
            [
                "crates",
                "foremand",
                "src",
                "lifecycle" | "ingress" | "scheduler",
                ..
            ] | ["crates", "foreman-store", "src", ..]
                | ["crates", "foreman-cli", "src", "upgrade", ..]
                | ["crates", "foreman-coordinatord", "src", "engine", ..]
        );
    let ci_release = matches!(
        dirs,
        [".github", "workflows", ..] | ["scripts", "packaging", ..] | ["packaging", ..]
    ) || matches!(segments, ["scripts", entry, ..] if entry.starts_with("release"));

    [
        (contract, RiskFloor::Contract),
        (migration, RiskFloor::Migration),
        (security, RiskFloor::SecurityIsolation),
        (lifecycle, RiskFloor::StateMachineLifecycle),
        (ci_release, RiskFloor::CiReleaseInfra),
    ]
    .into_iter()
    .filter_map(|(hit, floor)| hit.then_some(floor))
}

fn bucket<'a>(segments: &[&'a str]) -> Option<(&'a str, Option<&'a str>)> {
    match segments {
        [
            top @ ("crates" | "packages" | "scripts" | "skills"),
            name,
            ..,
        ] => Some((top, Some(name))),
        [top, ..] => Some((top, None)),
        [] => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case<'a> {
        paths: &'a [&'a str],
        truncated: bool,
        docs_only: bool,
        lines: u64,
        labels: &'a [&'a str],
    }

    const SMALL: Case<'static> = Case {
        paths: &[],
        truncated: false,
        docs_only: false,
        lines: 10,
        labels: &[],
    };

    fn assess(case: &Case<'_>) -> ShadowTriageAssessment {
        let owned = |items: &[&str]| -> Vec<String> { items.iter().map(|&s| s.into()).collect() };
        ShadowTriageAssessment::assess(&ShadowTriageInput {
            paths: &owned(case.paths),
            paths_truncated: case.truncated,
            docs_only: case.docs_only,
            changed_lines: case.lines,
            labels: &owned(case.labels),
        })
    }

    #[test]
    fn each_path_raises_only_the_floors_of_what_it_changes() {
        use RiskFloor::*;
        let rows: &[(&str, &[RiskFloor])] = &[
            ("contract/CONTRACT.md", &[Contract]),
            (".//contract/./fixtures/a.json", &[Contract]),
            ("/CONTRACT.md", &[Contract]),
            ("docs/CONTRACT.md", &[]),
            ("contracts/a.md", &[]),
            ("crates/foreman-store/migrations/0001_a.sql", &[Migration]),
            ("migrations/seed.txt", &[Migration]),
            ("scripts/qa/Seed.SQL", &[Migration]),
            ("test/fixtures/state/seed.sql", &[]),
            ("crates/a/tests/fixtures/seed.sql", &[]),
            ("test/fixtures/migrations/0001_a.sql", &[Migration]),
            ("crates/foreman-brokerd/src/lib.rs", &[SecurityIsolation]),
            ("crates/foreman-relayd/src/lib.rs", &[SecurityIsolation]),
            ("crates/foreman-reviewerd/src/a/b.rs", &[SecurityIsolation]),
            ("crates/foreman-qad/src/lib.rs", &[SecurityIsolation]),
            ("crates/foreman-diagd/src/lib.rs", &[SecurityIsolation]),
            ("crates/foreman-ipc/src/transcript.rs", &[SecurityIsolation]),
            ("crates/foreman-runtime/src/lib.rs", &[SecurityIsolation]),
            ("crates/foreman-roles/src/lib.rs", &[SecurityIsolation]),
            ("crates/foremand/src/github_auth.rs", &[SecurityIsolation]),
            ("crates/a/src/Seatbelt.rs", &[SecurityIsolation]),
            ("docs/auth.md", &[]),
            ("crates/foreman-ipc/README.md", &[]),
            ("crates/foreman-ipc-extra/src/lib.rs", &[]),
            ("crates/foreman-diagd/tests/integration/auth.rs", &[]),
            ("crates/foreman-qad/tests/broker_e2e.rs", &[]),
            ("crates/foreman-ipc/src/acl/tests/auth.rs", &[]),
            ("crates/foreman-ipc/src/privilege/acl/tests.rs", &[]),
            ("crates/foreman-reviewerd/src/service/ops_tests.rs", &[]),
            (
                "crates/foremand/src/lifecycle/a.rs",
                &[StateMachineLifecycle],
            ),
            ("crates/foremand/src/ingress/a.rs", &[StateMachineLifecycle]),
            (
                "crates/foremand/src/scheduler/a.rs",
                &[StateMachineLifecycle],
            ),
            ("crates/foremand/src/scheduler/tests.rs", &[]),
            ("crates/foremand/src/sync.rs", &[]),
            (
                "crates/foreman-store/src/store.rs",
                &[StateMachineLifecycle],
            ),
            (
                "crates/foreman-cli/src/upgrade/a.rs",
                &[StateMachineLifecycle],
            ),
            (
                "crates/foreman-coordinatord/src/engine/a.rs",
                &[StateMachineLifecycle],
            ),
            (
                "crates/foreman-store/src/capability.rs",
                &[SecurityIsolation, StateMachineLifecycle],
            ),
            (".github/workflows/check.yml", &[CiReleaseInfra]),
            (".github/CODEOWNERS", &[]),
            ("scripts/packaging/a.ts", &[CiReleaseInfra]),
            ("scripts/release.ts", &[CiReleaseInfra]),
            ("scripts/release/a.ts", &[CiReleaseInfra]),
            ("packaging/a.plist", &[CiReleaseInfra]),
            ("scripts/lint.ts", &[]),
        ];
        for (path, floors) in rows {
            let case = Case {
                paths: &[path],
                ..SMALL
            };
            assert_eq!(assess(&case).risk_floors, *floors, "{path}");
        }
    }

    #[test]
    fn floors_and_size_set_the_tier_and_a_label_only_raises_it() {
        use ShadowTier::*;
        const CONTRACT: &[&str] = &["contract/CONTRACT.md"];
        const LOW: &[&str] = &["complexity: low"];
        let docs = Case {
            docs_only: true,
            ..SMALL
        };
        let rows = [
            (SMALL, Low),
            (
                Case {
                    lines: 149,
                    ..SMALL
                },
                Low,
            ),
            (
                Case {
                    lines: 150,
                    ..SMALL
                },
                Medium,
            ),
            (Case { lines: 299, ..docs }, Low),
            (Case { lines: 300, ..docs }, Medium),
            (
                Case {
                    lines: 999,
                    ..SMALL
                },
                Medium,
            ),
            (
                Case {
                    lines: 1000,
                    ..SMALL
                },
                High,
            ),
            (
                Case {
                    lines: 9000,
                    ..SMALL
                },
                High,
            ),
            (
                Case {
                    paths: &["crates/a/x", "crates/a/y", "docs/z"],
                    ..SMALL
                },
                Low,
            ),
            (
                Case {
                    paths: &["crates/a/x", "crates/b/y", "docs/z"],
                    ..SMALL
                },
                Medium,
            ),
            (
                Case {
                    paths: CONTRACT,
                    labels: LOW,
                    ..docs
                },
                Medium,
            ),
            (
                Case {
                    paths: CONTRACT,
                    lines: 399,
                    ..docs
                },
                Medium,
            ),
            (
                Case {
                    paths: CONTRACT,
                    lines: 400,
                    labels: LOW,
                    ..docs
                },
                High,
            ),
            (
                Case {
                    paths: CONTRACT,
                    lines: 2500,
                    ..docs
                },
                Xhigh,
            ),
            (
                Case {
                    paths: &["contract/a", "packaging/b"],
                    labels: LOW,
                    ..SMALL
                },
                High,
            ),
            (
                Case {
                    paths: &["contract/a", "packaging/b", "c.sql"],
                    ..SMALL
                },
                Xhigh,
            ),
            (
                Case {
                    truncated: true,
                    labels: LOW,
                    ..docs
                },
                High,
            ),
            (
                Case {
                    labels: &["complexity: medium"],
                    ..SMALL
                },
                Low,
            ),
            (
                Case {
                    labels: &["complexity: high"],
                    ..docs
                },
                High,
            ),
            (
                Case {
                    labels: &["complexity: low", "complexity: xhigh"],
                    ..SMALL
                },
                Xhigh,
            ),
            (
                Case {
                    labels: &["complexity: high"],
                    paths: CONTRACT,
                    lines: 2500,
                    ..SMALL
                },
                Xhigh,
            ),
        ];
        for (index, (case, tier)) in rows.iter().enumerate() {
            let assessment = assess(case);
            assert_eq!(assessment.tier, *tier, "row {index}");
            let arm = match tier {
                Low => ShadowArm::Single,
                Medium => ShadowArm::TwoSinglesOrSecondRead,
                High | Xhigh => ShadowArm::SplitPlusSingle,
            };
            assert_eq!(assessment.recommended_arm, arm, "row {index}");
            let floor = assessment.risk_floors.contains(&RiskFloor::TruncatedPaths);
            assert_eq!(floor, case.truncated, "row {index}");
        }
    }
}
