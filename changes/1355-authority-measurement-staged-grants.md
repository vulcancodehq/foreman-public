# feat(authority): add scoped measurement and staged verification grants

## What changed

Founders can grant, list, update, check and revoke `production-measurement` for a named environment and workload, and `staged-verification` for explicit staging reasons. Repository, goal, issue, expiry and revocation bounds still apply. Neither class is included in routine or autonomous roles.

## Why

Production reads and releases with measurement owed need explicit scoped permission without broadening existing autonomous bindings.

## Decisions

Keep version-1 stores and legacy receipts unchanged when the optional fields are absent. Scope fields join request identities only when supplied. Mirror the grant vocabulary into Workflow; delegation manifests record intent and grant no runtime permission. Measurement and arming consumers remain separate work.
