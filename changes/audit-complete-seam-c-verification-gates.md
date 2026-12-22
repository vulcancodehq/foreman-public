# fix(verification): carry typed gates through PR check events

## What changed

Foremand includes head-specific gate states in check events. Pair uses those states and stable gate IDs to evaluate failures and decide when checks have passed. PR attention and Visual QA use the shared gate model.

## Why

The watch stream dropped the gate evidence Foremand computed, so Pair received only check names and the event type.

## Decisions

Events from older daemons still work when they omit gate evidence. A failed optional check travels with the required gate statuses on the failure event.
