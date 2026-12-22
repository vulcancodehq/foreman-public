# feat(coordinator): notify running lanes about changed assumptions

## What changed

The coordinator bundles regression, ruling and merged-dependency notices once per lane per wake. Late semantic conflicts stop the later lane until its blocker merges; founder requests pause or continue lanes. Every stop and notify uses a dry run first, and stopped lanes retain their holds.

## Why

Running lanes can adapt to changed assumptions before review or merge, without spending a recovery attempt or cancelling a pause.
