# refactor(distribution): embed workflow stages at generation and share the Pair asset list

## What changed

Distribution generation now embeds `shape-product`, `plan-release` and `publish-backlog` into `skills/develop-product/stages/` (renaming `SKILL.md` to `STAGE.md`) and rejects develop-product modules that import outside the folder. The committed stage copies and `packages/workflow/scripts/embed-stages.mjs` are gone. The generator's copy list, its required-asset check and the release script's source paths read one `scripts/distribution/pair-assets.json`. The twelve invalid example manifests are now patch rows in the preview tests. The release layout and receipt are unchanged.

## Why

The stage copies duplicated about 4,400 lines that a script kept in step, and the Pair asset list existed in four places.

## Decisions

- `pair-assets.json` lists `entrypoints` (the `bin/` entrypoints) separately from `files`. The required-asset check uses both, so no file is listed twice.
- `check-skills.mjs --skip-skill develop-product` keeps the checkout pass over the other skills. The develop-product tests check a temporary embedded copy.
- The installer keeps its own list, and a distribution test requires every asset it names to be in the shared list.
