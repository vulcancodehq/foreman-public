# Releases

A successful `main` CI run launches the `release` job after `check`. It runs only in `vulcancodehq/foreman` on `main`, for a push or a manually dispatched workflow. Release automation publishes a signed tag and stages a portable distribution on a draft GitHub Release. Publication finishes in [the native binary release workflow](../.github/workflows/release-binaries.yml).

## What changes a version

The release script compares the last `vX.Y.Z` tag with the checked source commit, or the empty tree for the first release. It counts:

- Rust workspace sources and toolchain pins: `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, and `crates/` (excluding `crates/foreman-bench/`, `crates/foreman-e2e/`, and `crates/foreman-test-support/`).
- Native runtime and packaging inputs: `scripts/qa/`, `scripts/launchd/`, `packaging/homebrew/`, `packaging/notices/`, `scripts/packaging/`, and `scripts/distribution/`.
- Contract, skills, and distribution assets: `contract/CONTRACT.md`, `contract/schema/`, `contract/examples/`, `skills/`, `packages/pair/{skills,hosts/claude,hosts/codex,hosts/agy}/`, Pair's JSON schemas (`config.schema.json`, `launcher.schema.json`, `qa-*.schema.json`) and `LICENSE`, and `packages/workflow/skills/`.
- Runtime `package.json` fields (ignoring `version`, `devDependencies`, `packageManager`, and scripts other than `preinstall`, `install`, and `postinstall`), plus changes to `version`, `engines`, or `interfaces` in `contract/package.json`, `packages/pair/package.json`, and `packages/workflow/package.json`.

Pair and workflow component versions retain their source-provenance meaning; automation manages only the Foreman version across `package.json`, `Cargo.toml` (`[workspace.package].version`), and workspace member entries in `Cargo.lock`. Lockfile-only Node changes (`pnpm-lock.yaml`), tests (including host tests), workflow development scripts, docs, CI workflows, other release tooling, and change fragments do not independently trigger a release. A fully reverted source change releases nothing. Preview committed changes with `pnpm release:preview`.

The first release uses `0.1.0` as-is. Later releases use the strongest non-merge commit signal touching counted paths: `type!:` or a `BREAKING CHANGE:` footer gives a major bump, `feat:` gives a minor bump, and anything else gives a patch. Before 1.0, breaking changes bump the minor version. GitHub's `squash_merge_commit_title=PR_TITLE` setting makes the Conventional PR title the squash subject, even for a one-commit PR. A `feat` only in the squash body does not change the bump.

Change fragments added since the last tag are sorted by issue number and placed under a new `CHANGELOG.md` section, with headings demoted. If none were added, escaped commit subjects with short-SHA links form the section. That section is also the GitHub release notes.

## Signing and publication

The `vulcan-release` App supplies a short-lived token with contents write access. The `release` environment allows only `main` and holds the App key, client ID, and release signing key. The release job checks the secret SSH key against [the pinned public key](../.github/release-signing.pub), bumps `package.json`, syncs `[workspace.package].version` in `Cargo.toml` and workspace entries in `Cargo.lock`, updates `CHANGELOG.md`, signs and verifies the `chore(release)` commit and annotated tag, and atomically pushes both refs. The generated commit has `[skip ci]`. A competing push rejects both refs; the script never rebases untested source.

Before creating a tag or pushing release refs, a full distribution preflight checks the local release commit—including the new `CHANGELOG.md` copied into the distribution—with the same generator and content policy. On refusal, it restores only its local metadata changes while the candidate is still clean; no tag, pushed release commit, or GitHub release assets are created. Correct the fragment in a later source commit and let checked-main automation try again.

During publication from the signed tag, the job verifies the tag and release diff (only `package.json`, `CHANGELOG.md`, `Cargo.toml`, and `Cargo.lock` may differ from the checked parent), records the [draft intent](#release-state-records), creates a draft GitHub Release, generates the format-2 native distribution (`components.foreman.distribution: "native"`), packs it into `foreman-distribution-X.Y.Z.tar.gz`, computes its SHA-256 checksum, and uploads the exact 3-asset set:

- `foreman-distribution-X.Y.Z.tar.gz` and `foreman-distribution-X.Y.Z.tar.gz.sha256`.
- `release.json`, byte-identical to the compatibility receipt inside the archive.

Each checksum contains `<sha256>  <asset-name>`. The archive has one top-level `foreman-distribution-X.Y.Z/` directory. All assets are uploaded with `--clobber` while the release is a draft; a refreshed release lookup must show exactly those three names before finalization. Both the initial lookup and refreshed reconciliation start at page 1 of the REST releases listing using the release App credentials, so interrupted drafts remain visible. Each subprocess requests one page of 100 releases and projects only the unfiltered page count and each matching release's identity, publication state and asset metadata before returning output. Lookup continues through pages without a match and past the first match until a short page (including an empty page after a full final page), refusing duplicate tags on any page. Historical release notes never enter the captured output. Missing or stray assets stop finalization. A retry completes the same tag without version drift or duplicate names; archive bytes may differ on retry, and the archive and checksum are replaced together. The verified draft updates the draft intent with its release ID and asset digests. The release script skips published releases and older tags.

`ci.yml` calls `release-binaries.yml` with the signed private tag. The private `mirror-build` job uses `MIRROR_PUSH_TOKEN` to copy the tagged tree to `vulcancodehq/foreman-public` under the same tag name. A repair checks that the existing mirror tag has the same tree and dispatches a fresh build. The public [build-binaries.yml workflow](../.github/workflows/build-binaries.yml) compiles and smoke-checks the native binaries on `macos-15`, `ubuntu-24.04`, and `ubuntu-24.04-arm`. It stages deterministic `.tar.gz` bundles, each with a `share/foreman/THIRD_PARTY_NOTICES.md` generated offline from the target's crates, and retains the three target artifacts for one day.

The private `publish` job runs only from `main`. It checks out `main`, fetches the requested tag as Git data, and verifies the signed tag against the release key pinned on `main`. It never runs scripts from the tag or trusts a key that the tag supplies. It also requires the tag on GitHub to be the verified tag object, and checks that again immediately before it publishes.

Before it uses a public build, the job checks that:

- The public tag resolves to the expected commit, and that commit has the same tree as the signed private tag.
- The run used `build-binaries.yml` with the expected commit and event, and its first attempt succeeded. GitHub lists artifacts per run, so a re-run could mix attempts. Start a new build instead of re-running one.
- The run has exactly one unexpired `native-<target>` artifact with a SHA-256 digest for each target.

It downloads each artifact by ID, compares the ZIP with its digest, and extracts only the expected archive and checksum. It records the run, artifact IDs and digests as build provenance.

To build in the private repository, set `MIRROR_CI_ENABLED=false` or dispatch `release-binaries.yml` with `local_fallback=true`. Use the fallback for repairs of drafts whose tags were cut before the public build workflow was added. The private matrix retains `CI_MACOS_RUNS_ON`, `CI_RUNS_ON`, and `CI_LINUX_ARM_RUNS_ON` routing for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu` respectively.

