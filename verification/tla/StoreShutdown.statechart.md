# Store writer shutdown

```mermaid
stateDiagram-v2
    [*] --> Open
    Open --> Closing: lock shutdown_state and close writer_slots
    Closing --> Closing: cancel reserve and release assigned capacity
    Closing --> Draining: reserve one mpsc slot and send Shutdown
    Closing --> Joining: reserve fails because the receiver closed
    Draining --> Draining: cancel the wait and retain reply_rx
    Draining --> Joining: receive the checkpoint result or observe a dropped reply
    Joining --> Joining: close the reader pool and start the join, or cancel the wait and retain the join task
    Joining --> Done: observe writer thread exit and return the result
    Done --> Done: return Ok on a later shutdown call
```

Cancelling the active caller releases the mutex. A later caller resumes from the stored phase. The writer continues even while the mutex has no owner. [Shutdown](../../crates/foreman-store/src/store.rs#L580-L667)

`HoldingSlot` covers assigned or acquired semaphore capacity before `try_send`. A pending acquire can fail on its next poll after `writer_slots.close()`. An already returned permit can still reach `try_send`, which may find the channel full or closed. `Sending` holds channel capacity from a successful reservation inside synchronous `try_send` until FIFO publication, which can occur after `rx.close()`. An `Exec` carries its semaphore permit into the writer closure, which drops it before calling `op`. [Admission and write reply](../../crates/foreman-store/src/store.rs#L477-L518)

On `Shutdown`, the writer closes the receiver, saves the reply sender, and drains queued commands and outstanding channel reservations. It then deletes the rows of abandoned webhook deliveries, whose claims were dropped before they settled, runs the passive checkpoint, drops the connection, replies, and exits. On panic, it closes both admission and the receiver, drops the saved reply, and discards queued and late commands before unwinding. [Writer loop](../../crates/foreman-store/src/store.rs#L699-L754)

## Assumptions

- TLC checks a two-slot FIFO with three clients submitting at most one write each. The model represents one live `Store` and serializes shutdown callers by mutex ownership. It abstracts the selection of semaphore waiters, reader leases, and SQLite result values. `DoneOk` records execution and a reply sent by the writer even if the client remains unpolled.
- `Checkpoint` stands for the whole writer tail, including the release of abandoned webhook deliveries. The writer issues those deletes itself, so they need no queue capacity. Their mutex is only held inside synchronous calls, so the writer never waits there for an unpolled client. A writer panic skips them.
- Writer and active shutdown steps are weakly fair. Write closures eventually return or panic, the shutdown checkpoint returns, and the join task reports writer exit. Client polls have no fairness. When the FIFO is empty, the writer can receive an already reserved synchronous send in the same step as its publication. This models the remainder of an in-progress `try_send` with no further `.await`.
- The `reserve_many` mutation disables `writer_slots`. Writes wait directly on `mpsc`, and shutdown calls `reserve_many(QueueCap)`. The model abstracts the order among writes waiting ahead of shutdown. With a healthy writer, an unpolled write can hold its assigned channel permit and stall the bulk reservation.

| TLC property                             | Rust boundary                                                                                                                                                                                                                                               |
| ---------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `TypeOK`                                 | The store defines the phases and creates a bounded channel and semaphore. [Fields](../../crates/foreman-store/src/store.rs#L323-L347), [initialization](../../crates/foreman-store/src/store.rs#L427-L452)                                                  |
| `ValidShutdownProgress`                  | The mutex holds state across cancellation. Reservation failure moves directly from `Closing` to `Joining`. [Shutdown](../../crates/foreman-store/src/store.rs#L588-L665)                                                                                    |
| `NoQueuedWriteDroppedOnGracefulShutdown` | `try_send` admits a write. The receive loop continues after `Shutdown`. [Send](../../crates/foreman-store/src/store.rs#L505-L517), [receive](../../crates/foreman-store/src/store.rs#L717-L743)                                                             |
| `NoWriteExecutedAfterCheckpoint`         | The writer releases abandoned deliveries and checkpoints after the receive loop ends, and drops the connection before replying. [Writer tail](../../crates/foreman-store/src/store.rs#L743-L751)                                                            |
| `NoWriteExecutedAfterWriterPanic`        | The panic handler closes admission and the receiver and skips executing later writes. [Panic handler](../../crates/foreman-store/src/store.rs#L719-L733)                                                                                                    |
| `NoCommandStrandedAtWriterExit`          | The shutdown and panic paths receive until the FIFO is empty and outstanding channel permits are used or dropped. [Receive loop](../../crates/foreman-store/src/store.rs#L717-L743)                                                                         |
| `ReaderPoolClosedBeforeDone`             | `Joining` closes the pool before waiting on the stored join task and setting `Done`. [Join](../../crates/foreman-store/src/store.rs#L620-L662)                                                                                                              |
| `ShutdownCompletesWithoutDeadlock`       | Writes wait on separate admission capacity. Shutdown reserves one channel slot and resumes with the preserved reply or join task. [Write](../../crates/foreman-store/src/store.rs#L497-L517), [shutdown](../../crates/foreman-store/src/store.rs#L588-L662) |
