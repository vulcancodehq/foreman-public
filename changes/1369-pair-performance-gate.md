# feat(pair): gate performance arming on trusted Foreman decisions

## What changed

Pair merge planning checks current Foreman performance decisions before arming, including closing-issue plans, block digests, workload declaration identity and the 15 minute validity window. Foreman supplies the trusted App id only through workload-enabled launchers; doctor detects an outdated installed Pair.

## Why

Performance PRs previously armed without measurements. Removed closing links and stale successful checks must not silently bypass obligations.

## Decisions

Keep ordinary PRs unchanged. Already armed PRs are not rechecked. The performance check is not ruleset-required. Pair trusts private grant and parameter inputs only within the decision window.

Foreign closing issues still participate in approval, red evidence and visual gates; only performance classification filters by repository. Decision completion matches GitHub's second precision, while freshness retains milliseconds.
