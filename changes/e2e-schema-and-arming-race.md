# fix(contract): define v2 authority/status schema fields and fix loopback arming race

## What changed

- `v2-status` declares the optional fields that a restricted host already reports: `disable_auto_merge`, `relay_policy_error`, `disable_visual_qa` and `visual_qa_required_by`.
- The new `v2-authority-show` definition describes `foreman authority show --json`, and the macOS E2E schema guard checks that command. `bootstrap-startup` shares its role and grant shapes, and still refuses `repo` in `authority`.
- The loopback GitHub changes an existing pull request and emits the matching event in one synchronous step.
- The telemetry check of the macOS E2E suite knows the `closure_review` and `closure_followup` records, and orders them by `created_at_ms`.

## Why

A host with `disable_auto_merge` or `disable_visual_qa` set returned a `status` that its own schema refused, and `authority show` had no v2 schema.

The loopback GitHub ran `git merge-tree` between setting `autoMerge` and emitting `auto_merge_enabled`. A poll could see the armed pull request before its event, so the check that foremand armed once after the genuine review failed intermittently.

`foreman telemetry export` gained the closure records in #2305, and the suite would have refused an export that holds one.

## Decisions

- A new pull request stays visible before its `opened` event, because the loopback steps already wait for the request that opens it.
- The schema additions are optional fields and a new definition, so they stay in output format 2.
