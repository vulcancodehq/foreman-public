# feat(refine): add offline validate-draft, pre-verifier dry-run, and draft preservation

## What changed

- `foreman refine validate-draft` checks a draft without the daemon or GitHub, and lists the checks that only the daemon can make in `deferred_checks`. Drafters run it before they finish.
- `--brief-file` writes a private context file beside the draft. `--apply` refuses a draft that belongs to another issue, or that nobody has revised since the brief, and keeps the file. `--apply` finds the context without a flag.
- The coordinator previews a draft before it starts the verifier, and no longer deletes earlier drafts.
- The pure draft parser and checks moved from `foremand` to `foreman-contract`, so both paths run the same code.

## Why

Drafters learned of structural errors only after a verifier had read the draft. Deleting drafts lost work that a later attempt could revise.

## Decisions

- Path checks read the pinned commit with `git ls-tree`, because the working copy can be on another branch.
- An issue body that changes after the brief is not refused here; `--expect-revision` covers it.
