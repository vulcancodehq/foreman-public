# feat(visual-qa): report unchanged merge-base findings as pre-existing

## What changed

Failed UI assessments replay their declared scenario at the PR merge-base. Verified finding regions that exactly match the same named, same-sized base screenshot remain visible as pre-existing warnings without failing Visual QA. New differences still fail.

Unavailable baseline evidence retains the original head result and records a bounded reason. Cleanup, interruption, lease and budget stops preserve their existing behavior; older stored reports and ledger rows still load.

## Why

A narrow UI fix should not inherit failures for unchanged design debt already visible at its merge-base.

## Decisions

Compare decoded pixels in code before computing verdicts. Base evidence shares the existing request caps and only includes full-viewport screenshots. Revalidate every stored exemption against retained provenance and pixels.
