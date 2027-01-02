# feat(foremand): show the evidence of scheduled checks in comments, Bugs and check show

## What changed

Schedule and result comments of scheduled checks now show a headline above collapsed details: the signed terms, and after a result the verdict, its time, the schedule link and each assertion beside its observed value. Target summaries and filed Bugs list the same evidence, and `foreman check show` prints it in fields. Record formats and `--json` output are unchanged.

## Why

The comments showed one line and kept the terms and values of a check inside encoded markers, so nobody could audit a check on GitHub.

## Decisions

- Literals are escaped visibly, for example as `\u0060`, so a signed value can neither leave its code span nor look like another value.
- `foremand` refuses to post a text whose number of ledger record markers is not the expected one.
