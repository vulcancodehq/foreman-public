# docs(agents): run the full check once per PR

## What changed

AGENTS.md "Changes and checks" now tells lanes to run `pnpm format`, `pnpm lint:code` and the full `pnpm check` before the first push of a PR. Later pushes on the same PR run `pnpm format`, `pnpm lint:code`, `pnpm typecheck` and only the test files covering the changed modules plus any test that failed earlier, with the command form for selecting test files. The full `pnpm check` runs again only when the change touches a named shared seam, changes an exported signature used outside its module, or a rebase brought in other changes to the same files.

## Why

Lanes ran the full `pnpm check` on every push, so each review round cost about ten minutes of tests even when the fix touched one module. The `check` on `main` still runs after every merge and remains the backstop.
