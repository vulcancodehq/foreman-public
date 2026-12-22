## Refine once

After the launch pass, after startup and every event batch, run `foreman refine <repo> --next --json` (passing the goal selectors when scoped). On later calls pass the wake's `--tried`, `--written`, `--in-progress` sets and initial `--count` returned by the first call. Follow `next`, each candidate's `disposition` and `reasons`, and `complete`; ask the command again as candidates finish.

Complete the selected bounded refinement pass before returning to the event stream or ending routine wake processing. Urgent gates take precedence: a `disarm`, a `health_changed` main incident reconciliation, and a founder message in the session. After handling an interruption, resume the same pass with the same wake inputs. An exit 2 runtime failure of `foreman refine` stops the whole wake: run no further refine command, apply, or launch pass, and drop pending drafts unapplied.

When `next` first names a candidate in the session, open [Refinement candidates](refine-candidates.md#refinement-candidates) for candidate handling.
