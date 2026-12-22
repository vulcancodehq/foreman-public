# fix(store): drain writes queued behind shutdown instead of dropping them

## What changed

Store shutdown now runs every write that holds, or has been assigned, writer-queue capacity before shutdown reserves the queue. It includes a write still waiting for its turn on a full queue. Such a write returns its result. Before this change it could get `WriterClosed`, or wait until every store handle was dropped. Writes that start after shutdown begins still fail with `WriterClosed`. Shutdown now also waits for those writes, so a caller must drop or keep polling a pending write future before awaiting shutdown.

## Why

A `main` CI run failed in `graceful_shutdown_drains_in_flight_writes_and_rejects_post_shutdown_ops`: a queued `append_event` got `WriterClosed`. A bounded tokio `send` reserves its slot before it pushes. So the shutdown command could land ahead of a write that had already passed the closed check. The writer thread stopped at the shutdown command and dropped that write. This broke the documented promise that shutdown drains every previously queued write.

## Decisions

- Shutdown reserves the queue's whole capacity before it sends its command. tokio hands out queue slots in FIFO order, so shutdown gets the last slot only after every earlier holder has pushed and the writer has received the write.
- On the shutdown command, the writer thread closes its receiver and keeps receiving until no reserved slot is outstanding. This covers writes that got a slot behind shutdown.
- The regression tests drive the writer thread with a reserved permit, and drive the store with manually polled futures. The store gains no test seam.
