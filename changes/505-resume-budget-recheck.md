# perf(lanes): recheck the resume attempt budget without snapshot loads under the ledger lock

## What changed

Live resume loads one full snapshot before taking the ledger lock. Both locked attempt-budget rechecks reuse it and refresh only the resumed issue's body when retry rulings are consulted.

## Why

Full snapshot loads held the ledger lock long enough for concurrent writers to time out. A fresh issue read still refuses a retry when its ruling has been removed.

## Decisions

Keep both locked rechecks, including the reservation check after stopping and archiving. Authority and ledger data remain fresh; goal hierarchy uses the pre-lock snapshot, matching launch. Founder retries and lineages below the automatic attempt limit need no ruling read. Null or mismatched issue reads retain the original ruling; read errors preserve the existing failure paths. Launch is unchanged.
