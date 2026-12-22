# fix(release): detect runtime lifecycle script changes

## What changed

Release comparisons count changes to `preinstall`, `install` and `postinstall`, alongside `build` and `prepack`. Synthetic tests cover each install script and full reverts.

## Why

A change confined to an install script changes the published package behavior and must trigger a release.
