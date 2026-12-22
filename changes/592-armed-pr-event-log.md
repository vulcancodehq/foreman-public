# feat(watch)!: persist event delivery and unify PR attention

## What changed

Watch records poll events in an append-only log before committing its baseline and advances a durable delivery cursor after each emit. Restarts replay pending events, migrate legacy alert and exit records, and recover torn or corrupt logs. Five PR event and status alert variants become `pr-attention` records with a reason, owner and shared fingerprint rule.

## Why

A failed delivery could permanently lose a poll event. Separate alert identities also made watch and status disagree about ownership and recovery.

## Decisions

Keep poll facts and main/release/merge memories in the baseline. The event log owns delivery and armed-PR deduplication; local action events keep direct delivery. The existing stdout-to-cursor crash window can repeat one event. Status keeps its string `alert` discriminator, with disarm thresholds implied by their presence.
