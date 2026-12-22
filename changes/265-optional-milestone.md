# feat(contract): make an issue's milestone optional

## What changed

Open issues may have no milestone. Within a priority, the planner orders them after issues in an open milestone. Issue creation accepts an omitted milestone and validates a named milestone as open.

## Why

Small unscheduled work no longer needs an unrelated release stage to pass lint.

## Decisions

Contract version 2 stays the same because this removes a lint failure for previously nonconforming issues. The planner's existing null-last comparison is unchanged.
