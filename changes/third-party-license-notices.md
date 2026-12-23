# feat(packaging): bundle third-party Rust license notices

## What changed

Each native release bundle includes `share/foreman/THIRD_PARTY_NOTICES.md`. It lists every third-party crate compiled for that target with its SPDX expression, authors, repository and copyright lines, followed by the full text of each license and notice. It also covers the Rust standard library and the bundled SQLite. The native manifest covers the file, and Homebrew and `foreman upgrade` install it.

The build workflows generate the notices offline before they stage a bundle. Main CI regenerates all three targets and compares them with a reviewed inventory. Publication extracts each archive and checks it against its manifest and the same inventory before it uploads anything.

## Why

The release binaries link more than 200 third-party crates whose licenses require their notices to accompany binary copies.

## Decisions

`cargo tree` decides which crates ship, because `cargo metadata` also enables features that only tests use. `cargo metadata` supplies the package details. It is filtered to the target, because a release runner downloads only that target's crates.

Every crate must carry the full text of an approved license for each term of its SPDX expression. `scripts/packaging/license-templates/` holds the complete wording of each approved license, so a text that lacks a clause is refused. `packaging/notices/reviewed.json` pins the exceptions by version, checksum and content hash: upstream licenses that six published crates omit, source file headers with their own terms, and the notices for the pinned Rust toolchain. A new version of any of them fails until someone reviews it.

`packaging/notices/inventory.json` records each target's crates and the digest of its notices. Its lockfile digest covers third-party entries only, so a release version bump does not change it. A dependency or toolchain change needs a reviewed `update-inventory` run.

The Rust section covers the crates that ship inside `rust-std` for the release targets. Rust's own `COPYRIGHT-library.html` omits `addr2line`, `adler2`, `miniz_oxide` and `object`, so their licenses come from the published crates.
