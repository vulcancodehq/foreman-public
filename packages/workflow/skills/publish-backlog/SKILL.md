---
name: publish-backlog
description: Preview, publish, verify native relations, and explicitly release a reviewed GitHub backlog batch.
metadata:
  author: vulcancodehq
  status: draft
---

# Preview, publish, verify and release a reviewed backlog

This draft package validates version-2 manifests against a supplied product specification and either a caller-supplied snapshot or a live GitHub repository. Preview is read-only. Apply creates a reviewed batch as held GitHub issues; verify checks native relations and runs live full-repository lint; release explicitly removes owned staging holds.

Read [manifest-v2](references/manifest-v2.md) when preparing input or interpreting validation errors. Read [live-preview](references/live-preview.md) before a live preview or when interpreting setup, stale or capability results. Read [semantic-review](references/semantic-review.md) before treating a valid preview as an acceptable release plan.
Read [apply-recovery](references/apply-recovery.md) before applying a batch or reconciling a stopped apply.
Read [verify-release](references/verify-release.md) before verifying or releasing a held batch, or reconciling a stopped verify or release.

Run `node scripts/publish-backlog.mjs preview --manifest <file> --planning-home <dir> --snapshot <file> [--foreman <bin>] [--json]` for an offline preview. Replace `--snapshot <file>` with `--repository <owner/name>` for a live preview. Run from any location by using the absolute helper path. Node 22 or newer is required; no package dependencies are required. A compatible Foreman CLI is required for linting: the helper runs `foreman --version --json` once and requires Foreman 0.61.0 or later with contract 2 and snapshot format 1. Live preview also requires authenticated `gh` with read access to the explicit repository. Missing tools, login, access, complete snapshot support or a compatible Foreman release produce a capability gap; preview cannot claim publication can proceed.

Exit 0 means intent validation passed and Foreman lint reported no errors; in live mode it also means setup and reviewed facts, when supplied, are current. Exit 1 means invalid input, incomplete setup, stale reviewed facts or Foreman lint errors. Exit 2 means wrong CLI usage. Exit 3 means a required capability or complete read was unavailable. Every result reminds the user that structural validation does not establish product correctness.

After a successful live preview and semantic review, save its JSON report and run `node scripts/publish-backlog.mjs apply --manifest <file> --planning-home <dir> --repository <owner/name> --reviewed <report.json> --json`. Apply reruns live validation, requires repository write permission, and stages all new issues with `foreman: hold`. Exit 0 reports `held`; exit 4 means partial publication needs an explicit retry or reconciliation. Keep the private receipt outside version control.

Inspect the created issues against the semantic review. Run the same command with `verify` in place of `apply` to attach and read back native parents and blockers and run real full-repository Foreman lint. Exit 0 reports `verified`. After reviewing that result, run the same command with `release` in place of `apply`. Release repeats content, graph, gate, lint, and hold-ownership checks before removing only tool-added staging holds. Exit 0 reports `released`. Exit 1 is invalid, stale, refused or lint errors; exit 2 is usage; exit 3 is a missing capability; exit 4 is partial progress requiring retry or reconciliation. A receipt is evidence for recovery, never proof of current GitHub state.

If live facts change after apply, run `preview --manifest <file> --planning-home <dir> --repository <owner/name> --state-dir <receipt-directory> --json`. This read-only preview uses the receipt to exclude the batch's own issues from comparison. Review the changed facts and product meaning, save the refreshed report, then pass it as `--reviewed` to verify or release. Do not edit reviewed JSON or a receipt to force a match.

Inspect planned issues, milestone dispositions, native relations, existing references, overlap candidates, coverage evidence and the semantic review checklist. Resolve uncertain product meaning with the responsible person before any later publication workflow.
