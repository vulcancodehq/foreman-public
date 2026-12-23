# feat(release): add dedicated main-only release promotion gate

## What changed

`promote-release.yml` promotes a held prerelease to `latest`. It runs only from `main`, in a `promote` environment that holds one read-only token for `foreman-sandbox`. It checks the signed tag, the candidate record and the sandbox run, reads the sandbox evidence as data, and evaluates the impact map on `main` itself. The evidence must prove either a verified exemption or a complete live run. `dry_run` runs every check and writes nothing.

Immediately before the update it checks the baseline, the release, its assets and the records again. It then confirms the new `latest` release, and commits `promotions/<request_id>.json` together with the `promoted` candidate record. Each request ID works once.

`triage-impact.ts` accepts `--map <file>`, so a caller can evaluate a range with a trusted impact map.

## Why

The sandbox tests candidate code, so it should not hold a token that can change production releases. A green sandbox run also did not prove which release, assets or suites it had tested, or that anyone had asked for a promotion.

## Decisions

Unmapped files never qualify for an exemption. They do not block a live run that includes every suite, because dependency and impact map changes are always unmapped.

Promotion always requires an immutable release. `GITHUB_TOKEN` cannot read the repository's Immutable Releases setting, so the job does not depend on it.

Automatic promotion needs an approved baseline. A first release has no earlier version for the upgrade suite, so it is promoted by hand.

The evidence names the commit of `main` whose impact evaluator the sandbox used. The promoter refuses a commit outside the first-parent history of `main`, or one with a different evaluator or impact map. `main` can otherwise advance between the two runs.

The sandbox requests promotion from its own last job, so the promoter waits up to 60 seconds for that run to finish. The limit includes the time that each read takes.

If promotion stops after the release update and before the record is committed, the job fails and does not repair the state. A retry cannot prove that its own request moved `latest`.
