use foreman_contract::workflow_gate::{
    MAX_WORKFLOW_BYTES, WorkflowBlob, WorkflowCommitInput, WorkflowCommitVerdict, WorkflowFileDiff,
    WorkflowHostRepoPolicy, classify_workflow_commit, is_workflow_path,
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
            let (find, replacement) = edit.split_once(" => ").expect("edit");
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
fn grants_and_host_policy_bound_tier2() {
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
    for (expected, file, policy, tier, pr_only) in [
        ("Tier1Unsupported", same, &ok, T1, true),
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
