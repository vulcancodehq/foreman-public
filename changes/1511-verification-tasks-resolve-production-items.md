# fix(issue-write): accept verification Tasks for Epic production resolutions

## What changed

Completed-Epic closure reviews accept a direct sub-issue identified by the existing `foreman-verification` marker as a production resolution, alongside the existing `needs: human` verification form. Open children and verification Tasks closed as not planned still prevent closure; implementation leaves and shortfall Bugs without the marker do not resolve production items.

## Why

Verification Tasks filed by `foreman measure open-verification` carry `spec: draft` rather than `needs: human`, so Foreman refused its own tracked confirmations as production evidence.

## Decisions

Carry required child bodies in the existing bounded closure query and parse identity with `verificationMarker` at the Epic gate. No extra reads or label requirements are added to the marker path. Goal closure reviews retain their current production-link rule.
