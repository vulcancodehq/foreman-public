# Releases

The founder cuts each release by hand. A push to `main` runs `ci.yml`, which only validates: it never creates a tag, uses the `release` environment or builds release binaries. [`release.yml`](../.github/workflows/release.yml) runs only on `workflow_dispatch` in `vulcancodehq/foreman` on `main`. It publishes a signed tag and stages a portable distribution on a draft GitHub Release. Publication finishes in [the native binary release workflow](../.github/workflows/release-binaries.yml).

## Cutting a release

Wait for `ci.yml` to pass on the current `main` commit. Then preview the release and dispatch it:

```sh
pnpm release:cut --dry-run
pnpm release:cut
```

`pnpm release:cut [sha]` fetches `origin/main` and the tags, and uses `origin/main` when you give no SHA. It exits 1 without dispatching anything, also with `--dry-run`, if:

- the commit is not the `origin/main` tip;
- there are [no unreleased source changes](#what-changes-a-version); or
- `ci.yml` has no passing `main` run for that exact commit with `check` and `mirror-ci` successful.

Otherwise it prints the planned tag, version, bump type, source commit, CI run ID and number of changed source files. With `--dry-run` it then prints the `gh workflow run` command and exits 0. Without it, it dispatches `release.yml`.

| Flag                       | Effect                                                                                      |
| -------------------------- | ------------------------------------------------------------------------------------------- |
| `--dry-run`                | Run every check and print the dispatch command without running it.                          |
| `--local-fallback`         | Build the native binaries in the private repository.                                        |
| `--allow-fallback-release` | Accept a commit that only [private validation](#releases-from-the-private-fallback) passed. |
| `--watch`                  | Dispatch, then [track the release](#tracking-a-release) until it finishes.                  |
| `--interval-ms <ms>`       | Time between polls with `--watch`. The default is 15000.                                    |
| `--timeout-ms <ms>`        | Time limit for `--watch`. The default is 2700000 (45 minutes).                              |

`--watch` cannot be combined with `--dry-run`. A usage error with `--watch` exits 2 and a refused cut exits 1, both without dispatching anything. After the dispatch, the exit status is the one that `pnpm release:status` gives.

A dispatch from the GitHub UI cannot skip these CI checks. Before the `release` job configures signing or runs `scripts/release.ts`, it checks that `commit_sha` is a full lowercase SHA, is the commit that was dispatched, and is still the `origin/main` tip. It then repeats the CI check. If `main` moves first, the job fails: wait for CI on the new tip and dispatch again.

## Tracking a release

```sh
pnpm release:status [tag] [--json] [--watch] [--interval-ms <ms>] [--timeout-ms <ms>]
```

This command only reads from GitHub. It needs a `gh` login that can read `vulcancodehq/foreman`, `vulcancodehq/foreman-public` and `vulcancodehq/foreman-sandbox`. It reports six stages, each with a status, a detail and a link:

| Stage              | Source                                                                                       |
| ------------------ | -------------------------------------------------------------------------------------------- |
| `release`          | The `release.yml` run.                                                                       |
| `build-binaries`   | The public build and its three targets, or the private build with `local_fallback`.          |
| `publish`          | The GitHub Release, its assets and its [state records](#release-state-records).              |
| `verify-candidate` | The sandbox run for the current request ID and its jobs, including a docs-only exemption.    |
| `promote-release`  | The [`promote-release.yml`](#promotion-to-latest) run.                                       |
| `artifacts`        | The sandbox run in the [artifact viewer](https://foreman-artifacts.vulcancode.dev/releases). |

Without a tag, it picks the first of these that exists: the release of an active `release.yml` run or the newest draft intent, the newest active held prerelease, the newest candidate record that is not older than `latest`, the `latest` release. A new `release.yml` run has no tag until it records its draft intent. Until then the command exits 2 with a link to the run, unless a draft intent already exists. Every report also lists the active held prereleases (`held_prereleases` with `--json`).

A held prerelease is active until a newer release becomes `latest` and supersedes it. If the candidate record of `latest` is still `held_prerelease`, because someone edited the release by hand, it supersedes nothing. To see a superseded prerelease, pass its tag: the report shows it as `held` and lists it.

The release state is one of:

- `in_progress`: a workflow is running, or the previous one finished less than 10 minutes ago and the next has not started.
- `promoted`: the release passed promotion, or was published before the state records existed.
- `bypassed`: the release was published with the [promotion gate](#release-promotion-gate) off.
- `held`: the release is still a prerelease and nothing is running to promote it.
- `failed`: the release, build, publication or promotion failed or stopped.

`--watch` polls until the state is no longer `in_progress`. On an interactive TTY it updates the status block in-place with live elapsed timers; when stdout is not a TTY it prints each state change. With `--json` it prints only the last report. The exit status is:

- `0`: `promoted` or `bypassed`, or `in_progress` without `--watch`.
- `1`: `held` or `failed`.
- `2`: a usage error, a failed GitHub request, a release that cannot be found, or a `--watch` timeout.

## Retrying verification for a held prerelease

When `verify-candidate` fails on a transient error or a request ID expires, you do not need to cut a new release or rebuild native binaries. Reauthorize the held prerelease and dispatch a fresh verification run:

```sh
pnpm release:retry [tag] [--dry-run] [--watch] [--interval-ms <ms>] [--timeout-ms <ms>]
```

Without a tag, it picks the newest active held prerelease. It refuses (exit 1) without dispatching if there is none, or if the tag is not a `held_prerelease`, is superseded by a newer `latest` release, is not a published prerelease on GitHub, or already has an active publication, verification or promotion workflow. Otherwise it dispatches `release-binaries.yml` with `reauthorize_only=true`, and with `--watch` it tracks the renewal through verification and promotion.

## Releases from the private fallback

The [offline macOS suite](testing.md#offline-macos-suite) runs only in the public repository. When `ci.yml` validates in the private repository instead, because `MIRROR_CI_ENABLED` is `false` or a dispatch sets `local_fallback=true`, `check` still reports main health but `mirror-ci` is skipped, so `release.yml` refuses the commit.

To release without the macOS suite, authorize it explicitly after the private run passes:

```sh
gh workflow run ci.yml --ref main -f local_fallback=true
pnpm release:cut --allow-fallback-release
```

`--allow-fallback-release` sets the `allow_fallback_release` input. It accepts a skipped `mirror-ci` only when `check`, `changes` and `repo-checks` all succeeded and no other job failed. Add `--local-fallback` to also build the native binaries in the private repository.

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

Before creating a tag or pushing release refs, a full distribution preflight checks the local release commit—including the new `CHANGELOG.md` copied into the distribution—with the same generator and content policy. On refusal, it restores only its local metadata changes while the candidate is still clean; no tag, pushed release commit, or GitHub release assets are created. Correct the fragment in a later source commit, then [cut the release](#cutting-a-release) again.

During publication from the signed tag, the job verifies the tag and release diff (only `package.json`, `CHANGELOG.md`, `Cargo.toml`, and `Cargo.lock` may differ from the checked parent), records the [draft intent](#release-state-records), creates a draft GitHub Release, generates the format-2 native distribution (`components.foreman.distribution: "native"`), packs it into `foreman-distribution-X.Y.Z.tar.gz`, computes its SHA-256 checksum, and uploads the exact 3-asset set:

- `foreman-distribution-X.Y.Z.tar.gz` and `foreman-distribution-X.Y.Z.tar.gz.sha256`.
- `release.json`, byte-identical to the compatibility receipt inside the archive.

Each checksum contains `<sha256>  <asset-name>`. The archive has one top-level `foreman-distribution-X.Y.Z/` directory. All assets are uploaded with `--clobber` while the release is a draft; a refreshed release lookup must show exactly those three names before finalization. Both the initial lookup and refreshed reconciliation start at page 1 of the REST releases listing using the release App credentials, so interrupted drafts remain visible. Each subprocess requests one page of 100 releases and projects only the unfiltered page count and each matching release's identity, publication state and asset metadata before returning output. Lookup continues through pages without a match and past the first match until a short page (including an empty page after a full final page), refusing duplicate tags on any page. Historical release notes never enter the captured output. Missing or stray assets stop finalization. A retry completes the same tag without version drift or duplicate names; archive bytes may differ on retry, and the archive and checksum are replaced together. The verified draft updates the draft intent with its release ID and asset digests. The release script skips published releases and older tags.

`release.yml` calls `release-binaries.yml` with the signed private tag. The private `mirror-build` job uses `MIRROR_PUSH_TOKEN` to copy the tagged tree to `vulcancodehq/foreman-public` under the same tag name. For an existing mirror tag, it checks that the tag has the same tree. It then dispatches a build with the tag as input.

The public [build-binaries.yml workflow](../.github/workflows/build-binaries.yml) compiles and smoke-checks the native binaries on `macos-15`, `ubuntu-24.04`, and `ubuntu-24.04-arm`. It stages deterministic `.tar.gz` bundles, each with a `share/foreman/THIRD_PARTY_NOTICES.md` generated offline from the target's crates, and retains the three target artifacts for one day.

The build runs only from `workflow_dispatch` on the public `main`, and checks out the mirror tag. GitHub lets a run read only the caches of its own ref and the default branch, so a run on a tag could not reuse the cache of an earlier release. On `main`, each release reads and updates one `Swatinem/rust-cache` entry per target.

The run's commit is therefore the public `main` commit at dispatch, not the tag commit. `mirror-build` finds the run by workflow, event, branch and its title, `Build Native Binaries <tag>`, and records its commit as `mirror_run_head_sha`. The title separates the builds of two tags that run on the same `main` commit.

The private `publish` job runs only from `main`. It checks out `main`, fetches the requested tag as Git data, and verifies the signed tag against the release key pinned on `main`. It never runs scripts from the tag or trusts a key that the tag supplies. It also requires the tag on GitHub to be the verified tag object, and checks that again immediately before it publishes.

Before it uses a public build, the job checks that:

- The public tag resolves to the expected commit, and that commit has the same tree as the signed private tag.
- The run used `build-binaries.yml` with the recorded `main` commit, the expected event and the title of this tag, and its first attempt succeeded. GitHub lists artifacts per run, so a re-run could mix attempts. Start a new build instead of re-running one.
- The run has exactly one unexpired `native-<target>` artifact with a SHA-256 digest for each target, from that run and commit.

It downloads each artifact by ID, compares the ZIP with its digest, and extracts only the expected archive and checksum. It records the run, its commit, the tag commit, artifact IDs and digests as build provenance.

To build in the private repository, set `MIRROR_CI_ENABLED=false` or dispatch `release-binaries.yml` with `local_fallback=true`. Use the fallback for repairs of drafts whose tags were cut before the public build workflow was added. The private matrix retains `CI_MACOS_RUNS_ON`, `CI_RUNS_ON`, and `CI_LINUX_ARM_RUNS_ON` routing for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu` respectively.

With either build path, `publish` verifies the native checksums, checks each archive against its own manifest and the reviewed notices with `native-release.ts verify-release`, and renders `SHA256SUMS` and `foreman.rb`. It reads the notices inventory and the Homebrew template from the verified tag, so a later change on `main` does not affect an older tag. Then `publish-release.ts` handles the release by its state:

- **Draft.** It requires a verified [draft intent](#release-state-records) for the same signed tag and release ID before it uploads anything. It uploads the eight native assets with `--clobber`, requires exactly the 11 expected assets, and compares the native assets with the build and the distribution with the draft intent. It saves everything it verified in the draft intent. By default, it then publishes the draft using `--draft=false --prerelease --latest=false` and writes the [candidate record](#release-state-records).
- **Published.** It never uploads assets to the release or edits it. If all 11 assets match the build and the release state records, a retry succeeds. If any asset is missing, extra or different, the job fails: release a new version instead. This holds whether or not GitHub Immutable Releases is enabled for the repository.

Repair assets only on a confirmed draft, and always dispatch `release-binaries.yml` from `main`. Do not dispatch it with an older tag as the workflow ref: older versions of the workflow replace assets on published releases.

Releases published before the release state records existed have no records under `refs/foreman/release-state`. `publish-release.ts` does not support them: a retry and `reauthorize_only` both refuse them without changing anything. Verify such a release independently, using its signed tag, its `.sha256` files and the asset digests that GitHub reports.

With the promotion gate enabled, `dispatch-verification` sends `verify-candidate` to `vulcancodehq/foreman-sandbox` after native publication succeeds. `release.yml` sends it for its own releases, and `release-binaries.yml` sends it when you dispatch that workflow directly. The dispatch includes the candidate tag and request ID, and enables promotion. The Release App must be installed on the sandbox repository with contents write access for the dispatch. The sandbox selects and runs the required Tier 3 suites, then uploads its evidence. It cannot change a release: [a separate workflow in this repository](#promotion-to-latest) checks the evidence and promotes the candidate. A failed verification leaves the candidate as a prerelease.

To rotate the key, create a new date-suffixed `RELEASE_SIGNING_KEY_YYYY_MM` environment secret and a PR replacing the pinned `.github/release-signing.pub` value and workflow reference. Register the public key as an SSH signing key on the founder's account. Before you merge that PR, finish pending publications and promote or abandon held prereleases: `publish` accepts only tags signed with the key pinned on `main`. Do not move tags or edit package versions by hand.

If the `release` job fails before it pushes the tag, re-run that job or [cut the release](#cutting-a-release) again. If it fails after the push, a re-run is refused, because the release commit is now the `main` tip. That commit has `[skip ci]`, so validate it first and, when that run passes, dispatch `release.yml` for it directly:

```sh
gh workflow run ci.yml -R vulcancodehq/foreman --ref main
gh workflow run release.yml -R vulcancodehq/foreman --ref main -f commit_sha=<release commit SHA>
```

If `MIRROR_CI_ENABLED` is `false`, `ci.yml` validates only in the private repository, so `release.yml` refuses the release commit by default. If the founder approves [releasing without the macOS suite](#releases-from-the-private-fallback), add `-f allow_fallback_release=true` to the `release.yml` dispatch.

`pnpm release:cut` does not dispatch this recovery, because the release commit has no unreleased changes. The script fetches tags and finishes pending publication before planning a new version. Re-run `dispatch-verification` if the dispatch request fails. A private repository on the current organisation plan cannot use `actions/attest-build-provenance`; asset verification relies on the signed commit and tag and release SHA-256 checksums.

A request ID expires 48 hours after it is issued. To renew it for a held prerelease, run `pnpm release:retry vX.Y.Z --watch` or dispatch `release-binaries.yml` with `reauthorize_only=true`:

```sh
gh workflow run release-binaries.yml -R vulcancodehq/foreman --ref main -f tag=vX.Y.Z -f reauthorize_only=true
```

The renewal needs no build and no build artifacts. It compares the signed tag, the release, all 11 assets and the baseline with the candidate record. Then it issues a new request ID and sends `verify-candidate` with that ID. Use it also when the release run can no longer be re-run. It changes and sends nothing if the release is already promoted or the promotion gate is off.

## Promotion to latest

[`promote-release.yml`](../.github/workflows/promote-release.yml) is the only workflow that turns a held prerelease into `latest`. It runs only from `main`, and shares the `foreman-release-main` concurrency group with `release` and `publish`. After a successful run, the sandbox either dispatches it or prints the command:

```sh
gh workflow run promote-release.yml -R vulcancodehq/foreman --ref main \
  -f candidate_release=vX.Y.Z -f request_id=<uuid> -f sandbox_run_id=<id>
```

Add `-f dry_run=true` to run every check and print the plan without writing anything.

The job uses the `promote` environment. Restrict that environment to the `main` branch, and store only `SANDBOX_EVIDENCE_READ_TOKEN` in it: a token with read access to Actions in `vulcancodehq/foreman-sandbox` and to nothing else. The environment holds no signing key and no Release App key. The job sends the sandbox token only to the sandbox repository. It writes to this repository with its own `GITHUB_TOKEN`. It fetches release tags as Git data, and never checks out or runs candidate code.

### Checks before either route

Every promotion passes the same checks first:

- The tag is signed by the key pinned on `main`, and GitHub still serves that tag object.
- The candidate record is `held_prerelease`, records an immutable release, and matches the signed tag. Its request ID is the requested one, has not expired, and has no promotion record.
- The candidate record has a baseline. A first release has no earlier version to upgrade from, so [promote it by hand](#release-promotion-gate).
- The sandbox run is the first attempt of `verify-candidate.yml` on `main`, dispatched and triggered by `vulcan-release[bot]`, and it succeeded. No job was cancelled, and `triage` and `evidence` succeeded. The job waits up to 60 seconds in total for the run to finish. It reads the run again after it downloads the evidence, and stops if the run was started again.
- The run has exactly one unexpired `verification-evidence` artifact. Its ZIP matches the digest that GitHub reports, and contains only `evidence.json`.
- The evidence agrees with what GitHub reports about the run. It asks for promotion, simulates no failure, and names the same release, baseline, request ID and manifest digest. The manifest digest covers the signed commit, the tag, all 11 assets and the baseline.
- The sandbox selected its suites automatically and did not skip the upgrade. Its declared Playwright setup flag matches whether it selected `visual-qa-and-pr-check`.
- The sandbox used an impact evaluator from the first-parent history of `main`, and neither the evaluator nor the impact map has changed on `main` since then. If one has changed, [renew the request](#signing-and-publication) to verify the release again.

The job also evaluates `verification/impact-map.yaml` itself, with the map and crates on `main`, over the changes from the baseline to the signed release commit. A candidate therefore cannot exempt itself.

### Routes

The evidence must then prove exactly one route:

- **`exemption`**: `tier-3` was skipped, and there is no execution or cleanup receipt. Both evaluations require no suites and have no unmapped files.
- **`live_run`**: `tier-3` succeeded. The selected suites include every suite that either evaluation requires. All of them ran in order and passed, with at least one assertion each and no failures. Delegated acceptance passed if `visual-qa-and-pr-check` ran. The sandbox tested the recorded archives, observed the expected versions, and cleaned up. If either evaluation has an unmapped file, the run must include every suite in the impact map.

Anything else leaves the release held.

### Final check and update

Immediately before the update, the job reads the baseline, the release, its 11 assets, the tag and the candidate record again. The release must still be an immutable prerelease. The job then clears the prerelease flag and sets `latest` in one request, confirms that GitHub reports this release as `latest`, and records the promotion.

If the job stops between the update and the record, it fails and says that the release may already be `latest`. The candidate record stays `held_prerelease`, and a retry refuses to continue because the release is no longer a prerelease. Compare the release with its candidate record by hand.

In `vulcancodehq/foreman-sandbox`, `reconcile-holds.yml` reads the release state records on a schedule. It reports overdue drafts, releases that stay held, and a `latest` release whose record is still `held_prerelease`.

## Release state records

Publication keeps private JSON records under the Git ref `refs/foreman/release-state` in `vulcancodehq/foreman`. The ref is outside branches and tags, so an update starts no workflow and never reaches the public mirror. Any caller with `contents: read` can read it. Only the publishing and promotion jobs write it. Each update is one commit on top of the previous one, and a writer that loses a race reads the new state and tries again.

- `drafts/<tag>.json` is the draft intent. GitHub shows drafts only to callers with push access, so this record lets a read-only job find an overdue draft. A retry keeps `created_at`. Its status changes in this order:
  - `draft_pending`: the `release` job writes it before it creates the draft.
  - `draft_ready`: the `release` job verified the three distribution assets. `publish` refuses a draft that never reached this status; [recover the `release` job](#signing-and-publication).
  - `publish_pending`: `publish` verified the draft and is about to publish it. The record adds all 11 assets, the baseline, the build provenance and whether the promotion gate was off.
- `candidates/<tag>.json` is the candidate publication record. The commit that adds it also deletes the draft intent. It holds the signed commit, tag and tree, the release ID, the ID, size and SHA-256 of all 11 assets, the build provenance, the publishing run, and a request ID that expires after 48 hours. Its status is `held_prerelease`, or `bypassed_latest` when the promotion gate is off. Promotion changes `held_prerelease` to `promoted`.
- `promotions/<request_id>.json` is the promotion record. The commit that adds it also marks the candidate `promoted`. It holds the release ID, the manifest digest, the route, the sandbox run, the evidence artifact ID and digest, and the promoting run. A request ID that has this record cannot be used again.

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

Set the `RELEASE_PROMOTION_GATE` repository variable to the exact lowercase value `false` to publish new drafts directly as `latest`, skip `dispatch-verification`, and dispatch a best-effort asynchronous `sync-viewer` event to `vulcancodehq/foreman-sandbox` so the artifact viewer refreshes without waiting for the scheduled sync.

```sh
gh variable set RELEASE_PROMOTION_GATE --body false --repo vulcancodehq/foreman
```

The gate is enabled for every other value, including an empty or unset variable. Delete the variable or set it to `true` to re-enable sandbox verification.

```sh
gh variable delete RELEASE_PROMOTION_GATE --repo vulcancodehq/foreman
gh variable set RELEASE_PROMOTION_GATE --body true --repo vulcancodehq/foreman
```

The gate applies only when a draft is published. Turning it off does not promote a prerelease that is already held, and a retry of that release skips `dispatch-verification`. To promote it, run [`promote-release.yml`](#promotion-to-latest).

Editing the release by hand skips every check and leaves the candidate record `held_prerelease`, which the sandbox reports as an incident. Do it only for a first release, or when the workflow cannot promote a release that you verified yourself.

```sh
gh release edit vX.Y.Z --repo vulcancodehq/foreman --prerelease=false --latest
```

## Versions and compatibility

Foreman releases coordinate the native Rust binaries (`foreman`, `pair`, and the control-plane/sidecar daemons), Pair plugin assets, and workflow skills under one signed tag and compatibility receipt. Foreman uses SemVer. `package.json` and `Cargo.toml` share the managed Foreman version; only release automation bumps them. Preview the committed branch with `pnpm release:preview`.

`foreman --version` lists the CLI, supported contract version, and snapshot format versions it reads. Snapshot writers should check `snapshotFormats` from `foreman --version --json` before calling `lint --snapshot`, instead of relying on a minimum release or lint's stderr. Each release supports the contract versions it lists. A repository on a newer contract needs a newer foreman. Adding support for a new contract version takes at least a minor release; a change that makes a conforming repository fail lint needs a new contract version under [contract §10](../contract/CONTRACT.md#10-versioning).

The versioned interfaces have separate owners: tracker contract and snapshot format schemas live in `contract/` (enforced by `crates/foreman-contract`); Pair config, launcher, and QA schemas live in `packages/pair/` (enforced by `crates/pair-cli` and `crates/foreman-qa`); verification recipes use `checks.json` version 1, validated by `crates/foreman-diagd`. Use `foreman --version --json` for contract and snapshot support, `claude plugin list --json` or `agy plugin list --json` for the installed Pair version, and `pair config show --json` with `PAIR_LAUNCHER_FILE` to validate a launcher. Unsupported versions or shapes are refused rather than coerced.

Each workspace package's `interfaces` metadata declares its providers, executable probes, and requirements; it never replaces runtime capability checks. A copied publisher skill can still use `--foreman <bin>`, and Foreman lanes use the installed Pair plugin and native `pair` binary through `PAIR_LAUNCHER_FILE`. A tracker change updates `CONTRACT.md`, its schema, `crates/foreman-contract/src/lint/mod.rs`, and a fixture together under contract §10. The private `@vulcancodehq/foreman-contract` package exports documents and schemas for workspace consumers without changing the published Foreman surface.
