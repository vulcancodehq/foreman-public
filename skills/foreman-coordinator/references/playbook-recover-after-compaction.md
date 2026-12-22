### Recover after compaction

**Recover after compaction.** Applies to coordinator sessions opted in through `claude-settings.json` (`foreman recovery-prompt`). First run `foreman context --skill coordinator --args-file <args-file> --json` (or `foreman context --skill coordinator --repo <repo> --cwd <checkout> --json`) using overrides from the compaction summary. If the result differs from the summary's repository or checkout, report it and ask the founder before running anything else.

Then run `foreman bootstrap <repo> --json` (passing the goal selectors from the compaction summary) and `foreman authority show <repo> --json`. Treat pre-compaction check results, decide revisions, and dry runs as void; run a fresh `foreman authority check` before every covered action. Discard every unapplied draft and start refinement again from a fresh plan under [Refine once](refine-once.md#refine-once).

Attach to the push event stream with `foreman events <repo> --since <event_cursor> --json` using the `event_cursor` returned by `bootstrap`, then run `foreman reconcile <repo> --json`. Review handover `open_questions` through the [Delegated-question pass](../SKILL.md#delegated-question-pass) and continue with [Launch once](launch-and-refine.md#launch-once) and [Refine once](refine-once.md#refine-once). Ask the founder for anything missing; never invent it.
