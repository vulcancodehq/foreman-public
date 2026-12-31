# feat(foremand): persist per-file workflow grants across launch and resume

## What changed

- At launch, `foremand` intersects the issue's `touches` with the `workflows` policy of `foreman-relayd` and stores the resulting per-file grants on the lane. The lane's capability carries them.
- Every mint checks the stored grants again against the current policy and sidecars. A resume never reads the issue body for grants, so an edited issue cannot add one.
- A grant is minted only when the broker, relay, reviewer and, with Visual QA enabled, `foreman-qad` accept workflow claims and the broker's `workflow_app` covers the repository. Otherwise the lane starts without workflow authority.
- The new `workflow_scope_decided` event reports the granted files, the refused files and the reasons. Lanes that touch no workflow file cause no extra sidecar requests and no event.

## Why

A lane needs bounded authority to publish routine workflow edits, and that authority must not grow after launch. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

## Decisions

- The stored grants are the ceiling for the whole attempt. A resume narrows only the minted capability, so a grant can return when the policy or a sidecar recovers.
- A stored Tier 2 grant becomes Tier 1 when the host allows the file only in Tier 1. A stored Tier 1 grant is dropped when the host allows only Tier 2.
