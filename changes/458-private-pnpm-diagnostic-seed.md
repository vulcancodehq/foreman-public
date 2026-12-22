# feat(diagnostic): prepare reusable offline pnpm seeds

## What changed

Added explicit founder-controlled `prepare-diagnostic-seed` preview and preparation. Diagnostic pnpm setup and local PR checks select a seed from pinned dependency metadata and toolchain identity, probe credentials and permissions, copy verified regular files into disposable scratch, and install offline with a frozen lockfile. Missing material fails closed without a refill. Evidence and local check configuration digests include the seed identity.

## Why

Private dependencies need prepared package material without placing registry credentials in the diagnostic account or allowing it to modify a shared store.

## Decisions

Preserve executable package modes in the inventory and private copy. Exclude pnpm project registrations and unrelated fixture metadata. Keep founder registry destinations and transport separate from pinned project settings. Batch ACL checks and preserve interruption reasons. Always copy independent file contents; never import from the shared seed directly. Reject unresolved or executable configuration and unsupported dependency material. Conservatively refuse macOS ACL allow entries on seed paths and controlling ancestors. Document founder-run cross-user permission, installed-tool, cancellation and inventory checks; injected tests cannot establish those host properties.
