# refactor(doctor): share one installation facts layer across doctor, upgrade and init

## What changed

Doctor, upgrade, install-distribution and the install hook now read lane accounts, registered distributions, Pair digests, skill links and the lane environment from one facts module. Doctor reads everything first, then judges a table of check rows, each with its own readiness flag. Upgrade runs one list of steps for dry and live runs, and calls install-distribution in process. Init parses the configuration once.

## Why

Each command had its own copy of the same probes. The copies drifted in small ways, and every change to an installation probe had to be made several times.

## Decisions

- Digest comparison has two modes: lane Pair checks compare the release-listed subset; the reviewer copy must match exactly.
- The lane environment has one constructor. Each caller keeps its current PATH and login variables.
- A failed install-distribution run inside upgrade becomes a failed `pair-hosts` step instead of an unreadable report.
- An upgrade dry run reports discovery and watch-service read errors as failed steps instead of aborting.
