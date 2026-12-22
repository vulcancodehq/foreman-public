# feat(contract): read trusted visual QA policy and evidence

## What changed

Accept optional visual QA mappings, capture declarations, binary reference digests and recipe checks at the pinned default-branch SHA, and report six visual lint warnings. Opted-in snapshots also retain PR head SHAs. Existing snapshots and repositories without the policy keep their behavior.

## Why

Later classification and refinement need trusted visual inputs that a PR branch cannot replace. Evidence reads remain read-only and start no process.
