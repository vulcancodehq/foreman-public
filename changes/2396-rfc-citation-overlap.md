# fix(contract): exclude RFC citations from draft path overlap

## What changed

A backticked token that is entirely one canonical `docs/rfcs/**/*.md` citation no longer counts as a draft path. This covers an optional leading `./` and a trailing `?query`, `#fragment` or `:<lines>` suffix, including comma-separated lines and ranges. Drafts that share only an RFC citation no longer trigger `sibling-leaves-unlinked` or get reordered by refinement selection, and a synthetic seed leaf that cites an RFC is no longer taken for a UI leaf under a broad `docs/**` glob.

## Why

Leaves of one Epic usually cite the same RFC, which merged lanes do not edit. Treating the citation as a shared path forced needless body repairs while filing.

## Decisions

- Composite tokens, non-numeric `:suffix` tokens and suffixes containing `/`, `;`, `,` or `|` still count as draft paths.
- Declared `lane.touches` on an RFC path still overlap between two refined leaves.
- The contract version stays at 2 because the rule is a warning.
