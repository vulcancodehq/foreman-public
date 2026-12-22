# fix(distribution): report progress while switching hosts

## What changed

`install-distribution --apply --execute` reports download, verification, host switches, lane host checks and rollback to stderr as each phase starts, including with `--json`. Host phases distinguish the founder from the configured lane user. The final stdout report and exit statuses are unchanged.

## Why

Long distribution upgrades appeared hung because the command printed its report only after all host work finished.
