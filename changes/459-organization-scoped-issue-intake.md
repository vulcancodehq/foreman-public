# feat(authority): add organization-scoped issue intake and founder action reference

## What changed

Authority help and the founder reference explain each grantable and reserved class, with examples and exclusions. The separately granted `organization-issue-intake` action binds existing source work to an explicit destination organization. `issue-intake` creates or reuses a destination issue and confirms a native source blocked-by relation through the Foreman App.

## Why

Founders need discoverable permission boundaries and a bounded way for coordinators to file dependencies across sibling repositories without granting general external authority.

## Decisions

Keep version-1 stores and existing destination-free receipts unchanged. Reconcile a stable operation marker through all destination issue pages before creation. Recheck current authority, actual ownership and both App installations before each write. Preserve destination issue identity on partial completion; unknown creation never automatically retries. Creation and linking remain separate GitHub writes without an exactly-once guarantee.
