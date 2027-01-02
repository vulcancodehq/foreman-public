# Documentation

- [Architecture](architecture.md): components, boundaries and pipeline diagrams.
- [Lane, reviewer and broker isolation](isolation.md): accounts, credentials, review gate and security checks.
- [Command reference](commands.md): the complete CLI, scheduling and recovery procedures.
- [Development](development.md): local checks, continuous integration and repository layout.
- [Testing](testing.md): critical paths, test boundaries and deterministic patterns.
- [Portable distributions](distributions.md): independent installation and rollback.
- [Releases](releases.md): versions, compatibility, signing and publication.
- [Repository setup](setup.md): guided setup, identities and troubleshooting.
- [Unattended hosts](unattended.md): the optional supervisor, its judge account, budgets and emergency stop, the host observer and the pane bridge.
- [Skills and coordinator sessions](skills.md): session options, delegation and request routing.
- [Source ownership and cutover](source-ownership.md): maintained sources and installation mapping.
- [Design record 0001](design/0001-foreman-contract-and-architecture.md): tracker contract and orchestrator rationale.
- [Design record 0002](design/0002-coordinator-session-handoff.md): coordinator session handoff investigation.
- [Design record 0003](design/0003-lane-reviewer-and-broker-isolation.md): lane, reviewer and broker isolation decisions.
- [Design record 0004](design/0004-container-lane-backend.md): container lane backend on llm-box, comparison and spike plan.
- [Design record 0005](design/0005-autonomous-workflow-publication.md): opt-in autonomous workflow publication, its security gates and rollout.
- [Private visual assessment](pilot/visual-assessment.md): regional vision review, evidence integrity and local reports.
- [Visual QA scenarios](pilot/visual-qa-scenarios.md): versioned pilot inputs and read-only validation.

## RFCs

Checked-in canonical specifications for Epics live under `docs/rfcs/` (immutable once merged; amendments go in a new dated file). Because this tree is mirrored publicly, RFCs omit private repository identifiers, hostnames and local paths.

- [RFC 2026-12-30: Pane bridge logos and issue-centric naming](rfcs/2026-12-30-pane-bridge-logos-and-names.md): Epic #2281 canonical plan for dynamic OSC 7501 harness/model logos and clean pane naming.
- [RFC 2026-12-30: Pair review hill-climb plan](rfcs/2026-12-30-pair-review-hill-climb.md): Epic #2286 canonical plan for non-blocking low advisories, boundary-audit removal and 2-concern split review.
- [RFC 2026-12-31: Foreman investigate RFC mode](rfcs/2026-12-31-foreman-investigate-rfc-mode.md): canonical specification for grounded RFC drafting, independent cross-model verification, post-approval PR check-in, and Epic filing handoff.
- [RFC 2026-12-31: Foreman v1 remnants audit and removal plan](rfcs/2026-12-31-foreman-v1-remnants-removal.md): Epic #2309 canonical plan for removing dead v1 ledger schemas, format-1 cutover shims, retired host/CLI shims, and stale v1 docs.
- [RFC 2026-12-31: Scheduled post-change observation checks](rfcs/2026-12-31-scheduled-observation-checks.md): canonical plan for GitHub-anchored Ed25519-signed observation checks, two-request polling, closed read-only probes, isolated judge evaluation, opt-in crash-safe failure filing, and `/foreman schedule`.
- [RFC 2027-01-01: Post-divergence continuation, refinement parity, and admission SLO visibility](rfcs/2027-01-01-post-divergence-refinement-and-slo-gaps.md): canonical plan for aligning post-divergence review continuation with ordinary follow-ups plus base-ref fallback, enforcing `Callers:` parity on `architecture` drafts, and splitting `foreman activity --slo` zero-active eligible time into two observed buckets.
- [RFC 2027-01-01: Streamlining foreman-investigate end-to-end flow](rfcs/2027-01-01-investigate-e2e-flow.md): canonical plan for excluding `docs/rfcs/` citations from `declaration_paths`, making `foreman-investigate` RFC-by-default with `--qa` routing, adding the Filing table and host-portable handoff, head-bound standalone Pair landing and cleanup, and opt-in `--auto` mode.
- [RFC 2027-01-02: Autonomous Tier 3 E2E self-healing and dual-view repository catalog cache](rfcs/2027-01-02-tier3-e2e-autofix-and-catalog-cache.md): canonical plan for splitting `RepoCatalogCache` into planning and fresh-arming views via a single-lock atomic read, updating Tier 3 E2E cycle guidance and unattended docs, and coordinating external automated split-job macOS Tier 3 PR proofs.
- [RFC 2027-01-02: Scheduled observation checks v1.1](rfcs/2027-01-02-scheduled-checks-v1-1.md): canonical specification for deterministic Markdown rendering, bounded string tokens and sample provenance, per-issue observation lifecycle with clean cutover, and first-class open-weights informational edge summaries.
- [RFC 2027-01-02: Zero-touch E2E autofix diagnostics, deduplication, and inspection readability](rfcs/2027-01-02-zero-touch-e2e-autofix.md): canonical specification for raising FailedRefine inspection limits and the inspect client read-frame ceiling in foreman-coordinatord, while deferring external diagnostic capture and multi-suite deduplication to follow-ups.
