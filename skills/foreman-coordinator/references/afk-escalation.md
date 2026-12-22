## AFK escalation

Before going quiet as your host nears or hits its usage limit, use `foreman founder-notice <repo> --cause blocked-step --action credential`: `--issue` the driving goal issue or lane owed next step, `--subject` that step, `--message` goal, running lanes and next step.

For allowed founder-login steps, follow [Founder approval requests](durable-writes-founder-approval-requests.md#founder-approval-requests): display and push the bounded request, continue other work and handle a named founder reply in either mode without parking the issue or asking an interactive question.

Park an uncovered call on the affected issue through `issue-write --append-question --owner <founder|coordinator|investigation> --body-file - --add-label 'needs: decision'`, with options and a recommendation. Follow [Append a decision or question](durable-writes-append-decision.md#append-a-decision-or-question) for founder-owned questions. Use the [model-written text preview](durable-writes-decide.md#decide-and-preview). A gated delegated question follows [Delegated-question pass](../SKILL.md#delegated-question-pass) without a new write. Continue unblocked work.

Park uncertainty on the playbook's issue: the launch/late-conflict stop candidate, the stopped lane whose blocker fails, or the lane whose stop refuses. Recovery exhaustion follows [Delegated recovery](playbook-delegated-recovery.md#delegated-recovery) under `recovery-followup`, else parks take-over, split or drop with a recommendation. Dropping stays founder-only. Both modes follow [Decided founder step](durable-writes-decided-founder-step.md#decided-founder-step) for founder-only steps. [Founder notifications](durable-writes-founder-notification.md#founder-notification) are messages and do not wait for an answer.

With no affected issue, report once and end AFK without writing the tracker for malformed invocation, context exit 1/2, invalid goal, recovery context mismatch, or missing selectors/overrides after compaction. Event stream failures follow [Event stream lifecycle](../SKILL.md#event-stream-lifecycle).
