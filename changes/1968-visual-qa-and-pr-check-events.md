# feat(supervision): explain Visual QA and PR-check holds and default results

## What changed

- A pull request head that waits for an unreachable `foreman-qad` or `foreman-diagd`, or for an answer that `foremand` does not know, gets one `visual_qa_held` or `pr_check_held` per reason. Retries and restarts add none. Reports about an earlier head or a closed pull request are ignored.
- The last failed Visual QA attempt for a head sends one `visual_qa_held` saying that no further attempt will start.
- `acceptance_gate_held` waits until `Pair review` has finished and no Visual QA retry is due.
- `visual_default_result` carries the scenarios, run and blocking reason from `foreman-qad`, with at most eight findings across all scenarios. It is sent even if the GitHub check was announced first.

## Why

An outage or the end of the retries was visible only in the `foremand` log, gates that only waited for review looked like work, and a failed default-branch run did not say what it found.

## Decisions

- Announced holds and gates that still wait are part of the saved watch state of the repository, so no migration is needed.
- The first failed call announces the outage. The reason text stays the same however the fault shows.
- `findings` and `findings_omitted` are optional, so older events and an older `foreman-qad` stay readable.
