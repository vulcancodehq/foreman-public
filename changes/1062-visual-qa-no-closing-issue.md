# fix(visual): hold Visual QA when a UI PR has no closing issue

## What changed

A pull request that changes a `visual_qa.ui_paths` area or `shared_paths` entry now gains an unclassified obligation when none of its readable closing issues declares a `Visual scenario:` whose recipe joins that area or entry. The obligation carries the area's or entry's first recipe and the reason `no_closing_issue` when the PR has no closing issue, or `no_declared_scenario` when its closing issues are unreadable or declare nothing for the area. Attestation therefore stays `unknown` and the required `Visual QA` check cannot pass on default recipes alone. Adding the closing keyword or the declared scenarios and pushing reclassifies the next run.

## Why

Two probe PRs opened without a closing keyword and Visual QA passed each on the unrelated default `ui_paths` scenario, so the screens they changed were never captured. A gate that passes without seeing the changed area gives false assurance.

## Decisions

The obligation comes from the PR's changed files, and the existing `reasons` field names the missing link without a new serialized field or gate code. The refine caller ignores the new declaration obligation because its own per-scenario gaps already report the missing declaration.