With either build path, `publish` verifies the native checksums, checks each archive against its own manifest and the reviewed notices with `native-release.ts verify-release`, and renders `SHA256SUMS` and `foreman.rb`. It reads the notices inventory and the Homebrew template from the verified tag, so a later change on `main` does not affect an older tag. Then `publish-release.ts` handles the release by its state:

- **Draft.** It requires a verified [draft intent](#release-state-records) for the same signed tag and release ID before it uploads anything. It uploads the eight native assets with `--clobber`, requires exactly the 11 expected assets, and compares the native assets with the build and the distribution with the draft intent. It saves everything it verified in the draft intent. By default, it then publishes the draft using `--draft=false --prerelease --latest=false` and writes the [candidate record](#release-state-records).
- **Published.** It never uploads assets to the release or edits it. If all 11 assets match the build and the release state records, a retry succeeds. If any asset is missing, extra or different, the job fails: release a new version instead. This holds whether or not GitHub Immutable Releases is enabled for the repository.

Repair assets only on a confirmed draft, and always dispatch `release-binaries.yml` from `main`. Do not dispatch it with an older tag as the workflow ref: older versions of the workflow replace assets on published releases.

Releases published before the release state records existed have no records under `refs/foreman/release-state`. `publish-release.ts` does not support them: a retry and `reauthorize_only` both refuse them without changing anything. Verify such a release independently, using its signed tag, its `.sha256` files and the asset digests that GitHub reports.

With the promotion gate enabled, `dispatch-verification` sends `verify-candidate` to `vulcancodehq/foreman-sandbox` after native publication succeeds. `ci.yml` sends it for its own releases, and `release-binaries.yml` sends it when you dispatch that workflow directly. The dispatch includes the candidate tag and request ID, and enables promotion. The Release App must be installed on the sandbox repository with contents write access for the dispatch. The sandbox selects and runs the required Tier 3 suites and promotes the candidate to `latest` on success. A failed verification leaves the candidate as a prerelease.

To rotate the key, create a new date-suffixed `RELEASE_SIGNING_KEY_YYYY_MM` environment secret and a PR replacing the pinned `.github/release-signing.pub` value and workflow reference. Register the public key as an SSH signing key on the founder's account. Before you merge that PR, finish pending publications and promote or abandon held prereleases: `publish` accepts only tags signed with the key pinned on `main`. Do not move tags or edit package versions by hand.

If the `release` job fails, re-run that job or run `gh workflow run ci.yml --ref main`. The script fetches tags, finishes pending publication before planning a new version, and skips stale source commits. It can recover a tag already pushed by the same checked source commit. Re-run `dispatch-verification` if the dispatch request fails. A private repository on the current organisation plan cannot use `actions/attest-build-provenance`; asset verification relies on the signed commit and tag and release SHA-256 checksums.

A request ID expires 48 hours after it is issued. To renew it for a held prerelease, dispatch the release workflow with `reauthorize_only=true`:

```sh
gh workflow run release-binaries.yml -R vulcancodehq/foreman --ref main -f tag=vX.Y.Z -f reauthorize_only=true
```

The renewal needs no build and no build artifacts. It compares the signed tag, the release, all 11 assets and the baseline with the candidate record. Then it issues a new request ID and sends `verify-candidate` with that ID. Use it also when the CI re-run window has expired. It changes and sends nothing if the release is already promoted or the promotion gate is off.

## Release state records

Publication keeps private JSON records under the Git ref `refs/foreman/release-state` in `vulcancodehq/foreman`. The ref is outside branches and tags, so an update starts no workflow and never reaches the public mirror. Any caller with `contents: read` can read it. Only the publishing jobs write it. Each update is one commit on top of the previous one, and a writer that loses a race reads the new state and tries again.

- `drafts/<tag>.json` is the draft intent. GitHub shows drafts only to callers with push access, so this record lets a read-only job find an overdue draft. A retry keeps `created_at`. Its status changes in this order:
  - `draft_pending`: the `release` job writes it before it creates the draft.
  - `draft_ready`: the `release` job verified the three distribution assets. `publish` refuses a draft that never reached this status; re-run the `release` job.
  - `publish_pending`: `publish` verified the draft and is about to publish it. The record adds all 11 assets, the baseline, the build provenance and whether the promotion gate was off.
- `candidates/<tag>.json` is the candidate publication record. The commit that adds it also deletes the draft intent. It holds the signed commit, tag and tree, the release ID, the ID, size and SHA-256 of all 11 assets, the build provenance, the publishing run, and a request ID that expires after 48 hours. Its status is `held_prerelease`, or `bypassed_latest` when the promotion gate is off.

A retry or renewal of a held prerelease checks the record against the release, then changes only the request ID and its expiry. The record stays unchanged if the release is already promoted or the promotion gate is off.

If publication stops before the candidate record is written, re-run the `publish` job while its build artifacts exist (one day). If the release is still a draft, the retry verifies and publishes it again. If the release is already published, the retry compares the release and its baseline with the `publish_pending` record, then writes the candidate record with the original assets, baseline and build provenance. It refuses a published release that has only a `draft_ready` record.

`baseline_transition` in the candidate record identifies the release that was `latest` when the candidate was published:

- `immutable`: GitHub reports the baseline as immutable.
- `last_mutable_baseline`: the baseline was published before Immutable Releases was enabled. GitHub does not protect its assets, so the recorded commit, asset IDs and digests define the approved baseline.
- `none`: no release was `latest`.

A baseline must have all 11 assets and be older than the candidate. A retry, recovery or renewal fails if any part of the baseline changed, or if another release has become `latest`. That candidate can no longer be authorized: release a new version.

## Third-party notices

Each native bundle carries the licenses of the crates compiled for its target, of the Rust standard library and of the bundled SQLite. `third-party-notices.ts` generates them offline from the downloaded crates and refuses unapproved licenses and missing license texts.

- `packaging/notices/reviewed.json` pins, by version and checksum, the upstream licenses that published crates omit, the source file headers with their own terms, and the notices for the pinned Rust toolchain. `packaging/notices/upstream/` holds the texts it pins.
- `packaging/notices/inventory.json` records the toolchain channel, a digest of the third-party `Cargo.lock` entries, and each target's crates and notices digest. Main CI regenerates and compares all three targets. Bundling and publication accept only the recorded digest. Release version bumps do not change it.

After changing a dependency or the toolchain, review the new terms, update `reviewed.json` if generation refuses them, and run:

```sh
cargo fetch --locked
node scripts/packaging/third-party-notices.ts update-inventory
```

## Release promotion gate

Set the `RELEASE_PROMOTION_GATE` repository variable to the exact lowercase value `false` to publish new drafts directly as `latest` and skip `dispatch-verification`.

```sh
gh variable set RELEASE_PROMOTION_GATE --body false --repo vulcancodehq/foreman
```

The gate is enabled for every other value, including an empty or unset variable. Delete the variable or set it to `true` to re-enable sandbox verification.

```sh
gh variable delete RELEASE_PROMOTION_GATE --repo vulcancodehq/foreman
gh variable set RELEASE_PROMOTION_GATE --body true --repo vulcancodehq/foreman
```

The gate applies only when a draft is published. Turning it off does not promote a prerelease that is already held, and a retry of that release skips `dispatch-verification`. To promote an existing candidate manually, edit the release for its tag.

```sh
gh release edit vX.Y.Z --repo vulcancodehq/foreman --prerelease=false --latest
```

## Versions and compatibility

Foreman releases coordinate the native Rust binaries (`foreman`, `pair`, and the control-plane/sidecar daemons), Pair plugin assets, and workflow skills under one signed tag and compatibility receipt. Foreman uses SemVer. `package.json` and `Cargo.toml` share the managed Foreman version; only release automation bumps them. Preview the committed branch with `pnpm release:preview`.

`foreman --version` lists the CLI, supported contract version, and snapshot format versions it reads. Snapshot writers should check `snapshotFormats` from `foreman --version --json` before calling `lint --snapshot`, instead of relying on a minimum release or lint's stderr. Each release supports the contract versions it lists. A repository on a newer contract needs a newer foreman. Adding support for a new contract version takes at least a minor release; a change that makes a conforming repository fail lint needs a new contract version under [contract §10](../contract/CONTRACT.md#10-versioning).

The versioned interfaces have separate owners: tracker contract and snapshot format schemas live in `contract/` (enforced by `crates/foreman-contract`); Pair config, launcher, and QA schemas live in `packages/pair/` (enforced by `crates/pair-cli` and `crates/foreman-qa`); verification recipes use `checks.json` version 1, validated by `crates/foreman-diagd`. Use `foreman --version --json` for contract and snapshot support, `claude plugin list --json` or `agy plugin list --json` for the installed Pair version, and `pair config show --json` with `PAIR_LAUNCHER_FILE` to validate a launcher. Unsupported versions or shapes are refused rather than coerced.

Each workspace package's `interfaces` metadata declares its providers, executable probes, and requirements; it never replaces runtime capability checks. A copied publisher skill can still use `--foreman <bin>`, and Foreman lanes use the installed Pair plugin and native `pair` binary through `PAIR_LAUNCHER_FILE`. A tracker change updates `CONTRACT.md`, its schema, `crates/foreman-contract/src/lint/mod.rs`, and a fixture together under contract §10. The private `@vulcancodehq/foreman-contract` package exports documents and schemas for workspace consumers without changing the published Foreman surface.
