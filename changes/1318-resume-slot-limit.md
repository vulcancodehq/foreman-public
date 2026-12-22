# fix(lanes): enforce slot and running limits on resume

## What changed

Resume checks occupied slots and the optional running limit before admission and again under the ledger lock. Capacity refusals preserve exit evidence and attempt credit; existing slot holders are counted once.

## Why

An exited lane could resume after another issue took its slot, exceeding the configured machine load limit.

## Decisions

Share plan's occupied issue calculation, including yielded-issue exclusions. Keep route capacity and conflict checks outside this change.
