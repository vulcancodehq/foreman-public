# feat(release): publish candidate prereleases and dispatch verification

## What changed

Native publication makes each verified build available as a candidate prerelease. Main CI dispatches `verify-candidate` to `foreman-sandbox`, which runs the Tier 3 suites selected by triage and promotes the candidate to `latest` after verification passes.

## Why

Default upgrades should pick up a release only after the required Tier 3 checks pass.

## Decisions

Native publication uses the workflow's built-in token. The dispatch job mints a separate installation token scoped to `foreman-sandbox`.
