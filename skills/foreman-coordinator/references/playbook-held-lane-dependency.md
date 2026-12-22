### Held-lane dependency

**Held-lane dependency.** When a blocking issue's PR merges (`pr_merged`) and `foreman verify <repo> --json` completes, check whether any held or stopped lane was waiting on that blocker. For a stopped or exited held lane whose blocker merged, preview `foreman resume <repo> <issue> --reason conflict --dry-run --json` and run live when admitted so the lane rebases onto the updated default branch. If the coordinator previously disarmed its PR for a late conflict, confirm the PR remains disarmed until clean review or founder action.
