# feat(distribution): execute Pair host upgrades with rollback

## What changed

`install-distribution --apply --execute` runs host install plans, rolls back failed hosts, reuses verified releases and reports final registrations for founder and lane users. It refuses active local work across repositories unless forced. Status reports Pair distribution drift with doctor's shared fix.

## Why

Updating the CLI leaves Pair on the previous distribution. Executing the verified plans removes the repeated manual upgrade step and startup status exposes mismatches.
