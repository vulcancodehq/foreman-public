# fix(webhook): answer Pair review deliveries before GitHub times out

## What changed

- A pull request event starts a Visual QA pass only if it is the first that `foremand` sees for the PR, or if the head, base or closing issues changed. `synchronize` and `reopened` always start one. So does an edit of a PR without closing issues, because its `Refs` lines can name another issue. A label change or a repeated `opened` with the same values no longer repeats the pass that a `Pair review` delivery then waits for.
- `check_run`, `status` and `check_suite` deliveries and catch-up now order arming the same way. If `Visual QA` is a required check, `foremand` runs the pass first and arms afterwards. Otherwise it does both at the same time.
- Each of them attempts the arm that it owes once. A refusal by GitHub is final, even if a catch-up made the attempt while the delivery was still running its pass, or if `foremand` could not store the result. An attempt that fails before GitHub decides stays owed, and a catch-up repeats it.
- An arm that a Visual QA pass triggers is now stored before the attempt. Before, a failed read lost it. If storing it fails, the next catch-up stores it.
- Visual QA and arming make independent GitHub and QA daemon reads at the same time instead of one after another.
- The local conflict check of a pull request event runs beside its Visual QA pass instead of after it.

## Why

GitHub gives up on a webhook after 10 seconds. On a hosted runner, `foremand` took longer than that to answer a `Pair review` success, so GitHub recorded a failed delivery although both checks were published.

## Decisions

- The response is still `200` with the same body, sent after the Visual QA pass and the arming end.
- The arm that a check causes is still stored in the same transaction as the check, so it survives a restart.
- Arming stores the closing issues that it reads from GitHub. A pass over UI changes therefore waits for the arm that its delivery owes before it chooses screens, so the first assessment covers every closing issue.
- A catch-up can take the owed arm before the gate passes and find that nothing may be armed yet. The pass then owes the arm again. It does not if an arm parked the lane or was refused while the pass ran. `foremand` keeps the last such arm of each open PR in memory, and any arm that it could not store yet. A crash loses both, so a refusal whose result was not stored can be repeated after a restart.
- An event for a PR that only a founder command has stored still starts a pass, because no webhook or sync has run one.
- A comparison that GitHub truncates, or a head repository that is not this one, still withdraws a pass, even if the read made beside it fails. A comparison or repository read that itself fails changes no check and is retried.
