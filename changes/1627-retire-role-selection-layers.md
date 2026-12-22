# feat(roles): retire legacy role selection layers

## What changed

Native lanes, primary reviews, and Visual QA assessments require role choices in `/etc/foreman/roles.json`. Pair config, sidecar status, Foreman doctor, and repository lint report the retired keys in the files they read.

## Why

Removing the roles file used to reactivate stale model and effort settings. Set the daemon roles with `foreman roles set` before upgrading.
