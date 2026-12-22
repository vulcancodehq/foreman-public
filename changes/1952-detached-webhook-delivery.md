# fix(webhook): finish in-flight webhook deliveries after client disconnect

## What changed

- `foremand` finishes a webhook delivery even if GitHub closes the connection first, for example after its 10-second limit. The delivery counts as processed.
- A delivery that shutdown interrupts, or that panics, is no longer left recorded as received. Redelivering it from GitHub processes it instead of answering `duplicate`. A delivery that was already processed stays recorded, even if a duplicate of it is interrupted.
- `foremand` answers 503 `too_many_deliveries_in_flight` when it is already processing as many deliveries as it accepts connections (`max_rpc_connections`). It does not record the refused delivery, so it can be sent again.
- A delivery that shutdown interrupts gets 503 `webhook_interrupted` if its sender is still connected, and so does one that arrives after that point. One that panics gets 500 `webhook_processing_failed`. These used to close the connection without a reply.

## Why

The HTTP request owned the work, so a sender that disconnected cancelled it halfway. The event was not applied, its row stayed, and a manual redelivery was answered `duplicate`.

## Decisions

- Each verified delivery runs in its own task from before its first database call. The request only waits for the result.
- A delivery owns the row it inserts until it succeeds. The row can be released only once the delivery has failed or been cancelled, so a delivery that can still succeed never loses its row. If the row is pruned and a redelivery inserts it again, the first delivery no longer owns it.
- One stop-grace deadline covers draining the webhook server, finishing deliveries and releasing the interrupted ones. Deliveries are interrupted after nine tenths of it, which leaves time for the release.
- The store deletes the remaining rows of failed and cancelled deliveries itself as it closes, after the last queued write. An interrupted delivery is therefore released even if the write queue was full when shutdown started.

## Known limits

- If `foremand` is killed, or its SQLite writer panics, the rows of unfinished deliveries stay recorded.
- If a delivery is still executing a step that cannot be cancelled when the store closes, its row stays recorded whether or not it then succeeds.
