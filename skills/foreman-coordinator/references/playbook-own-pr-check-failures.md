### Own-PR check failures

**Own-PR check failures.** Read the failing check, log excerpt, commands, and base/head evidence and classify it using the Scope of fixes principles: caused regressions in any file, agreed acceptance, and an established in-scope root cause belong in the PR. Editing the same file does not prove scope. For unsettled base reproduction, follow [Scratch diagnosis](playbook-scratch-diagnosis.md#scratch-diagnosis).

Never weaken or skip a required check, disable it, or relax a ruleset to unblock work. If a lane linked a blocker of its own issue, either record the hold with `foreman hold <repo> <issue> --until <blocker> --reason '<text>' --json`, or remove it with `foreman issue-write <repo> <issue> --remove-blocked-by <P> --json` under a decision.

- [In scope](playbook-own-pr-in-scope.md#in-scope).
- [Default branch fails the same way](playbook-own-pr-default-branch.md#default-branch-fails-the-same-way).
- [Base-reproduced or intermittent failure outside scope](playbook-own-pr-outside-scope.md#base-reproduced-or-intermittent-failure-outside-scope).
- [Authorized amendment](playbook-own-pr-authorized-amendment.md#authorized-amendment).
- [Separate prerequisite](playbook-own-pr-separate-prerequisite.md#separate-prerequisite).
