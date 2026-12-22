# feat(doctor): report reviewer and broker isolation

## What changed

Doctor reports nine named checks for secrets, sudo, helpers, token scope and GitHub runner/workflow settings. Broker-configured lane credential checks use founder installation reads instead of the lane key. Pair serve supports a read-only account/version ping. Setup documents the account boundary and readable inventory.

## Why

OS and organization settings can drift independently of Foreman, so missing protections must be visible without changing them. Installations without reviewer or broker configuration keep their existing readiness.

## Decisions

With a broker configured, retain existing lane credential assertions using the founder's organization installation read, as decided in #779 D2. Legacy JWT probes remain for identities without a broker.
