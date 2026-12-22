# fix(pair): accept Visual QA reproduction for visual-only Bugs

## What changed

Refine accepts the Visual QA reproduction bug marker only for Bugs with declared scenarios and UI-only mapped touches. Pair waives red commits for those plans with a current UI attestation and a required Visual QA gate. Non-exempt closing issues retain red-first evidence.

## Why

Visual-only fixes can use their scenario reproduction without adding presentation tests that repository specifications forbid.

## Decisions

Pass trusted visual policy through refineApply’s existing draftGaps context, as authorized by D1. Reuse Pair’s QA evaluator to validate classification without adding a public interface or parsing Foreman policy in Pair.
