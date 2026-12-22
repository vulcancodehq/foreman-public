# test(lanes): make the resume ledger-lock test reliable

## What changed

The resume snapshot test gates an unexpected second snapshot read on the competing writer settling, and gives that writer 2 seconds to acquire the lock. Lock detection allows 10 seconds. A permanent injected delay confirms that legitimate locked work can exceed the former 150 ms bound.

## Why

Real file and fsync operations can hold the lock beyond the old contender timeout under suite load. The test still requires exactly one snapshot read before locking and a successful resume and competing write. Production lock behaviour and timeouts are unchanged.
