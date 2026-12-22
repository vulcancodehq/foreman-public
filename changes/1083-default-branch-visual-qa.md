# feat(visual-qa): assess newly certifiable default-branch scenarios

## What changed

Watch schedules a separate, commit-pinned Visual QA run when a merged commit first makes a scenario certifiable. Results persist independently of PR QA, and non-passed scenarios produce a deduplicated founder alert naming the commit, verdict and assessment run.

## Why

Existing design debt should become visible when acceptance captures become certifiable, before unrelated UI work inherits the findings.

## Decisions

Use the merged PR as the shared QA slot owner. Compare structural certification at the first parent and merged commit, with live reference coverage only for new candidates. Default-branch assessments publish no GitHub checks or reviews and do not affect health or release recovery. Deduplicate notifications by the finished ledger run so later attempts can add findings; include mechanical failure reasons even before any assessment. Busy slots wait for observed free capacity, automatic retry holds stay in-session, exhausted holds reach the founder, and live default runners block upgrade.
