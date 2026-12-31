# feat(doctor): add workflow publication readiness checks and update docs

## What changed

- `foreman doctor` reports `workflow_publication` as `disabled`, `locally_ready` or `incompatible` for the repositories that the relay enables. A ready host also lists the `externally_unverified` GitHub settings that a founder must audit.
- The check fails on every host whose broker configures `workflows` for lane tokens.
- The setup, isolation and command guides cover the opt-in configuration, the relay operations and the audit.

## Why

Workflow publication depends on settings in three daemons and on GitHub. A founder needs to see a local mismatch before a lane does, and which settings doctor cannot verify.

## Decisions

- A relay that does not know `relay.policy` counts as `disabled`, because it predates workflow publication. Any other failure to read the policy fails the check.
- The check skips when the relay probe did not pass, because that probe already reports the cause.
- `allow_tier2` on a relay without `pr_only` fails, because the relay would refuse every Tier 2 change.
