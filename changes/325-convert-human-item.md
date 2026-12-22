# fix(coordinator): convert a needs: human item to agent work on the founder's ruling

## What changed

The coordinator skill lets the coordinator remove `needs: human` and set `spec: draft` in one `foreman issue-write` call, after it records the founder's ruling that the item becomes agent work. It still never removes `needs: human` otherwise, nor `needs: approval`, `foreman: hold` or `foreman: paused`.

## Why

After the founder chose an option on a `needs: human` item, the coordinator asked the founder to swap the labels by hand, although `foreman issue-write` already allows both writes.

## Decisions

Only the founder's own message in the current session authorizes the conversion, as for a decided founder step. A recorded Decision heading or other tool text alone does not.

An issue with sub-issues is never converted, because contract §3 may require its gate. The remaining work is filed as a new agent sub-issue instead.
