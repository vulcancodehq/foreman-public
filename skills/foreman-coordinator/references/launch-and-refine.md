## Launch once

Running-limit, resource-governor pressure, and exclusive-run holds are normal admission outcomes. Respect `lanes.max_running`, `governor` limits (`active_coding_lanes`, `build_slots`, `pressure`), and active diagnostic holds; do not work around them or launch manually.

1. Inspect `batch` in the plan returned by `bootstrap` for the first pass. On later passes or after a write that changes admission, run `foreman plan <repo> --json` (adding the goal selectors when scoped). Stop if `paused` is true and launch only what the plan admits. If `batch` is empty, end [Launch once](launch-and-refine.md#launch-once). After each live refinement write, handle any `disarm` or founder message, then repeat these steps at once for the newly admitted `batch` while other drafts continue.
2. Inspect `foreman capacity <repo> --json` (`governor`, `pressure`, `active_coding_lanes`, `build_slots`, `route_exhaustions`) and review each batch item against every active lane and every other batch item for **semantic conflicts**: the same behavior or output, the same contract rule, or an undeclared dependency despite separate paths. Read issue bodies and Foreman blocks with `gh issue view <issue> --repo <repo> --json body,labels,milestone --jq .`, read open PRs with `gh pr list --repo <repo> --json number,headRefName,body`, and read diffs and current default-branch files through git. First use `git -C <checkout> fetch origin`; inspect `origin/main` rather than a possibly dirty working tree. Do not infer conflicts from shared words alone.
3. If a real conflict requires a hold, use `foreman hold <repo> <issue> --until <blocker> --reason <text> --json`, then re-plan. If uncertain, escalate through that issue instead of launching it.
4. Launch the reviewed admitted issues together in one parallel batch call so `foremand` provisions CoW workspaces, port leases, and scoped capabilities concurrently: preview `foreman launch <repo> <issue1> <issue2> ... --dry-run --json`, then run `foreman launch <repo> <issue1> <issue2> ... --json`, adding the goal selectors when scoped to both (and `--account <primary|routed>` or `--route <route>` only when routing explicitly). Stop at the first refusal or nonzero exit; do not retry launch in this wake.

For a route-exhaustion or capacity refusal, use [Launch capacity outage](launch-capacity-outage.md#launch-capacity-outage).

## Resolved targets

Name each `resolved_targets` entry's `number` and `selector` in the start report. In later scoped commands and the recovery prompt, replace `--target` or the bare issue and keep the other selectors. Append the scope to every `foreman resume`, preview and live, including a `command` from reconcile:

- One shared `selector`: pass `--under <number>` or `--issue <number>` per entry.
- Mixed: write a goal file outside the checkout and pass only `--goal <absolute path>`: `{"version":1,"select":{"all":[{"any":[{"under":2128},{"issue":7}]},{"label":"ui"}]}}`, with each other selector dimension as a further `all` item.
