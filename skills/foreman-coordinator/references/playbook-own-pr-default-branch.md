#### Default branch fails the same way

2. **Default branch fails the same way.** Use this branch when the same check fails at the default-branch head, or the fresh plan's `recovery.incidents` reports an open `source` or `infrastructure` incident naming that check. A `release` incident does not route here. Follow [Main incident](playbook-main-incident.md#main-incident) to adopt or file the repair idempotently, then fix forward. Hold the lane on that Bug through [Separate prerequisite](playbook-own-pr-separate-prerequisite.md#separate-prerequisite).
