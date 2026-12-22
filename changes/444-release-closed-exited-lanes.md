# fix(lanes): release exited and handed-back lanes whose issue closed without a merge

## What changed

Plain verify releases stopped, exited and handed-back lanes when their issue is closed without a merged closing or result-named PR. It preserves the locked status and attempt recheck, records the previous status in the journal, and keeps failed lanes held for the founder. Command documentation and coordinator startup instructions name the released statuses.

## Why

Exited and handed-back lanes previously remained in local records after their issues closed.

## Decisions

The journal owns the shared released-status list for both verification and journal validation. Upgraded readers accept existing stopped transitions and new exited and handed-back transitions. Older versions reject the new transitions; a downgrade needs those local journal lines removed by hand.
