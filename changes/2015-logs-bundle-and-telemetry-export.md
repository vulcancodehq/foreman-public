# feat(observability): add unified foreman logs, local debug-bundle, and metadata-only telemetry export

## What changed

- `foreman logs review` and `foreman logs qa` show the transcript of one review job or Visual QA assessment, by ID, issue or pull request. They can narrow it by round, reviewer or scenario.
- `foreman debug-bundle` collects the lane logs, reviews, assessments and transcripts of an attempt, issue or pull request in a new private directory. It scrubs all text again, stays within `--max-bytes` and lists in `manifest.json` what is missing.
- `foreman telemetry export` writes one JSON line per lane generation, review job and assessment, newest first. Every value is a number, a validated ID or a word from a fixed list, apart from the repository name, which `--scrub-repo-names` replaces.
- The commands accept only a daemon that runs under the expected account, and hold one page of each listing or transcript at a time.

## Why

The daemons already recorded this history, but reading it took hand-written socket requests. Comparing models on another host needs data that cannot carry private text.

## Decisions

- Without `--tail`, `logs review` and `logs qa` show the whole transcript, as `logs lane` does.
- The sidecar sockets and UIDs use the variables that `pair` already reads, such as `PAIR_REVIEWER_SOCKET`, so an installation is described once.
- An export goes on only without a daemon that is not installed or not running. Any other failure ends it, because an unattended export would otherwise lose a whole kind of record unnoticed.
- A bundle also goes on without a daemon that refuses or times out, because it is meant for examining a broken one. Neither command goes on when a daemon runs under an unexpected account.
- `--out` accepts no links in its path, apart from those of the system itself, so private data cannot end up elsewhere.
- A bundle writes transcripts last and lane logs at the very end, because they are the largest and would otherwise use up the limit.
- A bundle never infers which attempt a review belongs to. It reports `exact`, `ambiguous` or `unknown` from the IDs in the records.
- An unknown state, scope or verdict is exported as `other`, like an unknown error code, so that it differs from a missing one.
- Secondary reviewers are exported as numbers derived from their IDs. The export then has to remember no IDs, and a reviewer has the same number in every export. Someone who guesses an ID can confirm it.
