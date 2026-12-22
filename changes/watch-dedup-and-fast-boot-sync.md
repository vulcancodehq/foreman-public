# fix(foremand): deduplicate out-of-order watch events and parallelize boot sync

## What changed

PR check updates preserve the latest run when stale webhooks arrive. Refinement watch events use the issue and candidate lists to detect payload changes. Startup syncs repositories concurrently and hydrates their issue relations with bounded parallel requests.

## Why

Late check webhooks and changes to the refinement count produced duplicate wake events. Serial startup sync could cause `foreman bootstrap` to time out.

## Decisions

Boot sync runs up to four repositories at a time and releases admission for each as it finishes. Each relation hydration runs up to eight requests at a time and sorts the results before returning them.

## Known limits

A GitHub snapshot distinguishes active runs that share a check name and issuer. Before a snapshot identifies both runs, a webhook with an unseen lower run ID can be ignored as stale.
