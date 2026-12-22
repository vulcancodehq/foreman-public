# fix(pair): preserve external auto-merge disarms

## What changed

Pair merge planning refuses to re-arm after another actor disables auto-merge or GitHub reports a reason other than a manual disable. Foreman routes CLEAN externally disarmed PRs to Founder notification instead of a Re-arm notice. Late-conflict recovery notices tell the lane to rebase, push and leave its PR disarmed for the existing Founder notification route.

## Why

An approved lane must respect a deliberate external disarm. Missing actor or enable evidence also refuses re-arming, while the lane's own manual disarm retains normal behavior.

## Decisions

Compare the latest disable with the latest enable across merge, squash and rebase. Keep the decision in existing plan reasons and optional reconciliation evidence, without changing persisted watch data or the rearm command. A coordinator disarm remains external, with no re-arm exception.
