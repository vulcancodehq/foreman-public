# feat(pair): add bounded failure-path self-probe support and enforcer

## What changed

- A PR may record up to three `Self-probe: <invariant> -> <test and interruption point> -> <observed result>` lines in `## Checks`.
- `merge-plan`, `rearm` and the unattended handoff refuse a PR whose `Self-probe:` lines are malformed or number more than three.
- Reviewer prompts carry valid entries in their own data block, even when a long PR description is shortened, and say that they are the author's own reports, to verify critically. Each part of an entry is cut to 512 bytes, with a mark.
- The Pair implement skill describes when to record a probe.

## Why

A high-risk change benefits from one concrete check of its failure path. A self-selected passing test can still encode the author's wrong assumption, so probes complement the independent review and do not replace it.

## Decisions

- Probes are optional. A PR without them behaves as before.
- Each line has exactly three non-empty parts. An extra `->` is refused because the split would be ambiguous.
- The lines follow the visibility rules of `Evidence result:`: fenced lines and closed comments that start a line are ignored.
