# fix(cli): honour PAIR_RELAY_UID in relay-gh

## What changed

`foreman relay-gh` reads `PAIR_RELAY_UID` as the expected UID of the relay socket peer. An empty, non-numeric or out-of-range value exits `2` before the CLI connects. When the variable is unset, the expected UID is resolved as before.

## Why

`pair push` already honoured the override, so a relay on a custom `FOREMAN_RELAY_SOCKET` under another account worked for `pair push` and failed for `relay-gh` with a peer UID mismatch.

## Decisions

`relay-gh` uses the same UID parser as `pair`. The error names the variable and does not repeat its value.
