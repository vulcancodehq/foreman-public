# fix(lint): exempt ordered human verification leaves from effect wording

## What changed

An ordered human verification leaf no longer needs another verifier merely because its own wording describes production effects. Its native local blocker must be another open sibling effect leaf of the same Epic.

## Why

Verification leaves describe the production outcomes they check, so the wording scan reported false positives on filed batches.

## Decisions

Use the wording-based effect set before applying exemptions, including for verification chains. Unordered human change leaves still need later human verification. Warning severity, contract version, output shape and the filing finish gate stay unchanged.
