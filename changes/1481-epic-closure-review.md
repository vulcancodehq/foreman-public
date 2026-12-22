# feat(issue-write): require resolved Epic closure reviews

## What changed

Completed-Epic closure requires a recorded review with resolved product findings and production outcomes. Foreman self-improvement observations do not block closure. The coordinator playbook reviews filed intent, leaf interactions, lane findings and production evidence before closing an epic.

## Why

Closed leaves alone do not establish that the merged epic delivers its filed intent or that lane limitations have been tracked.

## Decisions

The gate uses the existing issue body and sub-issue read and preserves refusal, JSON and verification-completion semantics. The coordinator runs the private cross-repository replay after merge, as agreed on #1481.
