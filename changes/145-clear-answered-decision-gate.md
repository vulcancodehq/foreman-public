# fix(coordinator): clear needs: decision when recording the founder's answer

## What changed

The coordinator now re-reads the issue after recording the founder's answer and removes `needs: decision` when the dated headings show no open decision remains.

## Why

Contract §6.3 requires whoever records the answer to clear the decision gate so the issue can proceed.

## Decisions

Only `needs: decision` is removed. The founder-controlled and person-only gates remain untouched.
