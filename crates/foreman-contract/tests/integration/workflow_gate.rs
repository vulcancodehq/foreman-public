use foreman_contract::workflow_gate::{
    MAX_WORKFLOW_BYTES, WorkflowBlob, WorkflowCommitInput, WorkflowCommitVerdict, WorkflowFileDiff,
    WorkflowHostRepoPolicy, WorkflowPrInput, WorkflowPrLandingVerdict, classify_workflow_commit,
    classify_workflow_pr, is_workflow_path,
};
use foreman_protocol::{WorkflowFileGrant, WorkflowTier};

const PATH: &str = ".github/workflows/ci.yml";
const CI: &str = r#"name: CI
on:
  push:
    branches: [main]
  workflow_dispatch:
permissions:
  contents: read
jobs:
  mirror-ci:
    if: ${{ vars.MIRROR != 'false' && inputs.local != true }}
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-24.04"') }}
    steps:
      - run: node mirror.ts
  changes:
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-24.04"') }}
    permissions:
      actions: read
    steps:
      # Comments may hold &anchors, *aliases and !tags.
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
      - run: |
          if [ ! -f x ] && ls *.rs; then
            match() { grep -qE "$1" <<<"$files" && echo true; }
            rust=$(match '^(Cargo\.toml|clippy\.toml)$')
            cat << 'EOT'
            EOT
          fi
          rm -rf "$tmp"
"#;
const TARGET: &str = "on:
  pull_request_target:
    types: [opened]
permissions: {}
jobs:
  title:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - run: echo ok
";
const REFUSED: &str = r#"
NonStringKey on: => true:
NonStringKey name: CI => name: CI\ntrue: {}
UnknownKey name: CI => name: CI\nyes: {}
UnknownKey name: CI => name: CI\nx-extra: 1
UnknownKey     permissions: =>     Environment: prod\n    permissions:
NodeIndirection name: CI => name: &a CI
NodeIndirection name: CI => name: &a CI\nrun-name: *a
NodeIndirection name: CI => name: !!str CI
NodeIndirection name: CI => name: ! CI
NodeIndirection name: CI => env: &a {A: 1}\ndefaults:\n  <<: *a
NodeIndirection name: CI => env:\n  <<: {A: 1}
DuplicateKey name: CI => name: CI\nJobs: {}
DuplicateKey   changes: =>   Mirror-CI: {}\n  changes:
DuplicateKey       actions: read =>       actions: read\n      Actions: read
InvalidYaml name: CI => name: CI\nname: CI
DocumentMarker name: CI => ---\nname: CI
DocumentMarker name: CI => name: CI\n...\n---\na: 1
ForbiddenCharacter echo true => echo \u{202E}
ForbiddenCharacter echo true => echo \u{85}
ForbiddenCharacter echo true => echo \u{0}
ForbiddenTrigger   workflow_dispatch: =>   pull_request:
ForbiddenTrigger   workflow_dispatch: =>   create:
ForbiddenTrigger   workflow_dispatch: =>   workflow_call:
ForbiddenTrigger   workflow_dispatch: =>   workflow_run: {workflows: [CI]}
ForbiddenTrigger   workflow_dispatch: =>   repository_dispatch:
ForbiddenTrigger   workflow_dispatch: =>   merge_group:
ForbiddenTrigger   workflow_dispatch: =>   ${{ github.x }}:
ForbiddenTrigger   workflow_dispatch: =>   pull_request_target:
ForbiddenTrigger     branches: [main] =>     paths: [a]
ForbiddenTrigger     branches: [main] =>     branches: [main]\n    tags: ['v*']
ForbiddenTrigger     branches: [main] =>     branches: [main]\n    branches-ignore: [x]
ForbiddenTrigger     branches: [main] =>     branches: ['main*']
ForbiddenTrigger     branches: [main] =>     branches: [main, dev]
ForbiddenTrigger     branches: [main] =>     branches: ['${{ github.ref }}']
ForbiddenTrigger   push:\n    branches: [main] =>   push:
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: push
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: schedule
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: pull_request_target
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: ${{ github.x }}
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: [push]
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: [workflow_dispatch, push]
ForbiddenTrigger on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: [workflow_dispatch, workflow_dispatch]
UnsupportedShape on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: []
UnsupportedShape on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: {}
UnsupportedShape on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: [1]
UnsupportedShape on:\n  push:\n    branches: [main]\n  workflow_dispatch: => on: [{workflow_dispatch: }]
"#;

