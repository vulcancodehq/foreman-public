# fix(doctor): isolate doctor e2e tests from host config files

## What changed

The doctor e2e test uses temporary roles and Pair configuration files, a temporary home and state directory, and an empty macOS LaunchDaemons directory. It verifies clean strict-mode output and the findings for malformed or missing roles and retired Pair keys.

## Why

Installed configuration and Spotlight indexing can add warnings to the healthy test case. Reviewer and QA mock responses now include the retired-key status that doctor expects from those sidecars.

## Decisions

The e2e binary supplies the temporary paths through the `test-support` feature and treats Spotlight status as unavailable. The production binary uses the root-owned system configuration and reads live Spotlight status.
