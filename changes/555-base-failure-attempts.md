# feat(lanes): resume base failures without spending automatic attempts

## What changed

Lanes record bounded base/head evidence and link a Bug before continuing past unrelated check failures. Coordinators can resume a base-failed attempt with `--base-failure <bug>`, exempting it once per Bug per replacement lineage. Dry runs, reservations and lane displays use the same charged budget.

## Why

Unrelated intermittent checks should stay tracked without consuming a lane's automatic attempts or requiring repeated founder rulings.
