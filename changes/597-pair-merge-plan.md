# feat(pair): centralize merge policy and refresh resume briefs

## What changed

Pair loads its review loop on entering review, with stable section links for landing. The read-only `merge-plan` command determines auto-merge actions, required checks and CI wait budgets. Hand-back questions use identified decision headings and the repository's decision gate. Resumed Foreman lanes receive the complete current launch brief before the correction and attempt instructions.

## Why

Long always-loaded instructions and duplicated merge policy drift across review rounds and resumed sessions. Reusing the launch composer keeps standing instructions and coordination boundaries available throughout the lane's lifetime.

## Decisions

Merge planning reads GitHub and local review state without writing either. Active rulesets and classic protection define merge blockers; approval applies only to its reviewed head and target. Without a required bot review gate, absent CI consumes the CLI-owned wait budget before arming.
