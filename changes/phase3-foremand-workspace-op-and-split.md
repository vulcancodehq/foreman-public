# refactor(foremand): consolidate lane workspace operations

## What changed

Restricted lanes provision each workspace or private temp directory in one sudo invocation. Resume and batched existence checks run in the same Rust helper. Workspace preparation, credential handling, ACL grants and reclamation now have separate modules. The lifecycle test now checks that mirror and base ACL grants precede the consolidated provision call.

## Why

Grouping the lane-side filesystem and Git operations removes repeated privilege switches from launch. Descriptor-relative traversal lets resume use macOS paths under `/var` safely.

## Decisions

Git checkouts use the shared CoW implementation and stage in the lane's private `.trash` directory. Startup reclamation sweeps abandoned checkouts and skips active provisions. Git provisioning has a 450-second budget with a monotonic publish cutoff five seconds earlier. The configured provisioning helper receives the staging destination. On macOS, the lane prefers the Apple Command Line Tools Git executable when installed.
