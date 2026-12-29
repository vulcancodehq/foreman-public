# fix(qa): require deterministic evidence for non-blocking Visual QA routes

## What changed

Visual QA no longer copies the six non-blocking routing claims from the Vision response. A finding is pre-existing only when its region matches the merge-base pixels. Empty or out-of-bounds regions and unknown evidence make the assessment inconclusive. Claims that a finding is superseded, undeclared, tolerated or missed earlier keep it blocking. Each recorded run carries `deterministic_routing_version`.

## Why

One wrong boolean from the model could turn a real UI regression into a passing verdict.

## Decisions

The pipeline has no input that can prove the superseded, undeclared, tolerated or missed-earlier claims, so they fail closed until that evidence is available. A merge-base PNG that does not decode counts as missing and does not abort the assessment.
