# feat(planner): admit lanes editing different Markdown sections in parallel

## What changed

Markdown section anchors now select text for lane freshness comparisons. The contract, README and drafting prompt describe section declarations, and tests pin parallel admission for different anchors.

## Why

Lanes editing separate README sections can share a batch without whole-file freshness checks making their declarations stale.

## Decisions

Contract version 2 and admission logic remain unchanged. Anchors compare by name, including parent and child anchors; missing or duplicate headings are unlocatable. Markdown paths share the existing ten-file contents cap.
