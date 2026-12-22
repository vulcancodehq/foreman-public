# fix(watch): preserve release recovery after a fresh open-incident baseline

## What changed

Fresh watch baselines leave older release passes unremembered while a release incident is open. Head recovery and deferred recovery emit once for configured and detected releases; later passes stay deduplicated.

## Why

Remembering a stale success at startup suppressed the later recovery event even though status showed the incident clearing.

## Decisions

Keep the persisted watch-state shape and existing saved baselines. Older remembered passes retain their suppression; `foreman watch --fresh` opts into the new baseline rule. Closed incidents at startup still remember every pass.
