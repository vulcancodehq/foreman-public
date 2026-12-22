# fix(visual-qa): persist viewport baselines and stop retrying refusals

## What changed

Visual QA validates baseline keys before capture and can persist and reuse baselines for viewport keys such as `1440x900@1`. Foreman ends retries for a refused assessment until the PR head, base or Visual QA policy changes.

## Why

The baseline cache rejected Foreman's viewport keys after capturing both revisions. Retrying the same refused request repeated the captures and left the Visual QA gate blocked.

## Decisions

Baseline keys use separate directory levels. Existing cache entries at the old paths are recaptured on demand. A vision finding outside the captured image remains retryable.
