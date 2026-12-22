### Late conflict

**Late conflict.** For a semantic conflict between two active lanes, inspect `foreman handover <repo> --json` (`pull_requests` `auto_merge` and `mergeable_local`) and `foreman lanes <repo> --json` (`started_at`, `state`). Choose the later-launched lane when both or neither PR is armed. Conflicts with exited lanes or unowned PRs escalate.

Before the first live disarm or stop, run `foreman hold <repo> <issue> --until <blocker> --reason '<text>' --dry-run --json` for the lane selected to stop, continuing only on `held` or `already-held`.

- **Neither armed:** stop the later-launched lane with `foreman stop <repo> <issue> --json`, then hold it with `foreman hold`.
- **Exactly one armed:** stop the other lane with `foreman stop <repo> <issue> --json`, then hold it on the armed lane's issue so the armed PR lands first.
- **Both armed:** preview `foreman disarm <repo> --pr <pr> --late-conflict <blocker> --dry-run --json` and `foreman stop <repo> <issue> --dry-run --json`. Only on clean previews, run live `foreman disarm`, live `foreman stop`, and `foreman hold`. Any live refusal escalates immediately.

When the blocker's PR merges, follow [Held-lane dependency](playbook-held-lane-dependency.md#held-lane-dependency).
