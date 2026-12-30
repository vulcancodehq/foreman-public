# fix(foremand): count only the reviewer App's Pair review checks

## What changed

Webhooks and delta sync now store the numeric GitHub App ID of each check run. Everything in `foremand` that reads `Pair review` uses one rule: only runs named exactly `Pair review` from the configured Reviewer App count, and the one with the highest ID decides. This covers automatic arming, the `rearm` sweep, the direct merge of an already clean PR, `pr-ready`, `pr.status`, Visual QA, held acceptance gates, lane wakes, pull request attention, `reconcile` and the PR-only hand-back.

## Why

The readers did not check who reported `Pair review` and disagreed on letter case and on which of several runs wins. A run from another App, or a stale one, could count as an approval or hide a real one.

## Decisions

- An unknown Reviewer App, a run without an App ID and a run from another App never count, neither as an approval nor as a failure.
- Runs that share the highest ID, or have none, must all pass. One pending run keeps the review pending, and any other result rejects it.
- Checks stored before the upgrade have no App ID. A newer stored run of the same issuer keeps the review pending, because its result is unproven, and a stored approval counts again only after the next sync of that head's checks or a new `Pair review` delivery.
- A webhook replaces a stored run only when the run ID matches, or when the name, issuer and App ID all match. A stored check without an App ID therefore stays until the next sync of that head's checks.
- A fetched list of checks is discarded when another check update for that pull request was applied while the list was being read. Otherwise it replaces the stored list. A discarded list is fetched again, at most twice, and then left to a recovery sync.
- Reviews fetched with a discarded list still apply, except when they would clear the last request for changes. Those wait for a list that applies, so that the pull request is never armed on outdated checks.
- When `Pair review` is required, automatic arming checks the stored approval again right before it arms. A review requested again in the meantime stops it.
- The snapshot schema is unchanged. The App ID is stored only in `foremand`'s own pull request row.
