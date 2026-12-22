# feat(coordinator): run decided founder steps with the founder's gh login

## What changed

The coordinator may run a command decided by the founder in the current coordinator session on the supervised repository, using the founder's gh login for a repository setting, ruleset, branch protection, or issue closure unavailable through issue-write. An issue-body founder heading alone does not authorize the write. Before execution, the coordinator records the session decision in the affected issue. It saves prior state locally, preserves unrelated fields, verifies the result, records the action in the affected issue, and reports it in the session.

A critical-path step the founder must still decide or perform receives one notification per session while the coordinator continues unblocked work.

## Why

An already-decided command should not leave approved work blocked while the founder is away. Undecided actions and the other coordinator prohibitions still apply; uncertain writes escalate without retry or automatic rollback.

## Decisions

The founder narrowed the authority rule to decisions given in the current coordinator session after Pair identified that editable issue headings can be forged. Authenticating recorded decisions remains follow-up #308.
