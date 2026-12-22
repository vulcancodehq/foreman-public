# fix(pair): tolerate delayed ref reads after API publication

## What changed

The Pair push helper waits for the published head with up to five ref reads and
two-second pauses through its injected sleep. A persistent mismatch still fails
before moving local HEAD; ref-read errors still stop immediately.

## Why

GitHub can briefly return the previous branch tip after a successful ref update.
Waiting through that lag lets publication synchronize local HEAD and its upstream
with the App-signed commits and preserve the tested tree.
