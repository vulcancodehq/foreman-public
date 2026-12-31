# docs(design): add 0005 autonomous workflow publication record and contract update

## What changed

Design record 0005 specifies how an opted-in host can publish and land workflow-file changes without founder action. Design record 0003, the isolation guide and the contract's `workflow-founder-push` note now point to it. The default is unchanged: lanes cannot push `.github/workflows/*`.

## Why

Autonomous sessions stop whenever a lane must edit a workflow file. The contract and design must change before the implementation.

## Decisions

- Workflow tokens come from a separate, optional `workflow_app` and are issued only to the relay.
- Workflow policy lives only in root-owned host configuration, not in `.github/foreman.yml`.
- Five live sandbox checks gate production activation, not the default-off implementation.
- The contract version and lint rules do not change.
