# feat(visual): lead QA failure reports with findings

## What changed

Visual QA reasons lead with differing-screen and severity counts. Check summaries list findings before unchecked states and changed files. For design states owned by a PR's closing issues, a merge-base wait expiry says the base cannot reach the designed state. Coordinator event guidance reads QA review findings before classifying a failure as tool-attributable.

## Why

Baseline context obscured real visual findings and made a findings failure look like a tool failure.

## Decisions

Keep serialized formats, verdicts, pre-existing classification and override eligibility unchanged. The founder updates the trusted QA Pair copy after release to adopt the findings text.
