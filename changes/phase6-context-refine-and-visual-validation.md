# fix(cli,refine): parse context --args-file, preserve refine provenance, and fix visual validation

## What changed

Foreman resolves repository and checkout targets from skill argument files and refuses conflicts or mismatched origins. Issue filing can use a named repository without a checkout, and setup accepts positional targets.

Refinement retains provenance in Choices made and applies the same visual validation to previews and live writes. The drafting prompt directs sibling leaves to their own documentation subsections.

## Why

Skill arguments could silently target the working directory's repository. Refinement could discard issue provenance and refuse drafts in repositories with Visual QA even when the draft needed no scenario or the pinned evidence was available.

## Decisions

Context preserves the original argument text alongside the resolved targets and refuses late target flags before the argument terminator. Visual validation reads only declared scenarios and their PNG references at the pinned default-branch SHA. It reads through GitHub’s Git Blobs API or an existing immutable base tree when the tracker client is absent. Reference images can be up to 32 MiB.
