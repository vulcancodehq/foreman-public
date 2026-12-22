# feat(workspace): import the canonical Pair runtime

## What changed

Add a self-contained Pair 0.29.2 workspace package with the canonical runtime, lifecycle skills, schemas, MIT license and synthetic tests. Root checks run both Foreman and Pair suites and verify imported blob identities, source execution and ownership boundaries.

## Why

Develop Foreman and Pair in one workspace while preserving existing standalone interfaces and installed-plugin integration. Provenance records imported assets and excluded historical records; existing Foreman release contents remain isolated from the workspace package.
