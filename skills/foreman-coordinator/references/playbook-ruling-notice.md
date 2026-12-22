### Ruling notice

**Ruling notice.** After writing any `### Decision, YYYY-MM-DD (coordinator|founder): …` to an active lane's issue body, record a notice with `foreman notify <repo> --kind info --message '<heading>: re-read issue body' --issue <issue> --json` naming the result's `heading` verbatim. For a parked or exited lane, resume through [Own-PR check failures](playbook-own-pr-check-failures.md#own-pr-check-failures) or `foreman resume <repo> <issue> --reason manual --json`.
