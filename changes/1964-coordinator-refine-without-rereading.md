# feat(coordinator): refine from subagent results without rereading drafts

## What changed

- The verifier returns each disputed point with evidence and a proposed ruling, and lists the scope, authority and founder points separately. A `pass` carries the SHA-256 of the draft it verified.
- A live `foreman refine --apply` requires that digest as `--verified-sha256` and refuses a missing or different one as `draft-unverified`, before any GitHub write. A dry run accepts a draft without a digest but refuses one that does not match.
- A corrected draft goes to a fresh verifier before live apply.
- `pnpm measure:coordinator` recognises a refinement pass when `refine --next` is piped, filtered, or run in a subshell, and reports a cost for each refined issue.

## Why

The coordinator reopened briefs, drafts and source to rule on disputes, to write corrections, and to trust corrected drafts. That reading made up about half of the context cost of a refinement pass.

## Decisions

- The gate binds verification to the exact draft bytes and needs no stored state. It does not identify who computed the digest.
- The digest stays optional on a dry run because small disputes are previewed before correction.
- The verifier needs a shell to compute the digest. Without one, live apply fails closed.
