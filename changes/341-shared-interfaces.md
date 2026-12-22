# feat(contract): validate workflow and Pair compatibility from one versioned interface

## What changed

Added private contract workspace entry points and interface metadata for Foreman, Pair and workflow. Workflow tests resolve the snapshot schema from its owner instead of a copied fixture. Foreman's version constants check schema values at module load, the sweep Pair floor is exported, and unsupported recipe versions have a specific refusal.

Offline integration tests run both publisher examples against the real Foreman CLI, validate generated recipe entries, and send Foreman's launcher output through Pair's schema and config reader. They check incompatible versions and shapes, interface ownership and acyclic workspace dependencies. The README records compatibility ownership, probes and standalone adapters.

## Why

A consolidated workspace needs executable evidence that its separately owned components agree, while copied skills and the published Foreman tarball retain their existing surfaces.

## Decisions

The founder's 2026-10-14 ruling preserves the constants' literal types (`2` and `1`), checking each against its schema const without changing consumers. The npm dry-run file lists before and after adding the nested package were identical, with no nested package manifest included.

Existing refusal behavior stays intact: unsupported config contracts are lint findings (exit 1), and Pair reports boolean `triage` as requiring a nonempty string. Tests assert these observed messages rather than changing either implementation to fit the refinement's predicted diagnostics.

Evidence is offline: launcher compatibility covers workspace Pair 0.29.2, not installed host plugins or older releases. Publisher checks cover synthetic snapshot mode, not live GitHub or branch protection. Installed-plugin and rollback coverage belongs to #343.

Tracked early validation of pass-through Pair options separately in [#368](https://github.com/vulcancodehq/foreman/issues/368); this PR preserves current launcher behavior.
