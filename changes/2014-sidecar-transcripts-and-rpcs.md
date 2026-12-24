# feat(observability): add scrubbed sidecar transcripts, pre-capture QA summaries, and founder read RPCs

## What changed

- `foreman-reviewerd` keeps the scrubbed output of each review and discussion job in one transcript of up to 16 MiB. Split reviewers, the verifier and retried discussions share it. The job also records its harness, model, effort, phase times and how complete the transcript is.
- `foreman-qad` records every `qa.assess` call and its screens before it captures anything, and updates each screen when its worker ends. A failed capture, a failed model run or a cancelled call stays in the history after a retry. Its transcripts hold capture summaries and model output, up to 4 MiB per call.
- The founder reads both through `reviewer.list_jobs`, `reviewer.transcript`, `qa.list_assessments`, `qa.assessment_detail` and `qa.transcript`. Lanes get `forbidden`, and so does any caller on `qa-lane.sock`.
- `reviewer.review`, `reviewer.discuss` and `qa.assess` accept `corr_issue` and `corr_attempt_id` from the founder. `foremand` sends them with an assessment when exactly one lane worked on the pull request.
- Each minute, the sidecars remove transcripts that are older than 14 days or exceed 1 GiB in total. They remove assessments and review phase times after 90 days.

## Why

Both daemons parsed the output of their models and then dropped it, and a QA run that failed early left no trace. Finding out why a review was slow or a capture failed needed `sudo` access to the service accounts.

## Decisions

- Output is transcribed when a process ends. Following a running process would need changes to the shared subprocess runner.
- A cancelled job reports its transcript as `partial` or `unavailable`, never as complete, because the runner discards the output of a process that it stops.
- An unterminated last line is dropped unless it is a complete JSON document, because a reader that stopped early looks the same as the end of the output.
- An interrupted assessment has no end time, so its retention counts from its start.
- Transcript records about how a step ended hold codes and exit statuses, not error texts. Error texts can quote output that the scrubber discarded. Callers still get them.
- A known secret that spans several lines is hidden line by line. If hiding a secret would break a JSON line, for example because it is a number, the whole line is hidden. This also applies to lane logs.
- If `foreman-qad` does not know the lane hint, `foremand` sends the assessment again without it. Any other refusal is final. Without this, a `foreman-qad` that an interrupted upgrade left behind would never assess that head.
