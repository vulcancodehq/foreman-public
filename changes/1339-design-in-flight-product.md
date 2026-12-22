# feat(design): add certified coverage to in-flight products

## What changed

Authorized design filing and adoption accept products with running lanes or open PRs and reuse their recorded design directory. Open trusted design blockers refuse rearm and hold the required Visual QA check. Merged design scenarios keep the gate held until refresh declares them on the product issue. Watch re-evaluates the same head when blockers or declarations change.

## Why

A product already in implementation must wait for newly requested design certification and be checked against all its declared scenarios before merging.

## Decisions

Design holds stay on the attestation path and suppress acceptance delegation. The QA runner publishes the held check, and refresh changes only scenario declarations with a pre-write drift check. The coordinator delivers the merged-design notice after declaring scenarios. Products without design inputs retain their gate fingerprints.
