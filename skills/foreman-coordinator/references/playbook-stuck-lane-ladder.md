### Stuck-lane ladder

For a founder decision in session, or a delegated `recovery-followup` decision, to drop a stopped lane and refine fresh against a changed premise, preview `foreman retire <repo> <issue> --action recovery-followup --dry-run --json` (or `--founder`), then run without `--dry-run` and return to refinement and plan. An open closing PR must go through `foreman pr-close` first.

**Stuck-lane ladder.** Inspect `foreman lanes <repo> --all --json` and `foreman reconcile <repo> --json` (`inspect_stalled_lane`, `wake_conflict`, `wake_check_failed`, `wake_review_changes_requested`) alongside fresh PR evidence (`gh pr view <pr> --repo <repo> --json reviews,comments,files,mergeStateStatus,autoMergeRequest,statusCheckRollup`). Choose the matching `--reason` (`stalled`, `conflict`, `check_failed`, `review_changes_requested`, `retry`, `manual`) and preview `foreman resume <repo> <issue> --reason <reason> --dry-run --json` before running live.

For a lane handed back for a missing external environment prerequisite, only after the person resolves it, preview `foreman rearm <repo> --pr <pr> --environment-resolved --dry-run --json`, then run live when eligible.

For a route-exhaustion or host-pressure hold, inspect `foreman capacity <repo> --json` and follow [Launch once](launch-and-refine.md#launch-once); do not kill or start processes directly.

**Context exhaustion with no open PR:** narrow the issue by recording a decision through `foreman issue-write <repo> <issue> --append-decision --by coordinator --body-file -` (dry run, then live) and moving unfinished Done-when items into a follow-up filed with `--blocked-by <issue>` through [Follow-ups](playbook-follow-ups-not-scope-creep.md#follow-ups-not-scope-creep). If a coherent smaller Done when remains, run a fresh `foreman plan <repo> --json` and launch once admitted. A resume or notice message never puts re-arming behind a local verification command that is not in `merge.required_checks`.

**Attempt limit:** if diagnosis establishes an environment or specification cause, check `foreman authority check <repo> --action retry-extension --subject <issue> --json`, record the dated decision with its receipt, and re-plan. When attempts are exhausted without usable retry credit and no open closing PR exists, follow [Delegated recovery](playbook-delegated-recovery.md#delegated-recovery) under `recovery-followup`, or escalate to the founder with options (take over, split, or drop). Dropping stays founder-only under reserved `product`.