const TIER1_CI: &str = r#"name: CI
on:
  push:
    branches: [main]
  workflow_dispatch:
permissions:
  contents: read
concurrency:
  group: foreman-ci-tests
jobs:
  mirror-ci:
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-24.04"') }}
    steps:
      - run: node scripts/mirror-ci.ts sync-ci
        env:
          MIRROR_PUSH_TOKEN: ${{ secrets.MIRROR_PUSH_TOKEN }}
  changes:
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-24.04"') }}
    permissions:
      actions: read
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - uses: legacy/action@v1
      - run: |
          rust=$(grep -qE '^(Cargo\.toml|clippy\.toml)$' <<<"$files" && echo true)
  rust:
    name: Rust ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-24.04]
    runs-on: ${{ matrix.os }}
    steps:
      - name: Seatbelt
        run: |
          cargo test --locked -p foreman-runtime -- --ignored
          cargo test --locked -p foremand -- --ignored
  routed-parity:
    needs: changes
    runs-on: ubuntu-24.04
    steps:
      - name: Routed tests
        run: node --test
"#;
const TRACKER: &str = r#"name: Tracker
on:
  schedule:
    - cron: "17 6 * * *"
  workflow_dispatch:
permissions:
  contents: read
  issues: read
jobs:
  lint:
    name: Tracker lint
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-latest"') }}
    steps:
      - name: Lint tracker
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          cleanup() {
            rm -rf "$tmp"
          }
          daemon_args=(
            --socket "$sock"
          )
          if grep -q "initial sync failed" "$log"; then
            exit 2
          fi
          target/debug/foreman lint "$GITHUB_REPOSITORY"
