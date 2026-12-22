# fix(pair): retain and publish unverified QA discrepancies

## What changed

Rejected reviewer discrepancies retain their text and citations with the first failed validation check. The HTML report and PR review show them as unverified findings. They cannot pass a round, cause a failed verdict, or enter repair markers.

## Why

Validation previously dropped rejected findings and left only a generic limitation, hiding reported visual differences from people reading the review.

## Decisions

The optional `unverified_discrepancies` result field preserves older results. Validation order and evidence ids stay unchanged. Update every Pair copy that validates or publishes results together (host, lane, reviewer and QA libexec): an older bundled schema rejects the new field.
