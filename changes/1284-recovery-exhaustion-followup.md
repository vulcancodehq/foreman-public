# feat(recovery): delegate exhausted recovery follow-ups

## What changed

Attempt budgets expose `attempts_exhausted` when automatic and delegated credit are spent, excluding host limits, unresolved starts and invalid recovery claims. The coordinator can record a changed-premise replacement or independent split through `decide --action recovery-followup` before filing it, inside or outside a recovery stop. Appending its receipt through `issue-write --append-decision` refuses.

## Why

Covered recovery follow-ups previously parked for the founder after attempts ran out. The coordinator now follows existing authority checks while dropping work stays founder-only and replacements retain the exhausted lineage's budget.

## Decisions

Keep the output version by adding an optional schema property that producers always emit. Reuse the existing decision authority enforcement and replacement lineage rules; add no retry credit or launch behavior. Exhausted-work choices require an own past lane attempt and continue existing decisions or replacement holds across restarts instead of filing another replacement.
