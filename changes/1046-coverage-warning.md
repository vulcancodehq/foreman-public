# feat(pair): pass coverage-only screens with warnings

## What changed

Visual QA approves screens whose rounds passed or are explicitly coverage-only. Uncovered acceptance detail ids and criteria appear as warnings in the review and successful required check. Findings, blocked rounds, other inconclusive results and legacy results keep blocking.

## Why

Implement the founder's D2 ruling after declaration-time coverage checks landed, so UI PRs no longer inherit holds for declaration coverage gaps.
