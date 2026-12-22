### `pr_opened`

Use `pr_number`, `issues`, `armed`, and `head_sha` from the event. An empty `issues` list signals a missing closing link. Inspect declared touches, the diff, and semantic overlap with other active lanes. Fetch once using `git -C <checkout> fetch origin`, then inspect the branch against `origin/main` from the checkout. For a real semantic conflict with another active lane, follow [Late conflict](playbook-late-conflict.md#late-conflict); conflicts with exited lanes or unowned PRs escalate.
