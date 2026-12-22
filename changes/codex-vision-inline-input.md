# fix(qad): inline input.json for Codex vision, pass baseline flag, and record verdict diagnostics

## What changed

Codex receives the complete assessment JSON on stdin and the screenshots in attachment order, with shell and image tools disabled. Both Vision harnesses receive the verdict rubric. Foreman skips base replay for accepted regression references and skips Vision when captures match them within tolerance.

## Why

Codex could see the images but could not read the acceptance details or allowed differences. An inconclusive result with zero findings left operators without the flags that explained the verdict.

## Decisions

Visual QA serializes the typed verdict facts as boolean flags and counts in the run's `diagnostics` field whenever Vision returns an assessment. Non-passing assessments log those same facts with the scenario and review IDs.
