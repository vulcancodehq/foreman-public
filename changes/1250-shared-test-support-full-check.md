# docs(ci): narrow full checks to shared test support

## What changed

Require the full `pnpm check` for test support used by more than one test file, the hermetic import, the serial file list and the test runner. Other test support changes run the test files that use them with the existing runner commands.

## Why

Single-test helpers do not affect the whole suite. Counting their test-file users with `git grep` avoids unnecessary full checks without maintaining a separate shared-helper list. The other full-check triggers and the `check` on `main` backstop remain unchanged.
