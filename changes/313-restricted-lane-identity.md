# feat(lanes): run implementer lanes under a restricted lane identity

## What changed

Launch, resume and notify share an optional lane identity configuration and macOS user boundary. Configured lanes receive a narrowed environment, use HTTPS Git transport and their own clone, Git metadata, home and credentials, and refuse an unusable boundary. Doctor checks the separate App permissions, founder credential isolation, lane authentication and SSH signing. A founder-owned broker safely relays private lane outputs into a protected handoff directory, and secrets stay out of sudo argv. Setup documents the user, separate clones, token helpers and rollout.

## Why

Implementers should not inherit the founder's stronger GitHub identity or be able to read the coordinator's App key. The OS user boundary protects stored credentials as well as the environment.

## Decisions

Follow the founder’s #313 identity decision and coordinator’s lane-only clone revision (#319): enforce once lane.json exists, preserve legacy launch and doctor/init readiness when absent, mint tokens inside the lane boundary, and retain signed commits. Real macOS and first-lane checks remain founder setup evidence; CI uses synthetic probes.
