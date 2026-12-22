# fix(coordinator): drop dry runs that repeat live command checks

## What changed

The coordinator runs mechanical writes directly and follows their live results. Previews remain for revision checks, the both-armed conflict pair, diagnostics, organization intake and model-written text. Compaction recovery follows that policy.

Refresh compares the live cleared reasons with the stale reasons already judged harmless and holds newly changed issues out of launch pending review.

## Why

Repeated previews reload repository state without adding information to the live command's refusal checks.
