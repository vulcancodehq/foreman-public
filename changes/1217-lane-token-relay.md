# fix(lanes): isolate lane tokens behind a credential relay

## What changed

Add a separate-account relay for allowlisted gh operations and fetch-only Git transport. Broker relay rollout denies lane-user token requests. Doctor checks the relay boundary, and launch, resume, notify, capacity and planning exclude provider routes until a later guard-lifting change.

## Why

A lane model could request and print its broker token, sending the value to its provider. Token custody now belongs to a deterministic relay account after founder rollout.

## Decisions

Preserve legacy broker callers until relay_user is configured and report incomplete rollout as missing. The provider-route guard is unconditional. Refuse gh jq environment reads as well as debug flags and file inputs. Real account setup and private-repository fetch/doctor checks remain founder rollout steps.
