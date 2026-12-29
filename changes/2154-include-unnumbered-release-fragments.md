# fix(release): include unnumbered change fragments and harden build checkout

## What changed

`scripts/release.ts` now collects every added top-level `changes/*.md` fragment (excluding `changes/README.md`) when building `CHANGELOG.md` sections and GitHub release notes, sorting numbered issue fragments numerically first and unnumbered fragments deterministically afterward by filename. The `build` job checkout in `.github/workflows/release-binaries.yml` now sets `persist-credentials: false`, while leaving the `publish` job checkout (which runs `git fetch`) intact.

## Why

The previous `/^changes\/\d+-.+\.md$/` filter silently dropped unnumbered fragments such as `changes/multi-host-isolation.md` and `changes/sl-*.md` whenever a release also contained numbered fragments, and the native build checkout left credentials persisted unnecessarily.
