# fix(lanes): exempt transient transport exits from attempt budgets

## What changed

Record network and transient GitHub publication failures as uncharged exits within the existing shared limit of five model host or transport failures. Resume evidence and lane output distinguish their kinds and select transport recovery before repeated causes.

## Why

A failed Pair publication could consume the automatic attempt budget even after the lane completed its work and passed checks. Evidence now comes from the last push command in the transcript, or terminal harness errors without a valid result; ordinary lane failures stay charged.
