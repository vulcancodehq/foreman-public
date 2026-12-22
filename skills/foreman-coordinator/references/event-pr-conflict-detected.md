### `pr_conflict_detected`

Emitted by `foremand`'s local `git merge-tree` conflict oracle (`pr_number`, `base_sha`, `head_sha`, `mergeable_local` of `conflicting`). Run `foreman reconcile <repo> --json` to read `wake_conflict` (`conflicting_files`). For a parked or exited lane whose issue is unblocked, preview and run `foreman resume <repo> <issue> --reason conflict --json` so the lane rebases onto the updated default branch. When another active lane overlaps semantically, follow [Late conflict](playbook-late-conflict.md#late-conflict).
