# feat(release): publish coordinated workspace artifacts

## What changed

Checked-main releases publish the existing Foreman npm assets alongside a complete distribution archive, checksum and compatibility receipt. Draft retries embed the registry's exact tarball and verify the full asset inventory before finalization. Shipped Pair/workflow changes now trigger coordinated releases.

## Why

Operators need a compatible CLI, Pair and workflow set with verified installation and a retained rollback path. Signed synthetic release fixtures exercise interruption, recovery, stale runs, workflow preview and both host installations. The source-ownership guide maps legacy commands and tracker dispositions without changing either legacy repository.
