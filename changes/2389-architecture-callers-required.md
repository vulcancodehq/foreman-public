# feat(refine): require cited callers on architecture drafts

## What changed

An `architecture` refinement draft needs a `Callers:` bullet that cites `path#symbol` or says `none (<reason>)`, as `feature`, `bug` and `refactor` drafts do. `validate-draft`, `patch-draft` and apply refuse a missing, blank or bare `none` bullet as `callers-required`. `routine` drafts stay exempt.

## Why

Architecture drafts have the widest effect, but any non-empty `Callers:` text passed.

## Decisions

- `callers-required` replaces the weaker `architecture-callers` rule, so one rule covers validation, apply and the coordinator's mechanical retry.
- The coordinator reads `architecture-callers` from a `foremand` that is not upgraded yet as `callers-required`, so the mechanical retry still works during an upgrade.
