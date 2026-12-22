# fix(release): publish releases atomically with native binaries and validate assets in upgrade

## What changed

Main CI now builds native binaries while the GitHub release stays in draft. It marks the release as latest only after all 11 assets are uploaded and nonempty and the distribution archive matches its checksum. Each draft retry regenerates and uploads all three distribution files. `foreman upgrade` checks the four required files before downloading and again before verifying checksums.

## Why

GitHub could advertise a release while its native binaries were still building. A partial download appeared successful and left users with a missing checksum error.

## Decisions

The existing `check` job still gates main health. Native builds use hosted runners with read access. Only the native publication job receives write access through the workflow token. If two drafts need binaries, CI selects the newer one. Operators can run Release Native Binaries manually for the older tag.
