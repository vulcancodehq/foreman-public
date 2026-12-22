# feat(journal): save scheduled activity reports and flag lessons reviews

## What changed

Added `foreman activity-report --due`, founder-local scheduling and threshold configuration, private versioned reports, and bounded retention. Reports flag repeated causes and excessive cumulative attempts per merged lane, with lane identifiers and existing evidence paths. Documented a macOS user agent and stdout/stderr logs.

## Why

Repeated failures and retry costs should be visible in a scheduled local report without requiring the founder to request the summary each day. Lessons judgment remains a founder-started workflow; reporting makes no GitHub calls and starts no model.