"#;
const HISTORICAL_CI: &str = r#"
d1bf307d       - name: Routed tests =>       - uses: pnpm/action-setup@ea17c68df8912ef543352723c149a84f56e3d413 # v6.1.0\n      - run: pnpm install --frozen-lockfile\n      - name: Routed tests
e15a141d       - name: Seatbelt =>       - uses: pnpm/action-setup@ea17c68df8912ef543352723c149a84f56e3d413 # v6.1.0\n      - run: pnpm install --frozen-lockfile\n      - name: Seatbelt
77ced157 (Cargo\.toml| => (Cargo\.toml|\.cargo/config\.toml|
8291d323     runs-on: ${{ matrix.os }} =>     runs-on: ${{ matrix.os }}\n    env:\n      RUST_TEST_THREADS: "3"
c0fef045 |\n          cargo test --locked -p foreman-runtime -- --ignored\n          cargo test --locked -p foremand -- --ignored => cargo test --locked --workspace --tests -- --ignored
"#;
const HISTORICAL_TRACKER: &str = r#"
911e003b             rm -rf =>             chmod -R -- u+w "$tmp" 2>/dev/null || true\n            rm -rf
beb7aae0           daemon_args=( =>           printf '%s\\n' '  primary: { uid: 65534, gid: 65534 }' >"$tmp/foremand.yaml"\n          chmod -- 0600 "$tmp/foremand.yaml"\n          daemon_args=(\n            --config "$tmp/foremand.yaml"
d96affa7 target/debug/foreman lint "$GITHUB_REPOSITORY" => status=0\n          target/debug/foreman lint "$GITHUB_REPOSITORY" || status=$?\n          exit "$status"
"#;
const TIER1_ACCEPTED: &str = r#"
copied-runner   rust: =>   added:\n    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-24.04"') }}\n    permissions: {}\n    steps: [{run: ls}]\n  rust:
literal-runner     runs-on: ${{ matrix.os }} =>     runs-on: [ubuntu-24.04]
narrowed       actions: read =>       actions: none
kept-action     permissions:\n      actions: read\n    steps: =>     permissions:\n      actions: read\n    steps:\n      - run: ls
"#;
const TIER1_REFUSED: &str = r#"
TopLevelChanged   workflow_dispatch: =>   schedule: [{cron: '1 1 * * *'}]
TopLevelChanged name: CI => name: CI\nenv: {BASH_ENV: ./x}
TopLevelChanged name: CI => name: Other
TopLevelChanged name: CI => name: CI\nrun-name: x
TopLevelChanged name: CI => name: CI\ndefaults: {run: {shell: ./x}}
TopLevelChanged   group: foreman-ci-tests =>   group: other
TopLevelChanged   contents: read =>   contents: write
TopLevelChanged permissions:\n  contents: read\n =>
LockedJobChanged mirror-ci.ts sync-ci => other.ts
LockedJobChanged   mirror-ci: =>   mirror:
PrivilegedJob node --test => echo ${{ toJSON(secrets) }}
PrivilegedJob node --test => echo ${{ secrets['A'] }}
PrivilegedJob node --test => echo ${{ format('}}', SECRETS.A) }}
PrivilegedJob node --test => echo ${{ secrets.A
PrivilegedJob     needs: changes =>     if: secrets.A != ''
PrivilegedJob     needs: changes =>     secrets: inherit
PrivilegedJob     needs: changes =>     environment: prod
PrivilegedJob     needs: changes =>     permissions: write-all
PrivilegedJob       actions: read =>       id-token: write
PrivilegedJob   rust: =>   added:\n    runs-on: ubuntu-24.04\n    permissions: {issues: write}\n  rust:
PermissionsWidened       actions: read =>       actions: read\n      issues: read
PermissionsWidened     permissions:\n      actions: read =>     permissions: read-all
PermissionsWidened     permissions:\n      actions: read\n =>
RunnerNotAllowed     runs-on: ${{ matrix.os }} =>     runs-on: self-hosted
RunnerNotAllowed     runs-on: ${{ matrix.os }} =>     runs-on: [ubuntu-24.04, self-hosted]
RunnerNotAllowed     runs-on: ${{ matrix.os }} =>     runs-on: {group: trusted}
RunnerNotAllowed     runs-on: ${{ matrix.os }} =>     runs-on: ${{ vars.OTHER }}
RunnerNotAllowed     name: Rust ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-24.04] =>     strategy:\n      matrix:\n        os: [self-hosted]
RunnerNotAllowed   rust: =>   added:\n    runs-on: ${{ matrix.os }}\n  rust:
RunnerNotAllowed   rust: =>   added:\n    uses: o/r/.github/workflows/x.yml@3d3c42e5aac5ba805825da76410c181273ba90b1\n  rust:
UnpinnedAction       - name: Seatbelt =>       - uses: actions/checkout@v4\n      - name: Seatbelt
UnpinnedAction       - name: Seatbelt =>       - uses: ./.github/x@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - name: Seatbelt
UnpinnedAction       - uses: legacy/action@v1 =>       - uses: legacy/action@v1\n      - uses: legacy/action@v1
UnpinnedAction       - name: Seatbelt =>       - uses: legacy/action@v1\n      - name: Seatbelt
ReservedCheckName     needs: changes =>     name: ' pair REVIEW '
ReservedCheckName     needs: changes =>     name: Conventional PR title
ReservedCheckName     needs: changes =>     name: ${{ 'Pair review' }}
ReservedCheckName     name: Rust ${{ matrix.os }} =>     name: ${{ matrix.os }}
ReservedCheckName         os: [ubuntu-24.04] =>         os: [Pair review]
"#;
const TIER1_REFUSED_UNCHANGED: &str = r#"
RunnerNotAllowed     runs-on: ubuntu-24.04 =>     runs-on: macos-15
RunnerNotAllowed     runs-on: ubuntu-24.04 =>     runs-on: ${{ needs.changes.outputs.os }}
RunnerNotAllowed         os: [ubuntu-24.04] =>         os: ['${{ needs.changes.outputs.os }}']
ReservedCheckName     needs: changes =>     name: Pair review
ForbiddenTrigger   workflow_dispatch: =>   pull_request:
"#;

fn cases(table: &str) -> impl Iterator<Item = (&str, String, String)> {
    let unescape = |text: &str| {
        text.replace(r"\\n", "\u{1}")
            .replace(r"\n", "\n")
            .replace('\u{1}', r"\n")
            .replace(r"\u{202E}", "\u{202E}")
            .replace(r"\u{85}", "\u{85}")
            .replace(r"\u{0}", "\0")
    };
    table
        .lines()
        .filter(|line| !line.is_empty())
        .map(move |line| {
            let (label, edit) = line.split_once(' ').expect("label");
            let (find, replacement) = edit.split_once(" =>").expect("edit");
            let replacement = replacement.strip_prefix(' ').unwrap_or(replacement);
            (label, unescape(find), unescape(replacement))
        })
}

fn edited(base: &str, find: &str, replacement: &str) -> String {
    assert!(base.contains(find), "{find:?} is not in the fixture");
    base.replacen(find, replacement, 1)
}

fn policy() -> WorkflowHostRepoPolicy {
    WorkflowHostRepoPolicy {
        allow_tier2: vec![PATH.to_owned()],
        ..Default::default()
    }
}

fn diff<'a>(base: &'a str, head: &'a str) -> WorkflowFileDiff<'a> {
    WorkflowFileDiff {
        path: PATH,
        base: WorkflowBlob::Bytes(base.as_bytes()),
        head: WorkflowBlob::Bytes(head.as_bytes()),
    }
}
fn commit(
    file: WorkflowFileDiff<'_>,
    policy: &WorkflowHostRepoPolicy,
    tier: WorkflowTier,
    pr_only: bool,
) -> String {
    let grant = WorkflowFileGrant {
        path: PATH.to_owned(),
        tier,
    };
    let outcome = match classify_workflow_commit(&WorkflowCommitInput {
        files: &[file],
        grants: &[grant],
        policy,
        pr_only,
        default_branch: "main",
    }) {
        WorkflowCommitVerdict::Accepted { tier } => format!("{tier:?}"),
        WorkflowCommitVerdict::Refused { reason } => format!("{:?}", reason.error),
    };
    outcome.split('(').next().unwrap_or_default().to_owned()
}

fn tier2(base: &str, head: &str) -> String {
    commit(diff(base, head), &policy(), WorkflowTier::Tier2PrOnly, true)
}

fn tier1_policy() -> WorkflowHostRepoPolicy {
    WorkflowHostRepoPolicy {
        allow_tier1: vec![PATH.to_owned()],
        allowed_hosted_runners: vec!["ubuntu-24.04".to_owned()],
        ..Default::default()
    }
}

fn tier1(base: &str, head: &str) -> String {
    let tier = WorkflowTier::Tier1SafeCi;
    commit(diff(base, head), &tier1_policy(), tier, false)
}

#[test]
fn shell_syntax_and_line_endings_are_accepted() {
    assert_eq!(tier2(CI, CI), "Tier2PrOnly");
    assert_eq!(tier2(CI, &CI.replace('\n', "\r\n")), "Tier2PrOnly");
}

#[test]
fn manual_triggers_are_accepted_without_a_mapping() {
    let triggers = "on:\n  push:\n    branches: [main]\n  workflow_dispatch:";
    for bare in ["on: workflow_dispatch", "on: [workflow_dispatch]"] {
        let head = edited(CI, triggers, bare);
        assert_eq!(tier2(CI, &head), "Tier2PrOnly", "{bare}");
    }
}

#[test]
fn private_use_characters_neither_fail_nor_hide_node_indirection() {
    for (expected, name) in [
        ("Tier2PrOnly", "'\u{E000} & \u{E001} * \u{E002} ! <<'"),
        ("Tier2PrOnly", r#""\uE000 & \uE001 * \uE002 ! \x26""#),
        ("NodeIndirection", "&a '\u{E000} &'"),
        ("NodeIndirection", "&a '\u{E000}a'\nrun-name: *a"),
        ("NodeIndirection", "!tag '\u{E002}tag'"),
        ("NodeIndirection", "'\u{E000}'\nenv: {<<: {A: '&'}}"),
    ] {
        let head = edited(CI, "name: CI", &format!("name: {name}"));
        assert_eq!(tier2(CI, &head), expected, "{name:?}");
    }
}

#[test]
fn unsafe_syntax_and_triggers_are_refused() {
    let mismatches: Vec<_> = cases(REFUSED)
        .map(|(expected, find, new)| (expected, tier2(CI, &edited(CI, &find, &new)), new))
        .filter(|(expected, actual, _)| expected != actual)
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    let padded = format!("{CI}#{}", "x".repeat(MAX_WORKFLOW_BYTES));
    assert_eq!(tier2(CI, &padded), "TooLarge");
}

#[test]
fn pull_request_target_must_be_unchanged_and_check_out_the_base() {
    let checkout = |input: &str| edited(TARGET, "persist-credentials: false", input);
    for (expected, head) in [
        ("Tier2PrOnly", edited(TARGET, "echo ok", "echo done")),
        ("Tier2PrOnly", checkout("ref: ${{ github.base_ref }}")),
        ("ForbiddenTrigger", edited(TARGET, "[opened]", "[closed]")),
        (
            "UnsafeCheckout",
            checkout("ref: ${{ github.event.pull_request.head.sha }}"),
        ),
        ("UnsafeCheckout", checkout("Ref: ${{ github.head_ref }}")),
        ("UnsafeCheckout", checkout("ref: refs/pull/1/merge")),
    ] {
        assert_eq!(tier2(TARGET, &head), expected, "{head}");
    }
}

#[test]
fn grants_and_host_policy_bound_each_tier() {
    use WorkflowTier::{Tier1SafeCi as T1, Tier2PrOnly as T2};
    let same = diff(CI, CI);
    let absent = WorkflowBlob::Absent;
    let added = WorkflowFileDiff {
        base: absent,
        ..same
    };
    let deleted = WorkflowFileDiff {
        head: absent,
        ..same
    };
    let path = ".github/workflows/CI.yml";
    let other = WorkflowFileDiff { path, ..same };
    let ok = policy();
    let empty = WorkflowHostRepoPolicy::default();
    let mut denied = policy();
    denied.deny.push(PATH.to_owned());
    let mut tier1_denied = tier1_policy();
    tier1_denied.deny.push(PATH.to_owned());
    for (expected, file, policy, tier, pr_only) in [
        ("NotAllowedByHost", same, &ok, T1, true),
        ("Tier2PrOnly", same, &tier1_policy(), T2, true),
        ("NotAllowedByHost", same, &tier1_denied, T1, false),
        ("AddedDeletedOrRenamed", added, &tier1_policy(), T1, false),
        ("AddedDeletedOrRenamed", deleted, &tier1_policy(), T1, false),
        ("Tier2NeedsPrOnly", same, &ok, T2, false),
        ("NotAllowedByHost", same, &denied, T2, true),
        ("NotAllowedByHost", same, &empty, T2, true),
        ("AddedDeletedOrRenamed", added, &ok, T2, true),
        ("AddedDeletedOrRenamed", deleted, &ok, T2, true),
        ("NotGranted", other, &ok, T2, true),
    ] {
        assert_eq!(commit(file, policy, tier, pr_only), expected);
    }
}

#[test]
fn workflow_paths_match_in_any_spelling() {
    for (path, expected) in [
        (PATH, true),
        (".github", true),
        ("./.GitHub//Workflows/ci.yml", true),
        ("docs/../.github/workflows/ci.yml", true),
        (".github/foreman.yml", false),
        (".github/workflows-old/ci.yml", false),
        ("docs/.github/workflows/ci.yml", false),
    ] {
        assert_eq!(is_workflow_path(path), expected, "{path}");
    }
}

#[test]
fn historical_and_unprivileged_edits_are_tier1() {
    for (base, table) in [
        (TIER1_CI, HISTORICAL_CI),
        (TRACKER, HISTORICAL_TRACKER),
        (TIER1_CI, TIER1_ACCEPTED),
    ] {
        for (label, find, new) in cases(table) {
            assert_eq!(
                tier1(base, &edited(base, &find, &new)),
                "Tier1SafeCi",
                "{label}"
            );
        }
    }
}

#[test]
fn privileged_or_unverifiable_edits_are_not_tier1() {
    let refused = cases(TIER1_REFUSED).map(|case| (TIER1_CI.to_owned(), case));
    let unchanged = cases(TIER1_REFUSED_UNCHANGED)
        .map(|(label, find, new)| (edited(TIER1_CI, &find, &new), (label, find, new)));
    let mismatches: Vec<_> = refused
        .chain(unchanged)
        .map(|(base, (expected, find, new))| {
            let head = edited(TIER1_CI, &find, &new);
            (expected, tier1(&base, &head), new)
        })
        .filter(|(expected, actual, _)| expected != actual)
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[test]
fn quoted_words_are_not_context_references() {
    for (expected, condition) in [
        ("Tier1SafeCi", "github.ref_name != 'secrets'"),
        ("Tier1SafeCi", "${{ github.ref_name != 'secrets' }}"),
        ("Tier1SafeCi", "github.ref_name != 'it''s secrets.A'"),
        (
            "Tier1SafeCi",
            "${{ github.ref_name != 'it''s }} secrets.A' }}",
        ),
        ("LockedJobChanged", "github.ref_name != 'secrets"),
        ("LockedJobChanged", "${{ github.ref_name != 'secrets }}"),
        ("LockedJobChanged", "github.ref_name != ' secrets ' || 'b"),
        (
            "LockedJobChanged",
            "${{ github.ref_name != ' secrets ' || 'b }}",
        ),
        (
            "LockedJobChanged",
            "github.ref_name != 'a' && secrets.A != 'b'",
        ),
        ("LockedJobChanged", "it's ${{ secrets.A }} it's"),
        ("LockedJobChanged", "${{ 'it''s' != secrets['A'] }}"),
        ("LockedJobChanged", "contains(toJSON(SECRETS), 'a')"),
    ] {
        let condition = format!("if: {condition:?}");
        let base = edited(TIER1_CI, "needs: changes", &condition);
        let head = edited(&base, "node --test", "node --test x");
        assert_eq!(tier1(&base, &head), expected, "{condition}");
    }
    for word in ["matrix", "strategy", "needs"] {
        let runner = format!("${{{{ vars.X == '{word}' && 'a' || 'b' }}}}");
        let base = edited(
            TIER1_CI,
            "runs-on: ubuntu-24.04",
            &format!("runs-on: {runner}"),
        );
        let added = format!("  added:\n    runs-on: {runner}\n  rust:");
        let head = edited(&base, "  rust:", &added);
        assert_eq!(tier1(&base, &head), "Tier1SafeCi", "{word}");
    }
}

#[test]
fn workflow_wide_privileges_lock_every_job() {
    for (find, new) in [
        ("issues: read", "issues: write"),
        (
            "permissions:\n  contents: read\n  issues: read",
            "permissions: write-all",
        ),
        (
            "name: Tracker\n",
            "name: Tracker\nenv: {A: '${{ secrets.A }}'}\n",
        ),
    ] {
        let base = edited(TRACKER, find, new);
        assert_eq!(tier1(&base, &base), "Tier1SafeCi", "{new}");
        let head = edited(&base, "exit 2", "exit 3");
        assert_eq!(tier1(&base, &head), "LockedJobChanged", "{new}");
    }
    let env = edited(TRACKER, "name: Tracker\n", "name: Tracker\nenv: {A: b}\n");
    assert_eq!(tier1(TRACKER, &env), "Tier1SafeCi");
}

#[test]
fn jobs_without_restrictive_permissions_cannot_be_added() {
    let base = edited(
        TRACKER,
        "permissions:\n  contents: read\n  issues: read\n",
        "",
    );
    for (expected, permissions) in [
        ("PermissionsWidened", ""),
        ("Tier1SafeCi", "    permissions: {}\n"),
    ] {
        let job = format!("jobs:\n  added:\n    runs-on: ubuntu-24.04\n{permissions}");
        assert_eq!(tier1(&base, &edited(&base, "jobs:\n", &job)), expected);
    }
}

#[test]
fn reusable_workflow_calls_must_keep_their_inputs() {
    let call = "routed-parity:
    uses: o/r/.github/workflows/x.yml@main
    with: {runner: a}
  old:";
    let base = edited(TIER1_CI, "routed-parity:", call);
    for (expected, find, new) in [
        ("Tier1SafeCi", "node --test", "node --test x"),
        ("RunnerNotAllowed", "x.yml@main", "y.yml@main"),
        ("RunnerNotAllowed", "{runner: a}", "{runner: b}"),
    ] {
        assert_eq!(tier1(&base, &edited(&base, find, new)), expected, "{new}");
    }
}

#[test]
fn a_pr_lands_unattended_only_when_every_workflow_change_is_tier1() {
    let safe = edited(TIER1_CI, "node --test", "node --test x");
    let locked = edited(TIER1_CI, "sync-ci", "other");
    let safe = diff(TIER1_CI, &safe);
    let side = |base, head| WorkflowFileDiff { base, head, ..safe };
    let (absent, unread) = (WorkflowBlob::Absent, WorkflowBlob::Unreadable);
    let added = side(absent, safe.head);
    let deleted = side(safe.base, absent);
    let other = ".github/workflows/other.yml";
    let moved = WorkflowFileDiff {
        path: other,
        ..added
    };
    let unread_other = WorkflowFileDiff {
        path: other,
        ..side(safe.base, unread)
    };
    let code = "src/lib.rs";
    let respelled = ".GitHub/Workflows/ci.yml";
    for (expected, complete, paths, diffs) in [
        ("NoWorkflowChanges", true, vec![code], vec![]),
        ("Tier1Eligible", true, vec![code, PATH], vec![safe]),
        (
            "FounderHold",
            true,
            vec![PATH],
            vec![diff(TIER1_CI, &locked)],
        ),
        ("FounderHold", true, vec![PATH], vec![added]),
        ("FounderHold", true, vec![PATH], vec![deleted]),
        ("FounderHold", true, vec![PATH, other], vec![deleted, moved]),
        ("Unknown", false, vec![code], vec![]),
        ("Unknown", false, vec![PATH], vec![safe]),
        ("Unknown", true, vec![PATH], vec![]),
        ("Unknown", true, vec![PATH, other], vec![safe]),
        ("Unknown", true, vec![respelled], vec![]),
        ("Unknown", true, vec![PATH], vec![safe, safe]),
        ("Unknown", true, vec![PATH], vec![side(safe.base, unread)]),
        ("Unknown", true, vec![PATH], vec![side(unread, absent)]),
        (
            "Unknown",
            true,
            vec![PATH, other],
            vec![deleted, unread_other],
        ),
    ] {
        let verdict = classify_workflow_pr(&WorkflowPrInput {
            pr_files_complete: complete,
            changed_paths: &paths,
            workflow_diffs: &diffs,
            policy: &tier1_policy(),
            default_branch: "main",
        });
        let name = match verdict {
            WorkflowPrLandingVerdict::NoWorkflowChanges => "NoWorkflowChanges",
            WorkflowPrLandingVerdict::Tier1Eligible => "Tier1Eligible",
            WorkflowPrLandingVerdict::FounderHold { .. } => "FounderHold",
            WorkflowPrLandingVerdict::Unknown { .. } => "Unknown",
        };
        assert_eq!(name, expected, "{paths:?}");
    }
}

#[test]
fn repository_ci_and_tracker_workflows_classify_as_tier1_for_unprivileged_edits() {
    let real_ci = include_str!("../../../../.github/workflows/ci.yml");
    let real_tracker = include_str!("../../../../.github/workflows/tracker.yml");
    let tracker_path = ".github/workflows/tracker.yml";
    let real_policy = WorkflowHostRepoPolicy {
        allow_tier1: vec![PATH.to_owned(), tracker_path.to_owned()],
        allow_tier2: vec![],
        deny: vec![
            ".github/workflows/release.yml".to_owned(),
            ".github/workflows/release-binaries.yml".to_owned(),
            ".github/workflows/pr-title.yml".to_owned(),
            ".github/workflows/pr-body.yml".to_owned(),
        ],
        allowed_hosted_runners: vec![
            "ubuntu-24.04".to_owned(),
            "ubuntu-latest".to_owned(),
            "macos-15".to_owned(),
        ],
    };
    let grants = vec![
        WorkflowFileGrant {
            path: PATH.to_owned(),
            tier: WorkflowTier::Tier1SafeCi,
        },
        WorkflowFileGrant {
            path: tracker_path.to_owned(),
            tier: WorkflowTier::Tier1SafeCi,
        },
    ];
    let check_case = |path: &str, base: &str, head: &str| {
        let diff = WorkflowFileDiff {
            path,
            base: WorkflowBlob::Bytes(base.as_bytes()),
            head: WorkflowBlob::Bytes(head.as_bytes()),
        };
        let commit_verdict = classify_workflow_commit(&WorkflowCommitInput {
            files: &[diff],
            grants: &grants,
            policy: &real_policy,
            pr_only: false,
            default_branch: "main",
        });
        let pr_verdict = classify_workflow_pr(&WorkflowPrInput {
            pr_files_complete: true,
            changed_paths: &[path],
            workflow_diffs: &[diff],
            policy: &real_policy,
            default_branch: "main",
        });
        (commit_verdict, pr_verdict)
    };

    let mutate = |base: &str, find: &str, replacement: &str| {
        let updated = edited(base, find, replacement);
        assert_ne!(
            updated, base,
            "expected fixture needle {find:?} to exist in real workflow"
        );
        updated
    };

    let safe_ci = mutate(real_ci, "run: pnpm test:repo", "run: pnpm test:repo --bail");
    assert_eq!(
        check_case(PATH, real_ci, &safe_ci),
        (
            WorkflowCommitVerdict::Accepted {
                tier: WorkflowTier::Tier1SafeCi,
            },
            WorkflowPrLandingVerdict::Tier1Eligible,
        ),
        "benign edit to unprivileged job in real ci.yml must pass Tier 1"
    );

    let locked_ci = mutate(
        real_ci,
        "node scripts/mirror-ci.ts sync-ci",
        "node scripts/mirror-ci.ts sync-ci --verbose",
    );
    let (locked_commit, locked_pr) = check_case(PATH, real_ci, &locked_ci);
    assert!(
        matches!(locked_commit, WorkflowCommitVerdict::Refused { .. }),
        "editing locked mirror-ci job must be refused, got {locked_commit:?}"
    );
    assert!(
        matches!(locked_pr, WorkflowPrLandingVerdict::FounderHold { .. }),
        "editing locked mirror-ci job must hold PR, got {locked_pr:?}"
    );

    let top_level_ci = mutate(real_ci, "name: CI\n", "name: CI\nenv:\n  FOO: bar\n");
    let (top_commit, top_pr) = check_case(PATH, real_ci, &top_level_ci);
    assert!(
        matches!(top_commit, WorkflowCommitVerdict::Refused { .. }),
        "adding top-level env beside locked mirror-ci must be refused, got {top_commit:?}"
    );
    assert!(
        matches!(top_pr, WorkflowPrLandingVerdict::FounderHold { .. }),
        "adding top-level env beside locked mirror-ci must hold PR, got {top_pr:?}"
    );

    let safe_tracker = mutate(real_tracker, "timeout-minutes: 10", "timeout-minutes: 15");
    assert_eq!(
        check_case(tracker_path, real_tracker, &safe_tracker),
        (
            WorkflowCommitVerdict::Accepted {
                tier: WorkflowTier::Tier1SafeCi,
            },
            WorkflowPrLandingVerdict::Tier1Eligible,
        ),
        "benign edit to lint job in real tracker.yml must pass Tier 1"
    );

    let widened_tracker = mutate(real_tracker, "contents: read", "contents: write");
    let (widened_commit, widened_pr) = check_case(tracker_path, real_tracker, &widened_tracker);
    assert!(
        matches!(widened_commit, WorkflowCommitVerdict::Refused { .. }),
        "widening permissions in real tracker.yml must be refused, got {widened_commit:?}"
    );
    assert!(
        matches!(widened_pr, WorkflowPrLandingVerdict::FounderHold { .. }),
        "widening permissions in real tracker.yml must hold PR, got {widened_pr:?}"
    );
}
