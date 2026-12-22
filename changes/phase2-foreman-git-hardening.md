# refactor(git): share bounded Git execution and harden cancellation

## What changed

Mirror diffs and other Git commands share capture, timeout and process-group cleanup. Base tree materialization keeps its staging directory until the blocking worker finishes. Conflict batches use bounded async Git commands and return results in the same order. Mirror consumers can read the stored origin URL and provision disposable CoW copies.

## Why

Cancellation can arrive while a Git helper still holds a pipe open or while a worker is writing a staging tree. Owning the child and staging directory through cleanup lets retries proceed safely.

## Decisions

The conflict oracle preserves its synchronous entry points. Manifest hashing retains incremental SHA-256 and the existing lowercase digest format.
