# feat(lanes): record structured attempt stop causes

## What changed

Contract §7 accepts an optional closed-set cause. Outcome resolution validates lane reports, ledger and exit history retain the cause, and lanes and occupancy reports count recorded causes by attempt. Host failure recording supplies the derived host_failure cause.

## Why

Supervision and failure reviews can count why attempts stopped without interpreting free-text notes. Existing results and local records remain readable.
